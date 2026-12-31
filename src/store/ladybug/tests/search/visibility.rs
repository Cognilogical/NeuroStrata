use super::*;
use crate::store::ladybug::tests::common::{
    filter_test_store, retired_test_payload, retired_test_store, search_with_filters,
    superseded_chain_store,
};
use serde_json::json;

#[test]
fn a_first_read_starts_the_count_at_one() {
    assert_eq!(
        bump_access_count("{}"),
        json!({"access_count": 1}).to_string()
    );
}

#[test]
fn counting_a_read_leaves_the_rest_of_the_blob_alone() {
    let before = json!({
        "domain": "database",
        "governs": ["src/daemon.rs"],
        "access_count": 4
    })
    .to_string();

    let after: Value = serde_json::from_str(&bump_access_count(&before)).unwrap();

    assert_eq!(after["access_count"], json!(5));
    assert_eq!(after["domain"], json!("database"));
    assert_eq!(after["governs"], json!(["src/daemon.rs"]));
}

#[test]
fn unusable_metadata_does_not_fail_a_read() {
    // Valid-empty metadata still starts the count at one.
    for empty in ["", "   ", "null"] {
        assert_eq!(
            bump_access_count(empty),
            json!({"access_count": 1}).to_string()
        );
    }
    // Damaged/non-object junk is preserved unchanged: a read must not erase
    // an access list or invent a public-looking blob.
    for junk in ["not json at all", "[1,2,3]", "\"x\"", "1", "true"] {
        assert_eq!(bump_access_count(junk), junk.to_string());
    }
}

#[test]
fn non_object_or_damaged_metadata_parses_fail_closed() {
    assert_eq!(super::parse_metadata_or_warn("", "m"), Value::Null);
    let null = super::parse_metadata_or_warn("null", "m");
    assert_eq!(null, Value::Null);
    assert!(!crate::rebac::is_damaged_metadata(&null));
    assert!(!crate::rebac::is_restricted(&null));
    assert!(crate::rebac::can_read_memory("bob", "owner", &null));
    assert!(crate::rebac::is_damaged_metadata(
        &super::parse_metadata_or_warn("not json", "m")
    ));
    for raw in ["[1,2,3]", "\"x\"", "1", "true"] {
        let v = super::parse_metadata_or_warn(raw, "m");
        assert!(crate::rebac::is_damaged_metadata(&v), "{raw} => {v}");
        assert!(crate::rebac::is_restricted(&v), "{raw} must be restricted");
        assert!(!crate::rebac::can_read_memory("bob", "owner", &v));
        assert!(crate::rebac::can_read_memory("admin", "owner", &v));
    }
}

#[tokio::test]
async fn null_metadata_round_trips_as_public_empty_metadata() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "null-meta",
            vec![1.0, 0.0, 0.0, 0.0],
            MemoryPayload {
                content: "row without metadata".to_string(),
                user_id: "owner".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: Value::Null,
            },
        )
        .await
        .unwrap();
    let (_, row) = store.get("probe", "null-meta").await.unwrap().unwrap();
    assert_eq!(row.metadata, Value::Null);
    assert!(!crate::rebac::is_damaged_metadata(&row.metadata));
    assert!(!crate::rebac::is_restricted(&row.metadata));
    assert!(crate::rebac::can_read_memory(
        "bob",
        &row.user_id,
        &row.metadata
    ));
}

