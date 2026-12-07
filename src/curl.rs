//! cURL command parser (import) and formatter (export).

use crate::model::{new_id, ApiKeyLocation, Auth, Method, SavedRequest};

/// Result of parsing a `curl` command line.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedCurl {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub auth: Auth,
    pub max_time_secs: Option<f64>,
    pub insecure: bool,
}

impl ParsedCurl {
    /// Converts this parsed cURL into a [`SavedRequest`] ready to store or load.
    pub fn into_saved_request(self) -> SavedRequest {
        SavedRequest {
            id: new_id("req"),
            name: String::new(),
            method: self.method,
            url: self.url,
            headers: self.headers,
            body: self.body,
            auth: self.auth,
        }
    }
}

/// Parses a `curl` command (with single/double quotes and `\` line continuations)
/// into a [`ParsedCurl`].
pub fn parse_curl(input: &str) -> Result<ParsedCurl, String> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Err("paste a curl command first".to_string());
    }

    let mut iter = tokens.into_iter().peekable();
    if iter
        .peek()
        .is_some_and(|t| t.eq_ignore_ascii_case("curl"))
    {
        iter.next();
    }

    let mut explicit_method: Option<Method> = None;
    let mut url: Option<String> = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut body: Option<String> = None;
    let mut auth = Auth::None;
    let mut max_time_secs: Option<f64> = None;
    let mut insecure = false;
    let mut is_json = false;

    while let Some(tok) = iter.next() {
        if tok == "-X" || tok == "--request" {
            let val = iter
                .next()
                .ok_or_else(|| format!("missing method after {tok}"))?;
            explicit_method = Some(parse_method(&val)?);
        } else if let Some(rest) = tok.strip_prefix("-X") {
            if !rest.is_empty() {
                explicit_method = Some(parse_method(rest)?);
            }
        } else if tok == "-H" || tok == "--header" {
            let val = iter
                .next()
                .ok_or_else(|| format!("missing header after {tok}"))?;
            if let Some((k, v)) = val.split_once(':') {
                let key = k.trim().to_string();
                if !key.is_empty() {
                    headers.push((key, v.trim().to_string()));
                }
            }
        } else if tok == "-d"
            || tok == "--data"
            || tok == "--data-raw"
            || tok == "--data-binary"
            || tok == "--data-urlencode"
        {
            let val = iter
                .next()
                .ok_or_else(|| format!("missing body after {tok}"))?;
            match &mut body {
                Some(existing) => {
                    existing.push('&');
                    existing.push_str(&val);
                }
                None => body = Some(val),
            }
        } else if tok == "--json" {
            let val = iter
                .next()
                .ok_or_else(|| "missing JSON body after --json".to_string())?;
            body = Some(val);
            is_json = true;
        } else if tok == "-u" || tok == "--user" {
            let val = iter
                .next()
                .ok_or_else(|| format!("missing credentials after {tok}"))?;
            let (username, password) = val
                .split_once(':')
                .map(|(u, p)| (u.to_string(), p.to_string()))
                .unwrap_or((val, String::new()));
            auth = Auth::Basic { username, password };
        } else if tok == "--max-time" || tok == "-m" {
            let val = iter
                .next()
                .ok_or_else(|| format!("missing seconds after {tok}"))?;
            let secs: f64 = val
                .parse()
                .map_err(|_| format!("invalid --max-time value: {val}"))?;
            if secs <= 0.0 || !secs.is_finite() {
                return Err(format!("invalid --max-time value: {val}"));
            }
            max_time_secs = Some(secs);
        } else if tok == "-k" || tok == "--insecure" {
            insecure = true;
        } else if tok == "-A" || tok == "--user-agent" {
            let val = iter
                .next()
                .ok_or_else(|| format!("missing user-agent after {tok}"))?;
            headers.push(("User-Agent".to_string(), val));
        } else if tok == "--url" {
            let val = iter
                .next()
                .ok_or_else(|| "missing URL after --url".to_string())?;
            url = Some(val);
        } else if !tok.starts_with('-') && url.is_none() {
            url = Some(tok);
        }
    }

    let url = url.ok_or_else(|| "no URL found in curl command".to_string())?;

    if is_json {
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept"))
        {
            headers.push(("Accept".to_string(), "application/json".to_string()));
        }
    }

    let method = match explicit_method {
        Some(m) => m,
        None if body.is_some() => Method::Post,
        None => Method::Get,
    };

    Ok(ParsedCurl {
        method,
        url,
        headers,
        body: body.unwrap_or_default(),
        auth,
        max_time_secs,
        insecure,
    })
}

