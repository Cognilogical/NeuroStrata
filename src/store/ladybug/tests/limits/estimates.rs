use super::*;
use crate::store::ladybug::tests::common::{capped_test_store, retired_test_payload};
use serde_json::json;

/// #414 Fix 2D: the estimate is a refusal guarantee, so every field the
/// row persists (including the id/namespace columns and the edge strings)
/// has to count. Under-counting lets a write through the cap check and
/// only then past the cap.
#[test]
fn estimates_count_every_persisted_field_and_edge() {
    use crate::rdf::action::{EdgeDelta, EdgeMutationOp, StagedMemoryWrite};

    let payload = retired_test_payload("fact", "agent", json!({}));
    let base = estimate_memory_write_bytes(4, "id", "ns", &payload);
    let mut wide = payload.clone();
    wide.user_id = "u".repeat(1000);
    wide.agent_name = Some("a".repeat(1000));
    wide.memory_type = "m".repeat(1000);
    let wide_estimate = estimate_memory_write_bytes(4, &"i".repeat(1000), &"n".repeat(1000), &wide);
    assert!(
        wide_estimate >= base + 4900,
        "id, namespace, user_id, agent_name, and memory_type must count: {base} -> {wide_estimate}"
    );

    let write = StagedMemoryWrite {
        id: "edge-owner".to_string(),
        vector: vec![0.0; 4],
        payload,
    };
    let without_edges = estimate_action_write_bytes(std::slice::from_ref(&write), &[], "ns");
    let edge = EdgeDelta {
        source: "s".repeat(1000),
        relation: "r".repeat(1000),
        target: "t".repeat(1000),
        existed_before: false,
        op: EdgeMutationOp::EnsurePresent,
    };
    let with_edge = estimate_action_write_bytes(std::slice::from_ref(&write), &[edge], "ns");
    assert!(
        with_edge >= without_edges + 3000,
        "edge source, relation, and target must count: {without_edges} -> {with_edge}"
    );
}

/// PR #453 re-review: namespace bytes are persisted on every emitted
/// edge, so a long namespace has to raise the estimate once per edge.
#[test]
fn long_namespaces_raise_the_estimate_for_every_declared_edge() {
    use crate::rdf::action::StagedMemoryWrite;

    let short_ns = "n";
    let long_ns = "n".repeat(1024);
    let metadata = json!({"related_to": ["probe::a", "probe::b", "probe::c"]});
    let upsert_short = estimate_upsert_write_bytes(
        4,
        "id",
        short_ns,
        &retired_test_payload("fact", "agent", metadata.clone()),
        4,
        &[],
    );
    let upsert_long = estimate_upsert_write_bytes(
        4,
        "id",
        &long_ns,
        &retired_test_payload("fact", "agent", metadata),
        4,
        &[],
    );
    assert!(
        upsert_long >= upsert_short + 3 * (long_ns.len() - short_ns.len()) as u64,
        "each declared edge must pay for the stored namespace: {upsert_short} -> {upsert_long}"
    );

    let write = StagedMemoryWrite {
        id: "action-row".to_string(),
        vector: vec![0.0; 4],
        payload: retired_test_payload(
            "fact",
            "agent",
            json!({"related_to": ["probe::a", "probe::b", "probe::c"]}),
        ),
    };
    let action_short = estimate_action_write_bytes(std::slice::from_ref(&write), &[], short_ns);
    let action_long = estimate_action_write_bytes(std::slice::from_ref(&write), &[], &long_ns);
    assert!(
        action_long >= action_short + 3 * (long_ns.len() - short_ns.len()) as u64,
        "each action edge must pay for the stored namespace: {action_short} -> {action_long}"
    );
}

/// PR #453 follow-up: relink/rebind admission pays for every replayed
/// edge, not just the declarer row.
#[test]
fn an_edge_batch_estimate_counts_every_target_and_the_metadata_rewrite() {
    let targets = ["probe::a.rs".to_string(), "probe::b.rs".to_string()];
    let two =
        estimate_edge_targets_bytes("GOVERNS", "probe::rule", targets.iter().map(String::as_str));
    let one = estimate_edge_targets_bytes(
        "GOVERNS",
        "probe::rule",
        targets[..1].iter().map(String::as_str),
    );
    assert!(
        two > one,
        "two targets must cost more than one: {one} -> {two}"
    );
    assert!(
        two >= 2 * (ROW_OVERHEAD_BYTES + EDGE_ROW_OVERHEAD_BYTES),
        "each edge carries a full row allowance: {two}"
    );
}

