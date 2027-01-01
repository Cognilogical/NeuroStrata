//! How settled and returned request ids change what is owed.

use super::*;

#[cfg(test)]
#[tokio::test]
async fn golden_rules_pending_settle_forget() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    let pending = merged(tracked("p1"), json!({"pending": true}));
    assert_eq!(shown(&call(&store, &ledger, pending).await), one);
    let settle = merged(tracked("r2"), json!({"settled": ["p1"]}));
    let settled = call(&store, &ledger, settle).await;
    assert!(shown(&settled).is_empty(), "settled p1 holds it: {settled}");
    let forget = merged(tracked("r3"), json!({"forget_request": ["p1"]}));
    assert_eq!(
        shown(&call(&store, &ledger, forget).await),
        one,
        "given back"
    );
    // pending without request_id is refused with nothing applied.
    let refused = call(
        &store,
        &ledger,
        json!({"session_id": "s1", "pending": true}),
    )
    .await;
    assert_eq!(refused["ok"], json!(false));
    assert_eq!(refused["give_backs_applied"], json!(false));
}

/// `request_id: "*"` beside a give-back is refused before the give-back
/// runs: the delivered rule stays delivered.
#[cfg(test)]
#[tokio::test]
async fn golden_rules_wildcard_request_id_applies_nothing() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    assert_eq!(
        shown(&call(&store, &ledger, tracked("r1")).await),
        strings(&["gr-1"])
    );
    for id in ["*", " * ", "\t*\t"] {
        let args = json!({"session_id": "s1", "request_id": id, "forget_request": ["r1"]});
        let refused = call(&store, &ledger, args).await;
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(refused["give_backs_applied"], json!(false), "{refused}");
    }
    let after = call(&store, &ledger, tracked("r2")).await;
    assert!(shown(&after).is_empty(), "r1 still delivered: {after}");
}

/// A bare-string `settled` settles as the array form does.
#[tokio::test]
async fn golden_rules_settled_string_settles_like_array() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let pending = merged(tracked("p1"), json!({"pending": true}));
    assert_eq!(
        shown(&call(&store, &ledger, pending).await),
        strings(&["gr-1"])
    );
    let settle = merged(tracked("r2"), json!({"settled": " p1 "}));
    let settled = call(&store, &ledger, settle).await;
    assert!(
        shown(&settled).is_empty(),
        "string settled holds it: {settled}"
    );
}

#[tokio::test]
async fn golden_rules_pending_not_held_until_settled() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    let pending = merged(tracked("p1"), json!({"pending": true}));
    assert_eq!(shown(&call(&store, &ledger, pending).await), one);
    // Inside the settle window a pending delivery does not count.
    let again = merged(tracked("p2"), json!({"pending": true}));
    assert_eq!(shown(&call(&store, &ledger, again).await), one);
}

#[tokio::test]
async fn golden_rules_settle_before_record_noop() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    let hook_ledger = ledger.clone();
    let _hook = set_before_record_hook(move || hook_ledger.settle(&scope(), "p1"));
    let pending = merged(tracked("p1"), json!({"pending": true}));
    assert_eq!(shown(&call(&store, &ledger, pending).await), one);
    // The early settle did nothing: p1 is still pending, so not held.
    assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), one);
}

#[cfg(test)]
#[tokio::test]
async fn golden_rules_unknown_id_mark_blocks_record() {
    let one = strings(&["gr-1"]);
    // Given back while in flight: the reply records nothing.
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let hook_ledger = ledger.clone();
    let hook = set_before_record_hook(move || hook_ledger.forget_request(&scope(), "r1"));
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    drop(hook);
    assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), one);
    // Given back before it was sent: the mark stops its later record.
    let ledger = started();
    let mark = json!({"session_id": "s1", "give_back_only": true, "forget_request": "r9"});
    assert_ok(&call(&store, &ledger, mark).await, true);
    assert_eq!(shown(&call(&store, &ledger, tracked("r9")).await), one);
    assert_eq!(shown(&call(&store, &ledger, tracked("r10")).await), one);
}

