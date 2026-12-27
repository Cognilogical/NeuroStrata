//! Hybrid and vector search through the handler: rows chosen by meaning, and
//! rows the caller may not read.

use super::*;

pub(super) struct StubEmbedder;

#[async_trait::async_trait]
impl Embedder for StubEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let mut v = vec![0.0f32; 4];
        for (i, b) in text.bytes().enumerate() {
            v[i % 4] += b as f32;
        }
        // A whole-number array binds as INTEGER[] in ARRAY_DISTANCE; keep it FLOAT[].
        for (i, x) in v.iter_mut().enumerate() {
            *x += (i as f32 + 1.0) * 0.001;
        }
        Ok(v)
    }
    fn dimensions(&self) -> usize {
        4
    }
}

pub(super) const QUERY: &str = "deploy pipeline checklist";
pub(super) const NO_KEYWORD: &str = "Ship releases only after the owner signs off.";

pub(super) fn payload(content: &str) -> MemoryPayload {
    MemoryPayload {
        content: content.to_string(),
        user_id: "tester".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: serde_json::json!({}),
    }
}

/// A rule only alice may read, owned by kenton.
fn restricted(content: &str) -> MemoryPayload {
    let mut p = payload(content);
    p.user_id = "kenton".to_string();
    p.metadata = serde_json::json!({ "visible_to": ["alice"] });
    p
}

/// A fresh store, and a map from an angle to a vector that far from the query.
pub(super) async fn store_and_tilt(ns: &str) -> (Arc<dyn VectorStore>, impl Fn(f32) -> Vec<f32>) {
    let dir = std::env::temp_dir().join(format!("ns-meaning-{}", uuid::Uuid::new_v4()));
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
    );
    store.init(ns).await.expect("create the schema");
    let q = StubEmbedder.embed(QUERY).await.unwrap();
    let norm = |v: Vec<f32>| {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.into_iter().map(|x| x / n).collect::<Vec<f32>>()
    };
    let qn = norm(q);
    let e = [0.0f32, 0.0, 0.0, 1.0];
    let dot: f32 = qn.iter().zip(e).map(|(a, b)| a * b).sum();
    let o = norm(e.iter().zip(&qn).map(|(b, a)| b - dot * a).collect());
    let tilt = move |theta: f32| -> Vec<f32> {
        qn.iter()
            .zip(&o)
            .map(|(a, b)| theta.cos() * a + theta.sin() * b)
            .collect()
    };
    (store, tilt)
}

/// Twelve rows matched by both the meaning and the keyword list, half facts.
async fn seed_dual_track(store: &Arc<dyn VectorStore>, ns: &str, tilt: &impl Fn(f32) -> Vec<f32>) {
    for i in 0..12 {
        let mut p = payload(&format!("deploy pipeline checklist step {i}"));
        if i % 2 == 0 {
            p.memory_type = "fact".to_string();
        }
        let id = format!("both-{i}");
        store
            .upsert(ns, &id, tilt(0.3 + 0.02 * i as f32), p)
            .await
            .unwrap();
    }
}

pub(super) async fn search_as(
    principal: &str,
    store: &Arc<dyn VectorStore>,
    args: serde_json::Value,
) -> String {
    crate::server::with_authenticated_principal_for_test(
        principal,
        handle_search_memory(args, Arc::new(StubEmbedder), store.clone()),
    )
    .await
}

/// Through the handler with a type filter: the two rules closest by meaning,
/// with no keyword match, survive rows found by both lists and two closer
/// facts, and the reply shows no ranking tag.
#[tokio::test]
async fn search_handler_keeps_the_closest_rule_by_meaning_after_type_filter() {
    let ns = "probe";
    let (store, tilt) = store_and_tilt(ns).await;
    seed_dual_track(&store, ns, &tilt).await;
    for (id, theta, memory_type) in [
        ("closer-fact-a", 0.002, "fact"),
        ("closer-fact-b", 0.004, "fact"),
        ("closest-rule", 0.01, "rule"),
        ("second-rule", 0.012, "rule"),
    ] {
        let mut p = payload(NO_KEYWORD);
        p.memory_type = memory_type.to_string();
        store.upsert(ns, id, tilt(theta), p).await.unwrap();
    }
    let text = handle_search_memory(
        serde_json::json!({
            "namespace": ns,
            "query": QUERY,
            "memory_types": ["rule"],
        }),
        Arc::new(StubEmbedder),
        store,
    )
    .await;
    assert!(text.contains("closest-rule"), "{text}");
    assert!(text.contains("second-rule"), "{text}");
    assert!(!text.contains("meaning-"), "{text}");
}

