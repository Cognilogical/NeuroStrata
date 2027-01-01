//! The `whole_list` request.

use super::*;

async fn five_large_rules() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
    let (tmp, store) = temp_store().await;
    for i in 1..=5 {
        let id = format!("r{i}");
        pinned(&store, &id, &sized(&id, 2000)).await;
    }
    (tmp, store)
}

fn assert_whole_list_refused(reply: &Value, field: &str) {
    assert_eq!(reply["ok"], json!(false), "{reply}");
    let error = reply["error"].as_str().expect("error");
    assert!(error.contains("whole_list"), "{reply}");
    assert!(error.contains(field), "{reply}");
    assert!(reply.get("whole_list").is_none(), "{reply}");
}

#[tokio::test]
async fn whole_list_returns_every_rule_past_the_budget() {
    let (_tmp, store) = five_large_rules().await;
    let listed: Vec<String> = rows(&store).await.iter().map(|r| r.id.clone()).collect();
    assert_eq!(listed.len(), 5);
    let reply = call(
        &store,
        &started(),
        json!({"stateless": true, "whole_list": true}),
    )
    .await;
    assert_ok(&reply, false);
    assert_eq!(shown(&reply), listed);
    assert!(not_shown(&reply).is_empty(), "{reply}");
    assert_eq!(reply["whole_list"], json!(true), "{reply}");
    for rule in reply["golden_rules"].as_array().expect("rules") {
        assert_eq!(rule["text"].as_str().expect("text").len(), 2000, "{rule}");
    }
}

/// Naming a session does not make the call tracked: a later tracked call
/// still owes every rule.
#[tokio::test]
async fn whole_list_with_a_session_records_nothing() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let listed = call(
        &store,
        &ledger,
        merged(
            tracked("r1"),
            json!({"stateless": true, "whole_list": true}),
        ),
    )
    .await;
    assert_ok(&listed, false);
    assert_eq!(shown(&listed).len(), 3, "{listed}");
    let next = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(shown(&next), shown(&listed), "{next}");
}

#[tokio::test]
async fn whole_list_hides_a_restricted_rule() {
    let (_tmp, store) = store_with_restricted().await;
    let ledger = DeliveredLedger::default();
    let list = json!({"stateless": true, "whole_list": true});
    let reply = call_as("bob-gr", &store, &ledger, list.clone()).await;
    assert_eq!(shown(&reply), strings(&["gr-1"]), "{reply}");
    let encoded = reply.to_string();
    assert!(
        !encoded.contains("secret")
            && !encoded.contains(SECRET_PROJ)
            && !encoded.contains(SECRET_GLOBAL),
        "{encoded}"
    );
    let reply = call_as("alice-gr", &store, &ledger, list).await;
    assert_eq!(shown(&reply).len(), 3, "{reply}");
}

/// A tracked whole list, pending under `request`.
fn whole_pending(request: &str) -> Value {
    merged(
        tracked(request),
        json!({"whole_list": true, "pending": true, "reports_resets": true}),
    )
}

fn after(request: &str, control: Value) -> Value {
    merged(
        tracked(request),
        merged(control, json!({"reports_resets": true})),
    )
}

#[tokio::test]
async fn a_tracked_whole_list_settles_whole() {
    let (_tmp, store) = five_large_rules().await;
    let ledger = DeliveredLedger::default();
    let reply = call(&store, &ledger, whole_pending("w1")).await;
    assert_ok(&reply, true);
    assert_eq!(reply["whole_list"], json!(true), "{reply}");
    assert_eq!(reply["tracked"], json!(true), "{reply}");
    assert_eq!(shown(&reply).len(), 5, "{reply}");
    // Pending until it is settled: another call is still owed rules.
    let early = call(
        &store,
        &ledger,
        merged(whole_pending("e"), json!({"whole_list": false})),
    );
    assert_eq!(shown(&early.await).len(), 3);
    let next = call(&store, &ledger, after("n1", json!({"settled": "w1"}))).await;
    assert!(
        shown(&next).is_empty() && not_shown(&next).is_empty(),
        "{next}"
    );
    // Held rules come back too: the list is whole whatever the context holds.
    let again = call(&store, &ledger, whole_pending("w2")).await;
    assert_eq!(shown(&again), shown(&reply), "{again}");
    // Giving that copy back leaves what the first request recorded.
    let next = call(
        &store,
        &ledger,
        after("n2", json!({"forget_request": "w2"})),
    )
    .await;
    assert!(shown(&next).is_empty(), "{next}");
}

