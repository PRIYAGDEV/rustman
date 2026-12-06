//! OpenAPI 3 import: one request per path and method, grouped by tag.

use openapiv3::{OpenAPI, Operation, PathItem, ReferenceOr, Server};

use crate::model::{new_id, Collection, Method, SavedRequest};

/// The collection used for operations without a tag.
pub const UNTAGGED: &str = "Misc";

/// One imported operation before it is placed in a collection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation2 {
    pub tag: String,
    pub name: String,
    pub method: Method,
    pub url: String,
}

/// Reads JSON or YAML into an OpenAPI document.
pub fn parse_document(text: &str, yaml: bool) -> Result<OpenAPI, String> {
    if yaml {
        serde_yaml::from_str::<OpenAPI>(text)
            .map_err(|err| format!("cannot read the YAML document: {err}"))
    } else {
        serde_json::from_str::<OpenAPI>(text)
            .map_err(|err| format!("cannot read the JSON document: {err}"))
    }
}

/// Picks the base URL: `servers[0]` with its variable defaults filled in.
pub fn base_url(document: &OpenAPI) -> String {
    document
        .servers
        .first()
        .map(server_url)
        .unwrap_or_default()
}

fn server_url(server: &Server) -> String {
    let mut url = server.url.clone();
    if let Some(variables) = &server.variables {
        for (name, variable) in variables {
            url = url.replace(&format!("{{{name}}}"), &variable.default);
        }
    }
    url
}

/// Rewrites `{param}` into the `{{param}}` placeholder the app interpolates.
pub fn to_template(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;

    while let Some(open) = rest.find('{') {
        let after = open + 1;
        let Some(close) = rest[after..].find('}') else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str("{{");
        out.push_str(&rest[after..after + close]);
        out.push_str("}}");
        rest = &rest[after + close + 1..];
    }

    out.push_str(rest);
    out
}

