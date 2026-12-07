//! Pre-request and post-response scripts.
//!
//! Each script runs in a fresh QuickJS runtime behind a five second interrupt
//! handler, so a runaway loop costs one timeout instead of the window. The `pm`
//! surface is written in JavaScript on top of a single data object, which keeps
//! the Rust side to three evaluations: data, prelude, user script.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rquickjs::{CaughtError, CatchResultExt, Context, Runtime};

/// Wall-clock budget for one script.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// Heap memory limit for one script runtime (32 MiB).
pub const MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Stack size limit for one script runtime (1 MiB).
pub const MAX_STACK_SIZE_BYTES: usize = 1024 * 1024;

/// One `pm.test` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestResult {
    pub name: String,
    pub passed: bool,
    pub message: Option<String>,
}

/// The request as a script sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
}

/// The response as a script sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptResponse {
    pub code: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub time_ms: u128,
}

/// What a script changed or reported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptOutcome {
    pub variables: HashMap<String, String>,
    pub removed_variables: Vec<String>,
    pub headers: Vec<(String, String)>,
    pub tests: Vec<TestResult>,
    pub error: Option<String>,
}

/// The `pm` object, built once per script run.
const PRELUDE: &str = r#"
var pm = (function () {
  var data = __data;
  var vars = Object.create(null);
  if (data.vars) {
    Object.keys(data.vars).forEach(function (k) {
      vars[k] = data.vars[k];
    });
  }
  var headers = (data.request && data.request.headers ? data.request.headers : []).map(function (pair) {
    return { key: String(pair[0]), value: String(pair[1]) };
  });
  var tests = [];

  function show(value) {
    try { return JSON.stringify(value); } catch (err) { return String(value); }
  }

  function hasHeader(headers, key) {
    return headers.some(function (header) {
      return header.key.toLowerCase() === String(key).toLowerCase();
    });
  }

  function contains(haystack, needle) {
    if (Array.isArray(haystack)) {
      return haystack.some(function (item) { return contains(item, needle); });
    }
    if (haystack && typeof haystack === "object") {
      return show(haystack).indexOf(String(needle)) >= 0;
    }
    return String(haystack).indexOf(String(needle)) >= 0;
  }

  function expect(value) {
    function check(ok, message) { if (!ok) { throw new Error(message); } }

    var api = {
      equal: function (other) {
        check(show(value) === show(other), "expected " + show(value) + " to equal " + show(other));
      },
      above: function (limit) {
        check(typeof value === "number" && value > limit, "expected " + show(value) + " to be above " + limit);
      },
      below: function (limit) {
        check(typeof value === "number" && value < limit, "expected " + show(value) + " to be below " + limit);
      },
      contain: function (needle) {
        check(contains(value, needle), "expected " + show(value) + " to contain " + show(needle));
      }
    };

    api.to = {
      equal: api.equal,
      eql: api.equal,
      contain: api.contain,
      be: { above: api.above, below: api.below }
    };
    api.not = {
      to: {
        equal: function (other) {
          check(show(value) !== show(other), "expected " + show(value) + " not to equal " + show(other));
        },
        contain: function (needle) {
          check(!contains(value, needle), "expected " + show(value) + " not to contain " + show(needle));
        }
      }
    };

    return api;
  }

  var response = data.response ? {
    code: data.response.code,
    headers: data.response.headers.map(function (pair) {
      return { key: String(pair[0]), value: String(pair[1]) };
    }),
    text: function () { return data.response.body; },
    json: function () { return JSON.parse(data.response.body); }
  } : undefined;

  var request = {
    url: data.request ? data.request.url : "",
    method: data.request ? data.request.method : "",
    headers: headers,
    setHeader: function (key, value) {
      var name = String(key);
      var text = String(value);
      for (var i = 0; i < headers.length; i += 1) {
        if (headers[i].key.toLowerCase() === name.toLowerCase()) {
          headers[i].value = text;
          return;
        }
      }
      headers.push({ key: name, value: text });
    },
    getHeader: function (key) {
      for (var i = 0; i < headers.length; i += 1) {
        if (headers[i].key.toLowerCase() === String(key).toLowerCase()) {
          return headers[i].value;
        }
      }
      return undefined;
    },
    removeHeader: function (key) {
      headers = headers.filter(function (header) {
        return header.key.toLowerCase() !== String(key).toLowerCase();
      });
      request.headers = headers;
    }
  };

  globalThis.__collect = function () {
    return JSON.stringify({
      vars: vars,
      headers: headers.map(function (header) { return [header.key, header.value]; }),
      tests: tests
    });
  };

  return {
    variables: {
      get: function (key) { return vars[String(key)]; },
      set: function (key, value) { vars[String(key)] = String(value); },
      has: function (key) { return Object.prototype.hasOwnProperty.call(vars, String(key)); },
      unset: function (key) { delete vars[String(key)]; }
    },
    request: request,
    response: response,
    execution: { responseTime: data.response ? data.response.time_ms : 0 },
    test: function (name, fn) {
      try {
        if (typeof fn === "function") { fn(); }
        tests.push({ name: String(name), passed: true, message: null });
      } catch (err) {
        tests.push({ name: String(name), passed: false, message: String((err && err.message) || err) });
      }
    },
    expect: expect
  };
})();
"#;

