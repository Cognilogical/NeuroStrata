//! Recall-epoch and delivered-ledger behavior of session lifecycle reports.

use super::*;

/// A start after startup, clear or compact, and a compaction, begin a
/// new recall epoch for the session; resume, a start without a reason
/// and an end keep it.
#[cfg(test)]
#[test]
fn a_report_that_empties_the_context_begins_a_new_recall_epoch() {
    use crate::context::delivered::{DeliveredLedger, EpochStart, SessionScope};
    let scope = SessionScope::new(NS, "s1", None);
    let report = |kind: &str, reason: Option<&str>| {
        let mut body = json!({"namespace": NS, "session_id": "s1", "folder": "/x", "kind": kind});
        if let Some(reason) = reason {
            body["reason"] = json!(reason);
        }
        SessionEvent::from_json(&body)
    };
    let ledger = DeliveredLedger::default();
    let keys = vec!["m1#abc".to_string()];
    let cases = [
        (report("start", Some("startup")), true),
        (report("start", Some("clear")), true),
        (report("start", Some("compact")), true),
        (report("compact", Some("auto")), true),
        (report("compact", None), true),
        (report("start", Some("resume")), false),
        (report("start", None), false),
        (report("end", Some("clear")), false),
    ];
    for (ev, resets) in cases {
        ledger.begin_epoch(&scope, EpochStart::Resume);
        ledger.mark_delivered(&scope, &keys);
        begin_recall_epoch(&ev, NS, &ledger);
        assert_eq!(!ledger.is_delivered(&scope, "m1#abc"), resets, "{ev:?}");
        // Any start or compaction marks the session as reported; an end
        // does not.
        let fresh = DeliveredLedger::default();
        begin_recall_epoch(&ev, NS, &fresh);
        let opened = fresh.open_reply(&json!({"session_id": "s1"}), NS).unwrap();
        let reported = ev.kind != Some(SessionEventKind::End);
        assert_eq!(opened.is_some(), reported, "{ev:?}");
    }
    // An ended session has nothing left out, even when a later session
    // passes its id by mistake; a resume takes it up where it was.
    let ended = DeliveredLedger::default();
    let opens = |l: &DeliveredLedger| {
        l.open_reply(&json!({"session_id": "s1"}), NS)
            .unwrap()
            .is_some()
    };
    begin_recall_epoch(&report("start", Some("startup")), NS, &ended);
    ended.mark_delivered(&scope, &keys);
    assert!(opens(&ended));
    begin_recall_epoch(&report("end", Some("clear")), NS, &ended);
    assert!(!opens(&ended));
    begin_recall_epoch(&report("start", Some("resume")), NS, &ended);
    assert!(opens(&ended) && ended.is_delivered(&scope, "m1#abc"));
    // Another session's report leaves this one's set alone.
    ledger.mark_delivered(&scope, &keys);
    let other = SessionEvent::from_json(
        &json!({"namespace": NS, "session_id": "s2", "folder": "/x", "kind": "start", "reason": "clear"}),
    );
    begin_recall_epoch(&other, NS, &ledger);
    assert!(ledger.is_delivered(&scope, "m1#abc"));
}

/// The ledger scope a /mcp file touch of `session` reads, as `admin`.
fn report_scope(session: &str) -> crate::context::delivered::SessionScope {
    crate::server::as_principal("admin", || {
        crate::context::delivered::SessionScope::new(NS, session, None)
    })
}

/// Marks one key as delivered to `session`, as a file touch would.
fn deliver_to(ledger: &crate::context::delivered::DeliveredLedger, session: &str) {
    use crate::context::delivered::EpochStart;
    let scope = report_scope(session);
    ledger.begin_epoch(&scope, EpochStart::Resume);
    ledger.mark_delivered(&scope, &["m1#abc".to_string()]);
}

fn is_delivered_to(ledger: &crate::context::delivered::DeliveredLedger, s: &str) -> bool {
    ledger.is_delivered(&report_scope(s), "m1#abc")
}