/// Each call sends one of the short rules.
fn one_at_a_time(request: &str) -> Value {
    merged(tracked(request), json!({"max_bytes": 22}))
}

#[tokio::test]
async fn golden_rules_mixed_batch() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let r1 = call(&store, &ledger, one_at_a_time("r1")).await;
    assert_eq!(shown(&r1), strings(&["gr-1"]));
    let r2 = call(&store, &ledger, one_at_a_time("r2")).await;
    assert_eq!(shown(&r2), strings(&["gr-2"]));
    let mixed = merged(
        tracked("r3"),
        json!({"forget_request": ["r1", "never-sent"]}),
    );
    let reply = call(&store, &ledger, mixed).await;
    assert_ok(&reply, true);
    assert_eq!(
        shown(&reply),
        strings(&["gr-1", "gr-3"]),
        "r1 back, r2 held"
    );
}

/// Fills `scope()`'s request cap with give-up marks, evicting the oldest.
fn fill_request_cap(ledger: &DeliveredLedger) {
    for i in 0..4096 {
        ledger.forget_request(&scope(), &format!("m{i}"));
    }
}

#[tokio::test]
async fn golden_rules_eviction_settled_vs_pending() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    // Settled: evicted past the cap, its keys stay held for good.
    let ledger = started();
    call(&store, &ledger, tracked("r1")).await;
    fill_request_cap(&ledger);
    let forget = merged(tracked("r2"), json!({"forget_request": ["r1"]}));
    let reply = call(&store, &ledger, forget).await;
    assert!(
        shown(&reply).is_empty(),
        "evicted settled stays held: {reply}"
    );
    // Pending: evicted before it settled, its keys stop counting.
    let ledger = started();
    let pending = merged(tracked("p1"), json!({"pending": true}));
    call(&store, &ledger, pending).await;
    fill_request_cap(&ledger);
    let settle = merged(tracked("r3"), json!({"settled": ["p1"]}));
    let reply = call(&store, &ledger, settle).await;
    assert_eq!(
        shown(&reply),
        strings(&["gr-1"]),
        "evicted pending released"
    );
}

#[cfg(test)]
#[tokio::test]
async fn golden_rules_give_back_only() {
    let (_tmp, inner) = temp_store().await;
    pinned(&inner, "gr-1", "one").await;
    let ledger = started();
    call(&inner, &ledger, tracked("r1")).await;
    // A case variant, and a store whose catalog, global and pinned reads fail.
    let mut fs = FailStore::wrap(inner.clone());
    fs.fail_namespaces = true;
    fs.fail_list.lock().unwrap().insert("global".to_string());
    fs.fail_pinned.lock().unwrap().insert(NS.to_uppercase());
    let store: Arc<dyn VectorStore> = Arc::new(fs);
    let args = json!({
        "namespace": NS.to_uppercase(), "session_id": "s1",
        "give_back_only": true, "forget_request": ["r1"]
    });
    let reply = call(&store, &ledger, args).await;
    assert_ok(&reply, true);
    assert!(
        shown(&reply).is_empty() && not_shown(&reply).is_empty(),
        "{reply}"
    );
    let next = call(&inner, &ledger, tracked("r2")).await;
    assert_eq!(shown(&next), strings(&["gr-1"]));
}

