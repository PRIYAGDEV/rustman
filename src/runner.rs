//! The collection runner: every request in a collection, iterated on the
//! background runtime, reporting one row at a time.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::http::{execute, Engine};
use crate::interp;
use crate::model::{Job, SavedRequest};
use crate::scripts;

/// One finished request inside one iteration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRow {
    pub iteration: u32,
    pub name: String,
    pub status: Option<u16>,
    pub elapsed_ms: u64,
    pub tests_passed: usize,
    pub tests_failed: usize,
    pub error: Option<String>,
}

impl RunRow {
    /// A row counts as failed when the request errored or a test failed.
    pub fn failed(&self) -> bool {
        self.error.is_some() || self.tests_failed > 0
    }
}

/// The document persisted to `~/.tongs/last-run.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRun {
    pub collection: String,
    pub started_at: u64,
    pub iterations: u32,
    pub rows: Vec<RunRow>,
    pub aborted: bool,
}

impl LastRun {
    pub fn passed(&self) -> usize {
        self.rows.iter().filter(|row| !row.failed()).count()
    }

    pub fn failed(&self) -> usize {
        self.rows.iter().filter(|row| row.failed()).count()
    }
}

/// What the UI configures before pressing Start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunConfig {
    pub iterations: u32,
    pub delay_ms: u64,
    /// One map per iteration; these override the active environment.
    pub data: Vec<HashMap<String, String>>,
}

/// Progress messages from the runner task.
#[derive(Debug)]
pub enum RunnerEvent {
    Row(Box<RunRow>),
    Finished(Box<LastRun>),
    Stopped(Box<LastRun>),
    Failed(String),
}

/// All requests of a collection in run order.
pub fn flatten(requests: &[SavedRequest]) -> Vec<SavedRequest> {
    requests.to_vec()
}

/// The variables one iteration runs with: the data row wins over the
/// environment.
pub fn iteration_vars(
    base: &HashMap<String, String>,
    row: Option<&HashMap<String, String>>,
) -> HashMap<String, String> {
    let mut vars = base.clone();
    if let Some(row) = row {
        for (key, value) in row {
            vars.insert(key.clone(), value.clone());
        }
    }
    vars
}

/// Reads a CSV or JSON data file into one variable map per iteration.
pub fn parse_data(path: &std::path::Path) -> Result<Vec<HashMap<String, String>>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;

    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match extension.as_str() {
        "csv" => parse_csv(&text),
        "json" => parse_json(&text),
        other => Err(format!(
            "unsupported data file type `{other}` — use .csv or .json"
        )),
    }
}

/// First row is the header, every following row one iteration.
pub fn parse_csv(text: &str) -> Result<Vec<HashMap<String, String>>, String> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());

    let headers = reader
        .headers()
        .map_err(|err| format!("cannot read the CSV header: {err}"))?
        .iter()
        .map(str::to_string)
        .collect::<Vec<_>>();

    if headers.is_empty() {
        return Err("the CSV file has no header row".to_string());
    }

    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|err| format!("cannot read a CSV row: {err}"))?;
        let mut row = HashMap::new();
        for (index, header) in headers.iter().enumerate() {
            row.insert(
                header.clone(),
                record.get(index).unwrap_or_default().to_string(),
            );
        }
        rows.push(row);
    }

    Ok(rows)
}

/// An array of objects; one object per iteration.
pub fn parse_json(text: &str) -> Result<Vec<HashMap<String, String>>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|err| format!("data file is not JSON: {err}"))?;

    let array = value
        .as_array()
        .ok_or_else(|| "the JSON data file must be an array of objects".to_string())?;

    let mut rows = Vec::new();
    for (index, entry) in array.iter().enumerate() {
        let object = entry
            .as_object()
            .ok_or_else(|| format!("entry {index} is not an object"))?;

        let mut row = HashMap::new();
        for (key, value) in object {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            row.insert(key.clone(), text);
        }
        rows.push(row);
    }

    Ok(rows)
}

