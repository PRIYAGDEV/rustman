//! The mock server: routes served by axum on localhost, with a live log.
//!
//! Route paths may use `:name` segments, which match any single segment, so
//! `/users/:id` answers `/users/42` as well as `/users/ada`.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Response, StatusCode};
use axum::routing::any;
use axum::Router;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::model::Method;

/// The port used when nothing else is configured.
pub const DEFAULT_PORT: u16 = 4010;

/// How many request log lines are kept in memory.
pub const MAX_LOG_ENTRIES: usize = 500;

/// One mock route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MockRoute {
    pub method: Method,
    pub path: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub delay_ms: u64,
}

impl Default for MockRoute {
    fn default() -> Self {
        Self {
            method: Method::Get,
            path: "/example".to_string(),
            status: 200,
            headers: Vec::new(),
            body: String::new(),
            delay_ms: 0,
        }
    }
}

/// The document persisted to `~/.tongs/mocks.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MockDocument {
    pub port: u16,
    pub routes: Vec<MockRoute>,
}

impl Default for MockDocument {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            routes: Vec::new(),
        }
    }
}

/// One line of the incoming-request log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MockLogEntry {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub matched: bool,
}

/// Does `pattern` match `path`? `:name` segments match anything.
pub fn path_matches(pattern: &str, path: &str) -> bool {
    let pattern_segments = segments(pattern);
    let path_segments = segments(path);

    if pattern_segments.len() != path_segments.len() {
        return false;
    }

    pattern_segments
        .iter()
        .zip(path_segments.iter())
        .all(|(pattern, actual)| pattern.starts_with(':') || pattern == actual)
}

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|segment| !segment.is_empty()).collect()
}

/// The first route matching both method and path.
pub fn find_route<'a>(
    routes: &'a [MockRoute],
    method: &str,
    path: &str,
) -> Option<&'a MockRoute> {
    routes.iter().find(|route| {
        route.method.as_str().eq_ignore_ascii_case(method) && path_matches(&route.path, path)
    })
}

/// Shared state the axum handlers read.
#[derive(Clone)]
struct Shared {
    routes: Arc<Mutex<Vec<MockRoute>>>,
    log: Sender<MockLogEntry>,
}

