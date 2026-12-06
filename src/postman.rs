//! Postman collection import (v2.1 export format).
//!
//! The tree is walked by hand over `serde_json::Value` instead of deriving
//! structs: exports differ slightly between Postman versions and generators, and
//! a manual walk lets an unexpected shape be skipped rather than failing the
//! whole import. Only genuinely unusable input (broken JSON, or a document that
//! is not a collection at all) is reported as an error.

use serde_json::{Map, Value};

use crate::model::{new_id, ApiKeyLocation, Auth, Collection, Method, SavedRequest};

/// Name of the collection that gathers requests found outside any folder when
/// the export carries no usable `info.name`.
const FALLBACK_COLLECTION_NAME: &str = "Imported collection";

/// Name used for a folder whose `name` is missing or blank.
const FALLBACK_FOLDER_NAME: &str = "Untitled folder";

/// Joins the names of nested folders, e.g. `"Parent / Child"`.
const FOLDER_SEPARATOR: &str = " / ";

/// Parses a Postman collection export into Tongs collections.
///
/// Every folder becomes one [`Collection`] named after the folder, with nested
/// folders flattened into `"Parent / Child"` names; requests that sit directly
/// in the export root land in a collection named after `info.name`. Requests
/// keep their name, method, url, enabled headers, raw body and auth.
pub fn parse_collection(json: &str) -> Result<Vec<Collection>, String> {
    let root: Value = serde_json::from_str(json)
        .map_err(|err| format!("invalid Postman collection JSON: {err}"))?;
    let object = root.as_object().ok_or_else(|| {
        "invalid Postman collection: the top level is not a JSON object".to_string()
    })?;
    if !object.contains_key("info") && !object.contains_key("item") {
        return Err(
            "invalid Postman collection: expected an object with \"info\" and/or \"item\""
                .to_string(),
        );
    }

    let root_name = object
        .get("info")
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(FALLBACK_COLLECTION_NAME)
        .to_string();

    let mut collections = Vec::new();
    let mut loose = Vec::new();
    let mut path: Vec<String> = Vec::new();
    if let Some(items) = object.get("item").and_then(Value::as_array) {
        walk_items(items, &mut path, &mut collections, &mut loose);
    }

    // Requests that were not inside a folder belong to the collection the
    // export itself is named after.
    if !loose.is_empty() {
        collections.insert(
            0,
            Collection {
                id: new_id("col"),
                name: root_name,
                requests: loose,
            },
        );
    }

    Ok(collections)
}

/// Walks one `item` array, pushing folder collections into `collections` and
/// this level's requests into `target`.
///
/// `path` holds the enclosing folder names and is what turns a nested folder
/// into a `"Parent / Child"` collection name.
fn walk_items(
    items: &[Value],
    path: &mut Vec<String>,
    collections: &mut Vec<Collection>,
    target: &mut Vec<SavedRequest>,
) {
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };

        if let Some(children) = object.get("item").and_then(Value::as_array) {
            // A folder: it gets a collection of its own, and its sub-folders get
            // theirs. Requests directly inside this folder are the collection's.
            let folder_name = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(FALLBACK_FOLDER_NAME);

            path.push(folder_name.to_string());
            let name = path.join(FOLDER_SEPARATOR);

            let mut requests = Vec::new();
            let mut nested = Vec::new();
            walk_items(children, path, &mut nested, &mut requests);
            path.pop();

            collections.push(Collection {
                id: new_id("col"),
                name,
                requests,
            });
            // Children follow their parent, so the tree reads top-down.
            collections.append(&mut nested);
        } else if let Some(request) = parse_request(object) {
            target.push(request);
        }
    }
}

/// Maps one `item` entry that carries a `request` into a [`SavedRequest`].
///
/// Returns `None` when the entry is not a request at all, so a stray object in
/// the tree cannot fail the import.
fn parse_request(item: &Map<String, Value>) -> Option<SavedRequest> {
    let request = item.get("request")?;

    let (method, url, headers, body, auth) = match request {
        // v2.0 allowed a bare url string in place of the request object.
        Value::String(url) => (
            Method::Get,
            url.trim().to_string(),
            Vec::new(),
            String::new(),
            Auth::None,
        ),
        Value::Object(request) => (
            parse_method(request.get("method")),
            parse_url(request.get("url")),
            parse_headers(request.get("header")),
            parse_body(request.get("body")),
            parse_auth(request.get("auth")),
        ),
        _ => return None,
    };

    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_name(method, &url));

    Some(SavedRequest {
        id: new_id("req"),
        name,
        method,
        url,
        headers,
        body,
        auth,
        timeout_secs: None,
        insecure: false,
        pre_request_script: String::new(),
        post_response_script: String::new(),
        kind: Default::default(),
        graphql_query: String::new(),
        graphql_variables: String::new(),
    })
}

