//! Parity verifier: parse the shipped catalog snapshot
//! (`catalog/models.bundled.json`, the file the package ships beside the
//! executable) against the strict schema and transport pinning.

use pa_models::pinning::{parse_provider_model_catalog, PinnedTemplates};
use pa_models::schema::{parse_model_catalog, InvalidEntries};
use pa_models::transports;
use pa_test_scratch as _; // a private TMPDIR for this test binary, deleted on exit
use serde_json::Value;

const SNAPSHOT: &str = include_str!("../../../catalog/models.bundled.json");

fn fixture() -> Value {
    serde_json::from_str(SNAPSHOT).expect("snapshot parses")
}

#[pa_test_scratch::pa_test]
#[test]
fn parses_the_real_payload_with_zero_failures() {
    let parsed =
        parse_model_catalog(&fixture(), InvalidEntries::Reject).expect("real payload parses");
    assert_eq!(parsed.models.len(), 1208, "the full catalog aggregate");
    // No entry ever carries headers from catalog data.
    assert!(parsed.models.iter().all(|model| model.headers.is_none()));
}

#[pa_test_scratch::pa_test]
#[test]
fn every_real_entry_survives_transport_pinning() {
    let pinned = parse_provider_model_catalog(&fixture(), &PinnedTemplates::from_compiled())
        .expect("pinned");
    assert_eq!(
        pinned.len(),
        1208,
        "every shipped entry rides a compiled transport"
    );
    let headers = pinned
        .iter()
        .filter(|model| model.headers.is_some())
        .count();
    assert!(headers > 0, "template headers are applied at parse time");
}

#[pa_test_scratch::pa_test]
#[test]
fn passes_the_packer_gates() {
    // The build lane's gate: >= 42 distinct (provider, api, baseUrl) tuples.
    let parsed = parse_model_catalog(&fixture(), InvalidEntries::Reject).unwrap();
    let tuples: std::collections::HashSet<(&str, &str, &str)> = parsed
        .models
        .iter()
        .map(|m| (m.provider.as_str(), m.api.as_str(), m.base_url.as_str()))
        .collect();
    assert!(tuples.len() >= 42, "packer gate: >=42 transport tuples");
    let compiled: std::collections::HashSet<(String, String, String)> =
        transports::compiled_models()
            .iter()
            .map(|m| (m.provider.clone(), m.api.clone(), m.base_url.clone()))
            .collect();
    assert!(
        parsed.models.iter().all(|m| compiled.contains(&(
            m.provider.clone(),
            m.api.clone(),
            m.base_url.clone()
        ))),
        "snapshot is compiled-transport-shaped"
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn skip_invalid_keeps_the_real_payload_whole() {
    let parsed = parse_model_catalog(&fixture(), InvalidEntries::SkipInvalid).expect("skip mode");
    assert_eq!(parsed.models.len(), 1208, "no real entry is skipped");
}
