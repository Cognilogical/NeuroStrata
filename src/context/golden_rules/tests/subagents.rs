//! Subagent scopes that report their own resets, and sessions that ended.

use super::*;

fn agent_scope() -> SessionScope {
    SessionScope::new(NS, "s1", Some("a1"))
}

/// A pending call on session `s1` from a caller that reports its resets,
/// settling `settles` first.
#[cfg(test)]
fn reporting(request: &str, settles: &[&str]) -> Value {
    json!({
        "session_id": "s1",
        "request_id": request,
        "pending": true,
        "settled": settles,
        "reports_resets": true,
    })
}

/// [`reporting`] from subagent `a1` of that session.
#[cfg(test)]
fn sub_reporting(request: &str, settles: &[&str]) -> Value {
    merged(reporting(request, settles), json!({"agent_id": "a1"}))
}

fn texts(reply: &Value) -> Vec<String> {
    reply["golden_rules"]
        .as_array()
        .unwrap_or_else(|| panic!("golden_rules missing: {reply}"))
        .iter()
        .map(|e| e["text"].as_str().expect("text").to_string())
        .collect()
}

#[tokio::test]
async fn subagent_with_reports_resets_is_tracked() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let first = call(&store, &ledger, sub_reporting("r1", &[])).await;
    assert_ok(&first, true);
    assert_eq!(first["tracked"], json!(true), "{first}");
    assert_eq!(shown(&first), strings(&["gr-1", "gr-2", "gr-3"]));
    let second = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
    assert_eq!(second["tracked"], json!(true), "{second}");
    assert!(shown(&second).is_empty(), "{second}");
    // The parent's record is its own.
    let parent = call(&store, &ledger, reporting("p1", &[])).await;
    assert_eq!(shown(&parent).len(), 3, "{parent}");
}

#[tokio::test]
async fn subagent_and_parent_each_get_a_correction() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    for (n, args) in [
        reporting("p1", &[]),
        sub_reporting("a1", &[]),
        reporting("p2", &["p1"]),
        sub_reporting("a2", &["a1"]),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = call(&store, &ledger, args).await;
        assert_eq!(shown(&reply).len(), if n < 2 { 3 } else { 0 }, "{reply}");
    }
    pinned(&store, "gr-2", "rule two, corrected").await;
    for (got, after) in [
        (reporting("p3", &[]), reporting("p4", &["p3"])),
        (sub_reporting("a3", &[]), sub_reporting("a4", &["a3"])),
    ] {
        let reply = call(&store, &ledger, got).await;
        assert_eq!(texts(&reply), strings(&["rule two, corrected"]), "{reply}");
        let reply = call(&store, &ledger, after).await;
        assert!(shown(&reply).is_empty(), "{reply}");
    }
}

/// After a daemon restart no lifecycle report has named the session.
#[tokio::test]
async fn unknown_session_gets_every_batch_once() {
    let (_tmp, store) = three_rules().await;
    let ledger = DeliveredLedger::default();
    let one = |request: &str, settles: &[&str]| {
        merged(reporting(request, settles), json!({"max_bytes": 22}))
    };
    let mut seen = Vec::new();
    for args in [one("r1", &[]), one("r2", &["r1"]), one("r3", &["r2"])] {
        let reply = call(&store, &ledger, args).await;
        assert_eq!(reply["tracked"], json!(true), "{reply}");
        assert_eq!(shown(&reply).len(), 1, "{reply}");
        seen.extend(shown(&reply));
    }
    assert_eq!(seen, strings(&["gr-1", "gr-2", "gr-3"]));
    let last = call(&store, &ledger, one("r4", &["r3"])).await;
    assert!(shown(&last).is_empty(), "{last}");
    assert!(not_shown(&last).is_empty(), "{last}");
}

#[tokio::test]
async fn a_session_compaction_owes_a_subagent_every_rule_again() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    call(&store, &ledger, sub_reporting("r1", &[])).await;
    let held = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
    assert!(shown(&held).is_empty(), "{held}");
    ledger.begin_session_epoch(&scope(), EpochStart::Compact);
    let reply = call(&store, &ledger, sub_reporting("r3", &[])).await;
    assert_eq!(shown(&reply).len(), 3, "{reply}");
}

