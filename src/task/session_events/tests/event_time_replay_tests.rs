//! Event-time grace, replay dedupe and revived-claim behavior.

use super::*;

/// P2-5: the grace runs from the client's event time, not the daemon's
/// receipt time — a queued end flushed long after it happened still
/// hands over to a start flushed with it; a future-dated stamp is
/// receipt time instead.
#[tokio::test]
async fn the_grace_measures_event_time_not_receipt_time() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW - 200).await;
    let mut end = event("end", "ses-a", &f.root());
    end["occurred_at"] = json!(utc(NOW - 120));
    send(&f, "admin", end, NOW).await;
    assert_eq!(
        claim_of(&f.store, "t-1").await.ended.unwrap().at,
        utc(NOW - 120),
        "the end is stamped when it happened"
    );
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    start["occurred_at"] = json!(utc(NOW - 90));
    send(&f, "admin", start, NOW + 6000).await;
    assert_eq!(
        claim_of(&f.store, "t-1").await.holder.session_id,
        "ses-c",
        "30 s by event time, though 6000 s by receipt"
    );

    // The exact boundary by event time: 60 s hands over, 61 s does not,
    // though both are delivered long after they happened.
    for (id, event_age, moves) in [
        ("t-3", HANDOVER_GRACE_SECS, true),
        ("t-4", HANDOVER_GRACE_SECS + 1, false),
    ] {
        seed(&f.store, id, ("ses-b", None), &f.root(), NOW - 200).await;
        let mut end = event("end", "ses-b", &f.root());
        end["occurred_at"] = json!(utc(NOW));
        send(&f, "admin", end, NOW).await;
        let mut start = event("start", "ses-c", &f.root());
        start["replaces"] = json!("ses-b");
        start["occurred_at"] = json!(utc(NOW + event_age));
        send(&f, "admin", start, NOW + 6000).await;
        let holder = claim_of(&f.store, id).await.holder.session_id;
        assert_eq!(
            holder == "ses-c",
            moves,
            "{id} at +{event_age}s by event time"
        );
    }

    seed(&f.store, "t-2", ("ses-x", None), &f.root(), NOW - 200).await;
    let mut future = event("end", "ses-x", &f.root());
    future["occurred_at"] = json!(utc(NOW + 3600));
    send(&f, "admin", future, NOW).await;
    assert_eq!(
        claim_of(&f.store, "t-2").await.ended.unwrap().at,
        utc(NOW),
        "a future-dated stamp falls back to receipt"
    );
}

/// P2-10: an end replayed after the holder's call revived the claim is
/// a no-op — it must not re-end the claim and open a fresh window.
/// With event identity (F0414) the same id is a replay; a different/no
/// identity is a distinct end.
#[tokio::test]
async fn a_replayed_end_does_not_re_end_a_revived_claim() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut first = event("end", "ses-a", &f.root());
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
    let mut again = event("end", "ses-a", &f.root());
    again["event_id"] = json!("evt-1"); // same identity => replay
    let again = send(&f, "admin", again, NOW + 40).await;
    assert_eq!(again["did"], json!([]), "{again}");
    let c = claim_of(&f.store, "t-1").await;
    assert!(c.ended.is_none(), "still live after the replayed end");
    assert_eq!(handoff_count(&task_of(&f.store, "t-1").await), 1);
}

/// An untimed second end with a new event id is a real second end after
/// the claim revived.
#[tokio::test]
async fn an_untimed_second_end_with_a_new_event_id_ends_a_revived_claim_again() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let root = f.root();
    let mut first = event("end", "ses-a", &root);
    first["event_id"] = json!("evt-1");
    send(&f, "admin", first, NOW + 5).await;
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
    second["event_id"] = json!("evt-2");
    let reply = send(&f, "admin", second, NOW + 40).await;
    assert_eq!(reply["did"].as_array().unwrap().len(), 1, "{reply}");
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());
}