/// Runs a collection on the engine runtime, sending one event per request.
pub fn spawn(
    engine: &Engine,
    collection: String,
    requests: Vec<SavedRequest>,
    base_vars: HashMap<String, String>,
    config: RunConfig,
    stop: Arc<AtomicBool>,
    tx: Sender<RunnerEvent>,
) {
    let engine = engine.clone();
    engine.clone().handle().spawn(async move {
        let mut iterations = config.iterations.max(1);
        if !config.data.is_empty() {
            iterations = iterations.min(config.data.len() as u32);
        }
        let mut run = LastRun {
            collection,
            started_at: unix_seconds(),
            iterations,
            rows: Vec::new(),
            aborted: false,
        };

        for iteration in 1..=iterations {
            let row_vars = config.data.get((iteration - 1) as usize);
            let vars = iteration_vars(&base_vars, row_vars);

            for request in &requests {
                if stop.load(Ordering::SeqCst) {
                    run.aborted = true;
                    let _ = tx.send(RunnerEvent::Stopped(Box::new(run)));
                    return;
                }

                let row = run_one(&engine, request, &vars, iteration).await;

                if tx.send(RunnerEvent::Row(Box::new(row.clone()))).is_err() {
                    return;
                }
                run.rows.push(row);

                if config.delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(config.delay_ms)).await;
                }
            }

            if stop.load(Ordering::SeqCst) {
                run.aborted = true;
                break;
            }
        }

        let event = if run.aborted {
            RunnerEvent::Stopped(Box::new(run))
        } else {
            RunnerEvent::Finished(Box::new(run))
        };
        let _ = tx.send(event);
    });
}

/// Runs a collection once, without the UI, and returns the results.
pub async fn run_collection(
    engine: &Engine,
    collection: &str,
    requests: &[SavedRequest],
    vars: &HashMap<String, String>,
) -> LastRun {
    let mut run = LastRun {
        collection: collection.to_string(),
        started_at: unix_seconds(),
        iterations: 1,
        rows: Vec::new(),
        aborted: false,
    };

    for request in requests {
        run.rows.push(run_one(engine, request, vars, 1).await);
    }

    run
}

/// Executes one request with its scripts.
async fn run_one(
    engine: &Engine,
    request: &SavedRequest,
    vars: &HashMap<String, String>,
    iteration: u32,
) -> RunRow {
    let mut vars = vars.clone();
    let has_pre = !request.pre_request_script.trim().is_empty();

    let pre = scripts::run(
        &request.pre_request_script,
        &scripts::ScriptRequest {
            url: request.url.clone(),
            method: request.method.as_str().to_string(),
            headers: request.headers.clone(),
        },
        None,
        &vars,
    );
    if has_pre {
        for key in &pre.removed_variables {
            vars.remove(key);
        }
        for (key, value) in &pre.variables {
            vars.insert(key.clone(), value.clone());
        }
    }

    let mut headers = if has_pre {
        pre.headers.clone()
    } else {
        request.headers.clone()
    };
    for (key, value) in headers.iter_mut() {
        *key = interp::interpolate(key, &vars);
        *value = interp::interpolate(value, &vars);
    }

    let body = if request.body.trim().is_empty() {
        None
    } else {
        Some(interp::interpolate(&request.body, &vars))
    };

    let job = Job {
        method: request.method,
        url: interp::interpolate(&request.url, &vars),
        headers,
        body,
        auth: interp::auth(&request.auth, &vars),
        timeout_secs: request.timeout_secs,
        insecure: request.insecure,
        proxy_url: None,
    };

    let name = display_name(request);
    let started = Instant::now();
    let client = engine.client(request.insecure);

    match execute(&client, &job, started).await {
        Ok(response) => {
            let post = scripts::run(
                &request.post_response_script,
                &scripts::ScriptRequest {
                    url: job.url.clone(),
                    method: job.method.as_str().to_string(),
                    headers: job.headers.clone(),
                },
                Some(&scripts::ScriptResponse {
                    code: response.status,
                    headers: response.headers.clone(),
                    body: response.body.clone(),
                    time_ms: response.elapsed.as_millis(),
                }),
                &vars,
            );

            let mut tests_passed = post.tests.iter().filter(|test| test.passed).count();
            let mut tests_failed = post.tests.iter().filter(|test| !test.passed).count();
            if has_pre {
                tests_passed += pre.tests.iter().filter(|test| test.passed).count();
                tests_failed += pre.tests.iter().filter(|test| !test.passed).count();
            }

            RunRow {
                iteration,
                name,
                status: Some(response.status),
                elapsed_ms: response.elapsed.as_millis() as u64,
                tests_passed,
                tests_failed,
                error: post.error,
            }
        }
        Err(err) => RunRow {
            iteration,
            name,
            status: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
            tests_passed: 0,
            tests_failed: 0,
            error: Some(err),
        },
    }
}