/// Runs one script and returns what it changed.
pub fn run(
    source: &str,
    request: &ScriptRequest,
    response: Option<&ScriptResponse>,
    variables: &HashMap<String, String>,
) -> ScriptOutcome {
    let mut base = ScriptOutcome {
        variables: variables.clone(),
        removed_variables: Vec::new(),
        headers: request.headers.clone(),
        tests: Vec::new(),
        error: None,
    };

    if source.trim().is_empty() {
        return base;
    }

    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            base.error = Some(format!("cannot start the script engine: {err}"));
            return base;
        }
    };

    runtime.set_memory_limit(MEMORY_LIMIT_BYTES);
    runtime.set_max_stack_size(MAX_STACK_SIZE_BYTES);
    let started = Instant::now();
    runtime.set_interrupt_handler(Some(Box::new(move || started.elapsed() > TIMEOUT)));

    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(err) => {
            base.error = Some(format!("cannot create a script context: {err}"));
            return base;
        }
    };

    let data = serde_json::json!({
        "vars": variables,
        "request": {
            "url": request.url,
            "method": request.method,
            "headers": request.headers,
        },
        "response": response.map(|response| serde_json::json!({
            "code": response.code,
            "headers": response.headers,
            "body": response.body,
            "time_ms": response.time_ms,
        })),
    });

    context.with(|ctx| {
        let setup = format!("var __data = {};", data);
        if let Err(err) = ctx.eval::<(), _>(setup).catch(&ctx) {
            base.error = Some(describe(err));
            return;
        }

        if let Err(err) = ctx.eval::<(), _>(PRELUDE).catch(&ctx) {
            base.error = Some(describe(err));
            return;
        }

        if let Err(err) = ctx.eval::<(), _>(source).catch(&ctx) {
            base.error = Some(describe(err));
        }

        let collected = match ctx.eval::<String, _>("__collect()").catch(&ctx) {
            Ok(collected) => collected,
            Err(err) => {
                if base.error.is_none() {
                    base.error = Some(describe(err));
                }
                return;
            }
        };

        let value: serde_json::Value = match serde_json::from_str(&collected) {
            Ok(value) => value,
            Err(err) => {
                base.error = Some(format!("script results are not JSON: {err}"));
                return;
            }
        };

        if let Some(vars) = value.get("vars").and_then(|value| value.as_object()) {
            base.variables = vars
                .iter()
                .map(|(key, value)| {
                    let text = value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string());
                    (key.clone(), text)
                })
                .collect();
            base.removed_variables = variables
                .keys()
                .filter(|k| !base.variables.contains_key(*k))
                .cloned()
                .collect();
        }

        if let Some(headers) = value.get("headers").and_then(|value| value.as_array()) {
            base.headers = headers
                .iter()
                .filter_map(|pair| {
                    let pair = pair.as_array()?;
                    let key = pair.first()?.as_str()?.to_string();
                    let value = pair.get(1)?.as_str()?.to_string();
                    Some((key, value))
                })
                .collect();
        }

        if let Some(tests) = value.get("tests").and_then(|value| value.as_array()) {
            base.tests = tests
                .iter()
                .map(|test| TestResult {
                    name: test
                        .get("name")
                        .and_then(|value| value.as_str())
                        .unwrap_or("test")
                        .to_string(),
                    passed: test
                        .get("passed")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    message: test
                        .get("message")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                })
                .collect();
        }
    });

    base
}

