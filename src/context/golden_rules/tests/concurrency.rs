//! Calls, reports and give-backs that overlap in time.

use super::*;
use crate::store::ladybug::as_current_caller;

/// A store over `inner` whose pinned reads wait at the gate while it is on.
fn gated(inner: &Arc<dyn VectorStore>) -> (Arc<FailStore>, Arc<dyn VectorStore>) {
    let fs = Arc::new(FailStore::wrap(inner.clone()));
    fs.gate_on.store(true, SeqCst);
    let store: Arc<dyn VectorStore> = fs.clone();
    (fs, store)
}

/// Waits until `n` pinned reads have reached the gate.
async fn wait_arrivals(fs: &FailStore, n: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while fs.arrivals.load(SeqCst) < n {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the calls reached the gate");
}

fn spawn_call(
    store: &Arc<dyn VectorStore>,
    ledger: &DeliveredLedger,
    extra: Value,
) -> tokio::task::JoinHandle<Value> {
    let (store, ledger) = (store.clone(), ledger.clone());
    tokio::spawn(as_current_caller(async move {
        call(&store, &ledger, extra).await
    }))
}

/// Three 3,000-byte rules: two fit one default reply.
async fn three_big() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
    let (tmp, store) = temp_store().await;
    for id in ["gr-1", "gr-2", "gr-3"] {
        pinned(&store, id, &sized(id, 3000)).await;
    }
    (tmp, store)
}

/// Every rule of `three_big` in exactly one of `replies`.
fn assert_each_once(replies: &[Vec<String>]) {
    let mut all: Vec<String> = replies.iter().flatten().cloned().collect();
    let count = all.len();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), count, "a rule in two replies: {replies:?}");
    assert_eq!(all, strings(&["gr-1", "gr-2", "gr-3"]), "{replies:?}");
}

#[tokio::test]
async fn golden_rules_concurrent_non_pending_once() {
    let (_tmp, inner) = three_big().await;
    let ledger = started();
    let (fs, store) = gated(&inner);
    let a = spawn_call(&store, &ledger, tracked("r1"));
    let b = spawn_call(&store, &ledger, tracked("r2"));
    wait_arrivals(&fs, 2).await;
    fs.gate.add_permits(2);
    let (a, b) = (a.await.expect("a"), b.await.expect("b"));
    let later = call(&inner, &ledger, tracked("r3")).await;
    assert!(shown(&later).is_empty(), "{later}");
    assert_each_once(&[shown(&a), shown(&b)]);
}

/// Two pending calls before settlement can both send a rule (a second
/// copy, by the ledger's design); once settled, neither this trigger,
/// claim nor file touch sends it again.
#[cfg(test)]
#[tokio::test]
async fn golden_rules_pending_duplicates_until_settled() {
    let (_tmp, inner) = temp_store().await;
    put(
        &inner,
        NS,
        "gr-1",
        "rule",
        "line one\nline two",
        governed_meta(),
    )
    .await;
    let task = create_task(&inner, &DeliveredLedger::default(), json!({})).await;
    let task_id = task["id"].as_str().expect("task id").to_string();
    let ledger = started();
    let (fs, store) = gated(&inner);
    let pending = |r: &str| merged(tracked(r), json!({"pending": true}));
    let a = spawn_call(&store, &ledger, pending("p1"));
    let b = spawn_call(&store, &ledger, pending("p2"));
    wait_arrivals(&fs, 2).await;
    fs.gate.add_permits(2);
    let one = strings(&["gr-1"]);
    assert_eq!(shown(&a.await.expect("a")), one);
    assert_eq!(shown(&b.await.expect("b")), one);
    let settle = merged(tracked("r3"), json!({"settled": ["p1", "p2"]}));
    let settled = call(&inner, &ledger, settle).await;
    assert!(shown(&settled).is_empty(), "{settled}");
    let again = call(&inner, &ledger, tracked("r4")).await;
    assert!(
        shown(&again).is_empty() && not_shown(&again).is_empty(),
        "{again}"
    );
    let claimed = claim_task(&inner, &ledger, &task_id, json!({})).await;
    let (golden, held) = context_golden(&claimed);
    assert!(!golden.contains(&one[0]), "{claimed}");
    assert!(held.contains(&one[0]), "{claimed}");
    let touched = touch(&inner, &ledger, json!({"session_id": "s1"})).await;
    assert_eq!(touched["already_delivered"], json!(["gr-1"]), "{touched}");
}

