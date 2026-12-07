//! Persistence: the whole workspace as JSON files under `~/.tongs/`.
//!
//! Every document is written to `<name>.json.tmp` first and then renamed over
//! its target, so an interrupted write can never publish a half-written file.
//! Reading is forgiving: a missing *or* corrupt document yields the `Default`
//! value instead of an error, because losing saved work is not an option the
//! user picked.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::model::{new_id, AppSettings, Collection, Environment, HistoryEntry, Method};

/// Saved collections document.
const COLLECTIONS_FILE: &str = "collections.json";
/// The single active environment document.
const ENVIRONMENT_FILE: &str = "environment.json";
/// Recent request history document.
const HISTORY_FILE: &str = "history.json";
/// The most recent collection run.
pub const LAST_RUN_FILE: &str = "last-run.json";
/// Mock server routes.
pub const MOCKS_FILE: &str = "mocks.json";
/// Monitors.
pub const MONITORS_FILE: &str = "monitors.json";
/// BYO cloud / server / webview settings document.
const SETTINGS_FILE: &str = "settings.json";

/// How many history entries are kept on disk and in memory.
const HISTORY_LIMIT: usize = 100;

/// Everything Tongs keeps on disk.
#[derive(Debug, Default)]
pub struct Workspace {
    pub collections: Vec<Collection>,
    pub environment: Environment,
    pub history: Vec<HistoryEntry>,
    pub settings: AppSettings,
}

/// Base directory for all state (`~/.tongs`).
pub fn dir() -> PathBuf {
    let home = if cfg!(windows) {
        std::env::var_os("USERPROFILE")
    } else {
        std::env::var_os("HOME")
    };

    match home {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(".tongs"),
        // No usable home variable: stay relative rather than panicking.
        _ => PathBuf::from(".tongs"),
    }
}

impl Workspace {
    /// Loads the workspace from the user's directory.
    pub fn load() -> Self {
        Self::load_from(&dir())
    }

    /// Loads the workspace from an arbitrary directory (missing files default).
    pub fn load_from(base: &Path) -> Self {
        Self {
            collections: read_json(base, COLLECTIONS_FILE),
            environment: read_json(base, ENVIRONMENT_FILE),
            history: read_json(base, HISTORY_FILE),
            settings: read_json(base, SETTINGS_FILE),
        }
    }

    /// Persists the workspace to the user's directory.
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&dir())
    }

    /// Persists the workspace to an arbitrary directory.
    pub fn save_to(&self, base: &Path) -> std::io::Result<()> {
        create_private_dir(base)?;

        write_json(base, COLLECTIONS_FILE, &self.collections)?;
        write_json(base, ENVIRONMENT_FILE, &self.environment)?;
        write_json(base, HISTORY_FILE, &self.history)?;
        write_json(base, SETTINGS_FILE, &self.settings)?;

        Ok(())
    }

    /// Records one finished (or failed) request at the front of the history.
    pub fn record(&mut self, method: Method, url: String, status: Option<u16>) {
        self.history.insert(
            0,
            HistoryEntry {
                timestamp: unix_seconds(),
                method,
                url,
                status,
            },
        );
        self.history.truncate(HISTORY_LIMIT);
    }
}

/// Saves one standalone document into the user's directory.
pub fn save_document<T: Serialize + ?Sized>(name: &str, value: &T) -> std::io::Result<()> {
    let base = dir();
    create_private_dir(&base)?;
    write_json(&base, name, value)
}

fn create_private_dir(base: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(base)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Loads one standalone document, falling back to `Default` when missing.
pub fn load_document<T: DeserializeOwned + Default>(name: &str) -> T {
    read_json(&dir(), name)
}

/// Current wall-clock time in unix seconds (0 if the clock is before the epoch).
fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Reads one JSON document, falling back to `T::default()` when the file is
/// missing, unreadable or corrupt.
fn read_json<T: DeserializeOwned + Default>(base: &Path, name: &str) -> T {
    let raw = match std::fs::read_to_string(base.join(name)) {
        Ok(raw) => raw,
        Err(_) => return T::default(),
    };

    serde_json::from_str(&raw).unwrap_or_default()
}

/// Serializes `value` with pretty printing and publishes it atomically.
fn write_json<T: Serialize + ?Sized>(base: &Path, name: &str, value: &T) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;

    write_atomic(base, name, json.as_bytes())
}