/// A report that is not an object reads as `{}`: skipped for a missing
/// namespace, and the ledger is left alone.
#[tokio::test]
async fn session_report_malformed_shapes_skip_without_a_reset() {
    let f = fixture().await;
    let ledger = crate::context::delivered::DeliveredLedger::default();
    deliver_to(&ledger, "ses-a");
    for bad in [json!(null), json!(1), json!("x"), json!([]), json!({})] {
        let reply = handle_report(&bad, f.store.clone(), &ledger, "admin").await;
        assert_eq!(reply["skipped"], json!("missing namespace"), "{bad}");
        assert!(is_delivered_to(&ledger, "ses-a"), "{bad}: ledger changed");
    }
}

/// A compaction through the report call stores the handoff, keeps the
/// claim and empties the session's delivered set.
#[tokio::test]
async fn session_report_compact_stores_a_handoff_and_clears_the_ledger() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), now).await;
    let ledger = crate::context::delivered::DeliveredLedger::default();
    deliver_to(&ledger, "ses-a");
    let mut ev = event("compact", "ses-a", &f.root());
    ev["reason"] = json!("manual");
    let reply = handle_report(&ev, f.store.clone(), &ledger, "admin").await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let task = task_of(&f.store, "t-1").await;
    assert!(notes(&task).pop().unwrap().starts_with("handoff (manual, "));
    assert!(claim_of(&f.store, "t-1").await.ended.is_none());
    assert!(!is_delivered_to(&ledger, "ses-a"));
}

/// An end through the report call ends the claim; the reply has the
/// report reply's fields (ok, did, skipped) and the session's set is
/// dropped.
#[tokio::test]
async fn session_report_end_ends_the_claim_with_the_report_reply() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), now).await;
    let ledger = crate::context::delivered::DeliveredLedger::default();
    deliver_to(&ledger, "ses-a");
    let reply = handle_report(
        &event("end", "ses-a", &f.root()),
        f.store.clone(),
        &ledger,
        "admin",
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["did"].as_array().unwrap().len(), 1, "{reply}");
    assert!(reply["skipped"].is_null(), "{reply}");
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());
    assert!(reply["error"].is_null(), "{reply}");
}

/// A replacing start moves the ended session's claim, answers with
/// handoffs as an array of objects, and clears the new session's set.
#[tokio::test]
async fn session_report_replacement_start_transfers_the_claim() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), now).await;
    let ledger = crate::context::delivered::DeliveredLedger::default();
    let end = handle_report(
        &event("end", "ses-a", &f.root()),
        f.store.clone(),
        &ledger,
        "admin",
    )
    .await;
    assert_eq!(end["ok"], json!(true), "{end}");
    deliver_to(&ledger, "ses-c");
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    start["reason"] = json!("clear");
    let reply = handle_report(&start, f.store.clone(), &ledger, "admin").await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(claim_of(&f.store, "t-1").await.holder.session_id, "ses-c");
    let handoffs = reply["handoffs"].as_array().expect("handoffs array");
    assert!(handoffs.iter().all(Value::is_object), "{reply}");
    assert!(!is_delivered_to(&ledger, "ses-c"));
}

/// A compaction whose write fails for one task answers with an error
/// (the plugin retries), still clears the ledger, and a retry that lands
/// clears it again.
#[tokio::test]
async fn session_report_partial_compact_clears_and_a_retry_clears_again() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), now).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), now).await;
    let flaky = Arc::new(FlakyStore {
        fail_lookup: Default::default(),
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(true),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(None),
        fail_list_global: std::sync::atomic::AtomicBool::new(false),
    });
    let store: Arc<dyn VectorStore> = flaky.clone();
    let ledger = crate::context::delivered::DeliveredLedger::default();
    deliver_to(&ledger, "ses-a");
    let mut ev = event("compact", "ses-a", &f.root());
    ev["reason"] = json!("manual");
    let reply = handle_report(&ev, store.clone(), &ledger, "admin").await;
    assert!(reply["error"].is_string(), "{reply}");
    assert!(!is_delivered_to(&ledger, "ses-a"), "cleared on a partial");
    flaky.fail_writes.store(false, Ordering::SeqCst);
    deliver_to(&ledger, "ses-a");
    let reply = handle_report(&ev, store, &ledger, "admin").await;
    assert!(reply["error"].is_null(), "{reply}");
    assert!(!is_delivered_to(&ledger, "ses-a"), "cleared on the retry");
}