/// The sidebar label of a request, falling back to its URL.
fn display_name(request: &SavedRequest) -> String {
    if request.name.trim().is_empty() {
        request.url.clone()
    } else {
        request.name.clone()
    }
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Auth, Method};

    fn request(name: &str, url: &str) -> SavedRequest {
        SavedRequest {
            id: format!("id-{name}"),
            name: name.to_string(),
            method: Method::Get,
            url: url.to_string(),
            ..SavedRequest::default()
        }
    }

    #[test]
    fn flatten_keeps_declaration_order() {
        let requests = vec![request("a", "https://a.test"), request("b", "https://b.test")];
        let names: Vec<String> = flatten(&requests).iter().map(display_name).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn unnamed_requests_fall_back_to_their_url() {
        let unnamed = request("", "https://a.test/x");
        assert_eq!(display_name(&unnamed), "https://a.test/x");
    }

    #[test]
    fn data_rows_override_the_environment_only() {
        let base = HashMap::from([
            ("host".to_string(), "prod.test".to_string()),
            ("keep".to_string(), "1".to_string()),
        ]);
        let row = HashMap::from([("host".to_string(), "csv.test".to_string())]);

        let vars = iteration_vars(&base, Some(&row));
        assert_eq!(vars.get("host").map(String::as_str), Some("csv.test"));
        assert_eq!(vars.get("keep").map(String::as_str), Some("1"));

        let untouched = iteration_vars(&base, None);
        assert_eq!(untouched.get("host").map(String::as_str), Some("prod.test"));
    }

    #[test]
    fn a_row_fails_on_error_or_on_a_failed_test() {
        let ok = RunRow {
            status: Some(200),
            ..RunRow::default()
        };
        assert!(!ok.failed());

        let failed_test = RunRow {
            status: Some(200),
            tests_failed: 1,
            ..RunRow::default()
        };
        assert!(failed_test.failed());

        let transport_error = RunRow {
            error: Some("connection refused".to_string()),
            ..RunRow::default()
        };
        assert!(transport_error.failed());
    }

    #[test]
    fn summary_counts_passed_and_failed_rows() {
        let run = LastRun {
            rows: vec![
                RunRow {
                    status: Some(200),
                    ..RunRow::default()
                },
                RunRow {
                    status: Some(500),
                    tests_failed: 2,
                    ..RunRow::default()
                },
                RunRow {
                    error: Some("timeout".to_string()),
                    ..RunRow::default()
                },
            ],
            ..LastRun::default()
        };

        assert_eq!(run.passed(), 1);
        assert_eq!(run.failed(), 2);
    }

    #[test]
    fn last_run_document_roundtrips_through_json() {
        let run = LastRun {
            collection: "Demo".to_string(),
            started_at: 1_700_000_000,
            iterations: 2,
            rows: vec![RunRow {
                iteration: 2,
                name: "GET /items".to_string(),
                status: Some(201),
                elapsed_ms: 12,
                tests_passed: 3,
                tests_failed: 0,
                error: None,
            }],
            aborted: false,
        };

        let json = serde_json::to_string(&run).expect("serialize");
        let back: LastRun = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, run);
    }

    #[test]
    fn csv_header_names_become_the_variables() {
        let rows = parse_csv("host,id\ncsv.test,1\ncsv.test,2\n").expect("parse");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("host").map(String::as_str), Some("csv.test"));
        assert_eq!(rows[1].get("id").map(String::as_str), Some("2"));
    }

    #[test]
    fn csv_tolerates_short_rows_and_rejects_empty_files() {
        let rows = parse_csv("a,b\n1\n").expect("parse");
        assert_eq!(rows[0].get("b").map(String::as_str), Some(""));

        assert!(parse_csv("").is_err());
    }

    #[test]
    fn json_arrays_become_one_map_per_object() {
        let rows = parse_json(r#"[{"host":"a.test","port":8080},{"host":"b.test","ok":true}]"#)
            .expect("parse");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("port").map(String::as_str), Some("8080"));
        assert_eq!(rows[1].get("ok").map(String::as_str), Some("true"));
    }

    #[test]
    fn json_data_must_be_an_array_of_objects() {
        assert!(parse_json(r#"{"host":"a.test"}"#).is_err());
        assert!(parse_json(r#"[1,2]"#).is_err());
        assert!(parse_json("not json").is_err());
    }

    #[test]
    fn data_files_are_dispatched_by_extension() {
        let dir = std::env::temp_dir().join(format!("tongs-data-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let csv_path = dir.join("rows.csv");
        std::fs::write(&csv_path, "host\na.test\n").unwrap();
        assert_eq!(
            parse_data(&csv_path).unwrap()[0]
                .get("host")
                .map(String::as_str),
            Some("a.test")
        );

        let json_path = dir.join("rows.json");
        std::fs::write(&json_path, r#"[{"host":"a.test"}]"#).unwrap();
        assert_eq!(
            parse_data(&json_path).unwrap()[0]
                .get("host")
                .map(String::as_str),
            Some("a.test")
        );

        let txt_path = dir.join("rows.txt");
        std::fs::write(&txt_path, "host\na.test\n").unwrap();
        assert!(parse_data(&txt_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unused_default_keeps_auth_none() {
        assert_eq!(Auth::None, request("x", "https://x.test").auth);
    }
}