/// Writes `bytes` to a unique `<name>.<id>.tmp`, then renames it over `<name>`.
fn write_atomic(base: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let target = base.join(name);
    let tmp = base.join(format!("{name}.{}.tmp", new_id("w")));

    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        // Best effort: get the bytes onto disk before the rename publishes them.
        let _ = file.sync_all();
    }

    if let Err(err) = std::fs::rename(&tmp, &target) {
        // Never leave a stray `.tmp` behind on a failed publish.
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Auth, EnvVar, SavedRequest};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Unique, self-cleaning temp directory so tests never touch `~/.tongs`.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);

            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tongs-store-{label}-{}-{nanos:x}-{seq:x}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);

            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sample_workspace() -> Workspace {
        let mut ws = Workspace::default();
        ws.collections.push(Collection {
            id: "col-1".to_string(),
            name: "Demo".to_string(),
            requests: vec![SavedRequest {
                id: "req-1".to_string(),
                name: "Create thing".to_string(),
                method: Method::Post,
                url: "https://example.com/things".to_string(),
                headers: vec![("Accept".to_string(), "application/json".to_string())],
                body: "{\"a\":1}".to_string(),
                auth: Auth::Bearer {
                    token: "secret".to_string(),
                },
                timeout_secs: Some(45),
                insecure: true,
                pre_request_script: "pm.variables.set('a', '1');".to_string(),
                post_response_script: String::new(),
                kind: crate::model::RequestKind::GraphQl,
                graphql_query: "query { viewer { login } }".to_string(),
                graphql_variables: "{\"id\":1}".to_string(),
            }],
        });
        ws.environment = Environment {
            name: "dev".to_string(),
            vars: vec![
                EnvVar {
                    key: "host".to_string(),
                    value: "localhost:8080".to_string(),
                    enabled: true,
                },
                EnvVar {
                    key: "disabled".to_string(),
                    value: "nope".to_string(),
                    enabled: false,
                },
            ],
        };
        ws.history = vec![
            HistoryEntry {
                timestamp: 1_700_000_000,
                method: Method::Get,
                url: "https://a.test/1".to_string(),
                status: Some(200),
            },
            HistoryEntry {
                timestamp: 1_699_999_000,
                method: Method::Delete,
                url: "https://b.test/2".to_string(),
                status: None,
            },
        ];
        ws
    }

    #[test]
    fn save_then_load_roundtrips_all_three_documents() {
        let tmp = TempDir::new("roundtrip");
        let ws = sample_workspace();

        ws.save_to(&tmp.path).expect("save_to should succeed");
        let loaded = Workspace::load_from(&tmp.path);

        // Collections.
        assert_eq!(loaded.collections.len(), 1);
        let col = &loaded.collections[0];
        assert_eq!(col.id, "col-1");
        assert_eq!(col.name, "Demo");
        assert_eq!(col.requests.len(), 1);
        let req = &col.requests[0];
        assert_eq!(req.id, "req-1");
        assert_eq!(req.name, "Create thing");
        assert_eq!(req.method, Method::Post);
        assert_eq!(req.url, "https://example.com/things");
        assert_eq!(
            req.headers,
            vec![("Accept".to_string(), "application/json".to_string())]
        );
        assert_eq!(req.body, "{\"a\":1}");
        assert_eq!(
            req.auth,
            Auth::Bearer {
                token: "secret".to_string()
            }
        );
        assert_eq!(req.timeout_secs, Some(45));
        assert!(req.insecure);
        assert_eq!(req.pre_request_script, "pm.variables.set('a', '1');");
        assert!(req.post_response_script.is_empty());
        assert_eq!(req.kind, crate::model::RequestKind::GraphQl);
        assert_eq!(req.graphql_query, "query { viewer { login } }");
        assert_eq!(req.graphql_variables, "{\"id\":1}");

        // Environment.
        assert_eq!(loaded.environment.name, "dev");
        assert_eq!(loaded.environment.vars.len(), 2);
        assert_eq!(loaded.environment.vars[0].key, "host");
        assert_eq!(loaded.environment.vars[0].value, "localhost:8080");
        assert!(loaded.environment.vars[0].enabled);
        assert_eq!(loaded.environment.vars[1].key, "disabled");
        assert!(!loaded.environment.vars[1].enabled);

        // History.
        assert_eq!(loaded.history.len(), 2);
        assert_eq!(loaded.history[0].timestamp, 1_700_000_000);
        assert_eq!(loaded.history[0].method, Method::Get);
        assert_eq!(loaded.history[0].url, "https://a.test/1");
        assert_eq!(loaded.history[0].status, Some(200));
        assert_eq!(loaded.history[1].method, Method::Delete);
        assert_eq!(loaded.history[1].status, None);
    }

    #[test]
    fn save_overwrites_previous_documents_and_leaves_no_tmp_files() {
        let tmp = TempDir::new("overwrite");

        sample_workspace().save_to(&tmp.path).unwrap();

        let mut second = Workspace::default();
        second.environment.name = "prod".to_string();
        second.collections.push(Collection::default());
        second.save_to(&tmp.path).unwrap();

        let loaded = Workspace::load_from(&tmp.path);
        assert_eq!(loaded.environment.name, "prod");
        assert_eq!(loaded.history.len(), 0);
        assert_eq!(loaded.collections.len(), 1);

        for entry in std::fs::read_dir(&tmp.path).unwrap() {
            let name = entry.unwrap().file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.ends_with(".tmp"),
                "atomic write left a stray temp file: {name}"
            );
        }
        assert!(tmp.join(COLLECTIONS_FILE).is_file());
        assert!(tmp.join(ENVIRONMENT_FILE).is_file());
        assert!(tmp.join(HISTORY_FILE).is_file());
    }

    #[test]
    fn documents_are_pretty_printed_json() {
        let tmp = TempDir::new("pretty");
        sample_workspace().save_to(&tmp.path).unwrap();

        let raw = std::fs::read_to_string(tmp.join(COLLECTIONS_FILE)).unwrap();
        assert!(raw.contains('\n'), "expected multi-line JSON, got: {raw}");
        assert!(
            raw.contains("\n  "),
            "expected two-space indentation, got: {raw}"
        );

        let parsed: Vec<Collection> = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.len(), 1);

        let env_raw = std::fs::read_to_string(tmp.join(ENVIRONMENT_FILE)).unwrap();
        assert!(env_raw.contains('\n'));
        serde_json::from_str::<Environment>(&env_raw).unwrap();
    }

    #[test]
    fn save_creates_missing_base_directory() {
        let tmp = TempDir::new("mkdir");
        let nested = tmp.path.join("a").join("b");

        sample_workspace()
            .save_to(&nested)
            .expect("save_to should create the directory");

        assert!(nested.is_dir());
        let loaded = Workspace::load_from(&nested);
        assert_eq!(loaded.environment.name, "dev");
    }

    #[test]
    fn missing_directory_yields_defaults() {
        let tmp = TempDir::new("missing-dir");
        let absent = tmp.path.join("does-not-exist");

        let loaded = Workspace::load_from(&absent);

        assert!(loaded.collections.is_empty());
        assert!(loaded.history.is_empty());
        assert_eq!(loaded.environment.name, "");
        assert!(loaded.environment.vars.is_empty());
    }

    #[test]
    fn missing_individual_files_yield_defaults() {
        let tmp = TempDir::new("missing-files");

        // Only collections.json exists; the other two files are absent.
        let mut ws = Workspace::default();
        ws.collections.push(Collection {
            id: "only".to_string(),
            name: "Only".to_string(),
            requests: Vec::new(),
        });
        ws.save_to(&tmp.path).unwrap();
        std::fs::remove_file(tmp.join(ENVIRONMENT_FILE)).unwrap();
        std::fs::remove_file(tmp.join(HISTORY_FILE)).unwrap();

        let loaded = Workspace::load_from(&tmp.path);

        assert_eq!(loaded.collections.len(), 1);
        assert_eq!(loaded.collections[0].name, "Only");
        assert_eq!(loaded.environment.name, Environment::default().name);
        assert!(loaded.environment.vars.is_empty());
        assert!(loaded.history.is_empty());
    }

    #[test]
    fn corrupt_files_yield_defaults_instead_of_panicking() {
        let tmp = TempDir::new("corrupt");
        sample_workspace().save_to(&tmp.path).unwrap();

        std::fs::write(tmp.join(COLLECTIONS_FILE), b"{ not json at all ").unwrap();
        std::fs::write(tmp.join(ENVIRONMENT_FILE), b"\x00\x01garbage").unwrap();
        std::fs::write(tmp.join(HISTORY_FILE), b"[{\"timestamp\":\"nope\"}]").unwrap();

        let loaded = Workspace::load_from(&tmp.path);

        assert!(loaded.collections.is_empty());
        assert!(loaded.environment.vars.is_empty());
        assert_eq!(loaded.environment.name, "");
        assert!(loaded.history.is_empty());
    }

    #[test]
    fn empty_file_yields_defaults() {
        let tmp = TempDir::new("empty-file");
        std::fs::create_dir_all(&tmp.path).unwrap();
        std::fs::write(tmp.join(COLLECTIONS_FILE), b"").unwrap();

        let loaded = Workspace::load_from(&tmp.path);

        assert!(loaded.collections.is_empty());
        assert_eq!(loaded.environment.name, Environment::default().name);
        assert!(loaded.environment.vars.is_empty());
    }

    #[test]
    fn record_prepends_and_caps_history_at_100() {
        let mut ws = Workspace::default();

        for i in 0..150u32 {
            ws.record(Method::Get, format!("https://example.com/{i}"), Some(200));
        }

        assert_eq!(ws.history.len(), HISTORY_LIMIT);
        assert_eq!(ws.history[0].url, "https://example.com/149");
        assert_eq!(ws.history[0].method, Method::Get);
        assert_eq!(ws.history[0].status, Some(200));
        assert_eq!(ws.history[HISTORY_LIMIT - 1].url, "https://example.com/50");
        assert!(ws
            .history
            .windows(2)
            .all(|pair| pair[0].timestamp >= pair[1].timestamp));

        let now = unix_seconds();
        assert!(
            ws.history[0].timestamp <= now + 1 && ws.history[0].timestamp + 60 >= now,
            "record should stamp unix seconds near now"
        );
    }

    #[test]
    fn record_keeps_status_none_and_other_methods() {
        let mut ws = Workspace::default();

        ws.record(Method::Delete, "https://x.test/a".to_string(), None);
        ws.record(Method::Patch, "https://x.test/b".to_string(), Some(418));

        assert_eq!(ws.history.len(), 2);
        assert_eq!(ws.history[0].url, "https://x.test/b");
        assert_eq!(ws.history[0].method, Method::Patch);
        assert_eq!(ws.history[0].status, Some(418));
        assert_eq!(ws.history[1].url, "https://x.test/a");
        assert_eq!(ws.history[1].status, None);
    }

    #[test]
    fn recorded_history_survives_a_save_and_load() {
        let tmp = TempDir::new("record-persist");
        let mut ws = Workspace::default();
        ws.record(Method::Post, "https://example.com/one".to_string(), Some(201));
        ws.record(Method::Get, "https://example.com/two".to_string(), None);

        ws.save_to(&tmp.path).unwrap();
        let loaded = Workspace::load_from(&tmp.path);

        assert_eq!(loaded.history.len(), 2);
        assert_eq!(loaded.history[0].url, "https://example.com/two");
        assert_eq!(loaded.history[1].url, "https://example.com/one");
        assert_eq!(loaded.history[1].status, Some(201));
    }

    #[test]
    fn dir_points_at_dot_tongs_and_never_panics() {
        let path = dir();

        assert_eq!(
            path.file_name().map(|name| name.to_os_string()),
            Some(std::ffi::OsString::from(".tongs"))
        );
    }
}
