use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::store::ladybug::tests::lexical::support::tantivy_exclusion_payload;
use serde_json::json;

#[tokio::test]
async fn par02_tantivy_hydration_respects_archive_escape_hatch() {
    let store = retired_test_store().await;
    let archived_payload =
        tantivy_exclusion_payload("archivetoken old row", json!({"archived": true}));
    let clean_payload = tantivy_exclusion_payload("archivetoken new row", json!({}));
    for (id, payload) in [
        ("archived-row", &archived_payload),
        ("clean-row", &clean_payload),
    ] {
        store
            .upsert("probe", id, vec![0.0; 4], payload.clone())
            .await
            .unwrap();
    }
    // Stale entries: metadata stripped, so the index itself cannot know
    // the row is archived; hydration must consult the stored row.
    let idx = crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap();
    for (id, payload) in [
        ("archived-row", &archived_payload),
        ("clean-row", &clean_payload),
    ] {
        let mut stale = payload.clone();
        stale.metadata = json!({});
        idx.upsert_memory("probe", id, &stale).unwrap();
    }
    *store.tantivy_lexical.write().unwrap() = Some(idx);

    let hidden = store
        .search_tantivy_lexical(
            "probe",
            "archivetoken",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "tester",
            },
        )
        .await
        .unwrap();
    let hidden_ids: Vec<&str> = hidden.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        hidden_ids.contains(&"clean-row"),
        "clean row must surface, got: {hidden_ids:?}"
    );
    assert!(
        !hidden_ids.contains(&"archived-row"),
        "archived row must not surface by default, got: {hidden_ids:?}"
    );

    let shown = store
        .search_tantivy_lexical(
            "probe",
            "archivetoken",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: true,
            },
            CallerScope {
                domains: &[],
                principal: "tester",
            },
        )
        .await
        .unwrap();
    let shown_ids: Vec<&str> = shown.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        shown_ids.contains(&"archived-row"),
        "include_archived must admit the archived row, got: {shown_ids:?}"
    );
}

#[tokio::test]
async fn par02_tantivy_hydration_uses_metadata_owner_for_acl() {
    // The hydration ACL check derives the owner canonically
    // (can_read_memory): an empty payload user_id with metadata user_id
    // alice is alice's row, even though its ACL names only carol.
    let store = retired_test_store().await;
    let mut payload = tantivy_exclusion_payload(
        "a1token metadata owner row",
        json!({"user_id": "alice", "visible_to": [{"principal": "carol", "role": "viewer"}]}),
    );
    payload.user_id = String::new();
    store
        .upsert("probe", "metadata-owner-row", vec![0.0; 4], payload.clone())
        .await
        .unwrap();
    let idx = crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap();
    idx.upsert_memory("probe", "metadata-owner-row", &payload)
        .unwrap();
    *store.tantivy_lexical.write().unwrap() = Some(idx);
    for (principal, expected) in [
        ("alice", true),
        ("admin", true),
        ("carol", true),
        ("bob", false),
        ("eve", false),
    ] {
        let outcome = store
            .search_tantivy_lexical(
                "probe",
                "a1token",
                10,
                SearchVisibility {
                    include_tasks: false,
                    include_archived: false,
                },
                CallerScope {
                    domains: &[],
                    principal,
                },
            )
            .await
            .unwrap();
        let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids.contains(&"metadata-owner-row"),
            expected,
            "principal {principal:?} hydration decision, got: {ids:?}"
        );
    }
}

