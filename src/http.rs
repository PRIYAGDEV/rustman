//! The http engine: one background thread owning a current-thread tokio runtime,
//! fed by an unbounded channel and answering through an std mpsc sender.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::model::{ApiKeyLocation, Auth, Job, Method, Reply, ResponseData};

/// Spawns the http thread and returns the channel the UI sends jobs on.
pub fn spawn_engine(reply_tx: Sender<Reply>) -> UnboundedSender<Job> {
    let (job_tx, mut job_rx) = tokio::sync::mpsc::unbounded_channel::<Job>();

    std::thread::Builder::new()
        .name("rustman-http".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    let _ = reply_tx.send(Reply {
                        result: Err(format!("cannot start async runtime: {err}")),
                    });
                    return;
                }
            };

            runtime.block_on(async move {
                let client = match reqwest::Client::builder()
                    .timeout(Duration::from_secs(30))
                    .user_agent(concat!("rustman/", env!("CARGO_PKG_VERSION")))
                    .build()
                {
                    Ok(client) => client,
                    Err(err) => {
                        let _ = reply_tx.send(Reply {
                            result: Err(format!("cannot build http client: {err}")),
                        });
                        return;
                    }
                };

                while let Some(job) = job_rx.recv().await {
                    let started = Instant::now();
                    let result = run_job(&client, &job, started).await;
                    if reply_tx.send(Reply { result }).is_err() {
                        break;
                    }
                }
            });
        })
        .expect("failed to spawn the http thread");

    job_tx
}

async fn run_job(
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

/// Executes a synchronous one-shot HTTP call for BYO cloud workspace sync.
pub fn sync_request(
    method: Method,
    url: &str,
    token: &str,
    body: Option<String>,
) -> Result<(u16, String), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start async runtime: {err}"))?;

    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("rustman/", env!("CARGO_PKG_VERSION")))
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
fn describe(err: &(dyn std::error::Error + 'static)) -> String {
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
}