/// `GET https://…` — used when an item carries no name of its own.
fn default_name(method: Method, url: &str) -> String {
    if url.is_empty() {
        method.as_str().to_string()
    } else {
        format!("{} {url}", method.as_str())
    }
}

/// `request.method`, with anything unrecognised falling back to `GET`.
fn parse_method(value: Option<&Value>) -> Method {
    let raw = value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    match raw.as_str() {
        "POST" => Method::Post,
        "PUT" => Method::Put,
        "PATCH" => Method::Patch,
        "DELETE" => Method::Delete,
        _ => Method::Get,
    }
}

/// `request.url.raw` when the url is an object, else the url string itself.
fn parse_url(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(url)) => url.trim().to_string(),
        Some(Value::Object(url)) => url
            .get("raw")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

/// `request.header`, skipping disabled entries and entries without a key.
fn parse_headers(value: Option<&Value>) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let Some(entries) = value.and_then(Value::as_array) else {
        return headers;
    };
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        if object
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(key) = object.get("key").and_then(Value::as_str) else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let header_value = object
            .get("value")
            .and_then(scalar_text)
            .unwrap_or_default();
        headers.push((key.to_string(), header_value));
    }
    headers
}

/// `request.body.raw`, but only for a raw body; every other body mode is empty.
fn parse_body(value: Option<&Value>) -> String {
    let Some(object) = value.and_then(Value::as_object) else {
        return String::new();
    };
    let mode = object
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if !mode.eq_ignore_ascii_case("raw") {
        return String::new();
    }
    object
        .get("raw")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// `request.auth`, translated into the Tongs [`Auth`] model.
fn parse_auth(value: Option<&Value>) -> Auth {
    let Some(auth) = value.and_then(Value::as_object) else {
        return Auth::None;
    };
    let Some(kind) = auth.get("type").and_then(Value::as_str) else {
        return Auth::None;
    };

    match kind.trim().to_ascii_lowercase().as_str() {
        "bearer" => match auth_param(auth, "bearer", "token") {
            Some(token) => Auth::Bearer { token },
            None => Auth::None,
        },
        "basic" => {
            let username = auth_param(auth, "basic", "username").unwrap_or_default();
            let password = auth_param(auth, "basic", "password").unwrap_or_default();
            if username.is_empty() && password.is_empty() {
                Auth::None
            } else {
                Auth::Basic { username, password }
            }
        }
        "apikey" => {
            let key = auth_param(auth, "apikey", "key").unwrap_or_default();
            let value = auth_param(auth, "apikey", "value").unwrap_or_default();
            if key.is_empty() && value.is_empty() {
                return Auth::None;
            }
            let location = match auth_param(auth, "apikey", "in") {
                Some(place) if place.trim().eq_ignore_ascii_case("query") => ApiKeyLocation::Query,
                _ => ApiKeyLocation::Header,
            };
            Auth::ApiKey {
                key,
                value,
                location,
            }
        }
        // "noauth", "inherit", and anything unknown simply carry no credential.
        _ => Auth::None,
    }
}

/// Reads one credential out of an auth block.
///
/// Postman writes `"bearer": [{"key": "token", "value": "…"}]`, but generators
/// also emit an object (`"bearer": {"token": "…"}`) or the bare field on the
/// auth object itself, so all three shapes are accepted. A part that cannot be
/// read yields `None` and is simply ignored.
fn auth_param(auth: &Map<String, Value>, kind: &str, name: &str) -> Option<String> {
    let typed = match auth.get(kind) {
        Some(Value::Array(entries)) => entries.iter().find_map(|entry| {
            let entry = entry.as_object()?;
            let key = entry.get("key").and_then(Value::as_str)?;
            if !key.trim().eq_ignore_ascii_case(name) {
                return None;
            }
            entry.get("value").and_then(scalar_text)
        }),
        Some(Value::Object(fields)) => fields.get(name).and_then(scalar_text),
        _ => None,
    };

    typed.or_else(|| auth.get(name).and_then(scalar_text))
}

/// Turns a JSON auth/header value into text.
///
/// Postman stores these as strings, but numeric or nested `{"value": …}` shapes
/// show up in hand-edited exports; anything else is not text and yields `None`.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Object(object) => object.get("value").and_then(scalar_text),
        Value::Null | Value::Array(_) => None,
    }
}

