//! Rows the reply's filters drop take no place in the store's page: the
//! store applies them to its direct matches before it cuts them, so rows it
//! counts as kept are rows the reply shows.

use super::search_reader_tests::{NO_KEYWORD, QUERY, payload, search_as, store_and_tilt};
use super::*;

/// A rule only alice may read, owned by kenton.
fn restricted(memory_type: &str, metadata: serde_json::Value) -> MemoryPayload {
    let mut p = payload(NO_KEYWORD);
    p.memory_type = memory_type.to_string();
    p.user_id = "kenton".to_string();
    p.metadata = metadata;
    p.metadata["visible_to"] = serde_json::json!(["alice"]);
    p
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
        .block_on(f)
}

fn lb(store: &Arc<dyn VectorStore>) -> &crate::store::ladybug::LadybugStore {
    crate::traits::VectorStore::as_any(store.as_ref())
        .downcast_ref::<crate::store::ladybug::LadybugStore>()
        .expect("a Ladybug store")
}

/// Bob asks for rules. One row he may not read and 450 readable facts lie
/// closer than five readable rules: more facts than the 100 (vector) or 400
/// (hybrid) direct matches the store keeps. The type filter drops the facts,
/// so they take no place and the rules reach the reply.
#[test]
fn rows_the_type_filter_drops_take_no_place_in_the_store_page() {
    block_on(async {
        let ns = "probe";
        let (store, tilt) = store_and_tilt(ns).await;
        // An ordinary write first records the store's embedding identity.
        store
            .upsert(
                ns,
                "secret-rule",
                tilt(0.00001),
                restricted("rule", serde_json::json!({})),
            )
            .await
            .unwrap();
        let mut fact = payload(NO_KEYWORD);
        fact.memory_type = "fact".to_string();
        lb(&store)
            .create_rows_for_test(ns, "open-fact", 450, &tilt(0.0001), &fact)
            .await
            .unwrap();
        for i in 0..5 {
            let id = format!("open-rule-{i}");
            store
                .upsert(ns, &id, tilt(0.3 + 0.01 * i as f32), payload(NO_KEYWORD))
                .await
                .unwrap();
        }
        for mode in ["hybrid", "vector"] {
            let args = serde_json::json!({
                "namespace": ns,
                "query": QUERY,
                "mode": mode,
                "memory_types": ["rule"],
            });
            let bob = search_as("bob", &store, args).await;
            for i in 0..5 {
                assert!(bob.contains(&format!("open-rule-{i}")), "{mode}: {bob}");
            }
            assert!(!bob.contains("secret-"), "{mode}: {bob}");
            assert!(!bob.contains("open-fact-"), "{mode}: {bob}");
            assert!(!bob.contains("search_scan: incomplete"), "{mode}: {bob}");
        }
    });
}

