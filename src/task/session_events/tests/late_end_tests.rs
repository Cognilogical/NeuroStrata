use super::*;

fn http_status(reply: &Value) -> u16 {
    if reply.get("skipped").and_then(Value::as_str) == Some(super::super::FOLDER_NOT_AUTHORIZED) {
        403
    } else if reply.get("error").is_some_and(|e| !e.is_null()) {
        503
    } else {
        200
    }
}

/// The plugin keeps an unsent report only while the daemon still trusts
/// its occurred_at: past OCCURRED_AT_SKEW_SECS an end or compact report
/// is stamped at receipt, after the start that replaced its session, and
/// the /clear handover is lost; a start is trusted up to
/// OCCURRED_AT_MAX_CEILING_SECS. The values live in two languages, so
/// this reads the plugin's constants and keeps each below the daemon's.
#[test]
fn the_plugin_keeps_a_report_only_while_the_daemon_trusts_its_time() {
    let core = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/core/index.ts");
    let src = std::fs::read_to_string(&core).expect("plugins/core/index.ts");
    let plugin_ms = |name: &str| -> i64 {
        let decl = format!("export const {name} = ");
        let at = src
            .find(&decl)
            .unwrap_or_else(|| panic!("{name} in plugins/core/index.ts"));
        let rest = &src[at + decl.len()..];
        let expr = rest.lines().next().expect("the constant's value");
        expr.split('*')
            .map(|n| n.trim().replace('_', "").parse::<i64>().expect(expr))
            .product()
    };
    let ttl_ms = plugin_ms("SESSION_EVENT_PENDING_TTL_MS");
    assert_eq!(
        ttl_ms,
        OCCURRED_AT_SKEW_SECS * 1000 - 10_000,
        "plugin end/compact TTL must keep a 10 s margin below the daemon's {OCCURRED_AT_SKEW_SECS} s"
    );
    assert!(
        ttl_ms < OCCURRED_AT_SKEW_SECS * 1000,
        "plugin TTL {ttl_ms} ms must stay below the daemon's {OCCURRED_AT_SKEW_SECS} s"
    );
    let start_ttl_ms = plugin_ms("SESSION_EVENT_START_PENDING_TTL_MS");
    assert!(
            start_ttl_ms < OCCURRED_AT_MAX_CEILING_SECS * 1000,
            "plugin start TTL {start_ttl_ms} ms must stay below the daemon's {OCCURRED_AT_MAX_CEILING_SECS} s"
        );
}

/// An end and the start that replaces it, flushed late (the plugin's
/// queue keeps them just under 5 minutes), still hand over: both keep
/// their event times, 5 s apart. Their receipt times are 70 s apart,
/// past the 60 s grace, so only event time lets the claim move.
#[tokio::test]
async fn an_end_and_start_flushed_four_minutes_late_still_hand_over() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW - 200).await;
    let mut end = event("end", "ses-a", &f.root());
    end["occurred_at"] = json!(utc(NOW));
    send(&f, "admin", end, NOW + 220).await;
    assert_eq!(
        claim_of(&f.store, "t-1").await.ended.unwrap().at,
        utc(NOW),
        "the end is stamped when it happened"
    );
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    start["occurred_at"] = json!(utc(NOW + 5));
    let reply = send(&f, "admin", start, NOW + 290).await;
    let c = claim_of(&f.store, "t-1").await;
    assert_eq!(c.holder.session_id, "ses-c", "{reply}");
}