#[tokio::test]
async fn par02_inferred_merge_excludes_rows_hidden_from_vector_passes() {
    // ReasoningAdapter::execute returns a hydrated row for the query
    // itself when the query equals a memory id, even with no ontology
    // expansion. The exact/vector passes exclude archived, retired,
    // task, registry, mesh-conflicting and structural rows (and, under a
    // domain filter, other-domain rows); the inferred merge must apply
    // the same predicates or those rows leak back in.
    let store = retired_test_store().await;
    let vec4 = vec![0.1; 4];
    // Anchor primary: at equal distance it sorts first (id ASC), so with
    // limit 1 it is the only primary and every row below can surface
    // only through the inferred merge.
    store
        .upsert(
            "probe",
            "a-anchor",
            vec4.clone(),
            retired_test_payload("fact", "agent", json!({"domain": "auth"})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "archived-row",
            vec4.clone(),
            retired_test_payload("fact", "agent", json!({"archived": true})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "retired-row",
            vec4.clone(),
            retired_test_payload("fact", "agent", json!({"valid_to": 1})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "task-row",
            vec4.clone(),
            retired_test_payload("task", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "registry-row",
            vec4.clone(),
            retired_test_payload(
                "fact",
                "agent",
                crate::registry::registry_metadata(&["auth".to_string()]),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "conflicting-row",
            vec4.clone(),
            retired_test_payload("fact", "agent", json!({"mesh": {"conflict": true}})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "structural-row",
            vec4.clone(),
            retired_test_payload("file", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "other-domain-row",
            vec4.clone(),
            retired_test_payload("fact", "agent", json!({"domain": "database"})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "z-clean-row",
            vec4.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    for excluded in [
        "archived-row",
        "retired-row",
        "task-row",
        "registry-row",
        "conflicting-row",
        "structural-row",
    ] {
        let outcome = store
            .search_with_domain(crate::traits::DomainSearchRequest {
                principal: "admin",
                namespace: "probe",
                vector: vec4.clone(),
                limit: 1,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                query_text: Some(excluded),
                exact: false,
            })
            .await
            .unwrap();
        let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
        assert!(
            ids.contains(&"a-anchor"),
            "anchor primary must surface for {excluded}, got: {ids:?}"
        );
        assert!(
            !ids.contains(&excluded),
            "inferred merge must not surface {excluded}, got: {ids:?}"
        );
    }

    // Domain predicate: under an "auth" filter, a database-domain row
    // queried by id must not re-enter through the inferred merge.
    let outcome = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: vec4.clone(),
            limit: 1,
            include_tasks: false,
            include_archived: false,
            domains: &["auth".to_string()],
            query_text: Some("other-domain-row"),
            exact: false,
        })
        .await
        .unwrap();
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"other-domain-row"),
        "inferred merge must not surface a domain-mismatched row, got: {ids:?}"
    );

    // Positive control: a clean row surfaces through the inferred merge
    // (limit 1 kept it out of the primaries).
    let outcome = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: vec4.clone(),
            limit: 1,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: Some("z-clean-row"),
            exact: false,
        })
        .await
        .unwrap();
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"z-clean-row"),
        "clean row must surface via the inferred merge, got: {ids:?}"
    );

    // The escape hatches still govern the inferred merge: with
    // include_tasks / include_archived set, those rows are admitted.
    for (id, include_tasks, include_archived) in
        [("task-row", true, false), ("archived-row", false, true)]
    {
        let outcome = store
            .search_with_domain(crate::traits::DomainSearchRequest {
                principal: "admin",
                namespace: "probe",
                vector: vec4.clone(),
                limit: 1,
                include_tasks,
                include_archived,
                domains: &[],
                query_text: Some(id),
                exact: false,
            })
            .await
            .unwrap();
        let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
        assert!(
            ids.contains(&id),
            "{id} must surface via the inferred merge when its escape hatch is set, got: {ids:?}"
        );
    }
}

#[tokio::test]
async fn tantivy_huge_offset_is_bounded() {
    let store = retired_test_store().await;
    let payload = retired_test_payload("fact", "owner", json!({}));
    store
        .upsert("probe", "huge-offset-row", vec![0.0; 4], payload)
        .await
        .unwrap();
    let outcome = store
        .search_tantivy_lexical_paged(
            "probe",
            "huge-offset-row",
            SearchPage {
                offset: usize::MAX,
                limit: 2,
            },
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "admin",
            },
            true,
        )
        .await
        .expect("a huge offset must be clamped, not overflow the TopDocs request");
    assert!(outcome.results.is_empty());
}
