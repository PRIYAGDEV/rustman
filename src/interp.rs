//! `{{variable}}` interpolation against the active environment.
//!
//! Substitution is one left-to-right pass over the template: an inserted value
//! is never re-scanned, so a variable whose value happens to contain
//! `{{other}}` is copied literally instead of being expanded again (which would
//! loop forever for `vars = {"a": "{{a}}"}`).

use std::collections::HashMap;

use crate::model::{Auth, Environment, Job};

/// Collects the enabled variables of an environment into a lookup map.
pub fn vars_from(environment: &Environment) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    for var in &environment.vars {
        if var.enabled && !var.key.is_empty() {
            vars.insert(var.key.clone(), var.value.clone());
        }
    }
    vars
}

/// Applies interpolation to every string an auth variant holds.
pub fn auth(auth: &Auth, vars: &HashMap<String, String>) -> Auth {
    match auth {
        Auth::None => Auth::None,
        Auth::Bearer { token } => Auth::Bearer {
            token: interpolate(token, vars),
        },
        Auth::Basic { username, password } => Auth::Basic {
            username: interpolate(username, vars),
            password: interpolate(password, vars),
        },
        Auth::ApiKey {
            key,
            value,
            location,
        } => Auth::ApiKey {
            key: interpolate(key, vars),
            value: interpolate(value, vars),
            location: *location,
        },
        Auth::OAuth2 {
            client_id,
            client_secret,
            auth_url,
            token_url,
            scope,
            grant,
            access_token,
            token_var,
        } => Auth::OAuth2 {
            client_id: interpolate(client_id, vars),
            client_secret: interpolate(client_secret, vars),
            auth_url: interpolate(auth_url, vars),
            token_url: interpolate(token_url, vars),
            scope: interpolate(scope, vars),
            grant: *grant,
            access_token: interpolate(access_token, vars),
            token_var: token_var.clone(),
        },
    }
}

/// Replaces every `{{name}}` whose name exists in `vars`; unknown names are left.
///
/// The name between the braces is trimmed, so `{{name}}`, `{{ name }}` and
/// `{{  name  }}` all resolve to the same variable. A name that is not in `vars`
/// (including one that is empty) keeps its placeholder byte for byte. A lone `{`
/// or `}}`, or a `{{` without a closing `}}`, is ordinary text and never panics.
pub fn interpolate(template: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(open) = rest.find("{{") {
        let after_open = open + 2;
        // Everything before the placeholder is copied untouched.
        out.push_str(&rest[..open]);

        let Some(close) = rest[after_open..].find("}}") else {
            // Unterminated placeholder: nothing further can expand, so the tail
            // is copied as it stands and the pass is over.
            out.push_str(&rest[open..]);
            return out;
        };
        let close = after_open + close;
        let name = rest[after_open..close].trim();

        match vars.get(name) {
            // Pushing the value directly is what keeps this a single pass.
            Some(value) => out.push_str(value),
            // Unknown name: keep the placeholder exactly as written, braces and
            // all, which also preserves its original spacing.
            None => out.push_str(&rest[open..close + 2]),
        }

        rest = &rest[close + 2..];
    }

    out.push_str(rest);
    out
}

/// Appends the names written as `{{name}}` in `text` that `vars` does not
/// define, so a typo is reported instead of being sent literally.
pub fn collect_unresolved(text: &str, vars: &HashMap<String, String>, out: &mut Vec<String>) {
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { return };
        let name = after[..end].trim();
        if !name.is_empty() && !vars.contains_key(name) && !out.iter().any(|seen| seen == name) {
            out.push(name.to_string());
        }
        rest = &after[end + 2..];
    }
}