/// An end resent with its event_id after the claim revived is the end
/// already applied: within the window (timed) and past it (untimed), it
/// leaves the claim live. A regression guard for existing behavior (the
/// timed check and #922's event_id replay check); the new same-second
/// condition is covered by an_end_in_the_revival_second_is_judged_by_its_event_id.
#[tokio::test]
async fn an_end_resent_with_its_event_id_spares_a_revived_claim() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut first = event("end", "ses-a", &f.root());
    first["occurred_at"] = json!(utc(NOW + 5));
    first["event_id"] = json!("evt-1");
    send(&f, "admin", first.clone(), NOW + 5).await;
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());
    let root = f.root();
    assert!(
        crate::task::resolve::renew_seen_at(
            &f.store,
            NS,
            "t-1",
            "ses-a",
            NOW + 30,
            Some(root.as_str()),
            crate::task::claim::ReviveCall::Write,
        )
        .await,
        "the holder's call revives"
    );
    for received in [NOW + 290, NOW + 400] {
        let again = send(&f, "admin", first.clone(), received).await;
        let c = claim_of(&f.store, "t-1").await;
        assert!(
            c.ended.is_none(),
            "received at +{}: {again}",
            received - NOW
        );
    }
}

/// Stamps are whole seconds: an end in the same second as the revival
/// is told apart by its event_id. A new id ends the claim; the id of the
/// end already applied does not.
#[tokio::test]
async fn an_end_in_the_revival_second_is_judged_by_its_event_id() {
    for (id, ends) in [("evt-2", true), ("evt-1", false)] {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let mut first = event("end", "ses-a", &f.root());
        first["occurred_at"] = json!(utc(NOW + 5));
        first["event_id"] = json!("evt-1");
        send(&f, "admin", first, NOW + 5).await;
        let root = f.root();
        assert!(
            crate::task::resolve::renew_seen_at(
                &f.store,
                NS,
                "t-1",
                "ses-a",
                NOW + 30,
                Some(root.as_str()),
                crate::task::claim::ReviveCall::Write,
            )
            .await,
            "the holder's call revives"
        );
        let mut second = event("end", "ses-a", &root);
        second["occurred_at"] = json!(utc(NOW + 30));
        second["event_id"] = json!(id);
        let reply = send(&f, "admin", second, NOW + 30).await;
        let c = claim_of(&f.store, "t-1").await;
        assert_eq!(c.ended.is_some(), ends, "{id}: {reply}");
    }
}

/// An end whose event id the claim already applied is a replay at any
/// stamp. A client clock ahead: the first send's stamp was in the future,
/// so it applied untimed; resent once the stamp is trusted, it is later
/// than the revival but must not end the revived claim.
#[tokio::test]
async fn an_applied_event_id_spares_a_revived_claim_whatever_its_stamp() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut first = event("end", "ses-a", &f.root());
    first["occurred_at"] = json!(utc(NOW + 100));
    first["event_id"] = json!("evt-1");
    send(&f, "admin", first.clone(), NOW + 5).await;
    assert_eq!(
        claim_of(&f.store, "t-1").await.ended.unwrap().at,
        utc(NOW + 5),
        "a future stamp applies at receipt"
    );
    let root = f.root();
    assert!(
        crate::task::resolve::renew_seen_at(
            &f.store,
            NS,
            "t-1",
            "ses-a",
            NOW + 30,
            Some(root.as_str()),
            crate::task::claim::ReviveCall::Write,
        )
        .await,
        "the holder's call revives"
    );
    let again = send(&f, "admin", first, NOW + 120).await;
    assert!(claim_of(&f.store, "t-1").await.ended.is_none(), "{again}");
}