#[tokio::test]
async fn a_wildcard_on_an_agent_scope_clears_only_that_scope() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    call(&store, &ledger, reporting("p1", &[])).await;
    call(&store, &ledger, sub_reporting("a1", &[])).await;
    call(&store, &ledger, reporting("p2", &["p1"])).await;
    let held = call(&store, &ledger, sub_reporting("a2", &["a1"])).await;
    assert!(shown(&held).is_empty(), "{held}");
    let wild = merged(sub_reporting("a3", &[]), json!({"forget_request": "*"}));
    let reply = call(&store, &ledger, wild).await;
    assert_eq!(shown(&reply).len(), 3, "{reply}");
    let parent = call(&store, &ledger, reporting("p3", &[])).await;
    assert!(shown(&parent).is_empty(), "{parent}");
}

#[tokio::test]
async fn a_rule_changed_back_is_sent_again() {
    let (_tmp, store) = temp_store().await;
    let ledger = started();
    let mut last: Option<String> = None;
    for (n, text) in ["text A", "text B", "text A"].into_iter().enumerate() {
        pinned(&store, "gr-1", text).await;
        let settles: Vec<&str> = last.as_deref().into_iter().collect();
        let request = format!("r{n}");
        let reply = call(&store, &ledger, sub_reporting(&request, &settles)).await;
        assert_eq!(texts(&reply), strings(&[text]), "delivery {n}: {reply}");
        last = Some(request);
    }
    // Late controls for the first delivery touch nothing of the third.
    let late = merged(
        sub_reporting("r3", &["r2", "r1"]),
        json!({"forget_request": ["r0"]}),
    );
    let reply = call(&store, &ledger, late).await;
    assert!(shown(&reply).is_empty(), "{reply}");
}

/// The context got text B from a claim, so the next call here sends B too, and
/// A again once the rule changes back.
#[tokio::test]
async fn a_rule_changed_back_after_a_claim_is_sent_again() {
    let (_tmp, store, task) = store_with_task().await;
    let ledger = started();
    pinned(&store, "gr-back", "text A").await;
    call(&store, &ledger, reporting("r1", &[])).await;
    call(&store, &ledger, reporting("r2", &["r1"])).await;
    pinned(&store, "gr-back", "text B").await;
    let claimed = claim_task(&store, &ledger, &task, json!({})).await;
    let (got, _) = context_golden(&claimed);
    assert!(got.contains(&"gr-back".to_string()), "{claimed}");
    let sent = call(&store, &ledger, reporting("r3", &[])).await;
    assert_eq!(texts(&sent), strings(&["text B"]), "{sent}");
    pinned(&store, "gr-back", "text A").await;
    let back = call(&store, &ledger, reporting("r4", &[])).await;
    assert_eq!(texts(&back), strings(&["text A"]), "{back}");
}

/// As above, but no call here comes between B, which `shown_by` sends, and
/// the change back: whatever showed B already dropped A.
#[cfg(test)]
async fn changed_back_before_the_next_call(shown_by: &str) {
    let (_tmp, store, task) = store_with_task().await;
    let ledger = started();
    let write = |text: &'static str| put(&store, NS, "gr-back", "rule", text, governed_meta());
    write("text A").await;
    call(&store, &ledger, reporting("r1", &[])).await;
    let held = call(&store, &ledger, reporting("r2", &["r1"])).await;
    assert!(shown(&held).is_empty(), "{held}");
    write("text B").await;
    let got_b = show(&store, &ledger, &task, shown_by, json!({})).await;
    assert!(got_b.contains("text B"), "{got_b}");
    write("text A").await;
    let back = call(&store, &ledger, reporting("r3", &[])).await;
    assert_eq!(shown(&back), strings(&["gr-back"]), "{back}");
    assert!(texts(&back)[0].contains("text A"), "{back}");
}

/// The reply of a claim, task creation, snapshot, file touch or call without
/// `reports_resets` on session `s1`.
#[cfg(test)]
async fn show(
    store: &Arc<dyn VectorStore>,
    ledger: &DeliveredLedger,
    task: &str,
    by: &str,
    extra: Value,
) -> String {
    let session = merged(json!({"session_id": "s1"}), extra.clone());
    match by {
        "claim" => claim_task(store, ledger, task, extra).await.to_string(),
        "create" => create_task(store, ledger, session).await.to_string(),
        "snapshot" => super::delivery::snapshot(store, ledger).await,
        "trigger" => call(store, ledger, merged(tracked("no-flag"), extra))
            .await
            .to_string(),
        _ => touch(store, ledger, session).await.to_string(),
    }
}