/// PR #453 re-review: a bulk delete detaches every edge attached to the
/// removed rows, so the estimate must scale with both counts.
#[test]
fn bulk_delete_estimate_counts_rows_and_attached_edges() {
    let one = estimate_bulk_delete_bytes(&["probe"], 1, 0);
    let many = estimate_bulk_delete_bytes(&["probe"], 40, 0);
    let with_edges = estimate_bulk_delete_bytes(&["probe"], 40, 60);
    assert!(
        many > one,
        "each removed row must be paid for: {one} -> {many}"
    );
    assert!(
        with_edges > many,
        "attached edges must be paid for: {many} -> {with_edges}"
    );
}

/// PR #453 re-review: counters rewrite the full metadata column, so the
/// admission estimate measures it instead of assuming an empty value.
#[tokio::test]
async fn a_rewrite_estimate_includes_the_existing_metadata_column() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("metadata-rewrite.db");
    let store = capped_test_store(&path, 0).await;
    let note = "x".repeat(4096);
    store
        .upsert(
            "probe",
            "meta-row",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({ "note": note })),
        )
        .await
        .expect("seed write");
    let measured = store
        .metadata_len_for_estimate("probe", "meta-row")
        .await
        .expect("metadata is readable");
    assert!(
        measured >= note.len() as u64,
        "the full metadata column must be counted: {measured}"
    );
    assert_eq!(
        store
            .metadata_len_for_estimate("probe", "missing")
            .await
            .expect("a missing row is not a read failure"),
        0
    );
}

/// PR #453 re-review: fixed row allowances alone must not make the edge
/// estimate pass; the variable strings themselves have to be counted.
#[test]
fn an_edge_estimate_tracks_variable_string_lengths() {
    let short = estimate_edge_targets_bytes("GOVERNS", "a", ["b"].into_iter());
    let source = "a".repeat(200);
    let target = "b".repeat(200);
    let long = estimate_edge_targets_bytes("GOVERNS", &source, [target.as_str()].into_iter());
    assert!(
        long >= short + 390,
        "variable source and target bytes must be counted: {short} -> {long}"
    );
}

/// PR #453 re-review: the upsert estimate must pay for the mention edges
/// it creates and for the `edge_sources` strings it repeats on the row.
#[test]
fn upsert_estimate_counts_mentions_and_long_edge_provenance() {
    let plain = retired_test_payload("rule", "agent", json!({}));
    let base = estimate_upsert_write_bytes(4, "rule-id", "probe", &plain, 4, &[]);
    let mentions = vec![
        "probe::one".to_string(),
        format!("probe::{}", "m".repeat(200)),
    ];
    let with_mentions = estimate_upsert_write_bytes(4, "rule-id", "probe", &plain, 4, &mentions);
    assert!(
        with_mentions >= base + 1000,
        "two mention edges must be counted: {base} -> {with_mentions}"
    );
    // Each mention must pay for itself: a single edge's page allowance
    // alone clears the +1000 threshold above, so pin the incremental
    // cost of the second mention as well as the first.
    let one_mention = estimate_upsert_write_bytes(4, "rule-id", "probe", &plain, 4, &mentions[..1]);
    let per_edge_floor = ROW_OVERHEAD_BYTES + EDGE_ROW_OVERHEAD_BYTES;
    assert!(
        one_mention >= base + per_edge_floor,
        "the first mention edge must be counted in full: {base} -> {one_mention}"
    );
    assert!(
        with_mentions >= one_mention + per_edge_floor,
        "the second mention edge must be counted in full: {one_mention} -> {with_mentions}"
    );

    let short = retired_test_payload("rule", "agent", json!({"related_to": ["probe::x"]}));
    let long = retired_test_payload(
        "rule",
        "agent",
        json!({"related_to": [format!("probe::{}", "t".repeat(200))]}),
    );
    let short_bytes = estimate_upsert_write_bytes(4, "rule-id", "probe", &short, 4, &[]);
    let long_bytes = estimate_upsert_write_bytes(4, "rule-id", "probe", &long, 4, &[]);
    let short_target = "probe::x";
    let long_target = format!("probe::{}", "t".repeat(200));
    let short_prov = EdgeProvenanceSource::from_row(
        &short.metadata,
        &short.location,
        &short.location_lines,
        &short.content,
    );
    let (_, short_entry) = edge_provenance_entry(
        "rule-id",
        "RELATES_TO",
        0,
        short_target,
        short_target,
        "self_to_target",
        &short_prov,
    );
    let (_, long_entry) = edge_provenance_entry(
        "rule-id",
        "RELATES_TO",
        0,
        &long_target,
        &long_target,
        "self_to_target",
        &short_prov,
    );
    let prov_delta = serde_json::to_vec(&long_entry).unwrap().len() as u64
        - serde_json::to_vec(&short_entry).unwrap().len() as u64;
    let meta_delta = estimate_memory_write_bytes(4, "rule-id", "probe", &long)
        - estimate_memory_write_bytes(4, "rule-id", "probe", &short);
    assert!(
            long_bytes - short_bytes
                >= meta_delta + prov_delta + (long_target.len() - short_target.len()) as u64,
            "a long declared target must pay for provenance, not only metadata and target bytes: {short_bytes} -> {long_bytes}"
        );
}