#[tokio::test]
async fn the_graph_does_not_bring_back_a_retired_rule() {
    let store = retired_test_store().await;
    let file = "probe::src/a.rs";

    store
        .upsert(
            "probe",
            file,
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "symbol",
            vec![1.1, 0.0, 0.0, 0.0],
            retired_test_payload(
                "code_ast",
                "auto-ingestor",
                json!({ "contained_by": [file] }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "retired-rule",
            vec![0.0, 1.0, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({ "governs": [file], "valid_to": 1 })),
        )
        .await
        .unwrap();

    // The symbol matches; its file is governed by the retired rule, two hops
    // out -- exactly the path the governing expansion follows. The query
    // vector is not whole numbers: `1` and `0` would print as an integer
    // list, which array_distance refuses.
    let ids: Vec<String> = store
        .search("probe", vec![0.9, 0.1, 0.1, 0.1], 5, false, false)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();

    assert!(ids.contains(&"symbol".to_string()), "{:?}", ids);
    assert!(
        !ids.contains(&"retired-rule".to_string()),
        "a retired rule stays retired: {:?}",
        ids
    );
}

#[test]
fn a_superseded_memory_without_valid_to_is_retired() {
    let now = 1_000;
    assert!(is_retired_at(&json!({ "superseded_by": "newer" }), now));
    assert!(is_retired_at(
        &json!({ "superseded_by": "newer", "valid_to": null }),
        now
    ));
    assert!(is_retired_at(
        &json!({ "superseded_by": "newer", "valid_to": now - 10 }),
        now
    ));
    // A replacement pointer retires the row even before a later expiry.
    assert!(is_retired_at(
        &json!({ "superseded_by": "newer", "valid_to": now + 10 }),
        now
    ));
    // The lexical document keeps a real supersede time and never reads a
    // superseded row as live at or after the time it was built.
    let sup = |valid_to: Value| json!({ "superseded_by": "newer", "valid_to": valid_to });
    assert_eq!(
        effective_valid_to(&sup(json!(now - 10)), now),
        Some(now - 10)
    );
    assert_eq!(effective_valid_to(&sup(json!(now + 10)), now), Some(now));
    assert_eq!(effective_valid_to(&sup(Value::Null), now), Some(0));
    assert_eq!(
        effective_valid_to(&json!({ "valid_to": now + 10 }), now),
        Some(now + 10)
    );
    for live in [
        json!({}),
        json!({ "superseded_by": null }),
        json!({ "superseded_by": "" }),
        json!({ "superseded_by": "  " }),
        json!({ "valid_to": null }),
        json!({ "valid_to": now + 1 }),
    ] {
        assert!(!is_retired_at(&live, now), "{live} is live");
    }
    assert!(is_retired_at(&json!({ "valid_to": now }), now));
    // The store's policy for an unreadable expiry is unchanged: hidden.
    assert!(is_retired_at(&json!({ "valid_to": "soon" }), now));
    // Shape parity with the task gate (the gate delegates here): float
    // and RFC 3339 expiries parse to their epoch instead of reading as
    // 0, and explicit markers retire a row with no expiry at all.
    assert!(is_retired_at(&json!({ "valid_to": (now - 1) as f64 }), now));
    assert!(!is_retired_at(
        &json!({ "valid_to": (now + 10) as f64 }),
        now
    ));
    assert_eq!(
        effective_valid_to(&json!({ "valid_to": (now + 10) as f64 }), now),
        Some(now + 10)
    );
    assert!(!is_retired_at(
        &json!({ "valid_to": "2999-01-01T00:00:00Z" }),
        now
    ));
    assert!(is_retired_at(&json!({ "retired": true }), now));
    assert!(is_retired_at(&json!({ "retired": "true" }), now));
    assert!(is_retired_at(
        &json!({ "lifecycle_state": "superseded" }),
        now
    ));
    assert!(!is_retired_at(&json!({ "retired": false }), now));
    assert_eq!(
        effective_valid_to(&json!({ "retired": true, "valid_to": now + 10 }), now),
        Some(now)
    );
}

#[tokio::test]
async fn search_leaves_out_a_superseded_memory_without_valid_to() {
    let store = superseded_chain_store().await;
    let ids: Vec<String> = store
        .search("probe", vec![0.1, 0.2, 0.3, 0.4], 10, false, false)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .filter(|id| id.starts_with("rule-"))
        .collect();
    assert_eq!(ids, vec!["rule-c".to_string()]);
}

#[tokio::test]
async fn get_memory_still_reads_a_superseded_memory_by_id() {
    let store = superseded_chain_store().await;
    let (_, payload) = store
        .get("probe", "rule-a")
        .await
        .unwrap()
        .expect("a superseded row is still readable by id");
    assert_eq!(payload.metadata["superseded_by"], json!("rule-b"));
}

/// The in-house lexical engine and the WASM export judge retirement from
/// the lexical document alone, without the store's check on hydration.
#[tokio::test]
async fn lexical_search_and_wasm_export_leave_out_a_superseded_memory() {
    let store = superseded_chain_store().await;
    let rule_ids = |ids: Vec<String>| -> Vec<String> {
        let mut ids: Vec<String> = ids
            .into_iter()
            .filter(|id| id.starts_with("rule-"))
            .collect();
        ids.sort();
        ids
    };
    let lexical = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "rule",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .unwrap()
        .results;
    assert_eq!(
        rule_ids(lexical.into_iter().map(|r| r.id).collect()),
        vec!["rule-c".to_string()]
    );
    let (docs, _) = store.export_wasm_snapshot("probe", false).await.unwrap();
    assert_eq!(
        rule_ids(docs.into_iter().map(|d| d.id).collect()),
        vec!["rule-c".to_string()]
    );
    let (docs, _) = store.export_wasm_snapshot("probe", true).await.unwrap();
    assert_eq!(rule_ids(docs.into_iter().map(|d| d.id).collect()).len(), 3);
}

#[tokio::test]
async fn search_returns_active_results_when_retired_rows_fill_first_pages() {
    let store = retired_test_store().await;
    // Insert many retired rows with very close (identical) embeddings,
    // then one live row further away.
    for i in 0..20 {
        store
            .upsert(
                "probe",
                &format!("retired-{}", i),
                vec![0.1; 4],
                retired_test_payload("rule", "agent", json!({"valid_to": 1})),
            )
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "live-row",
            vec![0.9; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();

    let results = store
        .search("probe", vec![0.1; 4], 5, false, false)
        .await
        .unwrap();
    let ids: Vec<String> = results.into_iter().map(|r| r.id).collect();
    assert!(
        ids.contains(&"live-row".to_string()),
        "paging must find the live row: {:?}",
        ids
    );
    assert!(
        ids.iter().all(|id| !id.starts_with("retired-")),
        "no retired rows should appear: {:?}",
        ids
    );
}

#[tokio::test]
async fn search_expansion_excludes_retired_while_live_sibling_surfaces() {
    let store = retired_test_store().await;
    let file = "probe::src/a.rs";

    store
        .upsert(
            "probe",
            file,
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "live-rule",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": [file] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "retired-rule",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": [file], "valid_to": 1 })),
        )
        .await
        .unwrap();

    let ids: Vec<String> = store
        .search("probe", vec![0.9, 0.1, 0.1, 0.1], 5, false, false)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();

    assert!(ids.contains(&"live-rule".to_string()), "{:?}", ids);
    assert!(!ids.contains(&"retired-rule".to_string()), "{:?}", ids);
}

#[tokio::test]
async fn include_archived_true_includes_archived_rows() {
    let store = filter_test_store().await;
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, true).await;
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"archived-fact"),
        "archived-fact should appear when include_archived=true"
    );
}

