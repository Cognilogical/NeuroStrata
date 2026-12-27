use super::*;
use crate::store::ladybug::tests::common::{
    generation_payload, retired_test_payload, retired_test_store,
};
use serde_json::json;

#[tokio::test]
async fn lexical_search_backfills_page_after_hydration_rejects() {
    let store = retired_test_store().await;
    for i in 0..8 {
        let id = format!("overfetch-{i}");
        let archived = i < 5;
        let mut payload = retired_test_payload("fact", "owner", json!({"archived": archived}));
        payload.content = "overfetchtoken candidate row".to_string();
        store
            .upsert("probe", &id, vec![0.0; 4], payload.clone())
            .await
            .unwrap();
        store.ensure_lexical_loaded("probe").await.unwrap();
        if archived {
            let mut doctored = LadybugStore::lexical_doc("probe", &id, &payload);
            doctored.archived = false;
            store
                .lexical
                .write()
                .expect("lexical index lock")
                .upsert(doctored);
        }
    }
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "overfetchtoken",
            limit: 2,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as admin");
    let ids = outcome
        .results
        .iter()
        .map(|r| r.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["overfetch-5".to_string(), "overfetch-6".to_string()],
        "hydration rejects must backfill from the unarchived candidates, got: {ids:?}"
    );
    for result in &outcome.results {
        assert!(
            !is_archived(&result.payload.metadata),
            "doctored archived row {} must never fill a page slot",
            result.id
        );
    }
}

