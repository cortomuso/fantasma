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
