//! The `search_scan: incomplete` line through the handler: a reply that
//! shows a full page never carries it, even for a domain filter that finds
//! few rows, or none, in a namespace larger than the scan's first window.

use super::search_reader_tests::{payload, search_as, store_and_tilt, NO_KEYWORD, QUERY};
use super::*;

const LINE: &str = "search_scan: incomplete";

/// A namespace past the handler's 4000-row scan bound: 50 rows of the
/// `release-flow` domain closest to the query, then 4100 rows of no domain.
async fn seed_beyond_the_bound(ns: &str) -> Arc<dyn VectorStore> {
    let (store, tilt) = store_and_tilt(ns).await;
    let lb = crate::traits::VectorStore::as_any(store.as_ref())
        .downcast_ref::<crate::store::ladybug::LadybugStore>()
        .unwrap();
    // An ordinary write first records the store's embedding identity.
    store
        .upsert(ns, "seed", tilt(0.2), payload(NO_KEYWORD))
        .await
        .unwrap();
    let mut in_domain = payload(NO_KEYWORD);
    in_domain.metadata = serde_json::json!({ "domain": "release-flow" });
    lb.create_rows_for_test(ns, "release", 50, &tilt(0.0), &in_domain)
        .await
        .unwrap();
    lb.create_rows_for_test(ns, "filler", 4100, &tilt(0.2), &payload(NO_KEYWORD))
        .await
        .unwrap();
    store
}

fn shown_rows(reply: &str) -> usize {
    reply.matches("--- Memory ID: ").count()
}

/// Fewer matching rows than the store's 100 candidates still fill the
/// five-row page, so the reply carries no incomplete line.
#[tokio::test]
async fn a_domain_search_with_a_full_page_says_nothing_about_the_scan() {
    let ns = "probe";
    let store = seed_beyond_the_bound(ns).await;
    for mode in ["hybrid", "vector"] {
        let args = serde_json::json!({
            "namespace": ns,
            "query": QUERY,
            "mode": mode,
            "domain": "release-flow",
        });
        let reply = search_as("admin", &store, args).await;
        assert_eq!(shown_rows(&reply), 5, "{mode}: {reply}");
        assert!(reply.contains("release-"), "{mode}: {reply}");
        assert!(!reply.contains(LINE), "{mode}: {reply}");
    }
}

/// A domain no row carries falls back to a full page of other rows, and
/// the reply carries no incomplete line.
#[tokio::test]
async fn a_domain_search_that_falls_back_to_a_full_page_says_nothing_about_the_scan() {
    let ns = "probe";
    let store = seed_beyond_the_bound(ns).await;
    for mode in ["hybrid", "vector"] {
        let args = serde_json::json!({
            "namespace": ns,
            "query": QUERY,
            "mode": mode,
            "domain": "absent-domain",
        });
        let reply = search_as("admin", &store, args).await;
        assert_eq!(shown_rows(&reply), 5, "{mode}: {reply}");
        assert!(!reply.contains(LINE), "{mode}: {reply}");
    }
}
