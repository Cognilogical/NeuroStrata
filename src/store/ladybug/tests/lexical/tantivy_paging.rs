use super::*;
use crate::store::ladybug::tests::common::{result_ids, retired_test_store};
use crate::store::ladybug::tests::lexical::support::tantivy_exclusion_payload;
use serde_json::json;

/// #404: an index can hold more stale archived entries than the first
/// hydration window carries. The search must keep widening the window
/// until the page is full or the index is exhausted, instead of returning
/// a short page because `limit * 4` slots were all dropped.
#[tokio::test]
async fn tantivy_hydration_backfills_past_dropped_hits() {
    let store = retired_test_store().await;
    const STALE: usize = 400;
    const CLEAN: usize = 5;
    let mut rows: Vec<(String, MemoryPayload)> = Vec::new();

    for i in 0..STALE {
        let id = format!("stale-{i:04}");
        let payload = tantivy_exclusion_payload(
            "backfillneedle backfillneedle backfillneedle archived tombstone",
            json!({"archived": true}),
        );
        store
            .upsert("probe", &id, vec![0.0; 4], payload.clone())
            .await
            .unwrap();
        rows.push((id, payload));
    }
    for i in 0..CLEAN {
        let id = format!("clean-{i:04}");
        let payload = tantivy_exclusion_payload(
                "backfillneedle diluted by a long tail of unrelated filler words that lower this row's score",
                json!({}),
            );
        store
            .upsert("probe", &id, vec![0.0; 4], payload.clone())
            .await
            .unwrap();
        rows.push((id, payload));
    }

    // Seed a stale index: same ids/content but the tombstone metadata is
    // stripped, so only hydration can drop the archived rows.
    let idx = crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap();
    let stale_rows: Vec<(String, String, MemoryPayload)> = rows
        .iter()
        .map(|(id, payload)| {
            let mut stale = payload.clone();
            stale.metadata = json!({});
            ("probe".to_string(), id.clone(), stale)
        })
        .collect();
    idx.rebuild(&stale_rows).unwrap();
    *store.tantivy_lexical.write().unwrap() = Some(idx);

    let results = store
        .search_tantivy_lexical(
            "probe",
            "backfillneedle",
            CLEAN,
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
        .unwrap()
        .results;
    let ids = result_ids(&results);
    assert_eq!(
        ids.len(),
        CLEAN,
        "the page must backfill past dropped hits, got {ids:?}"
    );
    assert!(
        ids.iter().all(|id| id.starts_with("clean-")),
        "only clean rows may fill the page, got {ids:?}"
    );
}

/// #404: a domain-filtered page must keep widening past non-matching
/// rows. The first window can be entirely other domains; stopping at
/// `limit` raw candidates, or falling back to them, returns rows the
/// caller excluded.
#[tokio::test]
async fn tantivy_domain_filter_widens_past_nonmatching_hits() {
    let store = retired_test_store().await;
    for i in 0..6 {
        store
            .upsert(
                "probe",
                &format!("other-{i:02}"),
                vec![0.0; 4],
                tantivy_exclusion_payload(
                    "domainfilterneedle domainfilterneedle domainfilterneedle domainfilterneedle",
                    json!({"domain": "other"}),
                ),
            )
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "wanted-00",
            vec![0.0; 4],
            tantivy_exclusion_payload(
                "domainfilterneedle diluted by a long tail of unrelated filler words",
                json!({"domain": "wanted"}),
            ),
        )
        .await
        .unwrap();

    let outcome = store
        .search_tantivy_lexical(
            "probe",
            "domainfilterneedle",
            1,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &["wanted".to_string()],
                principal: "tester",
            },
        )
        .await
        .unwrap();
    assert!(outcome.domain_filter_applied);
    assert_eq!(
        result_ids(&outcome.results),
        vec!["wanted-00".to_string()],
        "the filtered page must widen past other-domain hits, not fall back to them"
    );
}

