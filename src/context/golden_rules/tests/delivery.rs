//! What a tracked call records, and what it shares with the other delivery paths.

use super::*;

#[tokio::test]
async fn golden_rules_tracked_deferred_arrive_in_order() {
    let (_tmp, store) = temp_store().await;
    for id in ["gr-1", "gr-2", "gr-3"] {
        pinned(&store, id, &sized(id, 3000)).await;
    }
    let ledger = started();
    let one = call(&store, &ledger, tracked("r1")).await;
    assert_ok(&one, true);
    assert_eq!(shown(&one), strings(&["gr-1", "gr-2"]));
    assert_eq!(not_shown(&one), strings(&["gr-3"]));
    let two = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(shown(&two), strings(&["gr-3"]));
    assert!(not_shown(&two).is_empty());
    let three = call(&store, &ledger, tracked("r3")).await;
    assert!(shown(&three).is_empty() && not_shown(&three).is_empty());
}

#[tokio::test]
async fn golden_rules_epoch_reset_owes_again() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    assert!(shown(&call(&store, &ledger, tracked("r2")).await).is_empty());
    for (n, start) in [EpochStart::Startup, EpochStart::Clear, EpochStart::Compact]
        .into_iter()
        .enumerate()
    {
        ledger.begin_session_epoch(&scope(), start);
        let again = call(&store, &ledger, tracked(&format!("a{n}"))).await;
        assert_eq!(shown(&again), one, "{start:?}");
        let held = call(&store, &ledger, tracked(&format!("b{n}"))).await;
        assert!(shown(&held).is_empty(), "{start:?}");
    }
}

#[tokio::test]
async fn golden_rules_end_then_resume_keeps_held() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    call(&store, &ledger, tracked("r1")).await;
    ledger.end_session(&scope());
    let ended = call(&store, &ledger, tracked("r2")).await;
    assert_ok(&ended, false);
    assert_eq!(shown(&ended), strings(&["gr-1"]), "untracked after end");
    ledger.begin_session_epoch(&scope(), EpochStart::Resume);
    let resumed = call(&store, &ledger, tracked("r3")).await;
    assert!(shown(&resumed).is_empty(), "{resumed}");
}