/// In hybrid and vector modes a rule restricted with `visible_to` reaches
/// only the principals who may read it: a listed reader and its owner.
#[tokio::test]
async fn hybrid_and_vector_search_hide_a_row_the_caller_may_not_read() {
    let ns = "probe";
    let (store, tilt) = store_and_tilt(ns).await;
    store
        .upsert(ns, "secret-rule", tilt(0.01), restricted(NO_KEYWORD))
        .await
        .unwrap();
    store
        .upsert(ns, "open-rule", tilt(0.05), payload(NO_KEYWORD))
        .await
        .unwrap();
    for mode in ["hybrid", "vector"] {
        let args = serde_json::json!({ "namespace": ns, "query": QUERY, "mode": mode });
        let bob = search_as("bob", &store, args.clone()).await;
        assert!(!bob.contains("secret-rule"), "{mode}: {bob}");
        assert!(bob.contains("open-rule"), "{mode}: {bob}");
        for reader in ["alice", "kenton"] {
            let text = search_as(reader, &store, args.clone()).await;
            assert!(text.contains("secret-rule"), "{mode} as {reader}: {text}");
        }
    }
}

/// Rows the caller may not read take none of the places kept for the rows
/// closest by meaning: they are dropped before the page is chosen, so the
/// readable rule further away still keeps its place.
#[tokio::test]
async fn an_unreadable_row_takes_no_place_kept_by_meaning() {
    let ns = "probe";
    let (store, tilt) = store_and_tilt(ns).await;
    seed_dual_track(&store, ns, &tilt).await;
    for (id, theta) in [("secret-a", 0.002), ("secret-b", 0.004)] {
        store
            .upsert(ns, id, tilt(theta), restricted(NO_KEYWORD))
            .await
            .unwrap();
    }
    store
        .upsert(ns, "open-rule", tilt(0.05), payload(NO_KEYWORD))
        .await
        .unwrap();
    let text = search_as(
        "bob",
        &store,
        serde_json::json!({
            "namespace": ns,
            "query": QUERY,
            "mode": "hybrid",
            "memory_types": ["rule"],
        }),
    )
    .await;
    assert!(text.contains("open-rule"), "{text}");
    assert!(!text.contains("secret-"), "{text}");
}

/// More closer unreadable rows than the first vector scan window holds still
/// leave bob the readable row further away: the scan widens past them.
#[tokio::test]
async fn unreadable_rows_do_not_use_up_the_vector_scan_through_the_handler() {
    let ns = "probe";
    let (store, tilt) = store_and_tilt(ns).await;
    // The handler asks the store for 100 rows, which scans 1000 first; recall
    // asks for 3 and scans 30. 1010 closer unreadable rows fill both windows.
    for i in 0..1010 {
        let mut p = restricted(NO_KEYWORD);
        p.metadata["domain"] = serde_json::json!("release-flow");
        let id = format!("secret-{i:04}");
        store
            .upsert(ns, &id, tilt(0.0001 * (i + 1) as f32), p)
            .await
            .unwrap();
    }
    let mut open = payload(NO_KEYWORD);
    open.metadata = serde_json::json!({ "domain": "release-flow" });
    store
        .upsert(ns, "open-rule", tilt(0.3), open)
        .await
        .unwrap();

    let args = serde_json::json!({ "namespace": ns, "query": QUERY, "mode": "vector" });
    let bob = search_as("bob", &store, args.clone()).await;
    assert!(bob.contains("open-rule"), "{bob}");
    assert!(!bob.contains("secret-"), "{bob}");
    let alice = search_as("alice", &store, args).await;
    assert!(alice.contains("secret-"), "{alice}");

    let root = std::env::temp_dir().join(format!("ns-recall-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let log_args = serde_json::json!({
        "content": QUERY,
        "project_root": root.display().to_string(),
        "tags": ["release-flow"],
        "namespace": ns,
    });
    let reply = crate::server::with_authenticated_principal_for_test(
        "bob",
        crate::buffer::handle_append_log(log_args, Arc::new(StubEmbedder), store.clone()),
    )
    .await;
    let _ = std::fs::remove_dir_all(&root);
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let ids: Vec<&str> = parsed["recalled"]
        .as_array()
        .expect("recalled field must be present")
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert_eq!(ids, ["open-rule"], "{reply}");
}

