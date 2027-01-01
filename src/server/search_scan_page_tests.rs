//! The `search_scan: incomplete` line through the handler: a reply that
//! shows a full page does not carry it, unless the page fell back from the
//! asked domain after the scan reached its bound or a picked row was lost.

use super::search_reader_tests::{NO_KEYWORD, QUERY, payload, search_as, store_and_tilt};
use super::*;

const LINE: &str = "search_scan: incomplete";

/// Bob's view of a namespace past the handler's 4000-row scan bound: three
/// `release-flow` rows he may read closest to the query, then 4100 rows only
/// alice may read. The vector scan widens past alice's rows to its bound and
/// still holds only three rows for bob, so it is incomplete. With `far`, two
/// more `release-flow` rows he may read lie past the bound and carry the
/// query's words, so the keyword blend brings them and fills the page.
async fn seed_beyond_the_bound(ns: &str, far: bool) -> Arc<dyn VectorStore> {
    let (store, tilt) = store_and_tilt(ns).await;
    let lb = crate::traits::VectorStore::as_any(store.as_ref())
        .downcast_ref::<crate::store::ladybug::LadybugStore>()
        .unwrap();
    let mut hidden = payload(NO_KEYWORD);
    hidden.user_id = "kenton".to_string();
    hidden.metadata = serde_json::json!({ "visible_to": ["alice"] });
    // An ordinary write first records the store's embedding identity.
    store
        .upsert(ns, "seed", tilt(0.1), hidden.clone())
        .await
        .unwrap();
    let mut near = payload(NO_KEYWORD);
    near.metadata = serde_json::json!({ "domain": "release-flow" });
    lb.create_rows_for_test(ns, "release-near", 3, &tilt(0.0), &near)
        .await
        .unwrap();
    lb.create_rows_for_test(ns, "hidden", 4100, &tilt(0.1), &hidden)
        .await
        .unwrap();
    if far {
        let mut far = payload(QUERY);
        far.metadata = serde_json::json!({ "domain": "release-flow" });
        lb.create_rows_for_test(ns, "release-far", 2, &tilt(0.9), &far)
            .await
            .unwrap();
    }
    store
}

fn shown_rows(reply: &str) -> usize {
    reply.matches("--- Memory ID: ").count()
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
        .block_on(f)
}

/// The scan is incomplete in every case. Without the far rows the reply
/// shows three rows and says so; with them the page is full, and the reply
/// says so only when `full_page_line`: the page fell back from the asked
/// domain, whose rows may lie past the bound.
fn check_the_line(domain: &str, full_page_line: bool) {
    block_on(async {
        let ns = "probe";
        for (far, rows, line) in [(true, 5, full_page_line), (false, 3, true)] {
            let store = seed_beyond_the_bound(ns, far).await;
            for mode in ["hybrid", "vector"] {
                let args = serde_json::json!({
                    "namespace": ns,
                    "query": QUERY,
                    "mode": mode,
                    "domain": domain,
                });
                let reply = search_as("bob", &store, args).await;
                assert_eq!(shown_rows(&reply), rows, "{far} {mode}: {reply}");
                assert!(reply.contains("release-"), "{far} {mode}: {reply}");
                assert_eq!(reply.contains(LINE), line, "{far} {mode}: {reply}");
            }
        }
    });
}

/// A domain filter that finds few rows by meaning, with the page filled.
#[test]
fn a_domain_search_with_a_full_page_says_nothing_about_the_scan() {
    check_the_line("release-flow", false);
}

/// A domain no row carries falls back to rows of other domains: the scan
/// reached its bound, so even a full page says it is incomplete.
#[test]
fn a_domain_search_that_falls_back_at_the_bound_says_the_scan_is_incomplete() {
    check_the_line("absent-domain", true);
}