#[tokio::test]
async fn golden_rules_records_only_hook_meta_and_text_keys() {
    let (_tmp, store) = temp_store().await;
    let content = "line one\nline two";
    let meta = json!({"pinned": true, "not_definition": BANNER_META});
    put(&store, NS, "gr-1", "rule", content, meta).await;
    let ledger = started();
    let reply = call(&store, &ledger, tracked("r1")).await;
    let text = reply["golden_rules"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    let r = row(&store, "gr-1").await;
    let s = scope();
    let entry = golden_rule_entry(&r, false);
    assert!(ledger.is_delivered(&s, &golden_rule_hook_key(&entry)));
    assert!(ledger.is_delivered(&s, &golden_rule_meta_key(&entry)));
    assert!(ledger.is_delivered(&s, &delivery_key("gr-1", &text)));
    assert!(!ledger.is_delivered(&s, &delivery_key("gr-1", content)));
    let claim_text = golden_rule_entry(&r, true)["snippet"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(claim_text, text);
    assert!(!ledger.is_delivered(&s, &delivery_key("gr-1", &claim_text)));
}

#[tokio::test]
async fn golden_rules_text_key_matches_file_touch() {
    let (_tmp, store) = temp_store().await;
    put(
        &store,
        NS,
        "gr-1",
        "rule",
        "line one\nline two",
        governed_meta(),
    )
    .await;
    let ledger = DeliveredLedger::default();
    let reply = call(&store, &ledger, json!({})).await;
    let touched = touch(&store, &ledger, json!({})).await;
    let row = touched["files"][0]["memories"]
        .as_array()
        .expect("memories")
        .iter()
        .find(|m| m["id"] == "gr-1")
        .unwrap_or_else(|| panic!("file touch found gr-1: {touched}"))
        .clone();
    assert_eq!(
        reply["golden_rules"][0]["delivery_key"],
        row["delivery_key"]
    );
}

#[cfg(test)]
#[tokio::test]
async fn golden_rules_then_file_touch_leaves_rule_out() {
    let (_tmp, store) = temp_store().await;
    put(
        &store,
        NS,
        "gr-1",
        "rule",
        "line one\nline two",
        governed_meta(),
    )
    .await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    let touched = touch(&store, &ledger, json!({"session_id": "s1"})).await;
    let memories = touched["files"][0]["memories"]
        .as_array()
        .expect("memories");
    assert!(memories.iter().all(|m| m["id"] != "gr-1"), "{touched}");
    assert_eq!(touched["already_delivered"], json!(["gr-1"]), "{touched}");
}

/// File touch records only a rule's text key, not the key the trigger
/// checks, so a rule file touch sent is still owed here.
#[cfg(test)]
#[tokio::test]
async fn golden_rules_after_file_touch_still_owed() {
    let (_tmp, store) = temp_store().await;
    put(
        &store,
        NS,
        "gr-1",
        "rule",
        "line one\nline two",
        governed_meta(),
    )
    .await;
    let ledger = started();
    let touched = touch(&store, &ledger, json!({"session_id": "s1"})).await;
    let memories = touched["files"][0]["memories"]
        .as_array()
        .expect("memories");
    assert!(memories.iter().any(|m| m["id"] == "gr-1"), "{touched}");
    let one = strings(&["gr-1"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
}

#[tokio::test]
async fn a_claim_leaves_out_what_the_trigger_sent_but_the_trigger_resends_a_claims_rule() {
    let gr1 = "gr-1".to_string();
    for full in [false, true] {
        let mode = json!({"include_metadata": full});
        // Trigger first: the claim leaves the rule out.
        let (_tmp, store, task_id) = store_with_task().await;
        let ledger = started();
        let reply = call(&store, &ledger, tracked("r1")).await;
        assert_eq!(shown(&reply), vec![gr1.clone()]);
        let claimed = claim_task(&store, &ledger, &task_id, mode.clone()).await;
        let (golden, held) = context_golden(&claimed);
        assert!(!golden.contains(&gr1), "full={full}: {claimed}");
        assert!(held.contains(&gr1), "full={full}: {claimed}");

        // Claim first: the trigger still sends it, once.
        let (_tmp2, store, task_id) = store_with_task().await;
        let ledger = started();
        let claimed = claim_task(&store, &ledger, &task_id, mode).await;
        assert!(context_golden(&claimed).0.contains(&gr1), "{claimed}");
        let reply = call(&store, &ledger, tracked("r1")).await;
        assert_eq!(shown(&reply), vec![gr1.clone()], "full={full}: {reply}");
        let again = call(&store, &ledger, tracked("r2")).await;
        assert!(
            shown(&again).is_empty() && not_shown(&again).is_empty(),
            "full={full}: {again}"
        );
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_create_leaves_out_what_the_trigger_sent_but_the_trigger_resends_a_creates_rule() {
    let gr1 = "gr-1".to_string();
    let session = json!({"session_id": "s1"});
    for full in [false, true] {
        let tracked_create = merged(session.clone(), json!({"include_metadata": full}));
        // Trigger first.
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "shared rule").await;
        let ledger = started();
        call(&store, &ledger, tracked("r1")).await;
        let created = create_task(&store, &ledger, tracked_create.clone()).await;
        let (golden, held) = context_golden(&created);
        assert!(!golden.contains(&gr1), "full={full}: {created}");
        assert!(held.contains(&gr1), "full={full}: {created}");
        // Create first: the trigger still sends it, once.
        let (_tmp2, store) = temp_store().await;
        pinned(&store, "gr-1", "shared rule").await;
        let ledger = started();
        let created = create_task(&store, &ledger, tracked_create).await;
        assert!(context_golden(&created).0.contains(&gr1), "{created}");
        let reply = call(&store, &ledger, tracked("r1")).await;
        assert_eq!(shown(&reply), vec![gr1.clone()], "full={full}: {reply}");
        let again = call(&store, &ledger, tracked("r2")).await;
        assert!(shown(&again).is_empty(), "full={full}: {again}");
    }
}

/// Claude Code and Antigravity save a long tool reply to a file and show the
/// model a preview, so a rule in a claim's reply may never be seen. The next
/// hook sends it, once; later creations leave it out all along.
#[cfg(test)]
#[tokio::test]
async fn a_rule_in_a_claim_reply_the_host_cut_is_sent_by_the_next_hook() {
    let (_tmp, store, task_id) = store_with_task().await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    let hook = |request: &str, control: Value| {
        let base = json!({"pending": true, "reports_resets": true});
        merged(merged(tracked(request), base), control)
    };
    let claimed = claim_task(&store, &ledger, &task_id, json!({})).await;
    assert_eq!(context_golden(&claimed).0, one, "{claimed}");
    let session = json!({"session_id": "s1"});
    let created = create_task(&store, &ledger, session.clone()).await;
    let (golden, held) = context_golden(&created);
    assert!(golden.is_empty() && held.contains(&one[0]), "{created}");

    let lost = call(&store, &ledger, hook("h1", json!({}))).await;
    assert_eq!(shown(&lost), one, "{lost}");
    // The hook's reply never arrived: the rule is owed again, and the claim's
    // own record stays.
    let sent = call(&store, &ledger, hook("h2", json!({"forget_request": "h1"}))).await;
    assert_eq!(shown(&sent), one, "{sent}");
    let held = call(&store, &ledger, hook("h3", json!({"settled": "h2"}))).await;
    assert!(shown(&held).is_empty(), "{held}");
    let created = create_task(&store, &ledger, session).await;
    let (golden, held) = context_golden(&created);
    assert!(golden.is_empty() && held.contains(&one[0]), "{created}");
    let last = call(&store, &ledger, hook("h4", json!({}))).await;
    assert!(shown(&last).is_empty(), "{last}");
}

#[cfg(test)]
pub(super) async fn snapshot(store: &Arc<dyn VectorStore>, ledger: &DeliveredLedger) -> String {
    crate::server::get_snapshot_with_delivery(
        json!({"namespace": NS, "session_id": "s1"}),
        store.clone(),
        ledger.clone(),
    )
    .await
    .expect("snapshot")
}

/// A trigger delivery leaves the rule out of a later snapshot's body (one
/// text key) while its Golden Rules section still quotes it; a snapshot does
/// not record the trigger's key, so the trigger still owes the rule after it.
#[tokio::test]
async fn golden_rules_snapshot_interaction() {
    let rule = "RULE: snapshot shared rule";
    let one = strings(&["gr-1"]);
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", rule).await;
    let ledger = started();
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    let text = snapshot(&store, &ledger).await;
    let delivered_line = text
        .lines()
        .find(|l| l.starts_with("### Already delivered"))
        .unwrap_or_else(|| panic!("no Already delivered line: {text}"));
    assert!(delivered_line.contains("gr-1"), "{delivered_line}");
    let golden_section = text
        .split("### Golden Rules")
        .nth(1)
        .unwrap_or_else(|| panic!("no Golden Rules section: {text}"));
    assert!(golden_section.contains(rule), "{text}");

    let (_tmp2, store) = temp_store().await;
    pinned(&store, "gr-1", rule).await;
    let ledger = started();
    snapshot(&store, &ledger).await;
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
}

#[tokio::test]
async fn golden_rules_edit_owes_again_access_count_does_not() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "version one").await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    store
        .increment_access_count(NS, "gr-1")
        .await
        .expect("bump");
    assert!(shown(&call(&store, &ledger, tracked("r2")).await).is_empty());
    pinned(&store, "gr-1", "version two").await;
    assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), one);
    let tagged = json!({"pinned": true, "tags": ["x"]});
    put(&store, NS, "gr-1", "rule", "version two", tagged).await;
    assert_eq!(shown(&call(&store, &ledger, tracked("r4")).await), one);
    assert!(shown(&call(&store, &ledger, tracked("r5")).await).is_empty());
}

/// Main has no access count in the rank order (#817): reads change
/// neither the order nor the dedup winner, so nothing is sent again.
#[tokio::test]
async fn golden_rules_duplicate_text_swap() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "dup-1", "same text").await;
    pinned(&store, "dup-2", "same text").await;
    let ledger = started();
    let first = call(&store, &ledger, tracked("r1")).await;
    assert_eq!(shown(&first), strings(&["dup-1"]));
    for _ in 0..3 {
        store
            .increment_access_count(NS, "dup-2")
            .await
            .expect("bump");
    }
    let second = call(&store, &ledger, tracked("r2")).await;
    assert!(
        shown(&second).is_empty() && not_shown(&second).is_empty(),
        "{second}"
    );
}