/// An end or compaction whose session check fails on the store is skipped
/// with a retriable error and leaves the delivery record alone: it did not
/// pass the daemon's checks, so it resets nothing.
#[tokio::test]
async fn session_report_failed_session_check_keeps_the_ledger() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), now).await;
    let flaky = Arc::new(FlakyStore {
        fail_lookup: Default::default(),
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(true),
        fail_write_id: std::sync::Mutex::new(None),
        fail_list_global: std::sync::atomic::AtomicBool::new(false),
    });
    let store: Arc<dyn VectorStore> = flaky.clone();
    let ledger = crate::context::delivered::DeliveredLedger::default();
    deliver_to(&ledger, "ses-a");
    let epoch = ledger.epoch(&report_scope("ses-a"));
    for kind in ["end", "compact"] {
        let reply = handle_report(
            &event(kind, "ses-a", &f.root()),
            store.clone(),
            &ledger,
            "admin",
        )
        .await;
        assert_eq!(
            reply["skipped"],
            json!(SESSION_UNCHECKED),
            "{kind}: {reply}"
        );
        assert!(reply["error"].is_string(), "{kind}: {reply}");
        assert_eq!(reply["ok"], json!(false), "{kind}: {reply}");
        assert!(is_delivered_to(&ledger, "ses-a"), "{kind}: ledger changed");
        // An end would move the epoch without touching the keys.
        assert_eq!(
            ledger.epoch(&report_scope("ses-a")),
            epoch,
            "{kind}: epoch moved"
        );
    }
    // Once the store answers, the retried compaction applies and clears it.
    flaky.fail_list.store(false, Ordering::SeqCst);
    let mut ev = event("compact", "ses-a", &f.root());
    ev["reason"] = json!("manual");
    let reply = handle_report(&ev, store, &ledger, "admin").await;
    assert!(
        reply["skipped"].is_null() && reply["error"].is_null(),
        "{reply}"
    );
    assert!(!is_delivered_to(&ledger, "ses-a"), "the retry resets");
}

/// A compaction refused only for its claim part (no claim held, or a caller
/// that may not write to the claim) still empties the record, a subagent's
/// included, and leaves the claim alone. An end refused the same way, and a
/// compaction from a foreign folder, leave the record as it was.
#[tokio::test]
async fn session_report_compact_refused_for_its_claim_still_resets() {
    use crate::context::delivered::{DeliveredLedger, EpochStart, SessionScope};
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-1", ("ses-held", None), &f.root(), now).await;
    let foreign = git_repo();
    let foreign = foreign.path().to_string_lossy().into_owned();
    let root = f.root();
    let no_claim = SESSION_NOT_EVIDENCED;
    for (kind, session, folder, skipped, resets) in [
        ("compact", "ses-a", &root, no_claim, true),
        ("compact", "ses-held", &root, CALLER_NOT_AUTHORIZED, true),
        ("end", "ses-a", &root, no_claim, false),
        ("end", "ses-held", &root, CALLER_NOT_AUTHORIZED, false),
        ("compact", "ses-a", &foreign, FOLDER_NOT_AUTHORIZED, false),
    ] {
        let case = format!("{kind} {session} {skipped}");
        let ledger = DeliveredLedger::default();
        let scopes = crate::server::as_principal("someone", || {
            [None, Some("agent-1")].map(|agent| SessionScope::new(NS, session, agent))
        });
        for scope in &scopes {
            ledger.begin_epoch(scope, EpochStart::Resume);
            ledger.mark_delivered(scope, &["m1#abc".to_string()]);
        }
        let epochs = scopes.each_ref().map(|s| ledger.epoch(s));
        let before = task_of(&f.store, "t-1").await;
        let ev = event(kind, session, folder);
        let reply = handle_report(&ev, f.store.clone(), &ledger, "someone").await;
        assert_eq!(reply["skipped"], json!(skipped), "{case}: {reply}");
        assert_eq!(reply["did"], json!([]), "{case}: {reply}");
        assert_eq!(task_of(&f.store, "t-1").await, before, "{case}");
        for (scope, epoch) in scopes.iter().zip(epochs) {
            assert_eq!(!ledger.is_delivered(scope, "m1#abc"), resets, "{case}");
            assert_eq!(ledger.epoch(scope) != epoch, resets, "{case}");
        }
    }
}