#[tokio::test]
async fn lexical_search_clamps_oversized_limit() {
    let store = retired_test_store().await;
    for i in 0..3 {
        let mut payload = retired_test_payload("fact", "owner", json!({}));
        payload.content = "hugelimittoken candidate row".to_string();
        store
            .upsert("probe", &format!("huge-{i}"), vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    store.ensure_lexical_loaded("probe").await.unwrap();
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "hugelimittoken",
            limit: usize::MAX,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("an oversized limit must be clamped, not panic");
    assert_eq!(
        outcome.results.len(),
        3,
        "clamping must still return every eligible row"
    );
}

#[tokio::test]
async fn lexical_search_retries_unfiltered_after_stale_domain_vetoes() {
    let store = retired_test_store().await;
    let stale = "domain-stale";
    let mut stale_payload = retired_test_payload("fact", "owner", json!({"domain": "alpha"}));
    stale_payload.content = "domainfallbacktoken candidate row".to_string();
    store
        .upsert("probe", stale, vec![0.0; 4], stale_payload.clone())
        .await
        .unwrap();
    let outside = "domain-outside";
    let mut outside_payload = retired_test_payload("fact", "owner", json!({"domain": "gamma"}));
    outside_payload.content = "domainfallbacktoken candidate row".to_string();
    store
        .upsert("probe", outside, vec![0.0; 4], outside_payload)
        .await
        .unwrap();
    store.ensure_lexical_loaded("probe").await.unwrap();
    let mut doctored = LadybugStore::lexical_doc("probe", stale, &stale_payload);
    doctored.domains = vec!["beta".to_string()];
    store
        .lexical
        .write()
        .expect("lexical index lock")
        .upsert(doctored);
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "domainfallbacktoken",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["beta".to_string()],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as admin");
    let ids = outcome
        .results
        .iter()
        .map(|r| r.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![outside.to_string()],
        "stale-domain row must stay out while other matches surface via fallback"
    );
    assert!(
        !outcome.domain_filter_applied,
        "the fallback must report the domain filter as not applied"
    );
}

#[tokio::test]
async fn lexical_search_marks_truncation_after_vetoed_prefix() {
    let store = retired_test_store().await;
    for i in 0..1026 {
        let id = format!("prefix-{i:04}");
        let archived = i < 1024;
        let mut payload = retired_test_payload("fact", "owner", json!({"archived": archived}));
        payload.content = "prefixvetotoken candidate row".to_string();
        store
            .upsert("probe", &id, vec![0.0; 4], payload.clone())
            .await
            .unwrap();
        store.ensure_lexical_loaded("probe").await.unwrap();
        if archived {
            let mut doctored = LadybugStore::lexical_doc("probe", &id, &payload);
            doctored.archived = false;
            store
                .lexical
                .write()
                .expect("lexical index lock")
                .upsert(doctored);
        }
    }
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "prefixvetotoken",
            limit: 2,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as admin");
    assert!(
        outcome.incomplete,
        "a vetoed prefix that exhausts the candidate cap must be reported as truncated"
    );
    assert!(
        outcome.results.is_empty(),
        "rows beyond the cap must not be silently invented, got: {:?}",
        outcome
            .results
            .iter()
            .map(|r| r.id.clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn lexical_search_retries_saturated_window_after_publish_removes_results() {
    let store = retired_test_store().await;
    let mut second_generation = 0;
    let mut second_generation_ids = std::collections::HashSet::new();
    for generation_index in 0..2 {
        let generation = store.begin_generation("probe", "source-a").await.unwrap();
        for i in 0..257 {
            let path = format!("src/race-{i:03}.rs");
            let id = crate::parser::ingest::generation_scoped_id("probe", generation, &path);
            store
                .upsert(
                    "probe",
                    &id,
                    vec![0.0; 4],
                    generation_payload("publishracetoken candidate row", "source-a", json!({})),
                )
                .await
                .unwrap();
            if generation_index == 1 {
                second_generation_ids.insert(id);
            }
        }
        if generation_index == 0 {
            store
                .publish_generation("probe", "source-a", generation)
                .await
                .unwrap();
        } else {
            second_generation = generation;
        }
    }
    LEXICAL_PUBLISH_AFTER_HYDRATION.with(|pending| {
        *pending.borrow_mut() =
            std::collections::VecDeque::from([("source-a".to_string(), second_generation)]);
    });
    let outcome = search_lexical_paged(
        &store,
        "probe",
        "publishracetoken",
        0,
        256,
        false,
        false,
        &[],
        "admin",
        2,
    )
    .await
    .expect("saturated lexical search during publish");
    assert_eq!(
        outcome.results.len(),
        256,
        "a saturated window must retry after a publish removes hydrated rows"
    );
    assert!(
        outcome
            .results
            .iter()
            .all(|result| second_generation_ids.contains(&result.id)),
        "the retry must return only rows from the newly published generation"
    );
}

#[tokio::test]
async fn lexical_search_bounds_saturated_retries_under_repeated_publication() {
    let store = retired_test_store().await;
    let mut generations = Vec::new();
    for generation_index in 0..3 {
        let generation = store.begin_generation("probe", "source-a").await.unwrap();
        for i in 0..257 {
            let path = format!("src/repeated-{i:03}.rs");
            let id = crate::parser::ingest::generation_scoped_id("probe", generation, &path);
            store
                .upsert(
                    "probe",
                    &id,
                    vec![0.0; 4],
                    generation_payload("repeatedracetoken candidate row", "source-a", json!({})),
                )
                .await
                .unwrap();
        }
        if generation_index == 0 {
            store
                .publish_generation("probe", "source-a", generation)
                .await
                .unwrap();
        }
        generations.push(generation);
    }
    LEXICAL_PUBLISH_AFTER_HYDRATION.with(|pending| {
        *pending.borrow_mut() = generations[1..]
            .iter()
            .map(|generation| ("source-a".to_string(), *generation))
            .collect();
    });
    let outcome = search_lexical_paged(
        &store,
        "probe",
        "repeatedracetoken",
        0,
        256,
        false,
        false,
        &[],
        "admin",
        2,
    )
    .await
    .expect("saturated lexical search during repeated publication");
    assert!(
        outcome.incomplete,
        "exhausting the saturated retry budget must report truncation"
    );
    assert!(
        outcome.results.is_empty(),
        "a second publication must stop the scan instead of retrying without bound"
    );
}

#[tokio::test]
async fn lexical_domain_fallback_preserves_repeated_publish_truncation() {
    let store = retired_test_store().await;
    let mut generations = Vec::new();
    let mut stale = None;
    for generation_index in 0..3 {
        let generation = store.begin_generation("probe", "source-a").await.unwrap();
        for i in 0..257 {
            let path = format!("src/domain-repeated-{i:03}.rs");
            let id = crate::parser::ingest::generation_scoped_id("probe", generation, &path);
            let domain = if i == 0 { "gamma" } else { "beta" };
            let payload = generation_payload(
                "domainrepeatedracetoken candidate row",
                "source-a",
                json!({"domain": domain}),
            );
            if generation_index == 0 && i == 0 {
                stale = Some((id.clone(), payload.clone()));
            }
            store
                .upsert("probe", &id, vec![0.0; 4], payload)
                .await
                .unwrap();
        }
        if generation_index == 0 {
            store
                .publish_generation("probe", "source-a", generation)
                .await
                .unwrap();
        }
        generations.push(generation);
    }
    let (stale_id, stale_payload) = stale.unwrap();
    store.ensure_lexical_loaded("probe").await.unwrap();
    let mut doctored = LadybugStore::lexical_doc("probe", &stale_id, &stale_payload);
    doctored.domains = vec!["beta".to_string()];
    store
        .lexical
        .write()
        .expect("lexical index lock")
        .upsert(doctored);
    LEXICAL_PUBLISH_AFTER_HYDRATION.with(|pending| {
        *pending.borrow_mut() = generations[1..]
            .iter()
            .map(|generation| ("source-a".to_string(), *generation))
            .collect();
    });
    let outcome = search_lexical_paged(
        &store,
        "probe",
        "domainrepeatedracetoken",
        0,
        257,
        false,
        false,
        &["beta".to_string()],
        "admin",
        2,
    )
    .await
    .expect("domain fallback during repeated publication");
    assert_eq!(
        outcome.results.len(),
        257,
        "fallback must reload the partition invalidated by the last publish"
    );
    assert!(
        outcome.incomplete,
        "fallback must preserve the exhausted retry budget's truncation signal"
    );
}