#[tokio::test]
async fn a_rule_changed_back_right_after_a_claim_is_sent_again() {
    changed_back_before_the_next_call("claim").await;
}

#[tokio::test]
async fn a_rule_changed_back_right_after_a_task_creation_is_sent_again() {
    changed_back_before_the_next_call("create").await;
}

#[tokio::test]
async fn a_rule_changed_back_right_after_a_snapshot_is_sent_again() {
    changed_back_before_the_next_call("snapshot").await;
}

#[tokio::test]
async fn a_rule_changed_back_right_after_a_file_touch_is_sent_again() {
    changed_back_before_the_next_call("touch").await;
}

#[tokio::test]
async fn a_rule_changed_back_right_after_a_call_without_the_flag_is_sent_again() {
    changed_back_before_the_next_call("trigger").await;
}

/// Dropping older versions costs no extra copy of an unchanged rule, banner
/// and all: this trigger sends it once, also after a claim or creation did,
/// whatever follows and also when no call is settled before the last one.
#[cfg(test)]
#[tokio::test]
async fn the_trigger_sends_an_unchanged_rule_once_whatever_shows_it_next() {
    for (first, pending) in ["claim", "create", "trigger"]
        .into_iter()
        .flat_map(|first| [(first, false), (first, true)])
    {
        for next in [
            &["touch"][..],
            &["snapshot", "touch"],
            &["trigger", "touch"],
            &["touch", "snapshot", "touch"],
        ] {
            let (_tmp, store, task) = store_with_task().await;
            let ledger = started();
            put(&store, NS, "gr-1", "rule", "text A", governed_meta()).await;
            let mut settles = Vec::new();
            for (n, step) in [&[first][..], next].concat().into_iter().enumerate() {
                let request = format!("p{n}");
                let control = json!({"request_id": request, "pending": pending});
                if step == "trigger" {
                    let args = merged(reporting(&request, &[]), control);
                    call(&store, &ledger, args).await;
                } else {
                    show(&store, &ledger, &task, step, control).await;
                }
                settles.push(request);
            }
            let case = format!("{first}, {next:?}, pending {pending}");
            let settles: Vec<&str> = settles.iter().map(String::as_str).collect();
            let last = call(&store, &ledger, reporting("r9", &settles)).await;
            let asked = first == "trigger" || next.contains(&"trigger");
            let owed: &[&str] = if asked { &[] } else { &["gr-1"] };
            assert_eq!(shown(&last), strings(owed), "{case}: {last}");
            let after = call(&store, &ledger, reporting("r10", &["r9"])).await;
            assert!(shown(&after).is_empty(), "{case}: {after}");
            let touched = show(&store, &ledger, &task, "touch", json!({})).await;
            assert!(!touched.contains("text A"), "{case}: {touched}");
        }
    }
}

/// Two tool hooks at once after a rule changed: one's rules call and the
/// other's file touch both send it before either is settled. It is held then.
#[cfg(test)]
#[tokio::test]
async fn a_changed_rule_two_unsettled_hooks_sent_is_not_sent_a_third_time() {
    let (_tmp, store) = temp_store().await;
    let ledger = started();
    let write = |text: &'static str| put(&store, NS, "gr-1", "rule", text, governed_meta());
    write("text A").await;
    call(&store, &ledger, reporting("r1", &[])).await;
    call(&store, &ledger, reporting("r2", &["r1"])).await;
    write("text B").await;
    let first = call(&store, &ledger, reporting("h1", &[])).await;
    assert!(first.to_string().contains("text B"), "{first}");
    let control = json!({"session_id": "s1", "request_id": "h2", "pending": true});
    let second = touch(&store, &ledger, control).await;
    assert!(second.to_string().contains("text B"), "{second}");
    let next = call(&store, &ledger, reporting("r3", &["h1", "h2"])).await;
    assert!(shown(&next).is_empty(), "{next}");
}

/// The context is compacted while a claim or creation reads the rules, and the
/// new one gets a newer text: the late reply leaves that record alone.
#[cfg(test)]
#[tokio::test]
async fn a_reply_from_before_a_compaction_drops_nothing_after_it() {
    for by in ["claim", "create"] {
        let (_tmp, inner, task) = store_with_task().await;
        let ledger = started();
        put(&inner, NS, "gr-1", "rule", "text B", governed_meta()).await;
        let scope = SessionScope::new(NS, "s1", None);
        let newer = [crate::context::delivered::delivery_key("gr-1", "text C")];
        let store = Arc::new(FailStore::wrap(inner));
        let (late, at, key) = (ledger.clone(), scope.clone(), newer.clone());
        *store.after_pinned.lock().unwrap() = Some(Box::new(move || {
            late.begin_epoch(&at, crate::context::delivered::EpochStart::Compact);
            late.mark_delivered(&at, &key);
        }));
        let store: Arc<dyn VectorStore> = store;
        let reply = show(&store, &ledger, &task, by, json!({})).await;
        assert!(reply.contains("text B"), "{by}: {reply}");
        assert!(ledger.is_delivered(&scope, &newer[0]), "{by}: {reply}");
    }
}

