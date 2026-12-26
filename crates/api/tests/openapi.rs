use std::collections::BTreeSet;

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
    let spec = serde_json::to_value(fantasma_api::openapi()).expect("spec");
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
