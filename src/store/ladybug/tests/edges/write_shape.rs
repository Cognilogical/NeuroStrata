use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::store::ladybug::tests::edges::{
    fact_with_attempt, fact_with_topology, well_formed_attempt, well_formed_topology,
};
use serde_json::json;

#[test]
fn a_well_formed_topology_writes_without_a_warning() {
    let mut topology = well_formed_topology();
    // An extra key is not a defect: the declared shape ignores them.
    topology["extra_key"] = json!("ignored");
    let (specs, warnings) = parse_edge_specs(&fact_with_topology(topology));
    assert!(specs.is_empty(), "the check never touches the edge specs");
    assert!(
        !warnings.iter().any(|w| w.field == "metadata.topology"),
        "a well-formed topology raises no warning: {warnings:?}"
    );
    assert!(
        warnings.is_empty(),
        "the payload carries nothing else that could warn: {warnings:?}"
    );
}

#[test]
fn a_malformed_topology_warns_and_the_fact_is_still_written() {
    // A required key is missing.
    let mut missing = well_formed_topology();
    missing.as_object_mut().unwrap().remove("channel");
    let (specs, warnings) = parse_edge_specs(&fact_with_topology(missing));
    assert!(specs.is_empty(), "the check never touches the edge specs");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].field, "metadata.topology");
    assert_eq!(
        warnings[0].why,
        "metadata.topology is missing the required key \"channel\""
    );
    assert_eq!(
        warnings[0].skipped,
        "the topology shape check; the fact is still written"
    );

    // The topology is not an object at all: a string, an array, a null.
    for topology in [json!("not-an-object"), json!(["component"]), Value::Null] {
        let (_, warnings) = parse_edge_specs(&fact_with_topology(topology));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].field, "metadata.topology");
        assert_eq!(warnings[0].why, "metadata.topology must be an object");
    }

    // A present key that is not a string.
    let mut not_a_string = well_formed_topology();
    not_a_string["channel"] = json!(42);
    let (_, warnings) = parse_edge_specs(&fact_with_topology(not_a_string));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].field, "metadata.topology");
    assert_eq!(
        warnings[0].why,
        "metadata.topology key \"channel\" must be a string"
    );
}

#[test]
fn a_topology_on_a_memory_that_is_not_a_fact_is_not_checked() {
    let p = MemoryPayload {
        memory_type: "rule".into(),
        ..fact_with_topology(json!("not-an-object"))
    };
    let (_, warnings) = parse_edge_specs(&p);
    assert!(
        warnings.is_empty(),
        "the field is declared on a fact alone, and an undeclared metadata key is accepted unchanged: {warnings:?}"
    );
}

/// The check's key list and the vocabulary's own list must be the same
/// list. A vocabulary bump that added a key would otherwise leave the
/// store enforcing a stale shape, silently.
#[test]
fn the_topology_keys_match_the_vocabulary() {
    let v = crate::traits::memory_vocabulary();
    let summary = v["tool_summaries"]["memory_type"]
        .as_str()
        .expect("the memory_type summary is a string");
    let listed = summary
        .split_once("metadata.topology (")
        .expect("the summary lists the topology keys")
        .1
        .split_once(')')
        .expect("the listed keys are parenthesised")
        .0;
    let vocabulary_keys: Vec<&str> = listed.split(", ").collect();
    assert_eq!(
        vocabulary_keys,
        TOPOLOGY_KEYS.to_vec(),
        "the check enforces the vocabulary's own key list"
    );

    let definition = v["memory_types"]["fact"]["fields"]["topology"]["definition"]
        .as_str()
        .expect("the topology field carries a definition");
    for key in TOPOLOGY_KEYS {
        assert!(
            definition.contains(key),
            "the topology definition names {}",
            key
        );
    }
}