/// File touch records text B's text key only, on the main session.
#[cfg(test)]
#[tokio::test]
async fn a_rule_changed_back_after_a_file_touch_is_sent_again() {
    let (_tmp, store) = temp_store().await;
    let ledger = started();
    let write = |text: &'static str| put(&store, NS, "gr-1", "rule", text, governed_meta());
    write("text A").await;
    call(&store, &ledger, reporting("r1", &[])).await;
    write("text B").await;
    let touched = touch(&store, &ledger, json!({"session_id": "s1"})).await;
    assert!(touched.to_string().contains("text B"), "{touched}");
    let seen = call(&store, &ledger, reporting("r2", &["r1"])).await;
    assert_eq!(shown(&seen), strings(&["gr-1"]), "{seen}");
    write("text A").await;
    let back = call(&store, &ledger, reporting("r3", &["r2"])).await;
    assert!(texts(&back)[0].contains("text A"), "{back}");
}

/// Text B does not fit the one call made while it is current. The
/// context may still have got it elsewhere, so A no longer counts.
#[tokio::test]
async fn a_rule_changed_back_after_a_deferral_is_sent_again() {
    let (_tmp, store) = temp_store().await;
    let ledger = started();
    for args in [reporting as fn(&str, &[&str]) -> Value, sub_reporting] {
        pinned(&store, "gr-1", "text A").await;
        call(&store, &ledger, args("r1", &[])).await;
        let held = call(&store, &ledger, args("r2", &["r1"])).await;
        assert!(shown(&held).is_empty(), "{held}");
        pinned(&store, "gr-1", "text B").await;
        let small = merged(args("r3", &[]), json!({"max_bytes": 1}));
        let deferred = call(&store, &ledger, small).await;
        assert_eq!(not_shown(&deferred), strings(&["gr-1"]), "{deferred}");
        pinned(&store, "gr-1", "text A").await;
        let back = call(&store, &ledger, args("r4", &[])).await;
        assert_eq!(texts(&back), strings(&["text A"]), "{back}");
    }
}

#[tokio::test]
async fn a_call_after_session_end_hides_nothing() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    call(&store, &ledger, sub_reporting("r1", &[])).await;
    let held = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
    assert!(shown(&held).is_empty(), "{held}");
    ledger.end_session(&scope());
    for (request, settles) in [("r3", vec![]), ("r4", vec!["r3"])] {
        let reply = call(&store, &ledger, sub_reporting(request, &settles)).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        assert_eq!(reply["tracked"], json!(false), "{reply}");
    }
}

/// The end is read when the call opens: a resume that lands while the
/// rules are being read must not let the ended call's record in.
#[tokio::test]
async fn a_resume_during_an_ended_call_records_nothing() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    ledger.end_session(&scope());
    let resuming = ledger.clone();
    let _hook = set_after_open_hook(move || {
        resuming.begin_session_epoch(&scope(), EpochStart::Resume);
    });
    let ended = call(&store, &ledger, reporting("r1", &[])).await;
    assert_eq!(shown(&ended).len(), 3, "{ended}");
    assert_eq!(ended["tracked"], json!(false), "{ended}");
    let next = call(&store, &ledger, reporting("r2", &["r1"])).await;
    assert_eq!(next["tracked"], json!(true), "{next}");
    assert_eq!(shown(&next).len(), 3, "nothing was recorded: {next}");
}

