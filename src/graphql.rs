//! GraphQL request bodies and the introspection query.

/// The standard introspection query, sent by the Introspect button.
pub const INTROSPECTION_QUERY: &str = r#"query IntrospectionQuery {
  __schema {
    queryType { name }
    mutationType { name }
    subscriptionType { name }
    types { ...FullType }
    directives {
      name
      description
      locations
      args { ...InputValue }
    }
  }
}

fragment FullType on __Type {
  kind
  name
  description
  fields(includeDeprecated: true) {
    name
    description
    args { ...InputValue }
    type { ...TypeRef }
    isDeprecated
    deprecationReason
  }
  inputFields { ...InputValue }
  interfaces { ...TypeRef }
  enumValues(includeDeprecated: true) {
    name
    description
    isDeprecated
    deprecationReason
  }
  possibleTypes { ...TypeRef }
}

fragment InputValue on __InputValue {
  name
  description
  type { ...TypeRef }
  defaultValue
}

fragment TypeRef on __Type {
  kind
  name
  ofType {
    kind
    name
    ofType {
      kind
      name
      ofType {
        kind
        name
        ofType {
          kind
          name
          ofType {
            kind
            name
            ofType {
              kind
              name
              ofType { kind name }
            }
          }
        }
      }
    }
  }
}"#;

/// Builds `{"query": ..., "variables": {...}}`.
///
/// Empty variables mean an empty object; anything that is not a JSON object is
/// rejected, because a GraphQL server would reject it too.
pub fn body(query: &str, variables: &str) -> Result<String, String> {
    let variables = variables.trim();
    let variables = if variables.is_empty() {
        serde_json::json!({})
    } else {
        let parsed: serde_json::Value = serde_json::from_str(variables)
            .map_err(|err| format!("variables are not valid JSON: {err}"))?;
        if !parsed.is_object() {
            return Err("variables must be a JSON object".to_string());
        }
        parsed
    };

    serde_json::to_string(&serde_json::json!({
        "query": query,
        "variables": variables,
    }))
    .map_err(|err| format!("cannot build the request body: {err}"))
}

/// Adds `Content-Type: application/json` unless the user already set one.
pub fn ensure_content_type(headers: &mut Vec<(String, String)>) {
    let has_content_type = headers
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("content-type"));
    if !has_content_type {
        headers.push(("Content-Type".to_string(), "application/json".to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_wraps_query_and_variables() {
        let body = body("query { a }", r#"{"id": 3}"#).expect("build");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(value["query"], "query { a }");
        assert_eq!(value["variables"]["id"], 3);
    }

    #[test]
    fn empty_variables_become_an_empty_object() {
        let body = body("query { a }", "   ").expect("build");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(value["variables"], serde_json::json!({}));
    }

    #[test]
    fn non_object_variables_are_rejected() {
        assert!(body("query { a }", "[1,2]").is_err());
        assert!(body("query { a }", "{oops").is_err());
    }

    #[test]
    fn content_type_is_added_once() {
        let mut headers = Vec::new();
        ensure_content_type(&mut headers);
        ensure_content_type(&mut headers);
        assert_eq!(headers.len(), 1);
        assert!(headers[0].0.eq_ignore_ascii_case("content-type"));

        let mut custom = vec![("content-type".to_string(), "application/graphql".to_string())];
        ensure_content_type(&mut custom);
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].1, "application/graphql");
    }
}