/// Bob asks for `auth` rules without child domains. 450 readable rules of
/// the child domain `tls` and one `auth` rule he may not read lie closer
/// than five readable `auth` rules. The reply leaves the `tls` rows out, so
/// they take no place in the store's page and the `auth` rules reach it.
#[test]
fn child_domain_rows_take_no_place_when_the_domain_is_not_expanded() {
    block_on(async {
        let ns = "probe";
        let (store, tilt) = store_and_tilt(ns).await;
        let entries = vec![
            serde_json::json!({"slug": "auth", "parent": null, "aliases": [], "concept_iri": null}),
            serde_json::json!({"slug": "tls", "parent": "auth", "aliases": [], "concept_iri": null}),
        ];
        let mut registry = payload("Domain registry");
        registry.memory_type = "fact".to_string();
        registry.metadata = crate::registry::registry_metadata_v2(&entries);
        // An ordinary write first records the store's embedding identity.
        store
            .upsert(
                ns,
                &crate::registry::registry_row_id(ns),
                tilt(1.0),
                registry,
            )
            .await
            .unwrap();
        store
            .upsert(
                ns,
                "secret-rule",
                tilt(0.00001),
                restricted("rule", serde_json::json!({ "domain": "auth" })),
            )
            .await
            .unwrap();
        let mut child = payload(NO_KEYWORD);
        child.metadata = serde_json::json!({ "domain": "tls" });
        lb(&store)
            .create_rows_for_test(ns, "tls-rule", 450, &tilt(0.0001), &child)
            .await
            .unwrap();
        for i in 0..5 {
            let mut p = payload(NO_KEYWORD);
            p.metadata = serde_json::json!({ "domain": "auth" });
            let id = format!("auth-rule-{i}");
            store
                .upsert(ns, &id, tilt(0.3 + 0.01 * i as f32), p)
                .await
                .unwrap();
        }
        for mode in ["hybrid", "vector"] {
            let args = serde_json::json!({
                "namespace": ns,
                "query": QUERY,
                "mode": mode,
                "domain": "auth",
                "domain_expansion": false,
                "memory_types": ["rule"],
            });
            let bob = search_as("bob", &store, args).await;
            for i in 0..5 {
                assert!(bob.contains(&format!("auth-rule-{i}")), "{mode}: {bob}");
            }
            assert!(!bob.contains("secret-"), "{mode}: {bob}");
            assert!(!bob.contains("tls-rule-"), "{mode}: {bob}");
            assert!(!bob.contains("search_scan: incomplete"), "{mode}: {bob}");
        }
    });
}

/// Rule `governing-rule` governs fact `governed-fact`, the closest row by
/// meaning. 1,100 more facts lie closer than the rule, so the rule is no
/// direct match. A search for rules drops every fact, yet the fact still
/// leads to the rule that governs it, which reaches the reply (the fact's id
/// shows only in the rule's evidence path).
/// The facts sit clearly farther than the governed fact, so it is the
/// closest row by meaning on every engine build.
#[test]
fn a_dropped_direct_match_still_leads_to_the_rule_that_governs_it() {
    block_on(async {
        let ns = "probe";
        let (store, tilt) = store_and_tilt(ns).await;
        let mut fact = payload(NO_KEYWORD);
        fact.memory_type = "fact".to_string();
        store
            .upsert(ns, "governed-fact", tilt(0.0), fact.clone())
            .await
            .unwrap();
        lb(&store)
            .create_rows_for_test(ns, "filler-fact", 1100, &tilt(0.2), &fact)
            .await
            .unwrap();
        let mut rule = payload(NO_KEYWORD);
        rule.metadata = serde_json::json!({ "governs": ["governed-fact"] });
        store
            .upsert(ns, "governing-rule", tilt(0.5), rule)
            .await
            .unwrap();
        for principal in ["admin", "bob"] {
            for mode in ["hybrid", "vector"] {
                let args = serde_json::json!({
                    "namespace": ns,
                    "query": QUERY,
                    "mode": mode,
                    "memory_types": ["rule"],
                });
                let reply = search_as(principal, &store, args).await;
                if !reply.contains("governing-rule") {
                    // What the store holds and an unfiltered search finds, so
                    // a failure on another machine says why.
                    let unfiltered = search_as(
                        principal,
                        &store,
                        serde_json::json!({ "namespace": ns, "query": QUERY, "mode": mode, "limit": 3 }),
                    )
                    .await;
                    let stored = store.get(ns, "governing-rule").await;
                    let neighbors: Vec<_> = store
                        .list_edges(ns)
                        .await
                        .map(|edges| {
                            edges
                                .into_iter()
                                .filter(|(from, _, to, _)| {
                                    !from.starts_with("filler-") && !to.starts_with("filler-")
                                })
                                .map(|(from, rel, to, _)| format!("{from} -{rel}-> {to}"))
                                .collect()
                        })
                        .unwrap_or_default();
                    panic!(
                        "{principal} {mode}: {reply}\n--- unfiltered: {}\n--- rule row: {stored:?}\n--- edges: {neighbors:?}",
                        unfiltered.chars().take(2000).collect::<String>()
                    );
                }
                assert!(
                    !reply.contains("Memory ID: governed-fact"),
                    "{principal} {mode}: {reply}"
                );
                assert!(
                    !reply.contains("filler-fact"),
                    "{principal} {mode}: {reply}"
                );
            }
        }
    });
}