/// A scan that reaches its bound with too few rows the caller may read says
/// so in the reply, empty or not; a caller who may read the rows is not told.
#[tokio::test]
async fn a_scan_that_hits_its_bound_unread_says_so_in_the_reply() {
    let ns = "probe";
    let (store, tilt) = store_and_tilt(ns).await;
    let lb = crate::traits::VectorStore::as_any(store.as_ref())
        .downcast_ref::<crate::store::ladybug::LadybugStore>()
        .unwrap();
    // An ordinary write first records the store's embedding identity.
    store
        .upsert(ns, "secret-seed", tilt(0.0001), restricted(NO_KEYWORD))
        .await
        .unwrap();
    // The handler's first window is 1000 rows and its bound 4000: 4100 closer
    // unreadable rows fill every window.
    lb.create_rows_for_test(ns, "secret", 4100, &tilt(0.0001), &restricted(NO_KEYWORD))
        .await
        .unwrap();
    let line = "search_scan: incomplete";
    for mode in ["hybrid", "vector"] {
        let args = serde_json::json!({ "namespace": ns, "query": NO_KEYWORD, "mode": mode });
        let bob = search_as("bob", &store, args.clone()).await;
        assert!(
            bob.starts_with("No relevant memories found."),
            "{mode}: {bob}"
        );
        assert!(bob.contains(line), "{mode}: {bob}");
        let alice = search_as("alice", &store, args).await;
        assert!(alice.contains("secret-"), "{mode}: {alice}");
        assert!(!alice.contains(line), "{mode}: {alice}");
    }
    store
        .upsert(ns, "open-rule", tilt(0.3), payload(NO_KEYWORD))
        .await
        .unwrap();
    for mode in ["hybrid", "vector"] {
        let args = serde_json::json!({ "namespace": ns, "query": NO_KEYWORD, "mode": mode });
        let bob = search_as("bob", &store, args).await;
        assert!(bob.contains("open-rule"), "{mode}: {bob}");
        assert!(bob.contains(line), "{mode}: {bob}");
    }
}

/// Bob asks for rules. The first window holds five readable facts and rules
/// only alice may read; the one readable rule lies past it. The facts do not
/// count toward the page the reply shows, since the type filter drops them,
/// so the scan widens to the rule, and with the namespace read to its end
/// the reply does not say the scan was incomplete.
#[test]
fn rows_the_type_filter_drops_do_not_stop_a_widened_scan() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
        .block_on(async {
            let ns = "probe";
            let (store, tilt) = store_and_tilt(ns).await;
            let lb = crate::traits::VectorStore::as_any(store.as_ref())
                .downcast_ref::<crate::store::ladybug::LadybugStore>()
                .unwrap();
            for i in 0..5 {
                let mut fact = payload(NO_KEYWORD);
                fact.memory_type = "fact".to_string();
                let id = format!("open-fact-{i}");
                store.upsert(ns, &id, tilt(0.00005), fact).await.unwrap();
            }
            lb.create_rows_for_test(ns, "secret", 1495, &tilt(0.0001), &restricted(NO_KEYWORD))
                .await
                .unwrap();
            store
                .upsert(ns, "open-rule", tilt(0.3), payload(NO_KEYWORD))
                .await
                .unwrap();
            for mode in ["hybrid", "vector"] {
                let args = serde_json::json!({
                    "namespace": ns,
                    "query": QUERY,
                    "mode": mode,
                    "memory_types": ["rule"],
                });
                let bob = search_as("bob", &store, args).await;
                assert!(bob.contains("open-rule"), "{mode}: {bob}");
                assert!(!bob.contains("secret-"), "{mode}: {bob}");
                assert!(!bob.contains("open-fact-"), "{mode}: {bob}");
                assert!(!bob.contains("search_scan: incomplete"), "{mode}: {bob}");
            }
        });
}

/// A store that leaves `principal` unread hands bob a row only alice may
/// read; the handler's own read check keeps it out of every mode's reply,
/// while alice still sees it.
#[test]
fn the_handler_drops_rows_a_store_hands_back_unread() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime");
    runtime.block_on(async {
        let ns = "probe";
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        mock.set_search_ignores_reader(true);
        let store: Arc<dyn VectorStore> = mock;
        let vector = StubEmbedder.embed(QUERY).await.unwrap();
        store
            .upsert(ns, "hidden-rule", vector.clone(), restricted(QUERY))
            .await
            .unwrap();
        store
            .upsert(ns, "open-rule", vector, payload(QUERY))
            .await
            .unwrap();
        for mode in ["hybrid", "vector", "lexical-inhouse"] {
            let args = serde_json::json!({ "namespace": ns, "query": QUERY, "mode": mode });
            let bob = search_as("bob", &store, args.clone()).await;
            assert!(bob.contains("open-rule"), "{mode}: {bob}");
            assert!(!bob.contains("hidden-rule"), "{mode}: {bob}");
            let alice = search_as("alice", &store, args).await;
            assert!(alice.contains("hidden-rule"), "{mode}: {alice}");
        }
    });
}