/// #404: hydration must re-ask the canonical ACL predicate, including the
/// object (`{principal, role}`) form of `visible_to`. A stale index entry
/// must not widen an object-form ACL that excludes the caller.
#[tokio::test]
async fn tantivy_hydration_rechecks_acl_object_form() {
    let store = retired_test_store().await;
    let restricted_payload = tantivy_exclusion_payload(
        "aclobjneedle restricted row",
        json!({"visible_to": [{"principal": "alice", "role": "viewer"}]}),
    );
    let public_payload = tantivy_exclusion_payload("aclobjneedle public row", json!({}));
    for (id, payload) in [
        ("restricted-row", &restricted_payload),
        ("public-row", &public_payload),
    ] {
        store
            .upsert("probe", id, vec![0.0; 4], payload.clone())
            .await
            .unwrap();
    }

    // Seed a stale index whose entries carry no ACL metadata. Hydration
    // must use the store row, not the index entry.
    let idx = crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap();
    for (id, payload) in [
        ("restricted-row", &restricted_payload),
        ("public-row", &public_payload),
    ] {
        let mut stale = payload.clone();
        stale.metadata = json!({});
        idx.upsert_memory("probe", id, &stale).unwrap();
    }
    *store.tantivy_lexical.write().unwrap() = Some(idx);

    let alice = store
        .search_tantivy_lexical(
            "probe",
            "aclobjneedle",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "alice",
            },
        )
        .await
        .unwrap()
        .results;
    let alice_ids: std::collections::BTreeSet<&str> = alice.iter().map(|r| r.id.as_str()).collect();
    assert!(
        alice_ids.contains("restricted-row"),
        "the ACL principal must read their own row, got {alice_ids:?}"
    );

    let bob = store
        .search_tantivy_lexical(
            "probe",
            "aclobjneedle",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "bob",
            },
        )
        .await
        .unwrap()
        .results;
    let bob_ids: std::collections::BTreeSet<&str> = bob.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !bob_ids.contains("restricted-row"),
        "an object-form ACL must still deny a stranger at hydration, got {bob_ids:?}"
    );
    assert!(
        bob_ids.contains("public-row"),
        "the public row must still surface, got {bob_ids:?}"
    );
}

#[tokio::test]
async fn tantivy_page_widens_past_hydration_vetoes_and_reports_cap_truncation() {
    let store = retired_test_store().await;
    let live = "tantivy-live";
    let live_content = "tantivyshorttoken live row";
    let live_payload = tantivy_exclusion_payload(live_content, json!({}));
    store
        .upsert("probe", live, vec![0.0; 4], live_payload.clone())
        .await
        .unwrap();
    let archived_content = "tantivyshorttoken tantivyshorttoken tantivyshorttoken row";
    for i in 0..4 {
        let p = tantivy_exclusion_payload(archived_content, json!({"archived": true}));
        store
            .upsert("probe", &format!("tantivy-arch-{i}"), vec![0.0; 4], p)
            .await
            .unwrap();
    }
    // Index docs claim the archived rows are live, so TopDocs fills its
    // candidate window with them before hydration reads the real payloads.
    let idx = crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap();
    for i in 0..4 {
        let stale = tantivy_exclusion_payload(archived_content, json!({}));
        idx.upsert_memory("probe", &format!("tantivy-arch-{i}"), &stale)
            .unwrap();
    }
    idx.upsert_memory("probe", live, &live_payload).unwrap();
    *store.tantivy_lexical.write().unwrap() = Some(idx);

    let outcome = store
        .search_tantivy_lexical(
            "probe",
            "tantivyshorttoken",
            1,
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
        .expect("tantivy lexical search");
    let ids: Vec<String> = outcome.results.iter().map(|r| r.id.clone()).collect();
    assert_eq!(
        ids,
        vec![live.to_string()],
        "hydrated archived rows must never surface; the window must widen to the live row"
    );
    assert!(
        !outcome.incomplete,
        "the widened page found its only eligible row, so it is complete"
    );

    // A request larger than the scan cap cannot be answered in full even
    // when every eligible row is returned: say so instead of implying
    // completion.
    let capped = store
        .search_tantivy_lexical(
            "probe",
            "tantivyshorttoken",
            MAX_LEXICAL_SCAN_ROWS + 1,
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
        .expect("capped tantivy lexical search");
    assert_eq!(capped.results.len(), 1, "the live row must still be served");
    assert!(
        capped.incomplete,
        "a limit above the scan cap must be reported as truncated"
    );
}