/// Formats a request as a `curl` command: `curl -X METHOD 'URL' -H 'Key: Value' -d 'body'`.
pub fn format_curl(
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: &str,
    auth: &Auth,
) -> String {
    let mut parts = vec![
        "curl".to_string(),
        "-X".to_string(),
        method.as_str().to_string(),
        shell_quote(url.trim()),
    ];

    for (key, value) in headers {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        parts.push("-H".to_string());
        parts.push(shell_quote(&format!("{key}: {value}")));
    }

    match auth {
        Auth::None => {}
        Auth::Bearer { token } if !token.is_empty() => {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            {
                parts.push("-H".to_string());
                parts.push(shell_quote(&format!("Authorization: Bearer {token}")));
            }
        }
        Auth::Basic { username, password }
            if !username.is_empty() || !password.is_empty() =>
        {
            parts.push("-u".to_string());
            parts.push(shell_quote(&format!("{username}:{password}")));
        }
        Auth::ApiKey {
            key,
            value,
            location: ApiKeyLocation::Header,
        } if !key.is_empty() => {
            if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)) {
                parts.push("-H".to_string());
                parts.push(shell_quote(&format!("{key}: {value}")));
            }
        }
        _ => {}
    }

    if !body.is_empty() {
        parts.push("-d".to_string());
        parts.push(shell_quote(body));
    }

    parts.join(" ")
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn parse_method(raw: &str) -> Result<Method, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => Ok(Method::Get),
        "POST" => Ok(Method::Post),
        "PUT" => Ok(Method::Put),
        "PATCH" => Ok(Method::Patch),
        "DELETE" => Ok(Method::Delete),
        other => Err(format!("unsupported HTTP method: {other}")),
    }
}

/// Shell-like tokenizer supporting `'...'`, `"..."`, and `\` line continuations.
fn tokenize(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_token = true;
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(c);
                }
                if !closed {
                    return Err("unterminated single quote in curl command".to_string());
                }
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        match chars.peek().copied() {
                            Some('\n') => {
                                chars.next();
                            }
                            Some('\r') => {
                                chars.next();
                                if chars.peek() == Some(&'\n') {
                                    chars.next();
                                }
                            }
                            Some(esc @ ('"' | '\\' | '$' | '`')) => {
                                chars.next();
                                current.push(esc);
                            }
                            _ => current.push('\\'),
                        }
                    } else {
                        current.push(c);
                    }
                }
                if !closed {
                    return Err("unterminated double quote in curl command".to_string());
                }
            }
            '\\' => match chars.peek().copied() {
                Some('\n') => {
                    chars.next();
                }
                Some('\r') => {
                    chars.next();
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                }
                Some(next) => {
                    chars.next();
                    in_token = true;
                    current.push(next);
                }
                None => {}
            },
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            c => {
                in_token = true;
                current.push(c);
            }
        }
    }

    if in_token {
        tokens.push(current);
    }

    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiline_post_with_headers_and_body() {
        let cmd = r#"
            curl -X POST "https://api.example.com/items" \
              -H 'Content-Type: application/json' \
              -H "Authorization: Bearer tok" \
              --data-raw '{"name":"widget"}'
        "#;
        let parsed = parse_curl(cmd).expect("valid curl");
        assert_eq!(parsed.method, Method::Post);
        assert_eq!(parsed.url, "https://api.example.com/items");
        assert_eq!(
            parsed.headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer tok".to_string()),
            ]
        );
        assert_eq!(parsed.body, r#"{"name":"widget"}"#);
    }

    #[test]
    fn parses_json_flag_user_max_time_and_insecure() {
        let cmd = "curl https://example.com/login --json '{\"ok\":true}' -u alice:s3cr3t --max-time 12.5 -k";
        let parsed = parse_curl(cmd).expect("valid curl");
        assert_eq!(parsed.method, Method::Post);
        assert_eq!(parsed.url, "https://example.com/login");
        assert_eq!(parsed.body, "{\"ok\":true}");
        assert_eq!(
            parsed.auth,
            Auth::Basic {
                username: "alice".to_string(),
                password: "s3cr3t".to_string(),
            }
        );
        assert_eq!(parsed.max_time_secs, Some(12.5));
        assert!(parsed.insecure);
        assert!(parsed
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v == "application/json"));
    }

    #[test]
    fn rejects_unterminated_quote_and_missing_url() {
        assert!(parse_curl("curl 'https://example.com").is_err());
        assert!(parse_curl("curl -H 'Accept: */*'").is_err());
    }

    #[test]
    fn formats_curl_with_single_quote_escaping() {
        let out = format_curl(
            Method::Post,
            "https://httpbin.org/post",
            &[("Content-Type".to_string(), "application/json".to_string())],
            "{\"msg\":\"it's ok\"}",
            &Auth::None,
        );
        assert_eq!(
            out,
            "curl -X POST 'https://httpbin.org/post' -H 'Content-Type: application/json' -d '{\"msg\":\"it'\\''s ok\"}'"
        );
    }
}