/// Test module: fixtures are inline Postman v2.1 documents, and nothing here
/// touches the disk.
#[cfg(test)]
mod tests {
    use super::*;

    /// One folder holding a GET (with a header) and a POST (raw JSON body plus
    /// bearer auth), with a disabled header and a keyless header thrown in.
    const FIXTURE: &str = r#"
    {
      "info": {
        "name": "Tongs Fixture",
        "_postman_id": "0b9f8f7a-0000-4000-8000-000000000000",
        "schema": "https://schema.getpostman.com/json/collection/v2.1.0/collection.json"
      },
      "item": [
        {
          "name": "Users",
          "item": [
            {
              "name": "List users",
              "request": {
                "method": "GET",
                "header": [
                  { "key": "Accept", "value": "application/json", "type": "text" },
                  { "key": "X-Disabled", "value": "never sent", "disabled": true },
                  { "key": "   ", "value": "keyless", "type": "text" }
                ],
                "url": {
                  "raw": "https://api.example.com/users?page=1",
                  "host": ["api", "example", "com"],
                  "path": ["users"],
                  "query": [{ "key": "page", "value": "1" }]
                }
              },
              "response": []
            },
            {
              "name": "Create user",
              "request": {
                "method": "POST",
                "auth": {
                  "type": "bearer",
                  "bearer": [{ "key": "token", "value": "s3cr3t", "type": "string" }]
                },
                "header": [{ "key": "Content-Type", "value": "application/json" }],
                "body": {
                  "mode": "raw",
                  "raw": "{\"name\":\"Ada\"}",
                  "options": { "raw": { "language": "json" } }
                },
                "url": "https://api.example.com/users"
              },
              "response": []
            }
          ]
        }
      ]
    }
    "#;

    fn only(collections: &[Collection]) -> &Collection {
        assert_eq!(collections.len(), 1, "fixture has exactly one folder");
        &collections[0]
    }

    #[test]
    fn folder_becomes_collection_with_its_requests() {
        let collections = parse_collection(FIXTURE).expect("fixture must import");

        let collection = only(&collections);
        assert_eq!(collection.name, "Users");
        assert!(collection.id.starts_with("col-"), "id {}", collection.id);
        assert_eq!(collection.requests.len(), 2);
    }

    #[test]
    fn get_request_maps_method_url_headers() {
        let collections = parse_collection(FIXTURE).expect("fixture must import");
        let request = &only(&collections).requests[0];

        assert_eq!(request.name, "List users");
        assert!(request.id.starts_with("req-"), "id {}", request.id);
        assert_eq!(request.method, Method::Get);
        assert_eq!(request.url, "https://api.example.com/users?page=1");
        assert_eq!(
            request.headers,
            vec![("Accept".to_string(), "application/json".to_string())]
        );
        assert_eq!(request.body, "");
        assert_eq!(request.auth, Auth::None);
    }

