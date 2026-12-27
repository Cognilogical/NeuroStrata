use super::*;
use crate::store::ladybug::tests::common::{
    retired_test_payload, retired_test_store, PROBE_SOURCE,
};
use crate::store::ladybug::tests::files::support::fallback_corpus;
use serde_json::json;

/// A fallback hit with no edge at all is still a hit.
///
/// The fan-out is read with a join, and a join drops the rows that have
/// no match. The hit must come from the declaration alone, with a count
/// of zero -- not vanish.
#[tokio::test]
async fn a_fallback_hit_with_no_fan_out_is_still_a_hit() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "lonely-fallback",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "governs": ["src/a.rs"], "valid_from": 1_700_000_000 }),
            ),
        )
        .await
        .unwrap();

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    assert_eq!(hits.len(), 1, "the declaration alone is a hit");
    assert_eq!(hits[0].id, "lonely-fallback");
    assert_eq!(hits[0].match_kind, GraphMatchKind::MetadataFallback);
    assert_eq!(hits[0].linked_files, 0, "no edge means no linked file");
}

/// A memory that cites a file (refs, locations or its own location) but
/// has no governs link to it is still found for that file, below a
/// governs declaration and with its own match kind. Naming the file only
/// in the text is not a citation.
#[tokio::test]
async fn memories_that_cite_the_file_without_a_link_are_found_below_governs() {
    let store = retired_test_store().await;
    let rule = |metadata| retired_test_payload("rule", "agent", metadata);
    let mut rows = vec![
        (
            "governs-it",
            retired_test_payload("fact", "agent", json!({ "governs": ["src/a.rs"] })),
        ),
        (
            "refs-it",
            rule(json!({ "refs": [{ "file": "src/a.rs", "lines": "3-9" }] })),
        ),
        (
            "locations-it",
            rule(json!({ "locations": [{ "path": "./src/a.rs" }] })),
        ),
        ("located-at-it", rule(json!({}))),
        (
            "refs-another-a",
            rule(json!({ "refs": [{ "file": "lib/src/a.rs" }] })),
        ),
        ("only-names-it", rule(json!({}))),
        (
            "governs-and-cites-it",
            rule(json!({ "governs": ["src/a.rs"], "refs": [{ "file": "src/a.rs" }] })),
        ),
        (
            "governs-other-cites-it",
            rule(json!({ "governs": ["src/b.rs"], "refs": [{ "file": "src/a.rs" }] })),
        ),
        (
            "retired-refs-it",
            rule(json!({ "valid_to": 1, "refs": [{ "file": "src/a.rs" }] })),
        ),
        (
            "archived-refs-it",
            rule(json!({ "archived": true, "refs": [{ "file": "src/a.rs" }] })),
        ),
        (
            "registry-refs-it",
            retired_test_payload(
                "fact",
                "agent",
                json!({ "domain_registry": { "domains": [] }, "refs": [{ "file": "src/a.rs" }] }),
            ),
        ),
    ];
    rows[3].1.location = "src/a.rs".to_string();
    rows[5].1.content = "Never block in src/a.rs while holding the lock.".to_string();
    for (id, payload) in rows {
        store
            .upsert("probe", id, vec![0.0; 4], payload)
            .await
            .unwrap();
    }

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string(), "fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    let found: Vec<(&str, GraphMatchKind)> =
        hits.iter().map(|h| (h.id.as_str(), h.match_kind)).collect();
    assert_eq!(
        found,
        vec![
            // Its governs declaration formed an edge: linked, so reported once as linked.
            ("governs-and-cites-it", GraphMatchKind::ExactFile),
            ("governs-it", GraphMatchKind::MetadataFallback),
            ("governs-other-cites-it", GraphMatchKind::CitesFile),
            ("located-at-it", GraphMatchKind::CitesFile),
            ("locations-it", GraphMatchKind::CitesFile),
            ("refs-it", GraphMatchKind::CitesFile),
        ],
        "every hit: {hits:#?}"
    );
    assert_eq!(hits[2].explanation, "cites src/a.rs");
    assert_eq!(hits[4].explanation, "cites ./src/a.rs");
    assert!(
        hits.iter().all(|h| !h.content.is_empty()),
        "cited memories arrive whole"
    );
}

/// A rule naming its file as `ns::path` (or a legacy generation-pinned
/// `ns::G::path`) is found from the bare path, whatever generation or
/// worktree is published now.
#[tokio::test]
async fn a_fallback_hit_matches_a_namespace_qualified_declaration() {
    let store = retired_test_store().await;
    for (id, target) in [
        ("plain-ns", "probe::src/a.rs"),
        ("pinned", "probe::3::src/a.rs"),
    ] {
        store
            .upsert(
                "probe",
                id,
                vec![0.0; 4],
                retired_test_payload(
                    "fact",
                    "agent",
                    json!({ "governs": [target], "valid_from": 1_700_000_000 }),
                ),
            )
            .await
            .unwrap();
    }

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: false,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    let mut ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["pinned", "plain-ns"], "{hits:?}");
}