async fn serve(State(state): State<Shared>, request: Request) -> Response<Body> {
    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();

    let routes = {
        let guard = state.routes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()
    };

    let matched = find_route(&routes, &method, &path).cloned();

    let Some(route) = matched else {
        let _ = state.log.send(MockLogEntry {
            method,
            path,
            status: 404,
            matched: false,
        });

        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("no mock route matches this request"))
            .unwrap_or_else(|_| Response::new(Body::from("no mock route")));
    };

    if route.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(route.delay_ms)).await;
    }

    let _ = state.log.send(MockLogEntry {
        method,
        path,
        status: route.status,
        matched: true,
    });

    let mut response = Response::builder().status(
        StatusCode::from_u16(route.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
    );

    for (key, value) in &route.headers {
        if key.trim().is_empty() {
            continue;
        }
        response = response.header(key.trim(), value.as_str());
    }

    response
        .body(Body::from(route.body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// Starts the server on `127.0.0.1:port`, returning the bound port.
///
/// Binding happens before the task spawns, so a busy port is reported here
/// instead of disappearing into the background.
pub fn start(
    handle: &tokio::runtime::Handle,
    port: u16,
    routes: Arc<Mutex<Vec<MockRoute>>>,
    log: Sender<MockLogEntry>,
    shutdown: CancellationToken,
) -> Result<u16, String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .map_err(|err| format!("cannot bind 127.0.0.1:{port}: {err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("cannot configure the mock listener: {err}"))?;
    let bound = listener
        .local_addr()
        .map_err(|err| format!("cannot read the bound address: {err}"))?
        .port();

    handle.spawn(async move {
        let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
            return;
        };

        let state = Shared { routes, log };
        let router = Router::new().fallback(any(serve)).with_state(state);

        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move { shutdown.cancelled().await })
            .await;
    });

    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(method: Method, path: &str) -> MockRoute {
        MockRoute {
            method,
            path: path.to_string(),
            ..MockRoute::default()
        }
    }

    #[test]
    fn exact_paths_match_only_themselves() {
        assert!(path_matches("/users", "/users"));
        assert!(path_matches("/users/", "/users"));
        assert!(!path_matches("/users", "/users/42"));
        assert!(!path_matches("/users", "/user"));
    }

    #[test]
    fn wildcard_segments_match_one_segment_each() {
        assert!(path_matches("/users/:id", "/users/42"));
        assert!(path_matches("/users/:id/posts/:post", "/users/42/posts/7"));
        assert!(!path_matches("/users/:id", "/users/42/posts"));
        assert!(!path_matches("/users/:id/posts", "/users/42"));
    }

    #[test]
    fn the_method_must_match_too() {
        let routes = vec![route(Method::Get, "/users/:id"), route(Method::Post, "/users")];

        let found = find_route(&routes, "GET", "/users/9").expect("get route");
        assert_eq!(found.method, Method::Get);

        let found = find_route(&routes, "post", "/users").expect("post route");
        assert_eq!(found.method, Method::Post);

        assert!(find_route(&routes, "DELETE", "/users/9").is_none());
    }

    #[test]
    fn the_first_matching_route_wins() {
        let mut first = route(Method::Get, "/a");
        first.body = "first".to_string();
        let mut second = route(Method::Get, "/a");
        second.body = "second".to_string();

        let routes = vec![first, second];
        let found = find_route(&routes, "GET", "/a").expect("route");
        assert_eq!(found.body, "first");
    }

    #[tokio::test]
    async fn serves_wildcard_routes_logs_and_stops_on_cancel() {
        let handle = tokio::runtime::Handle::current();
        let routes = Arc::new(Mutex::new(vec![MockRoute {
            method: Method::Get,
            path: "/users/:id".to_string(),
            status: 201,
            headers: vec![("x-mock".to_string(), "yes".to_string())],
            body: "{\"ok\":true}".to_string(),
            delay_ms: 0,
        }]));

        let (log_tx, log_rx) = std::sync::mpsc::channel();
        let token = CancellationToken::new();
        let port = start(&handle, 0, routes, log_tx, token.clone()).expect("start");

        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://127.0.0.1:{port}/users/42"))
            .send()
            .await
            .expect("request");

        assert_eq!(response.status().as_u16(), 201);
        assert_eq!(response.headers().get("x-mock").expect("header"), "yes");
        assert_eq!(response.text().await.expect("body"), "{\"ok\":true}");

        let entry = log_rx.recv_timeout(Duration::from_secs(5)).expect("log line");
        assert!(entry.matched);
        assert_eq!(entry.status, 201);
        assert_eq!(entry.path, "/users/42");

        let missing = client
            .get(format!("http://127.0.0.1:{port}/deep/path"))
            .send()
            .await
            .expect("request");
        assert_eq!(missing.status().as_u16(), 404);

        let entry = log_rx.recv_timeout(Duration::from_secs(5)).expect("log line");
        assert!(!entry.matched);

        token.cancel();
    }

    #[test]
    fn documents_roundtrip_and_default_to_port_4010() {
        let document = MockDocument::default();
        assert_eq!(document.port, DEFAULT_PORT);

        let document = MockDocument {
            port: 5050,
            routes: vec![MockRoute {
                method: Method::Post,
                path: "/things/:id".to_string(),
                status: 201,
                headers: vec![("x-mock".to_string(), "yes".to_string())],
                body: "{\"ok\":true}".to_string(),
                delay_ms: 25,
            }],
        };

        let json = serde_json::to_string(&document).expect("serialize");
        let back: MockDocument = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, document);
    }
}