/// A failed read of the namespace list or of the namespace's registry row is a
/// passing failure: the report applies nothing and carries an `error`, so the
/// plugin sends it again and its reset is not lost.
#[tokio::test]
async fn session_report_failed_registry_read_is_retried() {
    let f = fixture().await;
    let flaky = Arc::new(FlakyStore {
        fail_lookup: Default::default(),
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(None),
        fail_list_global: AtomicBool::new(false),
    });
    let store: Arc<dyn VectorStore> = flaky.clone();
    for lookup in ["catalog", "registry"] {
        for recall_only in [false, true] {
            let case = format!("{lookup}, recall_only {recall_only}");
            let ledger = crate::context::delivered::DeliveredLedger::default();
            deliver_to(&ledger, "ses-a");
            let mut ev = event("compact", "ses-a", &f.root());
            ev["recall_only"] = json!(recall_only);
            if lookup == "catalog" {
                // Only the list can say which namespace this spelling means.
                ev["namespace"] = json!(NS.to_uppercase());
            }
            *flaky.fail_lookup.lock().unwrap() = Some(lookup);
            let reply = handle_report(&ev, store.clone(), &ledger, "admin").await;
            assert_eq!(
                reply["skipped"],
                json!(REGISTRY_UNREADABLE),
                "{case}: {reply}"
            );
            assert_eq!(
                reply["error"],
                json!(REGISTRY_UNREADABLE),
                "{case}: {reply}"
            );
            assert!(is_delivered_to(&ledger, "ses-a"), "{case}");
            *flaky.fail_lookup.lock().unwrap() = None;
            let reply = handle_report(&ev, store.clone(), &ledger, "admin").await;
            assert!(reply["error"].is_null(), "{case}: {reply}");
            assert!(!is_delivered_to(&ledger, "ses-a"), "{case}: no reset");
        }
    }
}

/// The namespace's own registry row proves an exact name, so a failed read of
/// the namespace list does not hold the report up.
#[tokio::test]
async fn session_report_with_an_exact_name_needs_no_namespace_list() {
    let f = fixture().await;
    let store: Arc<dyn VectorStore> = Arc::new(FlakyStore {
        fail_lookup: std::sync::Mutex::new(Some("catalog")),
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(None),
        fail_list_global: AtomicBool::new(false),
    });
    for recall_only in [false, true] {
        let ledger = crate::context::delivered::DeliveredLedger::default();
        deliver_to(&ledger, "ses-a");
        let mut ev = event("compact", "ses-a", &f.root());
        ev["recall_only"] = json!(recall_only);
        let reply = handle_report(&ev, store.clone(), &ledger, "admin").await;
        assert!(reply["error"].is_null(), "{recall_only}: {reply}");
        assert!(!is_delivered_to(&ledger, "ses-a"), "{recall_only}");
        let healthy = handle_report(&ev, f.store.clone(), &ledger, "admin").await;
        assert_eq!(reply, healthy, "{recall_only}");
    }
}
