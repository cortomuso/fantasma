use std::collections::BTreeSet;

use serde_json::{Value, json};

#[test]
fn committed_spec_matches_the_code() {
    let generated = fantasma_api::openapi().to_pretty_json().expect("spec");
    let committed = include_str!("../../../api/openapi.json");
    assert_eq!(
        committed.trim_end(),
        generated,
        "api/openapi.json is stale: run `just openapi`"
    );
}

#[test]
fn committed_league_schema_matches_the_code() {
    let generated = serde_json::to_string_pretty(&fantasma_api::league_schema()).expect("schema");
    let committed = include_str!("../../../api/league-v1.schema.json");
    assert_eq!(
        committed.trim_end(),
        generated,
        "api/league-v1.schema.json is stale: run `just openapi`"
    );
}

#[test]
fn every_operation_has_a_name_of_its_own() {
    let spec = spec();
    let mut names = BTreeSet::new();
    for (path, item) in spec["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("path item") {
            let name = operation["operationId"].as_str().expect("operationId");
            assert!(
                names.insert(name.to_owned()),
                "{method} {path}: {name} is taken"
            );
        }
    }
}

fn spec() -> Value {
    serde_json::to_value(fantasma_api::openapi()).expect("spec")
}

/// Every object of the document under `at`, with where it is.
fn nodes<'a>(at: &str, value: &'a Value, found: &mut Vec<(String, &'a Value)>) {
    match value {
        Value::Object(fields) => {
            found.push((at.to_owned(), value));
            for (name, field) in fields {
                nodes(&format!("{at}/{name}"), field, found);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                nodes(&format!("{at}/{index}"), item, found);
            }
        }
        _ => {}
    }
}

fn referred<'a>(spec: &'a Value, schema: &Value) -> Option<&'a Value> {
    spec.pointer(schema["$ref"].as_str()?.strip_prefix('#')?)
}

#[test]
fn every_union_says_which_variant_a_value_is() {
    let spec = spec();
    let mut found = Vec::new();
    nodes("", &spec, &mut found);
    let mut unions = 0;
    for (at, schema) in found {
        assert!(schema.get("anyOf").is_none(), "{at} has no tag");
        for part in schema["allOf"].as_array().into_iter().flatten() {
            let part = referred(&spec, part).unwrap_or(part);
            assert!(part.get("oneOf").is_none(), "{at} hides a union");
        }
        let Some(variants) = schema["oneOf"].as_array() else {
            continue;
        };
        if variants.len() == 2 && variants.contains(&json!({ "type": "null" })) {
            continue;
        }
        unions += 1;
        let tag = schema["discriminator"]["propertyName"]
            .as_str()
            .unwrap_or_else(|| panic!("{at} has no discriminator"));
        let mapping = schema["discriminator"]["mapping"]
            .as_object()
            .unwrap_or_else(|| panic!("{at} has no mapping"));
        assert_eq!(mapping.len(), variants.len(), "{at}");
        for variant in variants {
            let shape = referred(&spec, variant)
                .unwrap_or_else(|| panic!("{at} has a variant without a name"));
            let value = shape["properties"][tag]["enum"][0]
                .as_str()
                .unwrap_or_else(|| panic!("{variant} has no {tag}"));
            assert_eq!(mapping[value], variant["$ref"], "{at}");
            let required = shape["required"].as_array().expect("required");
            assert!(required.contains(&json!(tag)), "{variant} may lack {tag}");
        }
    }
    assert!(unions > 0);
}

#[test]
fn every_change_has_its_number_and_time() {
    let spec = spec();
    let changes = spec["components"]["schemas"]["ChangeView"]["oneOf"]
        .as_array()
        .expect("changes");
    for change in changes {
        let shape = referred(&spec, change).expect("a named change");
        let required = shape["required"].as_array().expect("required");
        for field in ["seq", "at"] {
            assert!(required.contains(&json!(field)), "{change} lacks {field}");
            assert!(shape["properties"][field].is_object(), "{change}: {field}");
        }
    }
}

#[test]
fn every_security_scheme_an_operation_names_is_declared() {
    let spec = spec();
    let mut named = BTreeSet::new();
    for (path, item) in spec["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("path item") {
            for requirement in operation["security"].as_array().into_iter().flatten() {
                for name in requirement.as_object().expect("requirement").keys() {
                    let scheme = &spec["components"]["securitySchemes"][name];
                    assert_eq!(scheme["type"], "http", "{method} {path}: {name}");
                    assert_eq!(scheme["scheme"], "bearer", "{method} {path}: {name}");
                    named.insert(name.as_str());
                }
            }
        }
    }
    assert_eq!(
        named,
        BTreeSet::from(["bearer", "registration_access_token"])
    );
}

/// Clients drop the content of an object that says neither its fields nor that it may have any.
#[test]
fn every_object_has_a_shape() {
    let spec = spec();
    let mut found = Vec::new();
    nodes("", &spec, &mut found);
    for (at, schema) in found {
        let object = match &schema["type"] {
            Value::Array(types) => types.contains(&json!("object")),
            one => one == "object",
        };
        assert!(
            !object
                || schema.get("properties").is_some()
                || schema.get("additionalProperties").is_some(),
            "{at} has no shape"
        );
    }
}