/// After a daemon restart the ledger does not know the session that ends.
#[tokio::test]
async fn an_end_for_an_unknown_session_still_hides_and_records_nothing() {
    let (_tmp, store) = three_rules().await;
    let ledger = DeliveredLedger::default();
    ledger.end_session(&scope());
    for (request, settles) in [("r1", vec![]), ("r2", vec!["r1"])] {
        for args in [
            reporting(request, &settles),
            sub_reporting(request, &settles),
        ] {
            let reply = call(&store, &ledger, args).await;
            assert_eq!(shown(&reply).len(), 3, "{reply}");
            assert_eq!(reply["tracked"], json!(false), "{reply}");
        }
    }
    ledger.begin_session_epoch(&scope(), EpochStart::Resume);
    for args in [reporting("r3", &["r2"]), sub_reporting("r3", &["r2"])] {
        let reply = call(&store, &ledger, args).await;
        assert_eq!(reply["tracked"], json!(true), "{reply}");
        assert_eq!(shown(&reply).len(), 3, "nothing was recorded: {reply}");
    }
}

#[tokio::test]
async fn a_new_subagent_after_the_end_is_not_recorded() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    ledger.end_session(&scope());
    for (request, settles) in [("r1", vec![]), ("r2", vec!["r1"])] {
        let reply = call(&store, &ledger, sub_reporting(request, &settles)).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        assert_eq!(reply["tracked"], json!(false), "{reply}");
    }
    ledger.begin_session_epoch(&scope(), EpochStart::Resume);
    let reply = call(&store, &ledger, sub_reporting("r3", &["r2"])).await;
    assert_eq!(shown(&reply).len(), 3, "{reply}");
    assert_eq!(reply["tracked"], json!(true), "{reply}");
}

/// A call after the end may come from another context that passes this id
/// by mistake: what it got must not count as held once the session
/// resumes, while what the session held before its end still does.
#[tokio::test]
async fn resume_after_it_loses_nothing() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let one = merged(sub_reporting("r1", &[]), json!({"max_bytes": 22}));
    assert_eq!(shown(&call(&store, &ledger, one).await), strings(&["gr-1"]));
    let settle = merged(
        sub_reporting("r2", &["r1"]),
        json!({"give_back_only": true}),
    );
    assert_eq!(call(&store, &ledger, settle).await["tracked"], json!(true));
    ledger.end_session(&scope());
    let ended = call(&store, &ledger, sub_reporting("r3", &[])).await;
    assert_eq!(shown(&ended).len(), 3, "{ended}");
    ledger.begin_session_epoch(&scope(), EpochStart::Resume);
    let resumed = call(&store, &ledger, sub_reporting("r4", &["r3"])).await;
    assert_eq!(shown(&resumed), strings(&["gr-2", "gr-3"]), "{resumed}");
    let last = call(&store, &ledger, sub_reporting("r5", &["r4"])).await;
    assert!(shown(&last).is_empty(), "{last}");
}

#[cfg(test)]
#[tokio::test]
async fn without_reports_resets_a_subagent_stays_untracked() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    for request in ["r1", "r2"] {
        let extra = merged(tracked(request), json!({"agent_id": "a1"}));
        let reply = call(&store, &ledger, extra).await;
        assert_ok(&reply, false);
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        assert!(reply.get("tracked").is_none(), "{reply}");
    }
    // Sent as false: the same reply, and the caller is told so.
    let extra = merged(sub_reporting("r3", &[]), json!({"reports_resets": false}));
    let reply = call(&store, &ledger, extra).await;
    assert_ok(&reply, false);
    assert_eq!(reply["tracked"], json!(false), "{reply}");
    assert_eq!(ledger.epoch(&agent_scope()), 0, "no scope was opened");
}

#[cfg(test)]
#[tokio::test]
async fn reports_resets_without_a_scope_is_untracked() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    for extra in [
        json!({"reports_resets": true}),
        json!({"reports_resets": true, "session_id": " "}),
        merged(sub_reporting("r1", &[]), json!({"stateless": true})),
    ] {
        let reply = call(&store, &ledger, extra).await;
        assert_ok(&reply, false);
        assert_eq!(reply["tracked"], json!(false), "{reply}");
    }
    let reply = call(&store, &ledger, json!({"reports_resets": "yes"})).await;
    assert_eq!(reply["ok"], json!(false), "{reply}");
    let error = reply["error"].as_str().expect("error");
    assert!(error.contains("reports_resets"), "{reply}");
}

#[tokio::test]
async fn a_compaction_during_the_call_records_nothing() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let _hook = set_before_record_hook(compact_on(&ledger));
    let reply = call(&store, &ledger, sub_reporting("r1", &[])).await;
    assert_eq!(reply["tracked"], json!(true), "{reply}");
    assert_eq!(shown(&reply).len(), 3, "{reply}");
    let next = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
    assert_eq!(shown(&next).len(), 3, "nothing was recorded: {next}");
}