#[cfg(test)]
#[tokio::test]
async fn golden_rules_give_backs_applied_matrix() {
    let (_tmp, inner) = temp_store().await;
    pinned(&inner, "gr-1", "one").await;
    let ledger = started();
    let refused = call(&inner, &ledger, json!({"session_id": "s1", "max_bytes": 0})).await;
    assert_eq!(refused["ok"], json!(false));
    assert_eq!(refused["give_backs_applied"], json!(false));
    let untracked = call(&inner, &ledger, json!({"forget_request": ["x"]})).await;
    assert_ok(&untracked, false);
    assert_ok(&call(&inner, &ledger, tracked("r1")).await, true);
    let fs = FailStore::wrap(inner.clone());
    fs.fail_list.lock().unwrap().insert("global".to_string());
    let store: Arc<dyn VectorStore> = Arc::new(fs);
    let failed = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(failed["ok"], json!(false));
    assert_eq!(failed["give_backs_applied"], json!(true));
    assert_eq!(failed["trigger"], json!("golden_rules"));
    // A notification (no JSON-RPC id): nothing touched.
    let reply = golden_rules_plan(&args_with(tracked("r3")), &inner, &ledger, false).await;
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_ok(&reply, false);
    assert!(shown(&reply).is_empty() && not_shown(&reply).is_empty());
    assert_eq!(
        shown(&call(&inner, &ledger, tracked("r4")).await),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn golden_rules_reused_request_id() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let r1 = call(&store, &ledger, one_at_a_time("r1")).await;
    assert_eq!(shown(&r1), strings(&["gr-1"]));
    let r2 = call(&store, &ledger, one_at_a_time("r2")).await;
    assert_eq!(shown(&r2), strings(&["gr-2"]));
    // Reusing r1 replaces its earlier record: gr-1 is owed again.
    let reused = call(&store, &ledger, one_at_a_time("r1")).await;
    assert_eq!(shown(&reused), strings(&["gr-3"]));
    let r4 = call(&store, &ledger, one_at_a_time("r4")).await;
    assert_eq!(shown(&r4), strings(&["gr-1"]));
}

#[tokio::test]
async fn golden_rules_empty_reused_call_keeps_record() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    assert!(shown(&call(&store, &ledger, tracked("r1")).await).is_empty());
    let forget = merged(tracked("r2"), json!({"forget_request": "r1"}));
    let reply = call(&store, &ledger, forget).await;
    assert_eq!(shown(&reply), one, "r1 still held its record");
}

/// Documented (ek10): a give-back sent while the session is ended is
/// untracked and not applied; once the request has left the ledger (an
/// hour's expiry, stood in for here by the 4,096-request cap, since the
/// ledger clock cannot be moved from outside `delivered.rs`), a resumed
/// give-back finds nothing and the keys stay held.
#[tokio::test]
async fn golden_rules_end_untracked_give_back_expired_resume() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    call(&store, &ledger, tracked("r1")).await;
    ledger.end_session(&scope());
    let give_back = merged(
        tracked("r2"),
        json!({"give_back_only": true, "forget_request": ["r1"]}),
    );
    assert_ok(&call(&store, &ledger, give_back.clone()).await, false);
    ledger.begin_session_epoch(&scope(), EpochStart::Resume);
    fill_request_cap(&ledger);
    assert_ok(&call(&store, &ledger, give_back).await, true);
    assert!(shown(&call(&store, &ledger, tracked("r3")).await).is_empty());
}

#[tokio::test]
async fn golden_rules_failed_reads_record_nothing() {
    let (_tmp, inner) = temp_store().await;
    pinned(&inner, "gr-1", "one").await;
    global_rule(&inner, "g-1", "RULE: global one").await;
    for failing in ["global", NS] {
        let ledger = started();
        let first = call(&inner, &ledger, one_at_a_time("r1")).await;
        assert_eq!(shown(&first), strings(&["gr-1"]));
        let fs = FailStore::wrap(inner.clone());
        if failing == "global" {
            fs.fail_list.lock().unwrap().insert("global".to_string());
        } else {
            fs.fail_pinned.lock().unwrap().insert(NS.to_string());
        }
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let args = merged(tracked("r2"), json!({"forget_request": ["r1"]}));
        let failed = call(&store, &ledger, args).await;
        assert_eq!(
            failed,
            json!({
                "ok": false,
                "error": "Golden Rules could not be read",
                "give_backs_applied": true,
                "trigger": "golden_rules"
            }),
            "{failing}"
        );
        // The give-back stayed applied and nothing new was recorded.
        let next = call(&inner, &ledger, tracked("r3")).await;
        assert_eq!(shown(&next), strings(&["gr-1", "g-1"]), "{failing}");
    }
}