    #[test]
    fn post_request_maps_raw_body_and_bearer_auth() {
        let collections = parse_collection(FIXTURE).expect("fixture must import");
        let request = &only(&collections).requests[1];

        assert_eq!(request.name, "Create user");
        assert_eq!(request.method, Method::Post);
        assert_eq!(request.url, "https://api.example.com/users");
        assert_eq!(
            request.headers,
            vec![("Content-Type".to_string(), "application/json".to_string())]
        );
        assert_eq!(request.body, r#"{"name":"Ada"}"#);
        assert_eq!(
            request.auth,
            Auth::Bearer {
                token: "s3cr3t".to_string()
            }
        );
    }

    #[test]
    fn nested_folders_are_named_with_a_slash() {
        let json = r#"
        {
          "info": { "name": "Nested" },
          "item": [
            {
              "name": "Parent",
              "item": [
                {
                  "name": "ping",
                  "request": {
                    "method": "GET",
                    "url": "https://api.example.com/ping"
                  }
                },
                {
                  "name": "Child",
                  "item": [
                    {
                      "name": "deep",
                      "request": {
                        "method": "DELETE",
                        "url": "https://api.example.com/deep"
                      }
                    }
                  ]
                }
              ]
            }
          ]
        }
        "#;

        let collections = parse_collection(json).expect("nested fixture must import");
        let names: Vec<&str> = collections.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["Parent", "Parent / Child"]);

        assert_eq!(collections[0].requests.len(), 1);
        assert_eq!(collections[0].requests[0].method, Method::Get);
        assert_eq!(collections[0].requests[0].url, "https://api.example.com/ping");

        assert_eq!(collections[1].requests.len(), 1);
        assert_eq!(collections[1].requests[0].method, Method::Delete);
        assert_eq!(collections[1].requests[0].name, "deep");
    }