/// Joins the base URL and the path without doubling or dropping a slash.
pub fn join_url(base: &str, path: &str) -> String {
    if base.is_empty() {
        return path.to_string();
    }

    let base = base.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

/// Every operation of a path item, in a stable order.
fn path_operations(item: &PathItem) -> Vec<(&'static str, Method, &Operation)> {
    let mut found = Vec::new();
    if let Some(operation) = &item.get {
        found.push(("GET", Method::Get, operation));
    }
    if let Some(operation) = &item.post {
        found.push(("POST", Method::Post, operation));
    }
    if let Some(operation) = &item.put {
        found.push(("PUT", Method::Put, operation));
    }
    if let Some(operation) = &item.patch {
        found.push(("PATCH", Method::Patch, operation));
    }
    if let Some(operation) = &item.delete {
        found.push(("DELETE", Method::Delete, operation));
    }
    found
}

/// Flattens a document into importable operations.
pub fn operations_of(document: &OpenAPI) -> Vec<Operation2> {
    let base = base_url(document);
    let mut operations = Vec::new();

    for (path, item) in document.paths.iter() {
        let ReferenceOr::Item(item) = item else {
            continue;
        };

        for (label, method, operation) in path_operations(item) {
            let tag = operation
                .tags
                .first()
                .map(|tag| tag.trim().to_string())
                .filter(|tag| !tag.is_empty())
                .unwrap_or_else(|| UNTAGGED.to_string());

            operations.push(Operation2 {
                tag,
                name: format!("{label} {path}"),
                method,
                url: join_url(&base, &to_template(path)),
            });
        }
    }

    operations
}

/// Groups operations into collections, one per tag, in first-seen order.
pub fn to_collections(document: &OpenAPI) -> Vec<Collection> {
    let mut collections: Vec<Collection> = Vec::new();

    for operation in operations_of(document) {
        let index = match collections
            .iter()
            .position(|collection| collection.name == operation.tag)
        {
            Some(index) => index,
            None => {
                collections.push(Collection {
                    id: new_id("col"),
                    name: operation.tag.clone(),
                    requests: Vec::new(),
                });
                collections.len() - 1
            }
        };

        collections[index].requests.push(SavedRequest {
            id: new_id("req"),
            name: operation.name,
            method: operation.method,
            url: operation.url,
            ..SavedRequest::default()
        });
    }

    collections
}

/// A one-line summary of an import, as shown in the notice bar.
pub fn summary(collections: &[Collection]) -> String {
    let operations: usize = collections
        .iter()
        .map(|collection| collection.requests.len())
        .sum();
    format!(
        "Imported {operations} operations into {} collections",
        collections.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str = r#"{
      "openapi": "3.0.0",
      "info": { "title": "Demo", "version": "1.0.0" },
      "servers": [{ "url": "https://api.test/v1/" }],
      "paths": {
        "/pets": {
          "get": { "tags": ["pets"], "responses": {} },
          "post": { "tags": ["pets"], "responses": {} }
        },
        "/pets/{petId}": {
          "get": { "tags": ["pets"], "responses": {} },
          "delete": { "tags": ["admin"], "responses": {} }
        },
        "/health": {
          "get": { "responses": {} }
        }
      }
    }"#;

    #[test]
    fn path_parameters_become_placeholders() {
        assert_eq!(to_template("/pets/{petId}"), "/pets/{{petId}}");
        assert_eq!(to_template("/plain"), "/plain");
        assert_eq!(to_template("/a/{b}/c/{d}"), "/a/{{b}}/c/{{d}}");
        assert_eq!(to_template("/broken/{oops"), "/broken/{oops");
    }

    #[test]
    fn urls_join_without_doubling_slashes() {
        assert_eq!(
            join_url("https://api.test/v1/", "/pets"),
            "https://api.test/v1/pets"
        );
        assert_eq!(
            join_url("https://api.test/v1", "pets"),
            "https://api.test/v1/pets"
        );
        assert_eq!(join_url("", "/pets"), "/pets");
    }

    #[test]
    fn server_variables_use_their_defaults() {
        let document = parse_document(
            r#"{
              "openapi": "3.0.0",
              "info": { "title": "Demo", "version": "1" },
              "servers": [{
                "url": "https://{host}/v{version}",
                "variables": {
                  "host": { "default": "api.test" },
                  "version": { "default": "2" }
                }
              }],
              "paths": {}
            }"#,
            false,
        )
        .expect("parse");

        assert_eq!(base_url(&document), "https://api.test/v2");
    }

    #[test]
    fn operations_are_named_and_grouped_by_tag() {
        let document = parse_document(DOCUMENT, false).expect("parse");
        let operations = operations_of(&document);

        assert_eq!(operations.len(), 5);
        assert_eq!(operations[0].name, "GET /pets");
        assert_eq!(operations[0].url, "https://api.test/v1/pets");
        assert_eq!(operations[0].tag, "pets");
        assert_eq!(operations[2].name, "GET /pets/{petId}");
        assert_eq!(operations[2].url, "https://api.test/v1/pets/{{petId}}");
        assert_eq!(operations[3].name, "DELETE /pets/{petId}");
        assert_eq!(operations[4].name, "GET /health");
        assert_eq!(operations[4].tag, UNTAGGED);

        let collections = to_collections(&document);
        let names: Vec<&str> = collections
            .iter()
            .map(|collection| collection.name.as_str())
            .collect();
        assert_eq!(names, vec!["pets", "admin", UNTAGGED]);

        assert_eq!(collections[0].requests.len(), 3);
        assert_eq!(collections[1].requests.len(), 1);
        assert_eq!(collections[2].requests.len(), 1);
        assert_eq!(collections[1].requests[0].method, Method::Delete);
    }

    #[test]
    fn yaml_documents_parse_like_json_ones() {
        let yaml = r#"
openapi: 3.0.0
info:
  title: Demo
  version: "1"
servers:
  - url: https://api.test
paths:
  /ping:
    get:
      tags: [ops]
      responses: {}
"#;
        let document = parse_document(yaml, true).expect("parse yaml");
        let collections = to_collections(&document);

        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].name, "ops");
        assert_eq!(collections[0].requests[0].url, "https://api.test/ping");
    }

    #[test]
    fn broken_documents_report_an_error() {
        assert!(parse_document("{ not json", false).is_err());
        assert!(parse_document("openapi: [", true).is_err());
    }

    #[test]
    fn summary_counts_operations_and_collections() {
        let document = parse_document(DOCUMENT, false).expect("parse");
        let collections = to_collections(&document);
        assert_eq!(
            summary(&collections),
            "Imported 5 operations into 3 collections"
        );
    }
}