#[tokio::test]
async fn a_fact_with_a_malformed_topology_is_still_written() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "probe::fact",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "topology": { "component": "api-gateway" } }),
            ),
        )
        .await
        .expect("a malformed topology is a warning, not a rejection");

    let stored = store
        .get("probe", "probe::fact")
        .await
        .unwrap()
        .expect("the fact is stored");
    assert_eq!(
        stored.1.metadata["topology"]["component"],
        json!("apigateway"),
        "the topology is stored exactly as it was given"
    );
}

#[test]
fn a_well_formed_attempt_writes_without_a_warning() {
    let (specs, warnings) = parse_edge_specs(&fact_with_attempt(well_formed_attempt()));
    assert!(specs.is_empty(), "the check never touches the edge specs");
    assert!(
        !warnings.iter().any(|w| w.field == "metadata.attempt"),
        "a well-formed attempt raises no warning: {warnings:?}"
    );
    assert!(
        warnings.is_empty(),
        "the payload carries nothing else that could warn: {warnings:?}"
    );
}

#[test]
fn a_malformed_attempt_warns_at_parse_edge_specs_level() {
    // missing key
    let mut missing = well_formed_attempt();
    missing.as_object_mut().unwrap().remove("context");
    let (specs, warnings) = parse_edge_specs(&fact_with_attempt(missing));
    assert!(specs.is_empty(), "the check never touches the edge specs");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].field, "metadata.attempt");
    assert_eq!(
        warnings[0].why,
        "metadata.attempt is missing the required key \"context\""
    );
    assert_eq!(
        warnings[0].skipped,
        "the attempt shape check; the fact is still written"
    );

    // not an object
    for attempt in [json!("not-an-object"), json!(["approach"]), Value::Null] {
        let (_, warnings) = parse_edge_specs(&fact_with_attempt(attempt));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].field, "metadata.attempt");
        assert_eq!(warnings[0].why, "metadata.attempt must be an object");
    }

    // non-string key
    let mut not_a_string = well_formed_attempt();
    not_a_string["approach"] = json!(42);
    let (_, warnings) = parse_edge_specs(&fact_with_attempt(not_a_string));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].field, "metadata.attempt");
    assert_eq!(
        warnings[0].why,
        "metadata.attempt key \"approach\" must be a string"
    );

    // empty string
    let mut empty = well_formed_attempt();
    empty["approach"] = json!("   ");
    let (_, warnings) = parse_edge_specs(&fact_with_attempt(empty));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].field, "metadata.attempt");
    assert_eq!(
        warnings[0].why,
        "metadata.attempt key \"approach\" must be a non-empty string"
    );
}

#[test]
fn an_attempt_on_a_memory_that_is_not_a_fact_is_not_checked() {
    let p = MemoryPayload {
        memory_type: "rule".into(),
        ..fact_with_attempt(json!("not-an-object"))
    };
    let (_, warnings) = parse_edge_specs(&p);
    assert!(
        warnings.is_empty(),
        "the field is declared on a fact alone: {warnings:?}"
    );
}

#[tokio::test]
async fn a_malformed_attempt_warns_and_the_write_still_succeeds() {
    let store = retired_test_store().await;
    store
            .upsert(
                "probe",
                "probe::fact",
                vec![0.0; 4],
                retired_test_payload(
                    "fact",
                    "agent",
                    json!({ "attempt": { "approach": "retry", "outcome": "failed", "failure_mode": "timeout" } }),
                ),
            )
            .await
            .expect("a malformed attempt is a warning, not a rejection");

    let stored = store
        .get("probe", "probe::fact")
        .await
        .unwrap()
        .expect("the fact is stored");
    assert_eq!(
        stored.1.metadata["attempt"]["approach"],
        json!("retry"),
        "the attempt is stored exactly as it was given"
    );
}