/// PR #453 re-review: an action batch materializes payload-declared edges,
/// so their bytes belong in the estimate before admission.
#[test]
fn action_estimate_counts_payload_declared_edges_and_variable_strings() {
    use crate::rdf::action::StagedMemoryWrite;
    let plain = StagedMemoryWrite {
        id: "action-row".to_string(),
        vector: vec![0.0; 4],
        payload: retired_test_payload("fact", "agent", json!({})),
    };
    let short = StagedMemoryWrite {
        id: "action-row".to_string(),
        vector: vec![0.0; 4],
        payload: retired_test_payload("fact", "agent", json!({"related_to": ["probe::a"]})),
    };
    let long = StagedMemoryWrite {
        id: "action-row".to_string(),
        vector: vec![0.0; 4],
        payload: retired_test_payload(
            "fact",
            "agent",
            json!({"related_to": [format!("probe::{}", "t".repeat(200))]}),
        ),
    };
    let bare = estimate_action_write_bytes(std::slice::from_ref(&plain), &[], "probe");
    let declared = estimate_action_write_bytes(std::slice::from_ref(&short), &[], "probe");
    let long_bytes = estimate_action_write_bytes(std::slice::from_ref(&long), &[], "probe");
    assert!(
        declared > bare,
        "declared edges must count: {bare} -> {declared}"
    );
    assert!(
        long_bytes >= declared + 390,
        "declared edge strings must count: {declared} -> {long_bytes}"
    );
    // Isolate the materialized edge's own string costs: metadata and
    // provenance growth alone clear +390, so pin the target-string
    // delta on top of both, exactly as the upsert estimate test does.
    let short_target = "probe::a";
    let long_target = format!("probe::{}", "t".repeat(200));
    let short_prov = EdgeProvenanceSource::from_row(
        &short.payload.metadata,
        &short.payload.location,
        &short.payload.location_lines,
        &short.payload.content,
    );
    let (_, short_entry) = edge_provenance_entry(
        "action-row",
        "RELATES_TO",
        0,
        short_target,
        short_target,
        "self_to_target",
        &short_prov,
    );
    let (_, long_entry) = edge_provenance_entry(
        "action-row",
        "RELATES_TO",
        0,
        &long_target,
        &long_target,
        "self_to_target",
        &short_prov,
    );
    let prov_delta = serde_json::to_vec(&long_entry).unwrap().len() as u64
        - serde_json::to_vec(&short_entry).unwrap().len() as u64;
    let meta_delta = estimate_memory_write_bytes(4, "action-row", "probe", &long.payload)
        - estimate_memory_write_bytes(4, "action-row", "probe", &short.payload);
    assert!(
            long_bytes - declared
                >= meta_delta + prov_delta + (long_target.len() - short_target.len()) as u64,
            "a long declared target must pay its edge string costs, not only metadata and provenance: {declared} -> {long_bytes}"
        );
}

/// PR #453 re-review: relinked edges carry both endpoints, not just the
/// target; a long source id must raise the estimate.
#[test]
fn relink_estimate_counts_each_edge_source_id() {
    let short = estimate_edge_pairs_bytes("GOVERNS", [("s", "t")].into_iter());
    let source = "s".repeat(200);
    let long = estimate_edge_pairs_bytes("GOVERNS", [(source.as_str(), "t")].into_iter());
    assert!(
        long >= short + 190,
        "source id bytes must count: {short} -> {long}"
    );
}