fn describe(err: CaughtError<'_>) -> String {
    match err {
        CaughtError::Exception(exception) => exception
            .message()
            .unwrap_or_else(|| "script threw an exception".to_string()),
        CaughtError::Value(value) => format!("script threw {value:?}"),
        CaughtError::Error(err) => err.to_string(),
    }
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

    fn request() -> ScriptRequest {
        ScriptRequest {
            url: "https://api.test/items".to_string(),
            method: "POST".to_string(),
            headers: vec![("Accept".to_string(), "application/json".to_string())],
        }
    }

    #[test]
    fn empty_script_is_a_no_op() {
        let outcome = run("", &request(), None, &vars(&[("a", "1")]));
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.variables.get("a").map(String::as_str), Some("1"));
        assert_eq!(outcome.headers, request().headers);
        assert!(outcome.tests.is_empty());
    }

    #[test]
    fn pm_variables_set_is_reported_back() {
        let outcome = run(
            "pm.variables.set('token', 'abc');",
            &request(),
            None,
            &HashMap::new(),
        );
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.variables.get("token").map(String::as_str), Some("abc"));
    }

    #[test]
    fn set_header_replaces_and_appends() {
        let outcome = run(
            "pm.request.setHeader('Accept', 'text/plain'); pm.request.setHeader('X-New', '1');",
            &request(),
            None,
            &HashMap::new(),
        );
        assert_eq!(
            outcome.headers,
            vec![
                ("Accept".to_string(), "text/plain".to_string()),
                ("X-New".to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn json_variable_does_not_leak_between_runs() {
        let first = run("pm.variables.set('leak', 'yes');", &request(), None, &HashMap::new());
        assert_eq!(first.variables.get("leak").map(String::as_str), Some("yes"));

        let second = run("", &request(), None, &HashMap::new());
        assert!(second.variables.is_empty());
    }

    #[test]
    fn passing_and_failing_tests_are_both_reported() {
        let response = ScriptResponse {
            code: 200,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: "{\"id\":7,\"name\":\"widget\"}".to_string(),
            time_ms: 120,
        };

        let source = r#"
            pm.test("status is 200", function () {
                pm.expect(pm.response.code).to.equal(200);
            });
            pm.test("fast enough", function () {
                pm.expect(pm.execution.responseTime).to.be.above(50);
            });
            pm.test("body has id", function () {
                pm.expect(pm.response.json().id).to.equal(7);
            });
            pm.test("deliberate failure", function () {
                pm.expect(pm.response.json().name).to.equal("gadget");
            });
        "#;

        let outcome = run(source, &request(), Some(&response), &HashMap::new());
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.tests.len(), 4);
        assert!(outcome.tests[0].passed);
        assert!(outcome.tests[1].passed);
        assert!(outcome.tests[2].passed);
        assert!(!outcome.tests[3].passed);
        assert!(outcome
            .tests[3]
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("gadget"));
    }

    #[test]
    fn contain_works_on_strings_and_objects() {
        let response = ScriptResponse {
            code: 201,
            headers: Vec::new(),
            body: "{\"message\":\"all good\"}".to_string(),
            time_ms: 5,
        };
        let source = r#"
            pm.test("text contains", function () {
                pm.expect(pm.response.text()).to.contain("good");
            });
            pm.test("json contains", function () {
                pm.expect(pm.response.json()).to.contain("all good");
            });
        "#;

        let outcome = run(source, &request(), Some(&response), &HashMap::new());
        assert!(outcome.tests.iter().all(|test| test.passed), "{:?}", outcome.tests);
    }

    #[test]
    fn a_thrown_error_is_reported_not_panicked() {
        let outcome = run("throw new Error('boom');", &request(), None, &HashMap::new());
        assert_eq!(outcome.error.as_deref(), Some("boom"));
    }

    #[test]
    fn a_syntax_error_is_reported() {
        let outcome = run("pm.variables.set(", &request(), None, &HashMap::new());
        assert!(outcome.error.is_some());
    }

    #[test]
    fn an_endless_loop_is_interrupted() {
        let started = Instant::now();
        let outcome = run("while (true) {}", &request(), None, &HashMap::new());
        assert!(outcome.error.is_some());
        assert!(
            started.elapsed() < TIMEOUT + Duration::from_secs(5),
            "interrupt handler did not fire"
        );
    }

    #[test]
    fn memory_limit_stops_unbounded_allocation() {
        let outcome = run(
            "var a = 'x'; while (true) { a = a + a; }",
            &request(),
            None,
            &HashMap::new(),
        );
        assert!(outcome.error.is_some());
    }

    #[test]
    fn stack_limit_stops_deep_recursion() {
        let outcome = run(
            "function f() { return f(); } f();",
            &request(),
            None,
            &HashMap::new(),
        );
        assert!(outcome.error.is_some());
    }

    #[test]
    fn unset_removes_existing_variable_and_reports_removal() {
        let initial = HashMap::from([("token".to_string(), "secret".to_string())]);
        let outcome = run("pm.variables.unset('token');", &request(), None, &initial);
        assert!(outcome.error.is_none());
        assert!(!outcome.variables.contains_key("token"));
        assert_eq!(outcome.removed_variables, vec!["token".to_string()]);
    }
}