/// "New end" is judged per claim. After a partial write (the handoff
/// target saved with the event id in its note, the second claim's write
/// failed), the retry in the second claim's revival second still ends
/// it: that claim never applied the id.
#[tokio::test]
async fn a_retry_after_a_partial_write_ends_the_claim_that_missed_it() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW).await;
    agent_note(&f, "t-1", "ses-a", NOW + 20).await;
    {
        let (mut task, vector) = load_task(&f.store, NS, "t-2").await.unwrap();
        let mut c = claim::read_claim(&task_value(&task)).unwrap();
        c.revived_at = Some(utc(NOW + 30));
        c.seen_at = Some(utc(NOW + 30));
        claim::write_claim(task_obj_mut(&mut task.payload), &c, None);
        f.store
            .upsert(NS, "t-2", vector, task.payload)
            .await
            .unwrap();
    }
    let flaky = Arc::new(FlakyStore {
        fail_lookup: Default::default(),
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(Some("t-2".to_string())),
        fail_list_global: std::sync::atomic::AtomicBool::new(false),
    });
    let store: Arc<dyn VectorStore> = flaky.clone();
    let mut body = event("end", "ses-a", &f.root());
    body["occurred_at"] = json!(utc(NOW + 30));
    body["event_id"] = json!("evt-1");
    let end = SessionEvent::from_json(&body);
    let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 30).await;
    assert_eq!(http_status(&reply), 503, "{reply}");
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_some(),
        "t-1 landed"
    );
    assert_eq!(handoff_count(&task_of(&f.store, "t-1").await), 1);
    assert!(
        claim_of(&f.store, "t-2").await.ended.is_none(),
        "t-2 did not"
    );

    *flaky.fail_write_id.lock().unwrap() = None;
    let reply = handle_session_event_at(end, store, "admin", NOW + 31).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert!(
        claim_of(&f.store, "t-2").await.ended.is_some(),
        "the retry ends the claim that missed the end: {reply}"
    );
}

/// The untimed variant: two revived claims and an end whose stamp the
/// daemon does not trust. After a partial write the retry still ends the
/// claim that missed it, judged by that claim's own applied ids and not
/// by the event id in the other task's handoff note.
#[tokio::test]
async fn an_untimed_retry_after_a_partial_write_ends_the_claim_that_missed_it() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW).await;
    agent_note(&f, "t-1", "ses-a", NOW + 20).await;
    for id in ["t-1", "t-2"] {
        let (mut task, vector) = load_task(&f.store, NS, id).await.unwrap();
        let mut c = claim::read_claim(&task_value(&task)).unwrap();
        c.revived_at = Some(utc(NOW + 30));
        c.seen_at = Some(utc(NOW + 30));
        claim::write_claim(task_obj_mut(&mut task.payload), &c, None);
        f.store.upsert(NS, id, vector, task.payload).await.unwrap();
    }
    let flaky = Arc::new(FlakyStore {
        fail_lookup: Default::default(),
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(Some("t-2".to_string())),
        fail_list_global: std::sync::atomic::AtomicBool::new(false),
    });
    let store: Arc<dyn VectorStore> = flaky.clone();
    let mut body = event("end", "ses-a", &f.root());
    body["occurred_at"] = json!(utc(NOW + 3600)); // not trusted: untimed
    body["event_id"] = json!("evt-1");
    let end = SessionEvent::from_json(&body);
    let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 40).await;
    assert_eq!(http_status(&reply), 503, "{reply}");
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_some(),
        "t-1 landed"
    );
    assert!(
        claim_of(&f.store, "t-2").await.ended.is_none(),
        "t-2 did not"
    );

    *flaky.fail_write_id.lock().unwrap() = None;
    let reply = handle_session_event_at(end, store, "admin", NOW + 41).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert!(
        claim_of(&f.store, "t-2").await.ended.is_some(),
        "the retry ends the claim that missed the end: {reply}"
    );
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());
}

/// An event id longer than the daemon keeps reads as absent, so two ids
/// that share their first 128 characters are never taken for one: the
/// second, untimed, ends the revived claim as an older plugin's would.
#[tokio::test]
async fn event_ids_sharing_a_128_character_prefix_are_not_one_replay_key() {
    let prefix = "e".repeat(128);
    let first_id = format!("{prefix}-1");
    let second_id = format!("{prefix}-2");
    assert!(SessionEvent::from_json(&json!({ "event_id": first_id }))
        .event_id
        .is_none());
    let at_limit = SessionEvent::from_json(&json!({ "event_id": prefix }));
    assert_eq!(at_limit.event_id.as_deref(), Some(prefix.as_str()));

    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut first = event("end", "ses-a", &f.root());
    first["event_id"] = json!(first_id);
    send(&f, "admin", first, NOW + 5).await;
    let root = f.root();
    assert!(
        crate::task::resolve::renew_seen_at(
            &f.store,
            NS,
            "t-1",
            "ses-a",
            NOW + 30,
            Some(root.as_str()),
            crate::task::claim::ReviveCall::Write,
        )
        .await,
        "the holder's call revives"
    );
    let mut second = event("end", "ses-a", &root);
    second["event_id"] = json!(second_id);
    let reply = send(&f, "admin", second, NOW + 40).await;
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_some(),
        "a different id is a new end: {reply}"
    );
}

