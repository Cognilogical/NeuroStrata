use super::*;
use crate::store::ladybug::tests::common::{
    PROBE_SOURCE, generation_payload, publish_fixture_generation, result_ids,
};
use serde_json::json;

#[tokio::test]
async fn lexical_search_returns_only_active_generation() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("gen.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();

    let first = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "lexgenneedle stale generation")],
    )
    .await;
    // Warm both caches on generation 1, so the second publish must
    // invalidate a loaded in-memory partition and an open Tantivy index.
    let warm_id = crate::parser::ingest::generation_scoped_id("gen", first, "src/a.rs");
    let warm_inhouse = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "lexgenneedle",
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
    assert_eq!(result_ids(&warm_inhouse), vec![warm_id.clone()]);
    let warm_tantivy = store
        .search_tantivy_lexical(
            "gen",
            "lexgenneedle",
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
    assert_eq!(result_ids(&warm_tantivy), vec![warm_id]);

    let second = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "lexgenneedle current generation")],
    )
    .await;
    assert_ne!(first, second, "the fixture must produce two generations");
    let expected = crate::parser::ingest::generation_scoped_id("gen", second, "src/a.rs");

    let inhouse = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "lexgenneedle",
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
        vec![expected.clone()],
        "in-house lexical must return exactly the current row"
    );

    let tantivy = store
        .search_tantivy_lexical(
            "gen",
            "lexgenneedle",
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
    assert_eq!(
        result_ids(&tantivy),
        vec![expected],
        "Tantivy lexical must return exactly the current row"
    );
}

#[tokio::test]
async fn deleted_path_absent_from_lexical() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("deleted.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();

    publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[
            ("src/kept.rs", "keptfileneedle still here"),
            ("src/gone.rs", "gonefileneedle removed later"),
        ],
    )
    .await;
    // Load generation 1 into both caches before it is superseded.
    let warm = store
        .search_tantivy_lexical(
            "gen",
            "gonefileneedle",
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
    assert_eq!(warm.len(), 1, "fixture generation 1 must contain the file");
    let warm_inhouse = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "gonefileneedle",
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
    assert_eq!(warm_inhouse.len(), 1);

    let second = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/kept.rs", "keptfileneedle still here")],
    )
    .await;

    let inhouse_gone = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "gonefileneedle",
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
        inhouse_gone.is_empty(),
        "in-house lexical still returns a deleted file: {:?}",
        result_ids(&inhouse_gone)
    );
    let tantivy_gone = store
        .search_tantivy_lexical(
            "gen",
            "gonefileneedle",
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
    assert!(
        tantivy_gone.is_empty(),
        "Tantivy lexical still returns a deleted file: {:?}",
        result_ids(&tantivy_gone)
    );

    let expected = crate::parser::ingest::generation_scoped_id("gen", second, "src/kept.rs");
    let kept = store
        .search_tantivy_lexical(
            "gen",
            "keptfileneedle",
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
    assert_eq!(result_ids(&kept), vec![expected]);
}

#[tokio::test]
async fn secret_skipped_absent_from_lexical() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("secret.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();

    publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[
            ("src/clean.rs", "cleanfileneedle harmless"),
            (
                "src/leaked.rs",
                "leakedsecretneedle scanner would skip this row",
            ),
        ],
    )
    .await;
    // Load both caches on the generation that still carries the row.
    let warm = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "leakedsecretneedle",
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
    assert_eq!(warm.len(), 1, "fixture generation 1 must carry the row");
    let warm_tantivy = store
        .search_tantivy_lexical(
            "gen",
            "leakedsecretneedle",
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
    assert_eq!(warm_tantivy.len(), 1);
    // The re-ingest skips the secret-bearing file entirely: it is absent
    // from the new generation, exactly as the pre-PAR-03 purge intends.
    publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/clean.rs", "cleanfileneedle harmless")],
    )
    .await;

    let inhouse = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "leakedsecretneedle",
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
        inhouse.is_empty(),
        "in-house lexical still serves a secret-bearing superseded row: {:?}",
        result_ids(&inhouse)
    );
    let tantivy = store
        .search_tantivy_lexical(
            "gen",
            "leakedsecretneedle",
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
    assert!(
        tantivy.is_empty(),
        "Tantivy lexical still serves a secret-bearing superseded row: {:?}",
        result_ids(&tantivy)
    );
}

#[tokio::test]
async fn scoped_row_without_any_pointer_stays_searchable() {
    // No IngestGeneration row exists at all: nothing has been superseded,
    // so the predicate keeps scoped rows. The Tantivy query must not turn
    // that into "generation 0 only".
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("nopointer.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let id = crate::parser::ingest::generation_scoped_id("gen", 1, "src/a.rs");
    store
        .upsert(
            "gen",
            &id,
            vec![0.0; 4],
            generation_payload("nopointerneedle scoped row", "worktree-x", json!({})),
        )
        .await
        .unwrap();

    let inhouse = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "nopointerneedle",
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
    assert_eq!(result_ids(&inhouse), vec![id.clone()]);
    let tantivy = store
        .search_tantivy_lexical(
            "gen",
            "nopointerneedle",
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
    assert_eq!(
        result_ids(&tantivy),
        vec![id],
        "a scoped row with no pointer must stay searchable on both routes"
    );
}

#[tokio::test]
async fn staged_rows_cannot_starve_the_inhouse_page() {
    // Warm the in-house partition on generation 1, then stage a batch of
    // higher-scoring generation-2 rows without publishing. Limit 1 must
    // still return the active row: staged rows enter the in-memory index
    // only through the filtered loader, and the Tantivy query excludes
    // them before TopDocs collects.
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("staged.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let first = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/active.rs", "stagedstarveneedle active row")],
    )
    .await;
    let active_id = crate::parser::ingest::generation_scoped_id("gen", first, "src/active.rs");
    let warm = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "stagedstarveneedle",
            limit: 1,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .unwrap()
        .results;
    assert_eq!(result_ids(&warm), vec![active_id.clone()]);

    let second = store.begin_generation("gen", PROBE_SOURCE).await.unwrap();
    for i in 0..20 {
        let id = crate::parser::ingest::generation_scoped_id(
            "gen",
            second,
            &format!("src/staged-{i}.rs"),
        );
        store
                .upsert(
                    "gen",
                    &id,
                    vec![0.0; 4],
                    generation_payload(
                        "stagedstarveneedle stagedstarveneedle stagedstarveneedle stagedstarveneedle stagedstarveneedle",
                        PROBE_SOURCE,
                        json!({}),
                    ),
                )
                .await
                .unwrap();
    }

    let inhouse = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "gen",
            query: "stagedstarveneedle",
            limit: 1,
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
        vec![active_id.clone()],
        "unpublished staged rows must not consume the in-house page"
    );
    let tantivy = store
        .search_tantivy_lexical(
            "gen",
            "stagedstarveneedle",
            1,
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
    assert_eq!(
        result_ids(&tantivy),
        vec![active_id],
        "unpublished staged rows must not consume the Tantivy page"
    );
}
