//! The OAuth 2.0 flows behind the Auth tab.
//!
//! The authorize URL is built with the `oauth2` crate (PKCE S256 included);
//! the token requests themselves go through the shared `reqwest` client so the
//! app keeps a single connection pool and one error style.

use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, RedirectUrl, Scope, TokenUrl,
};

/// Where an authorization-code flow sends the browser back to. Tongs does not
/// run a loopback server, so the user pastes the `code` query parameter.
pub const REDIRECT_URI: &str = "http://localhost:8787/callback";

/// One pending authorization-code flow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Flow {
    pub authorize_url: String,
    pub state: String,
    pub verifier: String,
}

/// One token endpoint response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Token {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: Option<u64>,
}

fn client(
    client_id: &str,
    client_secret: &str,
    auth_url: &str,
    token_url: &str,
) -> Result<BasicClient, String> {
    let auth_url = AuthUrl::new(auth_url.to_string())
        .map_err(|err| format!("invalid authorization URL: {err}"))?;
    let token_url =
        TokenUrl::new(token_url.to_string()).map_err(|err| format!("invalid token URL: {err}"))?;
    let secret = if client_secret.is_empty() {
        None
    } else {
        Some(ClientSecret::new(client_secret.to_string()))
    };

    let client = BasicClient::new(
        ClientId::new(client_id.to_string()),
        secret,
        auth_url,
        Some(token_url),
    );

    Ok(client)
}

/// Builds the URL the user opens in a browser for the authorization-code flow.
pub fn begin_authorization_code(
    client_id: &str,
    client_secret: &str,
    auth_url: &str,
    token_url: &str,
    scope: &str,
) -> Result<Flow, String> {
    if client_id.trim().is_empty() {
        return Err("client_id is required".to_string());
    }

    let client = client(client_id, client_secret, auth_url, token_url)?;
    let redirect =
        RedirectUrl::new(REDIRECT_URI.to_string()).map_err(|err| format!("bad redirect: {err}"))?;
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();

    let client = client.set_redirect_uri(redirect);
    let mut request = client
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(challenge);

    for part in scope.split_whitespace() {
        request = request.add_scope(Scope::new(part.to_string()));
    }

    let (url, state) = request.url();

    Ok(Flow {
        authorize_url: url.to_string(),
        state: state.secret().clone(),
        verifier: verifier.secret().clone(),
    })
}

/// Trades an authorization code (plus its PKCE verifier) for an access token.
pub async fn exchange_code(
    http: &reqwest::Client,
    client_id: &str,
    client_secret: &str,
    token_url: &str,
    code: &str,
    verifier: &str,
) -> Result<Token, String> {
    let code = code.trim();
    let code = code
        .split("code=")
        .nth(1)
        .map(|rest| rest.split('&').next().unwrap_or(rest).to_string())
        .unwrap_or_else(|| code.to_string());

    if code.is_empty() {
        return Err("paste the authorization code first".to_string());
    }

    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code),
        ("redirect_uri", REDIRECT_URI.to_string()),
        ("client_id", client_id.to_string()),
        ("code_verifier", verifier.to_string()),
    ];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret.to_string()));
    }

    post_token(http, token_url, form).await
}

/// Runs the client-credentials grant.
pub async fn client_credentials(
    http: &reqwest::Client,
    client_id: &str,
    client_secret: &str,
    token_url: &str,
    scope: &str,
) -> Result<Token, String> {
    if token_url.trim().is_empty() {
        return Err("token URL is required".to_string());
    }

    let mut form = vec![
        ("grant_type", "client_credentials".to_string()),
        ("client_id", client_id.to_string()),
    ];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret.to_string()));
    }
    if !scope.trim().is_empty() {
        form.push(("scope", scope.trim().to_string()));
    }

    post_token(http, token_url, form).await
}

async fn post_token(
    http: &reqwest::Client,
    token_url: &str,
    form: Vec<(&'static str, String)>,
) -> Result<Token, String> {
    if token_url.trim().is_empty() {
        return Err("token URL is required".to_string());
    }

    let response = http
        .post(token_url)
        .header("accept", "application/json")
        .form(&form)
        .send()
        .await
        .map_err(|err| format!("token request failed: {err}"))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| format!("cannot read token response: {err}"))?;

    if !status.is_success() {
        let detail = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("error_description")
                    .or_else(|| value.get("error"))
                    .and_then(|inner| inner.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| body.chars().take(300).collect());
        return Err(format!("{} {detail}", status.as_u16()));
    }

    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|err| format!("token response is not JSON: {err}"))?;

    let access_token = value
        .get("access_token")
        .and_then(|inner| inner.as_str())
        .ok_or_else(|| "token response has no access_token".to_string())?
        .to_string();

    Ok(Token {
        access_token,
        token_type: value
            .get("token_type")
            .and_then(|inner| inner.as_str())
            .unwrap_or("Bearer")
            .to_string(),
        expires_in: value.get("expires_in").and_then(|inner| inner.as_u64()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_url_carries_client_scope_state_and_pkce() {
        let flow = begin_authorization_code(
            "client-1",
            "",
            "https://auth.test/authorize",
            "https://auth.test/token",
            "read write",
        )
        .expect("should build");

        assert!(flow.authorize_url.starts_with("https://auth.test/authorize?"));
        assert!(flow.authorize_url.contains("client_id=client-1"));
        assert!(flow.authorize_url.contains("scope=read+write"));
        assert!(flow.authorize_url.contains("code_challenge_method=S256"));
        assert!(flow.authorize_url.contains(&format!("state={}", flow.state)));
        assert!(!flow.verifier.is_empty());
    }

    #[test]
    fn authorization_url_rejects_bad_inputs() {
        assert!(begin_authorization_code("", "", "https://a.test", "https://a.test/t", "").is_err());
        assert!(
            begin_authorization_code("id", "", "not a url", "https://a.test/t", "").is_err()
        );
    }

    #[tokio::test]
    async fn exchange_without_a_code_fails_before_any_request() {
        let http = reqwest::Client::new();
        let err = exchange_code(&http, "id", "", "https://auth.test/token", "  ", "v")
            .await
            .expect_err("should refuse");
        assert!(err.contains("authorization code"));
    }

    #[tokio::test]
    async fn client_credentials_requires_a_token_url() {
        let http = reqwest::Client::new();
        let err = client_credentials(&http, "id", "secret", "", "")
            .await
            .expect_err("should refuse");
        assert!(err.contains("token URL"));
    }
}