/// The acceptance sweep (AC 5): a fact with a well-formed access topology
/// round-trips, reaches the file it governs through the one-hop expansion,
/// and carries that `GOVERNS` edge into the exported graph.
///
/// The file node is written FIRST, so the edge resolves on the fact's
/// write, and it is written as a `file` -- a structural type, excluded
/// from the base candidate query. That is the point: the governed file is
/// reachable ONLY through the expansion, never as a direct match, which is
/// why the recall filters to direct matches and never recalls a governed
/// AST node in place of the fact.
#[tokio::test]
async fn a_topology_fact_reaches_its_governed_file_and_exports() {
    let store = retired_test_store().await;

    let topology = json!({
        "component": "apigateway",
        "target_system": "ledgerservice",
        "channel": "mTLS",
        "credential_boundary": "eu-west-1 VPC",
        "reason": "the ledger accepts traffic only from inside the VPC",
    });

    // The structural file node, written before the fact so the GOVERNS
    // edge has a target to resolve against.
    store
        .upsert(
            "probe",
            "ledger-file",
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .expect("the file node is written");

    store
        .upsert(
            "probe",
            "topology-fact",
            vec![1.1, 0.0, 0.0, 0.0],
            retired_test_payload(
                "fact",
                "agent",
                json!({
                    "governs": ["ledger-file"],
                    "topology": topology,
                }),
            ),
        )
        .await
        .expect("the fact is written");

    // (1) The topology round-trips unchanged through a search for it.
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .expect("the search runs");
    let fact = results
        .iter()
        .find(|r| r.id == "topology-fact")
        .unwrap_or_else(|| {
            panic!(
                "the fact is in the results: {:?}",
                results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
            )
        });
    assert_eq!(
        fact.payload.metadata["topology"], topology,
        "the access topology round-trips unchanged"
    );

    // (2) The fact reaches the file node through the GOVERNS edge, and the
    //     expansion row carries OneHop evidence.
    let file = results
        .iter()
        .find(|r| r.id == "ledger-file")
        .unwrap_or_else(|| {
            panic!(
                "the governed file is reached through the expansion: {:?}",
                results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
            )
        });
    let evidence = file
        .evidence
        .as_ref()
        .expect("the expansion row carries evidence");
    assert!(
        evidence
            .iter()
            .any(|e| e.kind == crate::traits::EvidenceKind::OneHop),
        "the governed file is reached in one hop: {:?}",
        evidence
            .iter()
            .map(|e| format!("{:?}", e.kind))
            .collect::<Vec<_>>()
    );
    assert!(
        evidence.iter().any(|e| e.path.iter().any(|edge| {
            edge.relation == "GOVERNS"
                && ((edge.source == "topology-fact" && edge.target == "ledger-file")
                    || (edge.source == "ledger-file" && edge.target == "topology-fact"))
        })),
        "the one-hop path names the GOVERNS edge between the fact and the file: {:?}",
        evidence
    );

    // (3) The file node is a structural type: it is NOT a base candidate,
    //     so it carries no DirectMatch and is reachable only through the
    //     expansion -- which is why the recall keeps the fact and drops
    //     the governed node.
    assert!(
        STRUCTURAL_MEMORY_TYPES.contains(&"file"),
        "a file node is a structural type: {:?}",
        STRUCTURAL_MEMORY_TYPES
    );
    assert!(
        !crate::traits::is_direct_match(&file.evidence),
        "the structural file is not a direct match: {:?}",
        file.evidence
    );
    assert!(
        crate::traits::is_direct_match(&fact.evidence),
        "the fact itself is the direct match: {:?}",
        fact.evidence
    );

    // (4) The export carries the fact node AND the GOVERNS link to the file.
    let graph = store
        .export_graph(false, false, &std::collections::HashMap::new(), None)
        .await
        .expect("the graph exports");
    let nodes = graph["nodes"].as_array().expect("the export carries nodes");
    let fact_node = nodes
        .iter()
        .find(|n| n["id"] == "topology-fact")
        .expect("the fact node is in the export");
    assert_eq!(
        fact_node["metadata"]["topology"], topology,
        "the export carries the topology with the fact"
    );
    let links = graph["links"].as_array().expect("the export carries links");
    assert!(
        links.iter().any(|l| {
            l["source"] == "topology-fact" && l["target"] == "ledger-file" && l["type"] == "GOVERNS"
        }),
        "the GOVERNS link to the file is in the export: {:?}",
        links
    );
}
