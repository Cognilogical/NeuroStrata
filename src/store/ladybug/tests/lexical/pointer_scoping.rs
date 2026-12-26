use super::*;
use crate::store::ladybug::tests::common::{
    generation_payload, publish_fixture_generation, result_ids, retired_test_payload,
    retired_test_store, PROBE_SOURCE,
};
use crate::store::ladybug::tests::lexical::support::tantivy_exclusion_payload;
use serde_json::json;

#[tokio::test]
async fn archiving_an_active_scoped_row_refreshes_the_inhouse_cache() {
    // The archive handler upserts the tombstone on the row's current id.
    // A scoped write must not be silently skipped by the cache, or the
    // loaded in-memory doc keeps saying "not archived".
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("archive.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let generation = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "archiveneedle visible row")],
    )
    .await;
    let id = crate::parser::ingest::generation_scoped_id("gen", generation, "src/a.rs");

    let warm = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "archiveneedle",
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
    assert_eq!(result_ids(&warm), vec![id.clone()]);

    store
        .upsert(
            "gen",
            &id,
            vec![0.0; 4],
            generation_payload(
                "archiveneedle visible row",
                PROBE_SOURCE,
                json!({"archived": true}),
            ),
        )
        .await
        .unwrap();

    let live = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "archiveneedle",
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
    assert!(
        live.is_empty(),
        "an archived scoped row must leave the default in-house page: {:?}",
        result_ids(&live)
    );
    let archived = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "archiveneedle",
            limit: 10,
            include_tasks: false,
            include_archived: true,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .unwrap()
        .results;
    assert_eq!(
        result_ids(&archived),
        vec![id],
        "include_archived must still find the row"
    );

    let tantivy = store
        .search_tantivy_lexical(
            "gen",
            "archiveneedle",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "admin",
            },
        )
        .await
        .unwrap()
        .results;
    assert!(tantivy.is_empty(), "Tantivy must agree the row is archived");
}

/// #404: the in-house lexical path and the Tantivy path must agree on what
/// an archived row is. `is_archived` used to read `as_bool()` only, so a
/// legacy `{"archived": 1}` row stayed visible here while Tantivy hid it.
#[tokio::test]
async fn inhouse_lexical_excludes_int_archived_rows() {
    let store = retired_test_store().await;
    let archived_payload =
        tantivy_exclusion_payload("intarchivneedle tombstoned row", json!({"archived": 1}));
    let visible_payload = tantivy_exclusion_payload("intarchivneedle visible row", json!({}));
    store
        .upsert("probe", "archived-int", vec![0.0; 4], archived_payload)
        .await
        .unwrap();
    store
        .upsert("probe", "visible", vec![0.0; 4], visible_payload)
        .await
        .unwrap();

    let default_page = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "intarchivneedle",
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
        result_ids(&default_page),
        vec!["visible".to_string()],
        "an integer tombstone must stay off the default in-house page"
    );

    let escape_hatch = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "intarchivneedle",
            limit: 10,
            include_tasks: false,
            include_archived: true,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .unwrap()
        .results;
    let escape_ids: std::collections::BTreeSet<&str> =
        escape_hatch.iter().map(|r| r.id.as_str()).collect();
    assert!(
        escape_ids.contains("archived-int"),
        "include_archived must still find the integer tombstone, got {escape_ids:?}"
    );
}

#[tokio::test]
async fn legacy_namespace_pointer_without_source_stamp_stays_visible() {
    // Pre-source-split store: the only pointer is keyed by the empty
    // source (`source_key = ''`), while rows still carry the ingest
    // worktree identity. Those rows must keep reading; hiding them would
    // make an upgrade look like data loss.
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("legacy.lbug"), 4).unwrap();
    store.init("legacy").await.unwrap();
    let generation = store
        .begin_generation("legacy", "worktree-x")
        .await
        .unwrap();
    let id = crate::parser::ingest::generation_scoped_id("legacy", generation, "src/a.rs");
    store
        .upsert(
            "legacy",
            &id,
            vec![0.0; 4],
            generation_payload(
                "legacypointerneedle still readable",
                "worktree-x",
                json!({}),
            ),
        )
        .await
        .unwrap();
    // The legacy namespace-wide pointer, keyed by the empty source.
    store
        .publish_generation("legacy", "", generation)
        .await
        .unwrap();

    let inhouse = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "legacy",
            query: "legacypointerneedle",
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
        result_ids(&inhouse),
        vec![id.clone()],
        "a legacy namespace pointer must keep its rows visible"
    );
    let tantivy = store
        .search_tantivy_lexical(
            "legacy",
            "legacypointerneedle",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "admin",
            },
        )
        .await
        .unwrap()
        .results;
    assert_eq!(result_ids(&tantivy), vec![id]);
}

#[tokio::test]
async fn lexical_owner_parity() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("owner.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();

    // Empty payload owner, metadata owner alice, ACL that names only bob.
    // The vector route lets alice in as owner; the lexical routes must too.
    let mut payload = retired_test_payload(
        "rule",
        "",
        json!({"user_id": "alice", "visible_to": ["bob"]}),
    );
    payload.content = "ownerparityneedle".to_string();
    store
        .upsert("probe", "owned-by-metadata", vec![0.0; 4], payload)
        .await
        .unwrap();

    for (principal, expected) in [("alice", 1), ("bob", 1), ("eve", 0)] {
        let inhouse = store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: "ownerparityneedle",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal,
                fuzzy_max_distance: 0,
            })
            .await
            .unwrap()
            .results;
        let tantivy = store
            .search_tantivy_lexical(
                "probe",
                "ownerparityneedle",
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
            .unwrap()
            .results;
        assert_eq!(
            inhouse.len(),
            expected,
            "in-house owner verdict for {principal}: {:?}",
            result_ids(&inhouse)
        );
        assert_eq!(
            tantivy.len(),
            expected,
            "Tantivy owner verdict for {principal}: {:?}",
            result_ids(&tantivy)
        );
        assert_eq!(
            result_ids(&inhouse),
            result_ids(&tantivy),
            "both lexical routes must agree for {principal}"
        );
    }
}