#[cfg(test)]
#[tokio::test]
async fn golden_rules_untracked_callers_record_nothing() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let one = strings(&["gr-1"]);
    for extra in [
        json!({"session_id": "s1", "stateless": true, "request_id": "u2"}),
        json!({"session_id": "s1", "agent_id": "sub-1", "request_id": "u3"}),
        json!({"session_id": "unreported", "request_id": "u1"}),
        json!({}),
    ] {
        for _ in 0..2 {
            let reply = call(&store, &ledger, extra.clone()).await;
            assert_ok(&reply, false);
            assert_eq!(shown(&reply), one, "{extra}");
        }
    }
    // The parent session still owes it.
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
}

/// Step 7's epoch branch: a compaction during the read records nothing,
/// and the reply carries every rule, held ones included.
#[tokio::test]
async fn golden_rules_epoch_change_during_read_records_nothing() {
    let (_tmp, inner) = temp_store().await;
    pinned(&inner, "gr-1", "one").await;
    pinned(&inner, "gr-2", "two").await;
    let ledger = started();
    let first = merged(tracked("r1"), json!({"max_bytes": 15}));
    assert_eq!(
        shown(&call(&inner, &ledger, first).await),
        strings(&["gr-1"])
    );
    let fs = FailStore::wrap(inner.clone());
    let hook_ledger = ledger.clone();
    *fs.on_pinned.lock().unwrap() = Some(Box::new(move || {
        hook_ledger.begin_session_epoch(&scope(), EpochStart::Compact);
    }));
    let store: Arc<dyn VectorStore> = Arc::new(fs);
    let both = strings(&["gr-1", "gr-2"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), both);
    // Nothing was recorded in the new epoch.
    assert_eq!(shown(&call(&inner, &ledger, tracked("r3")).await), both);
}