/// Every unresolved placeholder across one outgoing request, sorted.
pub fn unresolved_in_job(job: &Job, vars: &HashMap<String, String>) -> Vec<String> {
    let mut missing = Vec::new();

    collect_unresolved(&job.url, vars, &mut missing);
    for (key, value) in &job.headers {
        collect_unresolved(key, vars, &mut missing);
        collect_unresolved(value, vars, &mut missing);
    }
    if let Some(body) = &job.body {
        collect_unresolved(body, vars, &mut missing);
    }
    match &job.auth {
        Auth::None => {}
        Auth::Bearer { token } => collect_unresolved(token, vars, &mut missing),
        Auth::Basic { username, password } => {
            collect_unresolved(username, vars, &mut missing);
            collect_unresolved(password, vars, &mut missing);
        }
        Auth::ApiKey { key, value, .. } => {
            collect_unresolved(key, vars, &mut missing);
            collect_unresolved(value, vars, &mut missing);
        }
        Auth::OAuth2 {
            client_id,
            client_secret,
            auth_url,
            token_url,
            scope,
            access_token,
            token_var,
            ..
        } => {
            collect_unresolved(client_id, vars, &mut missing);
            collect_unresolved(client_secret, vars, &mut missing);
            collect_unresolved(auth_url, vars, &mut missing);
            collect_unresolved(token_url, vars, &mut missing);
            collect_unresolved(scope, vars, &mut missing);
            collect_unresolved(access_token, vars, &mut missing);
            collect_unresolved(token_var, vars, &mut missing);
        }
    }

    missing.sort();
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn empty_template_stays_empty() {
        assert_eq!(interpolate("", &vars(&[("host", "example.com")])), "");
    }

    #[test]
    fn template_without_placeholders_is_unchanged() {
        let template = "GET https://example.com/items?page=1&sort=asc";
        assert_eq!(
            interpolate(template, &vars(&[("host", "example.com")])),
            template
        );
    }

    #[test]
    fn known_variable_is_replaced() {
        assert_eq!(
            interpolate("https://{{host}}/users", &vars(&[("host", "example.com")])),
            "https://example.com/users"
        );
    }

    #[test]
    fn unknown_variable_keeps_its_braces() {
        let template = "https://{{missing}}/users";
        assert_eq!(
            interpolate(template, &vars(&[("host", "example.com")])),
            template
        );
        assert_eq!(interpolate("{{ missing }}", &vars(&[])), "{{ missing }}");
        assert_eq!(interpolate("{{}}", &vars(&[("a", "1")])), "{{}}");
    }

    #[test]
    fn repeated_variable_is_replaced_everywhere() {
        assert_eq!(
            interpolate("{{host}}/a/{{host}}/b/{{host}}", &vars(&[("host", "h")])),
            "h/a/h/b/h"
        );
    }

    #[test]
    fn whitespace_inside_braces_is_trimmed() {
        let vars = vars(&[("token", "abc")]);
        assert_eq!(interpolate("{{token}}", &vars), "abc");
        assert_eq!(interpolate("{{ token }}", &vars), "abc");
        assert_eq!(interpolate("{{\ttoken\n}}", &vars), "abc");
        assert_eq!(interpolate("Bearer {{   token   }}", &vars), "Bearer abc");
        // Inner whitespace is part of the name, so this one is unknown.
        assert_eq!(interpolate("{{to ken}}", &vars), "{{to ken}}");
    }

    #[test]
    fn inserted_values_are_not_rescanned() {
        let vars = vars(&[("a", "{{b}}"), ("b", "expanded"), ("self", "{{self}}")]);
        assert_eq!(interpolate("{{a}}", &vars), "{{b}}");
        assert_eq!(interpolate("<{{self}}>", &vars), "<{{self}}>");
        // The value is inserted literally even when that name does exist.
        assert_eq!(interpolate("{{b}} {{a}}", &vars), "expanded {{b}}");
    }

    #[test]
    fn adjacent_and_repeated_placeholders() {
        let vars = vars(&[("a", "1"), ("b", "2")]);
        assert_eq!(interpolate("{{a}}{{b}}", &vars), "12");
        assert_eq!(interpolate("{{a}}{{a}}{{b}}{{b}}", &vars), "1122");
        assert_eq!(interpolate("v{{a}}{{b}}/{{a}}", &vars), "v12/1");
        // Trailing braces that are not the end of a placeholder are kept.
        assert_eq!(interpolate("{{a}}}", &vars), "1}");
        assert_eq!(interpolate("{{{a}}}", &vars), "{{{a}}}");
    }

    #[test]
    fn lone_braces_never_panic() {
        let vars = vars(&[("a", "1")]);
        for template in [
            "{",
            "}",
            "{{",
            "}}",
            "{{{",
            "}}}",
            "a{b",
            "a}b",
            "}{",
            "}{{",
            "{{}}",
            "{{ }}",
            "{{{{",
            "}}}}",
            "no braces at all",
            "🦀 { 🦀",
        ] {
            assert_eq!(
                interpolate(template, &vars),
                template,
                "template {template:?} must be left as it is"
            );
        }
        assert_eq!(interpolate("}}{{a}}", &vars), "}}1");
        assert_eq!(interpolate("{{{a}}}", &vars), "{{{a}}}");
        assert_eq!(interpolate("{{a}}}", &vars), "1}");
        assert_eq!(interpolate("{{{a}}", &vars), "{{{a}}");
    }

    #[test]
    fn unicode_template_is_preserved() {
        let vars = vars(&[("näme", "Ünïcode"), ("emoji", "🦀")]);
        assert_eq!(interpolate("héllo {{näme}} ✓", &vars), "héllo Ünïcode ✓");
        assert_eq!(interpolate("{{emoji}}{{emoji}}", &vars), "🦀🦀");
        assert_eq!(interpolate("{{nope}} 🦀", &vars), "{{nope}} 🦀");
        assert_eq!(
            interpolate("日本語 {{näme}} 日本語", &vars),
            "日本語 Ünïcode 日本語"
        );
    }

    #[test]
    fn large_template_is_handled_in_one_pass() {
        let template = "{{a}}".repeat(2_000);
        assert_eq!(
            interpolate(&template, &vars(&[("a", "x")])),
            "x".repeat(2_000)
        );
        // Many unmatched openings must not blow up either.
        let openers = "{{".repeat(2_000);
        assert_eq!(interpolate(&openers, &vars(&[("a", "x")])), openers);
    }

    #[test]
    fn vars_from_keeps_only_enabled_non_empty_keys() {
        let mut environment = Environment::default();
        environment.vars = vec![
            crate::model::EnvVar {
                key: "host".to_string(),
                value: "example.com".to_string(),
                enabled: true,
            },
            crate::model::EnvVar {
                key: "off".to_string(),
                value: "hidden".to_string(),
                enabled: false,
            },
            crate::model::EnvVar {
                key: String::new(),
                value: "orphan".to_string(),
                enabled: true,
            },
        ];

        let vars = vars_from(&environment);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars.get("host").map(String::as_str), Some("example.com"));
        assert!(!vars.contains_key("off"));
        assert!(!vars.contains_key(""));
        assert_eq!(interpolate("{{host}}", &vars), "example.com");
        assert_eq!(interpolate("{{off}}", &vars), "{{off}}");
    }

    #[test]
    fn unresolved_names_are_listed_once_and_sorted() {
        let vars = vars(&[("base", "https://example.com")]);
        let job = crate::model::Job {
            method: crate::model::Method::Get,
            url: "{{base}}/{{missing}}/{{missing}}".to_string(),
            headers: vec![("X-Thing".to_string(), "{{other}}".to_string())],
            body: Some("{\"a\":\"{{base}}\"}".to_string()),
            auth: crate::model::Auth::None,
            timeout_secs: None,
            insecure: false,
            proxy_url: None,
        };

        assert_eq!(
            unresolved_in_job(&job, &vars),
            vec!["missing".to_string(), "other".to_string()]
        );
    }

    #[test]
    fn a_fully_resolved_request_reports_nothing() {
        let vars = vars(&[("base", "https://example.com"), ("user", "priyag")]);
        let job = crate::model::Job {
            method: crate::model::Method::Get,
            url: "{{base}}/x".to_string(),
            headers: vec![(
                "Authorization".to_string(),
                "Bearer {{user}}".to_string(),
            )],
            body: None,
            auth: crate::model::Auth::Bearer {
                token: "{{user}}".to_string(),
            },
            timeout_secs: None,
            insecure: false,
            proxy_url: None,
        };

        assert!(unresolved_in_job(&job, &vars).is_empty());
    }
}