#[tokio::test]
async fn the_registry_row_never_appears_in_search_results() {
    let dir = std::env::temp_dir().join(format!("ns-registry-row-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    store
        .upsert(
            "probe",
            "normal-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    let registry_id = crate::registry::registry_row_id("probe");
    let payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "system".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: crate::registry::registry_metadata(&["auth".to_string()]),
    };
    store
        .upsert("probe", &registry_id, query_vec.clone(), payload)
        .await
        .unwrap();

    let results = store
        .search("probe", query_vec, 10, false, false)
        .await
        .unwrap();
    assert!(
        !results.iter().any(|r| r.id == registry_id),
        "the registry row must never appear in search results"
    );
}

#[tokio::test]
async fn is_archived_recognizes_unsigned_tombstone_beyond_i64() {
    assert!(is_archived(&json!({"archived": u64::MAX})));
    assert!(!is_archived(&json!({"archived": 0_u64})));
}

/// The query naming a memory id brings that row back through the reasoning
/// merge alone; the merge applies the caller's read check like every pass.
#[tokio::test]
async fn the_inferred_merge_keeps_a_row_from_a_caller_who_may_not_read_it() {
    let store = retired_test_store().await;
    let vec4 = vec![0.1; 4];
    // At equal distance the anchor sorts first, so with limit 1 it is the
    // only primary and `secret-row` can surface only through the merge.
    let restricted = json!({"visible_to": ["alice"]});
    for (id, metadata) in [("a-anchor", json!({})), ("secret-row", restricted)] {
        let payload = retired_test_payload("fact", "agent", metadata);
        store
            .upsert("probe", id, vec4.clone(), payload)
            .await
            .unwrap();
    }
    for (principal, expected) in [("bob", false), ("alice", true)] {
        let outcome = store
            .search_with_domain(crate::traits::DomainSearchRequest {
                principal,
                namespace: "probe",
                vector: vec4.clone(),
                limit: 1,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                query_text: Some("secret-row"),
                exact: false,
            })
            .await
            .unwrap();
        let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"a-anchor"), "{principal}: {ids:?}");
        assert_eq!(
            ids.contains(&"secret-row"),
            expected,
            "{principal}: {ids:?}"
        );
    }
}