/// An identified end that finds the claims stale (the target and
/// another) records its id on both without ending them. Once the
/// holder's next call renews them, a resend of that end, timed or
/// untimed, is a replay and leaves both live.
#[tokio::test]
async fn an_end_that_finds_stale_claims_still_keeps_them_from_its_resend() {
    for timed in [true, false] {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW - 7200).await;
        seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW - 7200).await;
        agent_note(&f, "t-1", "ses-a", NOW - 7100).await;
        let mut end = event("end", "ses-a", &f.root());
        end["event_id"] = json!("evt-1");
        if timed {
            end["occurred_at"] = json!(utc(NOW));
        }
        let seen_before: Vec<_> = {
            let mut v = Vec::new();
            for id in ["t-1", "t-2"] {
                v.push((id, claim_of(&f.store, id).await.seen_at.clone()));
            }
            v
        };
        send(&f, "admin", end.clone(), NOW).await;
        for (id, seen_at_before) in &seen_before {
            let c = claim_of(&f.store, *id).await;
            assert!(c.ended.is_none(), "timed={timed} {id}: stale, not ended");
            assert_eq!(
                c.end_event_ids,
                vec!["evt-1".to_string()],
                "timed={timed} {id}"
            );
            assert_eq!(
                &c.seen_at, seen_at_before,
                "timed={timed} {id}: record-only pass must not renew the lease"
            );
        }
        assert_eq!(handoff_count(&task_of(&f.store, "t-1").await), 1);
        let root = f.root();
        for id in ["t-1", "t-2"] {
            assert!(
                crate::task::resolve::renew_seen_at(
                    &f.store,
                    NS,
                    id,
                    "ses-a",
                    NOW + 30,
                    Some(root.as_str()),
                    crate::task::claim::ReviveCall::Write,
                )
                .await,
                "timed={timed} {id}: the holder's call renews"
            );
        }
        let again = send(&f, "admin", end, NOW + 60).await;
        for id in ["t-1", "t-2"] {
            assert!(
                claim_of(&f.store, id).await.ended.is_none(),
                "timed={timed} {id}: the resend is a replay: {again}"
            );
        }
    }
}

/// The event id is read exactly as sent and must be plain: whitespace,
/// brackets, control characters, non-ASCII or over 128 characters read
/// as absent, so no id's note marker can end like another's.
#[tokio::test]
async fn an_event_id_is_validated_as_sent_and_must_be_plain() {
    let read = |id: &str| SessionEvent::from_json(&json!({ "event_id": id })).event_id;
    assert_eq!(read("\u{1}evt"), None, "leading control");
    assert_eq!(read("evt\u{1}"), None, "trailing control");
    assert_eq!(read("evt\n"), None, "trailing newline is a control");
    assert_eq!(read("   "), None, "blank");
    assert_eq!(
        read(&format!("{} ", "e".repeat(128))),
        None,
        "over-length with a space"
    );
    assert_eq!(read(" evt"), None, "leading space");
    assert_eq!(read("evt "), None, "trailing space");
    assert_eq!(
        read("a] [event_id:b"),
        None,
        "brackets could alias a marker"
    );
    assert_eq!(read("évt"), None, "non-ASCII");
    assert_eq!(
        read(&"e".repeat(128)).as_deref(),
        Some("e".repeat(128).as_str())
    );
    assert_eq!(
        read("6f1c2b9e-3d4a-4b5c-8d7e-0123456789ab").as_deref(),
        Some("6f1c2b9e-3d4a-4b5c-8d7e-0123456789ab")
    );
    assert_eq!(read("evt").as_deref(), Some("evt"));
}