#[tokio::test]
async fn a_tracked_whole_list_given_back_is_owed_again() {
    let (_tmp, store) = three_rules().await;
    let ledger = DeliveredLedger::default();
    let args = merged(whole_pending("w1"), json!({"pending": false}));
    let reply = call(&store, &ledger, args).await;
    let held = call(&store, &ledger, after("n1", json!({}))).await;
    assert!(shown(&held).is_empty(), "{held}");
    let next = call(
        &store,
        &ledger,
        after("n2", json!({"forget_request": "w1"})),
    )
    .await;
    assert_eq!(shown(&next), shown(&reply), "{next}");
}

/// The list belongs to the epoch its call started in: settled after a
/// compaction that came during the read, or after the reply, it holds nothing.
#[tokio::test]
async fn a_tracked_whole_list_settled_after_a_compaction_holds_nothing() {
    for during_the_read in [true, false] {
        let (_tmp, store) = three_rules().await;
        let ledger = DeliveredLedger::default();
        let failing = Arc::new(FailStore::wrap(store.clone()));
        if during_the_read {
            *failing.after_pinned.lock().unwrap() = Some(compact_on(&ledger));
        }
        let reading: Arc<dyn VectorStore> = failing;
        let reply = call(&reading, &ledger, whole_pending("w1")).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        assert_eq!(reply["whole_list"], json!(true), "{reply}");
        if !during_the_read {
            compact_on(&ledger)();
        }
        let next = call(&store, &ledger, after("n1", json!({"settled": "w1"}))).await;
        assert_eq!(shown(&next), shown(&reply), "{during_the_read}: {next}");
    }
}

#[tokio::test]
async fn a_tracked_whole_list_leaves_skipped_rules_owed() {
    let (_tmp, store) = three_rules().await;
    let ledger = DeliveredLedger::default();
    let args = merged(whole_pending("w1"), json!({"skip": ["gr-2", "unknown"]}));
    let reply = call(&store, &ledger, args).await;
    assert_eq!(shown(&reply).len(), 2, "{reply}");
    assert_eq!(not_shown(&reply), strings(&["gr-2"]), "{reply}");
    let next = call(&store, &ledger, after("n1", json!({"settled": "w1"}))).await;
    assert_eq!(shown(&next), strings(&["gr-2"]), "{next}");
}

#[tokio::test]
async fn whole_list_refuses_max_bytes() {
    let (_tmp, store) = temp_store().await;
    for stateless in [true, false] {
        let extra = json!({"stateless": stateless, "whole_list": true, "max_bytes": 6500});
        let reply = call(&store, &started(), extra).await;
        assert_whole_list_refused(&reply, "max_bytes");
    }
}

#[tokio::test]
async fn whole_list_must_be_a_boolean() {
    let (_tmp, store) = temp_store().await;
    for bad in [json!("yes"), json!(1), Value::Null] {
        let extra = json!({"stateless": true, "whole_list": bad});
        let reply = call(&store, &started(), extra).await;
        assert_whole_list_refused(&reply, "boolean");
    }
}

#[tokio::test]
async fn without_whole_list_the_reply_is_unchanged() {
    let (_tmp, store) = five_large_rules().await;
    for extra in [
        json!({"stateless": true}),
        json!({"stateless": true, "whole_list": false}),
        // Asked for, but a give-back reads no list to apply it to.
        json!({"stateless": true, "whole_list": true, "give_back_only": true}),
    ] {
        let reply = call(&store, &started(), extra).await;
        assert_ok(&reply, false);
        assert!(reply.get("whole_list").is_none(), "{reply}");
    }
    let reply = call(&store, &started(), json!({"stateless": true})).await;
    assert_eq!(shown(&reply).len(), 3, "{reply}");
    assert_eq!(not_shown(&reply).len(), 2, "{reply}");
}
