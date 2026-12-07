//! Shared types: the persisted document model and the runtime request/reply
//! messages that cross the UI <-> http-thread boundary.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// HTTP methods offered in the top bar and stored with saved requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    #[default]
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub const ALL: [Method; 5] = [
        Method::Get,
        Method::Post,
        Method::Put,
        Method::Patch,
        Method::Delete,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    pub fn to_reqwest(self) -> reqwest::Method {
        match self {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
            Method::Patch => reqwest::Method::PATCH,
            Method::Delete => reqwest::Method::DELETE,
        }
    }
}

/// Where an API-key credential is injected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeyLocation {
    #[default]
    Header,
    Query,
}

/// The OAuth 2.0 grants the Auth tab can run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantType {
    #[default]
    AuthorizationCode,
    ClientCredentials,
}

impl GrantType {
    pub const ALL: [GrantType; 2] = [GrantType::AuthorizationCode, GrantType::ClientCredentials];

    pub fn label(self) -> &'static str {
        match self {
            GrantType::AuthorizationCode => "Authorization code",
            GrantType::ClientCredentials => "Client credentials",
        }
    }
}

/// Authentication attached to a saved request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Auth {
    #[default]
    None,
    Bearer {
        token: String,
    },
    Basic {
        username: String,
        password: String,
    },
    ApiKey {
        key: String,
        value: String,
        location: ApiKeyLocation,
    },
    OAuth2 {
        client_id: String,
        client_secret: String,
        auth_url: String,
        token_url: String,
        scope: String,
        grant: GrantType,
        /// Last access token obtained through "Get Token".
        access_token: String,
        /// Environment variable the token is also stored in.
        token_var: String,
    },
}

impl Auth {
    /// Short label for the Auth dropdown.
    pub fn label(&self) -> &'static str {
        match self {
            Auth::None => "No auth",
            Auth::Bearer { .. } => "Bearer token",
            Auth::Basic { .. } => "Basic auth",
            Auth::ApiKey { .. } => "API key",
            Auth::OAuth2 { .. } => "OAuth 2.0",
        }
    }
}

/// How a saved request is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    #[default]
    Http,
    GraphQl,
    WebSocket,
}

/// A request stored inside a collection.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedRequest {
    pub id: String,
    pub name: String,
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub auth: Auth,
    /// Per-request timeout in seconds; `None` uses the engine default.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Skip TLS certificate verification for this request (`curl -k`).
    #[serde(default)]
    pub insecure: bool,
    /// JavaScript run before the request is sent.
    #[serde(default)]
    pub pre_request_script: String,
    /// JavaScript run once the response arrives.
    #[serde(default)]
    pub post_response_script: String,
    /// HTTP, GraphQL or WebSocket.
    #[serde(default)]
    pub kind: RequestKind,
    /// The GraphQL document.
    #[serde(default)]
    pub graphql_query: String,
    /// The GraphQL variables object, as JSON text.
    #[serde(default)]
    pub graphql_variables: String,
}

/// A named group of saved requests.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Collection {
    pub id: String,
    pub name: String,
    pub requests: Vec<SavedRequest>,
}

/// One `{{key}}` value in the active environment.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
    pub enabled: bool,
}

impl Default for EnvVar {
    fn default() -> Self {
        Self {
            key: String::new(),
            value: String::new(),
            enabled: true,
        }
    }
}

/// The single active environment (v1 keeps one; the type is ready for more).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Environment {
    pub name: String,
    pub vars: Vec<EnvVar>,
}

/// One entry of the last-100 request history.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Unix seconds.
    pub timestamp: u64,
    pub method: Method,
    pub url: String,
    pub status: Option<u16>,
}

/// How external web pages (HTML responses, OAuth, docs) are opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebViewMode {
    #[default]
    SystemBrowser,
    CustomExecutable,
    Disabled,
}

/// Bring-your-own cloud workspace sync configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudSyncConfig {
    pub enabled: bool,
    pub endpoint_url: String,
    pub auth_token: String,
}

/// Bring-your-own proxy / local server configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ByoServerConfig {
    pub enabled: bool,
    pub proxy_url: String,
    pub local_port: u16,
}

impl Default for ByoServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            proxy_url: String::new(),
            local_port: 4010,
        }
    }
}

/// Bring-your-own webview / browser configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebViewConfig {
    pub mode: WebViewMode,
    pub executable_path: String,
    pub extra_args: String,
}

/// Persisted user settings for BYO Cloud, Server, and WebView.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub cloud: CloudSyncConfig,
    pub server: ByoServerConfig,
    pub webview: WebViewConfig,
}

/// One request handed from the UI thread to the http thread.
#[derive(Clone, Debug, Default)]
pub struct Job {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub auth: Auth,
    pub timeout_secs: Option<u64>,
    pub insecure: bool,
    pub proxy_url: Option<String>,
}

/// One result handed from the http thread back to the UI.
pub struct Reply {
    pub result: Result<ResponseData, String>,
}

/// A finished response, owned by the UI thread.
pub struct ResponseData {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub elapsed: Duration,
}

/// Generates a short unique id for new collections and requests.
pub fn new_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos:x}-{seq:x}")
}