/// F0411: a stale (23h-old) client event time on a fresh claim is not
/// trusted (skew-bound, not a flat day) and receipt time stands.
#[tokio::test]
async fn a_stale_event_time_on_a_fresh_claim_uses_receipt_time() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut end = event("end", "ses-a", &f.root());
    end["occurred_at"] = json!(utc(NOW - 23 * 3600)); // 23h old, fresh claim
    send(&f, "admin", end, NOW).await;
    let c = claim_of(&f.store, "t-1").await;
    assert_eq!(
        c.ended.unwrap().at,
        utc(NOW),
        "23h-old event time must fall back to receipt time on a fresh claim"
    );
}

/// F0419: >24h occurred_at fallback boundary (24h+1s -> receipt time).
#[tokio::test]
async fn a_stale_event_time_over_24h_boundary_uses_receipt_time() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut end = event("end", "ses-a", &f.root());
    end["occurred_at"] = json!(utc(NOW - 86_401)); // 24h+1s old
    send(&f, "admin", end, NOW).await;
    let c = claim_of(&f.store, "t-1").await;
    assert_eq!(
        c.ended.unwrap().at,
        utc(NOW),
        "24h+1s old event time must fall back to receipt time"
    );
}

/// A late non-repeat end for a claim that was re-claimed after the
/// event must not backdate-end a re-claimed claim (F0408).
#[tokio::test]
async fn a_late_non_repeat_end_does_not_backdate_end_a_reclaimed_claim() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    // End the original claim (writes a handoff note with reason "end").
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW + 5).await;
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());

    // Re-claim the same task after the event (new claim cycle).
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW + 30).await;
    let before = claim_of(&f.store, "t-1").await;
    assert!(before.ended.is_none(), "re-claimed");

    // A late end that predates the re-claim but is not a repeat (different reason).
    let mut late = event("end", "ses-a", &f.root());
    late["reason"] = json!("timeout"); // different reason => non-repeat note
    late["occurred_at"] = json!(utc(NOW + 2)); // before the re-claim at NOW+30
    let reply = send(&f, "admin", late, NOW + 40).await;
    let c = claim_of(&f.store, "t-1").await;
    assert!(
        c.ended.is_none(),
        "late non-repeat end must not backdate-end a re-claimed claim: {reply:?} claim={c:?}"
    );
    // The claim cycle anchor is unchanged (not back-dated).
    assert_eq!(c.claimed_at, before.claimed_at);
}

/// An untimed replay still spares a revived claim after a later handoff
/// replaces the first note (and its event id marker) in place.
#[tokio::test]
async fn an_untimed_replay_spares_a_revived_claim_after_a_replacement_handoff() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let root = f.root();
    let mut first = event("end", "ses-a", &root);
    first["event_id"] = json!("evt-1");
    first["excerpt"] = json!("Done");
    let sent = send(&f, "admin", first.clone(), NOW + 5).await;
    assert_eq!(sent["did"].as_array().unwrap().len(), 1, "{sent}");
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());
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
    let mut compact = event("compact", "ses-a", &root);
    compact["event_id"] = json!("evt-c");
    compact["excerpt"] = json!("Compacting");
    let replaced = send(&f, "admin", compact, NOW + 35).await;
    assert_eq!(replaced["did"].as_array().unwrap().len(), 1, "{replaced}");
    assert_eq!(handoff_count(&task_of(&f.store, "t-1").await), 1);
    let stored = task_of(&f.store, "t-1").await;
    let note = stored["history"][0]["note"].as_str().unwrap_or("");
    assert!(
        !note.contains("[event_id:evt-1]"),
        "the fixture replaced the first marker: {note}"
    );

    let replay = send(&f, "admin", first, NOW + 40).await;
    assert_eq!(replay["did"], json!([]), "{replay}");
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_none(),
        "the replayed untimed end must not end the revived claim"
    );
}