    #[test]
    fn apikey_auth_honours_the_in_field() {
        let json = r#"
        {
          "info": { "name": "Keys" },
          "item": [
            {
              "name": "Search",
              "request": {
                "method": "GET",
                "url": "https://api.example.com/search",
                "auth": {
                  "type": "apikey",
                  "apikey": [
                    { "key": "key", "value": "api_key", "type": "string" },
                    { "key": "value", "value": "abc123", "type": "string" },
                    { "key": "in", "value": "query", "type": "string" }
                  ]
                }
              }
            },
            {
              "name": "Header key",
              "request": {
                "method": "GET",
                "url": "https://api.example.com/header-key",
                "auth": {
                  "type": "apikey",
                  "apikey": [
                    { "key": "key", "value": "X-Api-Key" },
                    { "key": "value", "value": "def456" },
                    { "key": "in", "value": "header" }
                  ]
                }
              }
            }
          ]
        }
        "#;

        let collections = parse_collection(json).expect("apikey fixture must import");
        // Top-level requests land in the collection named after info.name.
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].name, "Keys");
        assert_eq!(collections[0].requests.len(), 2);

        assert_eq!(
            collections[0].requests[0].auth,
            Auth::ApiKey {
                key: "api_key".to_string(),
                value: "abc123".to_string(),
                location: ApiKeyLocation::Query,
            }
        );
        assert_eq!(
            collections[0].requests[1].auth,
            Auth::ApiKey {
                key: "X-Api-Key".to_string(),
                value: "def456".to_string(),
                location: ApiKeyLocation::Header,
            }
        );
    }

    #[test]
    fn basic_auth_and_object_valued_credentials() {
        let json = r#"
        {
          "info": { "name": "Basic" },
          "item": [
            {
              "name": "basic",
              "request": {
                "method": "PUT",
                "url": "https://api.example.com/basic",
                "auth": {
                  "type": "basic",
                  "basic": [
                    { "key": "username", "value": { "value": "ada" } },
                    { "key": "password", "value": "lovelace" }
                  ]
                }
              }
            },
            {
              "name": "object shaped bearer",
              "request": {
                "method": "PATCH",
                "url": "https://api.example.com/bearer",
                "auth": { "type": "bearer", "bearer": { "token": "obj-token" } }
              }
            },
            {
              "name": "no auth",
              "request": {
                "method": "GET",
                "url": "https://api.example.com/none",
                "auth": { "type": "noauth" }
              }
            }
          ]
        }
        "#;

        let collections = parse_collection(json).expect("auth fixture must import");
        let requests = &collections[0].requests;

        assert_eq!(
            requests[0].auth,
            Auth::Basic {
                username: "ada".to_string(),
                password: "lovelace".to_string()
            }
        );
        assert_eq!(
            requests[1].auth,
            Auth::Bearer {
                token: "obj-token".to_string()
            }
        );
        assert_eq!(requests[2].auth, Auth::None);
        assert_eq!(requests[0].method, Method::Put);
        assert_eq!(requests[1].method, Method::Patch);
    }

    #[test]
    fn top_level_requests_use_the_collection_name_and_folders_follow() {
        let json = r#"
        {
          "info": { "name": "Mixed" },
          "item": [
            {
              "name": "root GET",
              "request": { "method": "GET", "url": "https://api.example.com/root" }
            },
            {
              "name": "Folder",
              "item": [
                {
                  "name": "inner",
                  "request": { "method": "POST", "url": "https://api.example.com/inner" }
                }
              ]
            }
          ]
        }
        "#;

        let collections = parse_collection(json).expect("mixed fixture must import");
        assert_eq!(collections.len(), 2);
        assert_eq!(collections[0].name, "Mixed");
        assert_eq!(collections[0].requests.len(), 1);
        assert_eq!(collections[0].requests[0].url, "https://api.example.com/root");
        assert_eq!(collections[1].name, "Folder");
        assert_eq!(collections[1].requests.len(), 1);
    }

    #[test]
    fn ids_are_unique_across_imported_items() {
        let first = parse_collection(FIXTURE).expect("fixture must import");
        let second = parse_collection(FIXTURE).expect("fixture must import");
        let mut ids: Vec<&str> = first
            .iter()
            .flat_map(|collection| {
                std::iter::once(collection.id.as_str())
                    .chain(collection.requests.iter().map(|request| request.id.as_str()))
            })
            .chain(second.iter().map(|collection| collection.id.as_str()))
            .collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total, "every id must be unique");
    }

    #[test]
    fn malformed_documents_are_rejected_with_a_message() {
        for (json, needle) in [
            ("", "invalid Postman collection JSON"),
            ("{ not json", "invalid Postman collection JSON"),
            ("[]", "not a JSON object"),
            ("\"collection\"", "not a JSON object"),
            ("{\"requests\": []}", "info"),
        ] {
            match parse_collection(json) {
                Ok(collections) => panic!("expected an error for {json:?}, got {collections:?}"),
                Err(message) => assert!(
                    message.contains(needle),
                    "message {message:?} should mention {needle:?}"
                ),
            }
        }
    }

    #[test]
    fn odd_shapes_do_not_panic() {
        let json = r#"
        {
          "info": {},
          "item": [
            null,
            42,
            "not an item",
            { "name": "no request at all" },
            { "name": "null request", "request": null },
            { "request": {} },
            { "name": "string url", "request": "https://api.example.com/shorthand" },
            {
              "name": "broken parts",
              "request": {
                "method": "BREW",
                "header": "not an array",
                "body": { "mode": "formdata", "raw": "ignored" },
                "auth": { "bearer": [{ "key": "token", "value": null }] },
                "url": { "raw": null }
              }
            }
          ]
        }
        "#;

        let collections = parse_collection(json).expect("odd shapes must still import");
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].requests.len(), 3);

        // An empty request object is still a request: a GET with no url.
        let empty = &collections[0].requests[0];
        assert_eq!(empty.name, "GET");
        assert_eq!(empty.method, Method::Get);
        assert_eq!(empty.url, "");

        // The v2.0 shorthand of a bare url string.
        let shorthand = &collections[0].requests[1];
        assert_eq!(shorthand.name, "string url");
        assert_eq!(shorthand.method, Method::Get);
        assert_eq!(shorthand.url, "https://api.example.com/shorthand");

        // Unknown method, unusable body and unreadable auth are tolerated.
        let broken = &collections[0].requests[2];
        assert_eq!(broken.method, Method::Get);
        assert_eq!(broken.url, "");
        assert_eq!(broken.body, "");
        assert_eq!(broken.headers, Vec::new());
        assert_eq!(broken.auth, Auth::None);
    }

    #[test]
    fn missing_name_falls_back_to_method_and_url() {
        let json = r#"
        {
          "info": { "name": "Fallback" },
          "item": [
            {
              "item": [
                { "request": { "method": "POST", "url": "https://api.example.com/named" } }
              ]
            }
          ]
        }
        "#;

        let collections = parse_collection(json).expect("fallback fixture must import");
        assert_eq!(collections[0].name, FALLBACK_FOLDER_NAME);
        assert_eq!(
            collections[0].requests[0].name,
            "POST https://api.example.com/named"
        );
    }

    #[test]
    fn info_without_items_yields_no_collections() {
        let collections = parse_collection(r#"{"info": {"name": "Empty"}}"#)
            .expect("an info-only document is still a collection document");
        assert!(collections.is_empty());
    }
}