/// Runs `waiter` until its pinned read waits at the gate, then `racer`
/// to completion with the gate off, then lets `waiter` finish. Returns
/// (waiter's reply, racer's reply).
async fn race<W, R>(fs: &FailStore, waiter: W, racer: R) -> (Value, Value)
where
    W: std::future::Future<Output = Value> + Send + 'static,
    R: std::future::Future<Output = Value>,
{
    let waiting = tokio::spawn(as_current_caller(waiter));
    wait_arrivals(fs, 1).await;
    fs.gate_on.store(false, SeqCst);
    let raced = racer.await;
    fs.gate.add_permits(1);
    (waiting.await.expect("waiter"), raced)
}

#[tokio::test]
async fn golden_rules_races_claim_both_orders() {
    for trigger_waits in [true, false] {
        let (_tmp, inner) = three_big().await;
        let task = create_task(&inner, &DeliveredLedger::default(), json!({})).await;
        let task_id = task["id"].as_str().expect("task id").to_string();
        let ledger = started();
        let (fs, store) = gated(&inner);
        let claim = {
            let (store, ledger) = (store.clone(), ledger.clone());
            async move { claim_task(&store, &ledger, &task_id, json!({})).await }
        };
        let trigger = {
            let (store, ledger) = (store.clone(), ledger.clone());
            async move { call(&store, &ledger, tracked("r1")).await }
        };
        let (trigger, claimed) = if trigger_waits {
            race(&fs, trigger, claim).await
        } else {
            let (claimed, trigger) = race(&fs, claim, trigger).await;
            (trigger, claimed)
        };
        let later = call(&inner, &ledger, tracked("r2")).await;
        let last = call(&inner, &ledger, tracked("r3")).await;
        assert!(
            shown(&last).is_empty(),
            "trigger_waits={trigger_waits}: {last}"
        );
        // The trigger sends every rule once. The claim leaves out what the
        // trigger sent before it; what it sent first, the trigger repeats.
        assert_each_once(&[shown(&trigger), shown(&later)]);
        let golden = context_golden(&claimed).0;
        if trigger_waits {
            assert_eq!(golden, shown(&trigger), "{claimed}");
        } else {
            assert_each_once(&[shown(&trigger), golden]);
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn golden_rules_races_create_both_orders() {
    for trigger_waits in [true, false] {
        let (_tmp, inner) = three_big().await;
        let ledger = started();
        let (fs, store) = gated(&inner);
        let create = {
            let (store, ledger) = (store.clone(), ledger.clone());
            async move { create_task(&store, &ledger, json!({"session_id": "s1"})).await }
        };
        let trigger = {
            let (store, ledger) = (store.clone(), ledger.clone());
            async move { call(&store, &ledger, tracked("r1")).await }
        };
        let (trigger, created) = if trigger_waits {
            race(&fs, trigger, create).await
        } else {
            let (created, trigger) = race(&fs, create, trigger).await;
            (trigger, created)
        };
        let later = call(&inner, &ledger, tracked("r2")).await;
        let last = call(&inner, &ledger, tracked("r3")).await;
        assert!(
            shown(&last).is_empty(),
            "trigger_waits={trigger_waits}: {last}"
        );
        // The trigger sends every rule once. The creation leaves out what the
        // trigger sent before it; what it sent first, the trigger repeats.
        assert_each_once(&[shown(&trigger), shown(&later)]);
        let golden = context_golden(&created).0;
        if trigger_waits {
            assert_eq!(golden, shown(&trigger), "{created}");
        } else {
            assert_each_once(&[shown(&trigger), golden]);
        }
    }
}

/// Two small rules, gr-1 already held on session s1.
async fn one_held() -> (tempfile::TempDir, Arc<dyn VectorStore>, DeliveredLedger) {
    let (tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    pinned(&store, "gr-2", "two").await;
    let ledger = started();
    let first = merged(tracked("r1"), json!({"max_bytes": 15}));
    assert_eq!(
        shown(&call(&store, &ledger, first).await),
        strings(&["gr-1"])
    );
    (tmp, store, ledger)
}

#[tokio::test]
async fn golden_rules_compaction_during_resolution() {
    let (_tmp, inner, ledger) = one_held().await;
    let fs = FailStore::wrap(inner.clone());
    *fs.on_namespaces.lock().unwrap() = Some(compact_on(&ledger));
    let store: Arc<dyn VectorStore> = Arc::new(fs);
    let both = strings(&["gr-1", "gr-2"]);
    let reply = call(&store, &ledger, tracked("r2")).await;
    assert_ok(&reply, true);
    assert_eq!(shown(&reply), both, "the rerun carries every rule");
    // Nothing was recorded in the new epoch.
    assert_eq!(shown(&call(&inner, &ledger, tracked("r3")).await), both);
}

#[tokio::test]
async fn golden_rules_compaction_before_epoch_check() {
    let (_tmp, inner, ledger) = one_held().await;
    let fs = FailStore::wrap(inner.clone());
    *fs.after_pinned.lock().unwrap() = Some(compact_on(&ledger));
    let store: Arc<dyn VectorStore> = Arc::new(fs);
    let both = strings(&["gr-1", "gr-2"]);
    let reply = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(shown(&reply), both, "the rerun carries every rule");
    assert_eq!(shown(&call(&inner, &ledger, tracked("r3")).await), both);
}

/// A compaction between the epoch check and `record`: the ledger refuses
/// the keys, so the reply is chosen again with nothing held (as file
/// touch renders again) and carries every rule; nothing is recorded.
#[tokio::test]
async fn golden_rules_compaction_before_record() {
    let (_tmp, store, ledger) = one_held().await;
    let compact = compact_on(&ledger);
    let _hook = set_before_record_hook(compact);
    let both = strings(&["gr-1", "gr-2"]);
    let reply = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(shown(&reply), both, "{reply}");
    assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
}

/// The open takes this call's own `"*"` before reading its generation,
/// under one lock: a plain give-back leaves the generation, a wildcard's
/// is the one it left, and another call's later wildcard differs from it.
#[test]
fn golden_rules_open_takes_its_own_wildcard_generation() {
    let ledger = started();
    let before = ledger.forget_generation(&scope());
    let plain = merged(tracked("r1"), json!({"forget_request": "r0"}));
    let rc = ledger
        .open_reply_wildcard(&plain, NS)
        .expect("open")
        .expect("tracked");
    assert_eq!(rc.generation, before);
    let own = merged(tracked("r2"), json!({"forget_request": ["r0", "*"]}));
    let rc = ledger
        .open_reply_wildcard(&own, NS)
        .expect("open")
        .expect("tracked");
    assert_eq!(rc.generation, ledger.forget_generation(&scope()));
    assert_ne!(rc.generation, before);
    ledger.forget_all(&scope());
    assert_ne!(rc.generation, ledger.forget_generation(&scope()));
}

/// A wildcard recovery between the epoch check and `record` (a stale
/// generation): as after a compaction, every rule is sent and nothing
/// is recorded.
#[tokio::test]
async fn golden_rules_stale_generation_before_record() {
    let (_tmp, store, ledger) = one_held().await;
    let forget = ledger.clone();
    let _hook = set_before_record_hook(move || {
        forget.forget_all(&scope());
    });
    let both = strings(&["gr-1", "gr-2"]);
    let reply = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(shown(&reply), both, "{reply}");
    assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
}

/// Another call's `"*"` landing after this reply opened (its generation
/// already taken) refuses this reply's record: nothing is held after.
#[tokio::test]
async fn golden_rules_other_wildcard_after_open_refuses_record() {
    let (_tmp, store, ledger) = one_held().await;
    let forget = ledger.clone();
    let _hook = set_after_open_hook(move || {
        forget.forget_all(&scope());
    });
    let both = strings(&["gr-1", "gr-2"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), both);
    assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
}

/// A call's own `"*"` does not refuse its own record.
#[tokio::test]
async fn golden_rules_own_wildcard_records() {
    let (_tmp, store, ledger) = one_held().await;
    let own = merged(tracked("r2"), json!({"forget_request": "*"}));
    let both = strings(&["gr-1", "gr-2"]);
    assert_eq!(shown(&call(&store, &ledger, own).await), both);
    assert!(shown(&call(&store, &ledger, tracked("r3")).await).is_empty());
}

/// Through the trigger: this call's `"*"` is applied inside the open, so
/// a compaction after it, and a rule the new context is then sent, are
/// not undone by it.
#[tokio::test]
async fn golden_rules_wildcard_in_open_survives_a_later_compaction() {
    let (_tmp, store, ledger) = one_held().await;
    let hook_ledger = ledger.clone();
    let key = "gr-2#new-context".to_string();
    let hook_key = key.clone();
    let _hook = set_after_open_hook(move || {
        hook_ledger.begin_session_epoch(&scope(), EpochStart::Compact);
        let epoch = hook_ledger.epoch(&scope());
        let _ = hook_ledger.record(&scope(), Some(epoch), Some("b1"), false, &[hook_key]);
    });
    let wildcard = merged(
        tracked("r2"),
        json!({"give_back_only": true, "forget_request": "*"}),
    );
    let _ = call(&store, &ledger, wildcard).await;
    assert!(ledger.is_delivered(&scope(), &key));
}

/// Through the trigger: this call's `"*"` is applied inside the open, so
/// an End after it cannot undo the clear, and after a Resume the rule is
/// sent again.
#[tokio::test]
async fn golden_rules_wildcard_in_open_survives_a_later_end() {
    let (_tmp, store, ledger) = one_held().await;
    let hook_ledger = ledger.clone();
    let _hook = set_after_open_hook(move || {
        hook_ledger.end_session(&scope());
    });
    let wildcard = merged(
        tracked("r2"),
        json!({"give_back_only": true, "forget_request": "*"}),
    );
    let _ = call(&store, &ledger, wildcard).await;
    ledger.begin_session_epoch(&scope(), EpochStart::Resume);
    let both = strings(&["gr-1", "gr-2"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
}

/// `forget_request: "*"`, alone or in an array, with or without a read,
/// forgets everything the session holds, as on file touch.
#[tokio::test]
async fn golden_rules_wildcard_forget_releases() {
    let one = strings(&["gr-1"]);
    for (forget, give_back_only) in [
        (json!("*"), true),
        (json!(["r9", "*"]), true),
        (json!("*"), false),
        (json!(["r9", "*"]), false),
    ] {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        let args = merged(
            tracked("r2"),
            json!({"forget_request": forget, "give_back_only": give_back_only}),
        );
        let reply = call(&store, &ledger, args).await;
        assert_ok(&reply, true);
        let want = if give_back_only { vec![] } else { one.clone() };
        assert_eq!(shown(&reply), want, "{forget}: {reply}");
        let next = call(&store, &ledger, tracked("r3")).await;
        let want = if give_back_only { one.clone() } else { vec![] };
        assert_eq!(shown(&next), want, "{forget}: {next}");
    }
}

/// A wildcard give-back landing while a call is in flight refuses that
/// call's record, as on file touch: the rule stays owed.
#[tokio::test]
async fn golden_rules_wildcard_refuses_inflight_record() {
    let one = strings(&["gr-1"]);
    let (_tmp, inner) = temp_store().await;
    pinned(&inner, "gr-1", "one").await;
    let ledger = started();
    let (fs, store) = gated(&inner);
    let inflight = spawn_call(&store, &ledger, tracked("r1"));
    wait_arrivals(&fs, 1).await;
    let give_back = merged(
        tracked("g"),
        json!({"give_back_only": true, "forget_request": "*"}),
    );
    assert_ok(&call(&inner, &ledger, give_back).await, true);
    fs.gate.add_permits(1);
    assert_eq!(shown(&inflight.await.expect("in-flight reply")), one);
    assert_eq!(shown(&call(&inner, &ledger, tracked("n")).await), one);
}

/// Two in-flight copies of request r1 (both opened, both past
/// `open_reply`) and a give-back of r1, in all three orders.
/// - copy, copy, give-back: the second copy finds the rule held and
///   sends nothing; the give-back makes it owed again.
/// - copy, give-back, copy: the second copy sends it but records
///   nothing (the give-back's mark); owed again.
/// - give-back, copy, copy: the mark stops the first copy's record and is
///   used up; the second copy records what it sent, so the rule stays
///   held (existing ledger behavior: one mark stops one record).
#[tokio::test]
async fn golden_rules_inflight_copies_three_orders() {
    let one = strings(&["gr-1"]);
    let none = Vec::<String>::new();
    for (order, copies_want, next_want) in [
        (
            "copy copy give-back",
            vec![one.clone(), none.clone()],
            one.clone(),
        ),
        (
            "copy give-back copy",
            vec![one.clone(), one.clone()],
            one.clone(),
        ),
        (
            "give-back copy copy",
            vec![one.clone(), one.clone()],
            none.clone(),
        ),
    ] {
        let (_tmp, inner) = temp_store().await;
        pinned(&inner, "gr-1", "one").await;
        let ledger = started();
        let (fs, store) = gated(&inner);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..2 {
            let (store, ledger, tx) = (store.clone(), ledger.clone(), tx.clone());
            tokio::spawn(as_current_caller(async move {
                let _ = tx.send(call(&store, &ledger, tracked("r1")).await);
            }));
        }
        wait_arrivals(&fs, 2).await;
        let give_back = merged(
            tracked("g"),
            json!({"give_back_only": true, "forget_request": ["r1"]}),
        );
        let mut copies = Vec::new();
        for step in order.split(' ') {
            if step == "give-back" {
                assert_ok(&call(&inner, &ledger, give_back.clone()).await, true);
            } else {
                fs.gate.add_permits(1);
                copies.push(shown(&rx.recv().await.expect("copy reply")));
            }
        }
        assert_eq!(copies, copies_want, "{order}");
        let next = call(&inner, &ledger, tracked("n")).await;
        assert_eq!(shown(&next), next_want, "{order}");
    }
}

/// A call that read the rules before a compaction leaves the new context's
/// record alone, also where that holds a newer text of a rule it read.
#[tokio::test]
async fn a_read_from_before_a_compaction_retires_nothing_after_it() {
    let (_tmp, inner) = temp_store().await;
    pinned(&inner, "gr-1", "old text").await;
    let ledger = started();
    let fs = Arc::new(FailStore::wrap(inner));
    let newer = delivery_key("gr-1", "newer text");
    let (compact, new_context, key) = (compact_on(&ledger), ledger.clone(), newer.clone());
    *fs.after_pinned.lock().unwrap() = Some(Box::new(move || {
        compact();
        new_context.mark_delivered(&scope(), &[key]);
    }));
    let store: Arc<dyn VectorStore> = fs;
    let args = merged(tracked("r1"), json!({"reports_resets": true}));
    let reply = call(&store, &ledger, args).await;
    assert_eq!(shown(&reply), strings(&["gr-1"]), "{reply}");
    assert!(ledger.is_delivered(&scope(), &newer));
}