/// F0414: an untimed second end after revival ends the claim again
/// (sequence/event identity distinguishes replay from second end).
#[tokio::test]
async fn two_untimed_ends_after_revival_end_the_claim_again() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let root = f.root();

    // First untimed end.
    let r1 = send(&f, "admin", event("end", "ses-a", &root), NOW + 5).await;
    assert_eq!(r1["did"].as_array().unwrap().len(), 1, "{r1}");
    assert!(claim_of(&f.store, "t-1").await.ended.is_some(), "first end");

    // Revive.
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
        "revived"
    );
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_none(),
        "revived live"
    );

    // Second untimed end (no occurred_at) must end the revived claim.
    let r2 = send(&f, "admin", event("end", "ses-a", &root), NOW + 40).await;
    assert_eq!(r2["did"].as_array().unwrap().len(), 1, "{r2}");
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_some(),
        "second untimed end after revival must end the claim"
    );
}

/// A timed end stamped after the revival is a real second end, even
/// when its note repeats the first: the claim ends again and the note
/// is not written twice. The same end stamped before the revival is
/// the replay and stays a no-op.
#[tokio::test]
async fn a_later_timed_end_ends_a_revived_claim_again() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let root = f.root();
    let timed_end = |at: i64| {
        let mut e = event("end", "ses-a", &root);
        e["occurred_at"] = json!(utc(at));
        e
    };
    send(&f, "admin", timed_end(NOW + 5), NOW + 5).await;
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
    let replay = send(&f, "admin", timed_end(NOW + 5), NOW + 40).await;
    assert_eq!(replay["did"], json!([]), "{replay}");
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_none(),
        "the timed replay does not re-end"
    );
    let later = send(&f, "admin", timed_end(NOW + 50), NOW + 50).await;
    assert_eq!(later["did"].as_array().unwrap().len(), 1, "{later}");
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_some(),
        "a later real end ends the revived claim again"
    );
    assert_eq!(
        handoff_count(&task_of(&f.store, "t-1").await),
        1,
        "the repeated end writes no second note"
    );
}

/// F0415: stamp parse/format spellings round-trip through one helper.
#[test]
fn stamp_parse_format_round_trip_table() {
    let cases = [
        (0_i64, "1970-01-01T00:00:00Z"),
        (1_800_000_000_i64, "2027-01-15T08:00:00Z"),
        (1_234_567_890_i64, "2009-02-13T23:31:30Z"),
    ];
    for (epoch, spelling) in cases {
        assert_eq!(utc(epoch), spelling, "format {epoch}");
        assert_eq!(parse_stamp_epoch(spelling), Some(epoch), "parse {spelling}");
        assert_eq!(stamp_epoch(spelling), Some(epoch), "stamp_epoch {spelling}");
        assert_eq!(
            parse_stamp_epoch(&utc(epoch)),
            Some(epoch),
            "round trip {epoch}"
        );
    }
    for bad in ["", "nope", "2027-01-15T08:00:00"] {
        assert_eq!(parse_stamp_epoch(bad), None, "bad {bad}");
    }
}

/// P3-2: replay dedupe scans the whole history, not only its last
/// entry — an interleaved note does not resurrect a duplicate.
#[test]
fn replay_dedupe_finds_the_note_beyond_an_interleaved_entry() {
    let note_at = |h: i64| format!("handoff (end, {}): status in_progress.", utc(h));
    let task = json!({
        "history": [
            { "session": "ses-a", "at": utc(NOW - 100), "note": note_at(NOW - 100) },
            { "session": "ses-b", "at": utc(NOW - 50), "note": "unrelated work" },
        ]
    });
    assert!(repeats_handoff(&task, "ses-a", &note_at(NOW)));
    assert!(!repeats_handoff(&task, "ses-b", &note_at(NOW)));
    let other = "handoff (end, ".to_string() + &utc(NOW) + "): status blocked.";
    assert!(!repeats_handoff(&task, "ses-a", &other));
}

