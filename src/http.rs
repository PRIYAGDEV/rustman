//! The http engine: one background thread owning a current-thread tokio runtime,
//! fed by an unbounded channel and answering through an std mpsc sender.
//!
//! The [`Engine`] handle is cloneable, so the UI thread can also spawn runner,
//! websocket, mock-server and monitor tasks on the same runtime and reuse the
//! same connection pool.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::model::{ApiKeyLocation, Auth, Job, Method, Reply, ResponseData};

/// Timeout applied when a request does not carry its own.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

const USER_AGENT: &str = concat!("tongs/", env!("CARGO_PKG_VERSION"));

/// A cloneable handle to the background runtime and its http clients.
#[derive(Clone)]
pub struct Engine {
    inbox: UnboundedSender<Job>,
    client: reqwest::Client,
    insecure_client: reqwest::Client,
    handle: tokio::runtime::Handle,
}

impl Engine {
    /// Queues one request; its reply arrives on the channel given to
    /// [`spawn_engine`].
    pub fn submit(&self, job: Job) -> Result<(), String> {
        self.inbox
            .send(job)
            .map_err(|_| "the http engine is no longer running".to_string())
    }

    /// Handle used to spawn runner, websocket, mock-server and monitor tasks.
    pub fn handle(&self) -> tokio::runtime::Handle {
        self.handle.clone()
    }

    /// The shared client, or the one that ignores certificate errors.
    pub fn client(&self, insecure: bool) -> reqwest::Client {
        if insecure {
            self.insecure_client.clone()
        } else {
            self.client.clone()
        }
    }
}

fn build_client(insecure: bool) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        .danger_accept_invalid_certs(insecure)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|err| format!("cannot build http client: {err}"))
}

/// Spawns the http thread and returns the handle the UI sends jobs through.
pub fn spawn_engine(reply_tx: Sender<Reply>) -> Result<Engine, String> {
    let client = build_client(false)?;
    let insecure_client = build_client(true)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start async runtime: {err}"))?;
    let handle = runtime.handle().clone();

    let (job_tx, mut job_rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
    let loop_client = client.clone();
    let loop_insecure = insecure_client.clone();

    std::thread::Builder::new()
        .name("tongs-http".to_string())
        .spawn(move || {
            runtime.block_on(async move {
                while let Some(job) = job_rx.recv().await {
                    let client = if job.insecure {
                        &loop_insecure
                    } else {
                        &loop_client
                    };
                    let started = Instant::now();
                    let result = execute(client, &job, started).await;
                    if reply_tx.send(Reply { result }).is_err() {
                        break;
                    }
                }
            });
        })
        .map_err(|err| format!("failed to spawn the http thread: {err}"))?;

    Ok(Engine {
        inbox: job_tx,
        client,
        insecure_client,
        handle,
    })
}

/// Runs one request and measures it from `started`.
pub async fn execute(
    client: &reqwest::Client,
    job: &Job,
    started: Instant,
) -> Result<ResponseData, String> {
    let mut url = job.url.clone();

    if let Auth::ApiKey {
        key,
        value,
        location: ApiKeyLocation::Query,
    } = &job.auth
    {
        if !key.is_empty() {
            let separator = if url.contains('?') { '&' } else { '?' };
            url.push(separator);
            url.push_str(&percent_encode(key));
            url.push('=');
            url.push_str(&percent_encode(value));
        }
    }

    let proxied_client;
    let active_client = if let Some(proxy_url) = job
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|err| describe(&err))?;
        proxied_client = reqwest::Client::builder()
            .proxy(proxy)
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("rustman/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| describe(&err))?;
        &proxied_client
    } else {
        client
    };

    let mut request = active_client.request(job.method.to_reqwest(), &url);

    if let Some(secs) = job.timeout_secs {
        if secs > 0 {
            request = request.timeout(Duration::from_secs(secs));
        }
    }

    for (key, value) in &job.headers {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        request = request.header(key, value.as_str());
    }

    match &job.auth {
        Auth::Bearer { token } if !token.is_empty() => {
            request = request.bearer_auth(token);
        }
        Auth::Basic { username, password } => {
            request = request.basic_auth(username, Some(password));
        }
        Auth::OAuth2 { access_token, .. } if !access_token.is_empty() => {
            request = request.bearer_auth(access_token);
        }
        Auth::ApiKey {
            key,
            value,
            location: ApiKeyLocation::Header,
        } if !key.is_empty() => {
            request = request.header(key.as_str(), value.as_str());
        }
        _ => {}
    }

    if let Some(body) = &job.body {
        request = request.body(body.clone());
    }

    let response = request.send().await.map_err(|err| describe(&err))?;
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.to_string(),
                value.to_str().unwrap_or("<non-utf8>").to_string(),
            )
        })
        .collect();
    let body = response.text().await.map_err(|err| describe(&err))?;

    Ok(ResponseData {
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or_default().to_string(),
        headers,
        body,
        elapsed: started.elapsed(),
    })
}

/// Returns true when `url` uses `https://` or targets a local loopback dev server.
pub fn is_allowed_sync_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("https://") {
        return true;
    }
    for prefix in [
        "http://localhost",
        "http://127.0.0.1",
        "http://[::1]",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.is_empty() || rest.starts_with(':') || rest.starts_with('/') {
                return true;
            }
        }
    }
    false
}

/// Executes a synchronous one-shot HTTP call for BYO cloud workspace sync.
pub fn sync_request(
    method: Method,
    url: &str,
    token: &str,
    body: Option<String>,
) -> Result<(u16, String), String> {
    let url = url.trim();
    if !is_allowed_sync_url(url) {
        return Err(
            "BYO cloud sync requires an https:// URL (or http://localhost for local dev)"
                .to_string(),
        );
    }

    let https_only = url.to_ascii_lowercase().starts_with("https://");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start async runtime: {err}"))?;

    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .https_only(https_only)
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("tongs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| describe(&err))?;

        let mut req = client
            .request(method.to_reqwest(), url)
            .header("Content-Type", "application/json");
        if !token.is_empty() {
            req = req.bearer_auth(token);
        }
        if let Some(body) = body {
            req = req.body(body);
        }
        let resp = req.send().await.map_err(|err| describe(&err))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|err| describe(&err))?;
        Ok((status, text))
    })
}

/// Flattens an error and its source chain into one readable line.
pub fn describe(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

/// Percent-encodes everything outside the unreserved set (RFC 3986).
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encodes_reserved_bytes() {
        assert_eq!(percent_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(percent_encode("safe-._~"), "safe-._~");
    }

    #[test]
    fn sync_request_rejects_cleartext_remote_http() {
        assert!(is_allowed_sync_url("https://sync.example.com/ws"));
        assert!(is_allowed_sync_url("http://127.0.0.1:4010/ws"));
        assert!(is_allowed_sync_url("http://localhost:8080/ws"));
        assert!(!is_allowed_sync_url("http://sync.example.com/ws"));
        assert!(!is_allowed_sync_url("http://localhost.evil.com/ws"));
        let err = sync_request(Method::Get, "http://sync.example.com/ws", "tok", None)
            .expect_err("cleartext remote http must be rejected");
        assert!(err.contains("https://"));
    }
}
