//! cURL import and export.
//!
//! Importing accepts the shapes people actually paste: `curl 'url' -H 'K: V'`,
//! backslash line continuations, `--json`, `-u user:pass`, `-k` and
//! `--max-time`. Unknown flags are skipped rather than rejected, so a copied
//! browser command still imports.

use crate::model::{ApiKeyLocation, Auth, Method};

/// Everything one `curl` command line can set on a request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CurlRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub auth: Auth,
    pub timeout_secs: Option<u64>,
    pub insecure: bool,
}

/// Splits a command line into words, honouring quotes and continuations.
pub fn tokenize(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                has_token = true;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    current.push(inner);
                }
            }
            '"' => {
                has_token = true;
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => break,
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                current.push(escaped);
                            }
                        }
                        other => current.push(other),
                    }
                }
            }
            '\\' => match chars.peek() {
                // A backslash before a newline is a continuation, not a word.
                Some('\n') | Some('\r') => {
                    chars.next();
                }
                Some(_) => {
                    has_token = true;
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    }
                }
                None => {}
            },
            c if c.is_whitespace() => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            other => {
                has_token = true;
                current.push(other);
            }
        }
    }

    if has_token {
        tokens.push(current);
    }

    tokens
}

/// Parses one `curl` command into request fields.
pub fn parse(input: &str) -> Result<CurlRequest, String> {
    let tokens = tokenize(input);
    let mut index = 0;

    while index < tokens.len() && !tokens[index].eq_ignore_ascii_case("curl") {
        index += 1;
    }
    if index >= tokens.len() {
        return Err("not a curl command: expected it to start with `curl`".to_string());
    }
    index += 1;

    let mut request = CurlRequest {
        method: Method::Get,
        ..CurlRequest::default()
    };
    let mut method_set = false;
    let mut body_parts: Vec<String> = Vec::new();
    let mut json_body = false;
    let mut max_time: Option<u64> = None;

    while index < tokens.len() {
        let token = tokens[index].clone();
        index += 1;

        let (flag, inline_value) = match token.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag.to_string(), Some(value.to_string())),
            _ => (token.clone(), None),
        };

        let take_value = |index: &mut usize| -> Option<String> {
            if let Some(value) = inline_value.clone() {
                return Some(value);
            }
            let value = tokens.get(*index).cloned();
            if value.is_some() {
                *index += 1;
            }
            value
        };

        match flag.as_str() {
            "-X" | "--request" => {
                if let Some(value) = take_value(&mut index) {
                    request.method = parse_method(&value);
                    method_set = true;
                }
            }
            "-H" | "--header" => {
                if let Some(value) = take_value(&mut index) {
                    if let Some((key, header_value)) = value.split_once(':') {
                        let key = key.trim().to_string();
                        let header_value = header_value.trim().to_string();
                        if !key.is_empty() {
                            request.headers.push((key, header_value));
                        }
                    }
                }
            }
            "-d" | "--data" | "--data-raw" | "--data-binary" | "--data-ascii" | "--data-urlencode" => {
                if let Some(value) = take_value(&mut index) {
                    body_parts.push(value);
                }
            }
            "--json" => {
                if let Some(value) = take_value(&mut index) {
                    body_parts.push(value);
                    json_body = true;
                }
            }
            "-u" | "--user" => {
                if let Some(value) = take_value(&mut index) {
                    let (username, password) = value
                        .split_once(':')
                        .map(|(user, pass)| (user.to_string(), pass.to_string()))
                        .unwrap_or((value, String::new()));
                    request.auth = Auth::Basic { username, password };
                }
            }
            "-m" | "--max-time" => {
                if let Some(value) = take_value(&mut index) {
                    max_time = value.trim().parse::<f64>().ok().map(|secs| secs.ceil() as u64);
                }
            }
            "-k" | "--insecure" => request.insecure = true,
            "--url" => {
                if let Some(value) = take_value(&mut index) {
                    request.url = value;
                }
            }
            "-b" | "--cookie" | "-c" | "--cookie-jar" | "-A" | "--user-agent" | "-e" | "--referer"
            | "-o" | "--output" | "-r" | "--range" | "--cert" | "--connect-timeout" => {
                // Known flag with a value we do not model.
                if inline_value.is_none() {
                    index += 1;
                }
            }
            other if other.starts_with('-') => {}
            other => {
                if request.url.is_empty() {
                    request.url = other.to_string();
                }
            }
        }
    }

    if !body_parts.is_empty() {
        request.body = Some(body_parts.join("&"));
        if !method_set {
            request.method = Method::Post;
        }
    }

    if json_body {
        let has_content_type = request
            .headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("content-type"));
        if !has_content_type {
            request
                .headers
                .push(("Content-Type".to_string(), "application/json".to_string()));
        }
    }

    request.timeout_secs = max_time.filter(|secs| *secs > 0);

    if request.url.trim().is_empty() {
        return Err("curl command has no URL".to_string());
    }

    Ok(request)
}