/// P2-12: a write failure for one task mid-report reports the tasks
/// that landed, fails retryably, and the replay finishes only the rest.
#[tokio::test]
async fn a_partial_write_failure_lands_the_rest_on_replay() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW).await;
    let flaky = Arc::new(FlakyStore {
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(Some("t-2".to_string())),
        fail_list_global: std::sync::atomic::AtomicBool::new(false),
    });
    let store: Arc<dyn VectorStore> = flaky.clone();
    let end = SessionEvent::from_json(&event("end", "ses-a", &f.root()));
    let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 5).await;
    assert!(reply["error"].is_string(), "{reply}");
    assert_eq!(reply["did"].as_array().unwrap().len(), 1, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("t-2"), "{reply}");
    assert!(
        claim_of(&f.store, "t-1").await.ended.is_some(),
        "t-1 landed"
    );
    assert!(
        claim_of(&f.store, "t-2").await.ended.is_none(),
        "t-2 did not"
    );

    *flaky.fail_write_id.lock().unwrap() = None;
    let reply = handle_session_event_at(end, store, "admin", NOW + 6).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["did"].as_array().unwrap().len(), 1, "{reply}");
    assert!(claim_of(&f.store, "t-2").await.ended.is_some());
    assert_eq!(
        handoff_count(&task_of(&f.store, "t-1").await),
        1,
        "the landed task is not noted again"
    );
}

/// P2 review: a partial end retry keeps the handoff on the original
/// target instead of writing it on another live claim.
#[tokio::test]
async fn a_partial_end_retry_keeps_the_handoff_on_the_original_target() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW).await;
    let flaky = Arc::new(FlakyStore {
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(Some("t-2".to_string())),
        fail_list_global: std::sync::atomic::AtomicBool::new(false),
    });
    let store: Arc<dyn VectorStore> = flaky.clone();
    let end = SessionEvent::from_json(&event("end", "ses-a", &f.root()));
    let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 5).await;
    assert!(reply["error"].is_string(), "{reply}");
    assert_eq!(
        handoff_count(&task_of(&f.store, "t-1").await),
        1,
        "the target landed"
    );

    *flaky.fail_write_id.lock().unwrap() = None;
    let reply = handle_session_event_at(end, store, "admin", NOW + 6).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert!(
        claim_of(&f.store, "t-2").await.ended.is_some(),
        "the retry ends the remaining claim"
    );
    assert_eq!(
        handoff_count(&task_of(&f.store, "t-1").await),
        1,
        "the original target keeps the one handoff"
    );
    assert_eq!(
        handoff_count(&task_of(&f.store, "t-2").await),
        0,
        "the retry does not write the handoff on another claim"
    );
}

/// Replay dedupe matches a new entry by its session token, and an entry
/// written before tokens by its raw session.
#[test]
fn replay_dedupe_matches_by_token_or_old_raw_session() {
    let note = |h: i64| format!("handoff (end, {}): status in_progress.", utc(h));
    for entry in [
        json!({ "session_token": claim::opaque_session_token("ses-a"), "at": utc(NOW - 9), "note": note(NOW - 9) }),
        json!({ "session": "ses-a", "at": utc(NOW - 9), "note": note(NOW - 9) }),
    ] {
        let task = json!({ "history": [entry] });
        assert!(repeats_handoff(&task, "ses-a", &note(NOW)), "{task}");
        assert!(!repeats_handoff(&task, "ses-b", &note(NOW)), "{task}");
    }
}

/// Callers that are not a real session never match each other's entries.
#[test]
fn anonymous_entries_are_never_deduped() {
    let note = |h: i64| format!("handoff (end, {}): status in_progress.", utc(h));
    for anon in ["", "  ", "unknown"] {
        let task = json!({ "history": [
            { "session": anon, "at": utc(NOW - 9), "note": note(NOW - 9) },
            { "session_token": claim::opaque_session_token(anon), "at": utc(NOW - 8), "note": note(NOW - 8) },
        ]});
        assert!(!repeats_handoff(&task, anon, &note(NOW)), "{anon:?}");
    }
}