/// Hybrid search for rules: the handler asks the store for 100 rows, so 100
/// rows seed graph expansion. 99 facts, then `governed-fact`, lie closer than
/// four rules; 1,100 more facts keep `governing-rule` (which governs
/// `governed-fact`) off the page. The rules the reply keeps rank where the
/// page ranked them (101 to 104), not 1 to 4, so the 100 closest facts are
/// the seeds and the governing rule is found.
#[test]
fn kept_rows_rank_with_dropped_seeds_on_one_scale() {
    block_on(async {
        let ns = "probe";
        let (store, tilt) = store_and_tilt(ns).await;
        let mut fact = payload(NO_KEYWORD);
        fact.memory_type = "fact".to_string();
        // An ordinary write first records the store's embedding identity.
        store
            .upsert(ns, "governed-fact", tilt(0.02), fact.clone())
            .await
            .unwrap();
        lb(&store)
            .create_rows_for_test(ns, "closer-fact", 99, &tilt(0.0), &fact)
            .await
            .unwrap();
        lb(&store)
            .create_rows_for_test(ns, "near-rule", 4, &tilt(0.1), &payload(NO_KEYWORD))
            .await
            .unwrap();
        lb(&store)
            .create_rows_for_test(ns, "filler-fact", 1100, &tilt(0.2), &fact)
            .await
            .unwrap();
        let mut rule = payload(NO_KEYWORD);
        rule.metadata = serde_json::json!({ "governs": ["governed-fact"] });
        store
            .upsert(ns, "governing-rule", tilt(0.5), rule)
            .await
            .unwrap();
        for principal in ["admin", "bob"] {
            let args = serde_json::json!({
                "namespace": ns,
                "query": QUERY,
                "mode": "hybrid",
                "memory_types": ["rule"],
            });
            let reply = search_as(principal, &store, args).await;
            assert!(reply.contains("governing-rule"), "{principal}: {reply}");
        }
    });
}

/// Vector mode, `auth` without child domains: the keyword blend must not
/// bring back a `tls` rule the vector filter left out.
#[test]
fn the_vector_keyword_blend_keeps_child_domain_rows_out() {
    block_on(async {
        let ns = "probe";
        let (store, tilt) = store_and_tilt(ns).await;
        let entries = vec![
            serde_json::json!({"slug": "auth", "parent": null, "aliases": [], "concept_iri": null}),
            serde_json::json!({"slug": "tls", "parent": "auth", "aliases": [], "concept_iri": null}),
        ];
        let mut registry = payload("Domain registry");
        registry.memory_type = "fact".to_string();
        registry.metadata = crate::registry::registry_metadata_v2(&entries);
        store
            .upsert(
                ns,
                &crate::registry::registry_row_id(ns),
                tilt(1.0),
                registry,
            )
            .await
            .unwrap();
        let mut auth = payload(NO_KEYWORD);
        auth.metadata = serde_json::json!({ "domain": "auth" });
        store
            .upsert(ns, "auth-rule", tilt(0.01), auth)
            .await
            .unwrap();
        let mut tls = payload(QUERY);
        tls.metadata = serde_json::json!({ "domain": "tls" });
        store.upsert(ns, "tls-rule", tilt(0.2), tls).await.unwrap();
        let args = serde_json::json!({
            "namespace": ns,
            "query": QUERY,
            "mode": "vector",
            "domain": "auth",
            "domain_expansion": false,
        });
        let bob = search_as("bob", &store, args.clone()).await;
        assert!(bob.contains("auth-rule"), "{bob}");
        assert!(!bob.contains("tls-rule"), "{bob}");
        // With child domains the keyword match is welcome.
        let mut expanded = args;
        expanded["domain_expansion"] = serde_json::json!(true);
        let bob = search_as("bob", &store, expanded).await;
        assert!(bob.contains("tls-rule"), "{bob}");
    });
}