/// Renders the current request back into a copy-pasteable `curl` command.
pub fn format(
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    auth: &Auth,
    timeout_secs: Option<u64>,
    insecure: bool,
) -> String {
    let mut url = url.to_string();
    let mut parts: Vec<String> = vec![
        "curl".to_string(),
        format!("-X {}", method.as_str()),
        quote(&url),
    ];

    if let Auth::ApiKey {
        key,
        value,
        location: ApiKeyLocation::Query,
    } = auth
    {
        if !key.is_empty() {
            let separator = if url.contains('?') { '&' } else { '?' };
            url.push(separator);
            url.push_str(key);
            url.push('=');
            url.push_str(value);
            parts[2] = quote(&url);
        }
    }

    for (key, value) in headers {
        if key.trim().is_empty() {
            continue;
        }
        parts.push(format!("-H {}", quote(&format!("{}: {}", key.trim(), value))));
    }

    if let Auth::Bearer { token } = auth {
        if !token.is_empty() {
            parts.push(format!("-H {}", quote(&format!("Authorization: Bearer {token}"))));
        }
    }

    match auth {
        Auth::Basic { username, password } => {
            parts.push(format!(
                "-u {}",
                quote(&format!("{username}:{password}"))
            ));
        }
        Auth::ApiKey {
            key,
            value,
            location: ApiKeyLocation::Header,
        } if !key.is_empty() => {
            parts.push(format!("-H {}", quote(&format!("{key}: {value}"))));
        }
        _ => {}
    }

    if let Some(body) = body {
        if !body.is_empty() {
            parts.push(format!("--data-raw {}", quote(body)));
        }
    }

    if let Some(secs) = timeout_secs {
        parts.push(format!("--max-time {secs}"));
    }

    if insecure {
        parts.push("-k".to_string());
    }

    parts.join(" \\\n  ")
}

/// Single-quotes a value for a POSIX shell, closing the quote around any `'`.
fn quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }

    let safe = value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "-._~/:@%+=,?&".contains(ch));
    if safe {
        return value.to_string();
    }

    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn parse_method(value: &str) -> Method {
    match value.trim().to_ascii_uppercase().as_str() {
        "POST" => Method::Post,
        "PUT" => Method::Put,
        "PATCH" => Method::Patch,
        "DELETE" => Method::Delete,
        _ => Method::Get,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_browser_style_copy() {
        let command = "curl 'https://api.test/items?page=2' \\\n  -H 'accept: application/json' \\\n  -H 'content-type: application/json' \\\n  --data-raw '{\"a\":1}' \\\n  --compressed";
        let parsed = parse(command).expect("should parse");

        assert_eq!(parsed.method, Method::Post);
        assert_eq!(parsed.url, "https://api.test/items?page=2");
        assert_eq!(
            parsed.headers,
            vec![
                ("accept".to_string(), "application/json".to_string()),
                ("content-type".to_string(), "application/json".to_string()),
            ]
        );
        assert_eq!(parsed.body.as_deref(), Some("{\"a\":1}"));
    }

    #[test]
    fn honours_explicit_method_basic_auth_timeout_and_insecure() {
        let parsed = parse("curl -X PUT https://api.test/x -u me:secret -m 2.5 -k -H 'X: 1'")
            .expect("should parse");

        assert_eq!(parsed.method, Method::Put);
        assert_eq!(
            parsed.auth,
            Auth::Basic {
                username: "me".to_string(),
                password: "secret".to_string()
            }
        );
        assert_eq!(parsed.timeout_secs, Some(3));
        assert!(parsed.insecure);
        assert_eq!(parsed.headers, vec![("X".to_string(), "1".to_string())]);
        assert!(parsed.body.is_none());
    }

    #[test]
    fn json_flag_sets_the_content_type() {
        let parsed = parse("curl --json '{\"ok\":true}' https://api.test/json").expect("parse");
        assert_eq!(parsed.method, Method::Post);
        assert_eq!(parsed.url, "https://api.test/json");
        assert!(parsed
            .headers
            .contains(&("Content-Type".to_string(), "application/json".to_string())));
    }

    #[test]
    fn rejects_input_that_is_not_curl() {
        assert!(parse("wget https://example.com").is_err());
        assert!(parse("curl -H 'a: b'").is_err());
    }

    #[test]
    fn export_roundtrips_into_the_parser() {
        let headers = vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("X-Quote".to_string(), "it's here".to_string()),
        ];
        let command = format(
            Method::Post,
            "https://api.test/items",
            &headers,
            Some("{\"a\":1}"),
            &Auth::Bearer {
                token: "tok".to_string(),
            },
            Some(10),
            true,
        );

        let parsed = parse(&command).expect("exported command should parse");
        assert_eq!(parsed.method, Method::Post);
        assert_eq!(parsed.url, "https://api.test/items");
        assert_eq!(parsed.body.as_deref(), Some("{\"a\":1}"));
        assert_eq!(parsed.timeout_secs, Some(10));
        assert!(parsed.insecure);

        let names: Vec<&str> = parsed
            .headers
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        assert!(names.contains(&"Accept"));
        assert!(names.contains(&"X-Quote"));
        assert!(names.contains(&"Authorization"));
    }

    #[test]
    fn tokenizer_handles_quotes_and_escapes() {
        assert_eq!(
            tokenize("a 'b c' \"d e\" f\\ g"),
            vec!["a", "b c", "d e", "f g"]
        );
    }
}