/// An exact-target row names other rows by id: neither its
/// `probe::3::src/a.rs` nor a bare `src/a.rs` is read as the file
/// `src/a.rs`.
#[tokio::test]
async fn a_fallback_never_reads_an_exact_target_as_a_file_path() {
    let store = retired_test_store().await;
    for (id, exact, target) in [
        ("ordinary", false, "probe::3::src/a.rs"),
        ("exact", true, "probe::3::src/a.rs"),
        ("ordinary-bare", false, "src/a.rs"),
        ("exact-bare", true, "src/a.rs"),
    ] {
        // Exact rows are vault-owned: only the trusted importer may
        // mint their stamps (the store boundary strips caller stamps).
        let mut payload = retired_test_payload(
            "fact",
            "agent",
            json!({
                "governs": [target],
                "exact_edge_targets": exact,
                "vault_source": exact,
                "valid_from": 1_700_000_000,
                "_ns_trusted_vault_import": exact,
            }),
        );
        if exact {
            payload.agent_name = Some(VAULT_IMPORTER_AGENT.to_string());
        }
        store
            .upsert("probe", id, vec![0.0; 4], payload)
            .await
            .unwrap();
    }

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: false,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    let mut ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["ordinary", "ordinary-bare"], "{hits:?}");
}

/// With no edge to lean on, the fallback reads a pin to the caller's own
/// generation or to a retired one as the bare path, and keeps a pin to
/// another worktree's published generation with that worktree.
#[tokio::test]
async fn a_fallback_pin_reaches_its_own_worktree_and_no_other() {
    let store = retired_test_store().await;
    for (id, target) in [
        ("pin-a", "probe::1::src/a.rs"),
        ("pin-b", "probe::2::src/a.rs"),
        ("pin-retired", "probe::7::src/a.rs"),
    ] {
        store
            .upsert(
                "probe",
                id,
                vec![0.0; 4],
                retired_test_payload(
                    "fact",
                    "agent",
                    json!({ "governs": [target], "valid_from": 1_700_000_000 }),
                ),
            )
            .await
            .unwrap();
    }
    store.publish_generation("probe", "key-a", 1).await.unwrap();
    store.publish_generation("probe", "key-b", 2).await.unwrap();

    for (source, expected) in [
        ("key-a", ["pin-a", "pin-retired"]),
        ("key-b", ["pin-b", "pin-retired"]),
    ] {
        let hits = store
            .memories_for_file(crate::traits::MemoriesForFileRequest {
                namespace: "probe",
                source: Some(source),
                path: "src/a.rs",
                symbol: None,
                include_ancestors: false,
                memory_types: &["fact".to_string()],
                exclude_ids: &[],
                limit: 20,
            })
            .await
            .expect("graph read succeeds");
        let mut ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, expected, "caller {source}: {hits:?}");
    }
}

/// The fallback's counts are the oracle's counts.
///
/// The fallback's fan-out is read in one query now, but the count it
/// produces must be exactly the count the batched oracle produces.
#[tokio::test]
async fn the_fallback_census_counts_exactly_like_the_batched_oracle() {
    let store = retired_test_store().await;
    // A file node the fallback hits can reach. It is not the queried
    // path, so the hit stays a fallback hit.
    let mut payload = retired_test_payload("file", "auto-ingestor", json!({}));
    payload.location = "src/other.rs".to_string();
    store
        .upsert("probe", "probe::src/other.rs", vec![0.0; 4], payload)
        .await
        .unwrap();
    fallback_corpus(&store, 3).await;
    // One fallback hit reaches the file.
    store
            .with_conn(|conn| {
                conn.query(
                    "MATCH (a:Memory {id: 'fallback-0000'}), (b:Memory {id: 'probe::src/other.rs'}) MERGE (a)-[r:RELATES_TO]->(b) ON CREATE SET r.source = 'probe', r.valid_from = 0, r.valid_to = 0, r.generation = 0, r.extractor = 'test', r.confidence = 1.0, r.evidence_id = 'fallback-0000', r.origin = 'local'",
                )?;
                Ok(())
            })
            .await
            .expect("seed the relates-to edge");

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    assert_eq!(hits.len(), 3, "the three fallback hits are found");

    let mut oracle_hits = hits.clone();
    let oracle_hits = store
        .with_conn(move |conn| {
            set_linked_files(conn, &mut oracle_hits)?;
            Ok(oracle_hits)
        })
        .await
        .expect("the oracle census succeeds");

    let folded: Vec<(String, usize)> = hits
        .iter()
        .map(|h| (h.id.clone(), h.linked_files))
        .collect();
    let oracle: Vec<(String, usize)> = oracle_hits
        .iter()
        .map(|h| (h.id.clone(), h.linked_files))
        .collect();
    assert_eq!(
        folded, oracle,
        "the fallback fold and the oracle count the same files"
    );
    let by_id: std::collections::HashMap<&str, usize> = hits
        .iter()
        .map(|h| (h.id.as_str(), h.linked_files))
        .collect();
    assert_eq!(
        by_id.get("fallback-0000"),
        Some(&1),
        "the related file is counted"
    );
    assert_eq!(
        by_id.get("fallback-0001"),
        Some(&0),
        "the hit with no edge counts nothing"
    );
}

/// A generation-scoped declaration is a fallback hit only while its
/// generation is the active one.
///
/// A superseded tree must not contribute a declaration to the read, the
/// same way the edge path already refuses a superseded node.
#[tokio::test]
async fn a_generation_scoped_declaration_is_a_fallback_hit_only_while_its_generation_is_active() {
    let store = retired_test_store().await;
    let id = crate::parser::ingest::generation_scoped_id("probe", 7, "src/a.rs");
    store
        .upsert(
            "probe",
            &id,
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "governs": ["src/a.rs"], "valid_from": 1_700_000_000 }),
            ),
        )
        .await
        .unwrap();

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    assert!(
        hits.is_empty(),
        "a superseded generation declares nothing: {:?}",
        hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>()
    );

    store
        .publish_generation("probe", PROBE_SOURCE, 7)
        .await
        .unwrap();
    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    assert_eq!(
        hits.len(),
        1,
        "the active generation's declaration is a hit"
    );
    assert_eq!(hits[0].id, id);
}