/// An id with brackets reads as absent, so it cannot alias another id's
/// note marker and swallow a later report.
#[tokio::test]
async fn an_event_id_with_brackets_cannot_alias_another() {
    // An id with brackets would have written a marker ending in
    // ` [event_id:b]`, and a later report with id `b` would have been
    // taken for it. It reads as absent, so the later report is written.
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut first = event("compact", "ses-a", &f.root());
    first["event_id"] = json!("a] [event_id:b");
    first["occurred_at"] = json!(utc(NOW + 5));
    first["excerpt"] = json!("First message.");
    send(&f, "admin", first, NOW + 5).await;
    let mut second = event("compact", "ses-a", &f.root());
    second["event_id"] = json!("b");
    second["occurred_at"] = json!(utc(NOW + 20));
    second["excerpt"] = json!("Second message.");
    let reply = send(&f, "admin", second, NOW + 20).await;
    let task = task_of(&f.store, "t-1").await;
    assert!(
        notes(&task).iter().any(|n| n.contains("Second message.")),
        "the report with id b is written: {reply} {:?}",
        notes(&task)
    );
}

/// A compaction resent under its event id after the transcript grew is
/// the same report: the accepted handoff stays, and no second is added.
#[tokio::test]
async fn a_resent_compaction_keeps_its_accepted_handoff() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut compact = event("compact", "ses-a", &f.root());
    compact["event_id"] = json!("evt-c");
    compact["occurred_at"] = json!(utc(NOW + 5));
    compact["excerpt"] = json!("First message.");
    send(&f, "admin", compact.clone(), NOW + 5).await;
    compact["excerpt"] = json!("A later message the transcript gained.");
    let again = send(&f, "admin", compact, NOW + 10).await;
    let task = task_of(&f.store, "t-1").await;
    assert_eq!(handoff_count(&task), 1, "{again}");
    assert!(
        notes(&task).iter().any(|n| n.contains("First message.")),
        "the accepted handoff stays: {:?}",
        notes(&task)
    );
}

/// A revived claim that got no handoff is still spared a repeated timed
/// end report.
#[tokio::test]
async fn a_replayed_end_spares_a_revived_claim_that_has_no_handoff() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW - 60).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW).await;
    let mut end = event("end", "ses-a", &f.root());
    end["excerpt"] = json!("Done");
    end["occurred_at"] = json!(utc(NOW + 5));
    send(&f, "admin", end.clone(), NOW + 5).await;
    assert_eq!(handoff_count(&task_of(&f.store, "t-1").await), 0);
    let root = f.root();
    assert!(
        crate::task::resolve::renew_seen_at(
            &f.store,
            NS,
            "t-1",
            "ses-a",
            NOW + 30,
            Some(root.as_str()),
            crate::task::claim::ReviveCall::Write,
        )
        .await,
        "the holder's call revives"
    );
    let again = send(&f, "admin", end, NOW + 40).await;
    assert_eq!(again["did"], json!([]), "{again}");
    assert!(claim_of(&f.store, "t-1").await.ended.is_none());
}

/// An untimed end replayed with its event id spares a revived claim that
/// got no handoff on the first end.
#[tokio::test]
async fn an_untimed_replayed_end_spares_a_revived_claim_that_has_no_handoff() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW - 60).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW).await;
    let mut end = event("end", "ses-a", &f.root());
    end["event_id"] = json!("evt-1");
    end["excerpt"] = json!("Done");
    send(&f, "admin", end.clone(), NOW + 5).await;
    assert_eq!(handoff_count(&task_of(&f.store, "t-1").await), 0);
    let root = f.root();
    assert!(
        crate::task::resolve::renew_seen_at(
            &f.store,
            NS,
            "t-1",
            "ses-a",
            NOW + 30,
            Some(root.as_str()),
            crate::task::claim::ReviveCall::Write,
        )
        .await,
        "the holder's call revives"
    );
    let again = send(&f, "admin", end, NOW + 40).await;
    assert_eq!(again["did"], json!([]), "{again}");
    assert!(claim_of(&f.store, "t-1").await.ended.is_none());
}
