//! Claim handover when a start or clear replaces a predecessor session.

use super::*;

/// A start's word that it replaces a session is no proof: without the
/// daemon's own record of that session's end, its live claim stays put.
#[tokio::test]
async fn a_start_never_takes_a_live_claim_whose_session_has_not_ended() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["did"], json!([]), "{reply}");
    let c = claim_of(&f.store, "t-1").await;
    assert_eq!(c.holder.session_id, "ses-a");
    assert!(c.ended.is_none());
}

/// A claim that went stale before its session ended never becomes
/// transferable through that end: not on Codex's start that reports the
/// end itself, nor on an end followed by the start that replaces it.
#[tokio::test]
async fn a_claim_stale_before_the_end_is_never_handed_over() {
    let f = fixture().await;
    let stale = NOW - gate::STALE_AFTER_SECS - 10;
    seed(&f.store, "t-codex", ("ses-a", None), &f.root(), stale).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["replaced_ended"] = json!(true);
    send(&f, "admin", ev, NOW).await;
    assert_eq!(
        claim_of(&f.store, "t-codex").await.holder.session_id,
        "ses-a"
    );

    seed(&f.store, "t-claude", ("ses-x", None), &f.root(), stale).await;
    send(&f, "admin", event("end", "ses-x", &f.root()), NOW).await;
    let mut start = event("start", "ses-y", &f.root());
    start["replaces"] = json!("ses-x");
    send(&f, "admin", start, NOW + 1).await;
    let task = task_of(&f.store, "t-claude").await;
    assert_eq!(claim::read_claim(&task).unwrap().holder.session_id, "ses-x");
    assert!(
        notes(&task).iter().any(|n| n.starts_with("handoff (end, ")),
        "the handoff is still written"
    );
}

/// A write the store refuses is not acknowledged, so the plugin keeps
/// the report; the replay finishes the work, and a replay of a report
/// already applied changes nothing.
#[tokio::test]
async fn a_failed_write_is_not_acknowledged_and_a_replay_is_harmless() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    flaky.fail_writes.store(true, Ordering::SeqCst);
    let store: Arc<dyn VectorStore> = flaky.clone();
    let end = SessionEvent::from_json(&event("end", "ses-a", &f.root()));
    let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 5).await;
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert!(reply["error"].is_string(), "{reply}");
    assert!(claim_of(&f.store, "t-1").await.ended.is_none());

    flaky.fail_writes.store(false, Ordering::SeqCst);
    flaky.fail_list.store(true, Ordering::SeqCst);
    let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 5).await;
    assert!(reply["error"].is_string(), "a failed listing: {reply}");

    flaky.fail_list.store(false, Ordering::SeqCst);
    let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 6).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["did"].as_array().unwrap().len(), 1, "{reply}");
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    let start = SessionEvent::from_json(&start);
    handle_session_event_at(start.clone(), store.clone(), "admin", NOW + 7).await;
    let before = task_of(&f.store, "t-1").await;
    assert_eq!(
        claim::read_claim(&before).unwrap().holder.session_id,
        "ses-c"
    );

    // Replays: the end finds no claim of ses-a left, the start finds
    // nothing ses-a still holds or ended in the grace.
    let again = handle_session_event_at(end, store.clone(), "admin", NOW + 8).await;
    assert_eq!(again["did"], json!([]), "{again}");
    let again = handle_session_event_at(start, store, "admin", NOW + 9).await;
    assert_eq!(again["did"], json!([]), "{again}");
    assert_eq!(task_of(&f.store, "t-1").await, before);
}

/// A handover whose save fails for one claim lists that claim under the
/// error only: no `handed_over` entry for it, and its holder stays put,
/// while the claim that saved is listed and moved.
#[tokio::test]
async fn a_failed_handover_save_gets_no_handed_over_entry() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW).await;
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    let store: Arc<dyn VectorStore> = flaky.clone();
    let end = SessionEvent::from_json(&event("end", "ses-a", &f.root()));
    let reply = handle_session_event_at(end, store.clone(), "admin", NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");

    *flaky.fail_write_id.lock().unwrap() = Some("t-2".to_string());
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    let start = SessionEvent::from_json(&start);
    let reply = handle_session_event_at(start.clone(), store.clone(), "admin", NOW + 6).await;
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("t-2"), "{reply}");
    let did = reply["did"].as_array().unwrap();
    assert!(!did.iter().any(|e| e["task_id"] == "t-2"), "{reply}");
    let saved: Vec<_> = did.iter().filter(|e| e["task_id"] == "t-1").collect();
    assert_eq!(saved.len(), 1, "{reply}");
    assert_eq!(saved[0]["action"], "handed_over", "{reply}");
    assert!(saved[0].get("signed").is_none(), "{reply}");
    assert_eq!(claim_of(&f.store, "t-1").await.holder.session_id, "ses-c");
    assert_eq!(claim_of(&f.store, "t-2").await.holder.session_id, "ses-a");

    // The replay moves the claim that failed, and lists it once.
    *flaky.fail_write_id.lock().unwrap() = None;
    let reply = handle_session_event_at(start, store, "admin", NOW + 7).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let did = reply["did"].as_array().unwrap();
    let moved: Vec<_> = did.iter().filter(|e| e["task_id"] == "t-2").collect();
    assert_eq!(moved.len(), 1, "{reply}");
    assert_eq!(moved[0]["action"], "handed_over", "{reply}");
    assert!(!did.iter().any(|e| e["task_id"] == "t-1"), "{reply}");
    assert_eq!(claim_of(&f.store, "t-2").await.holder.session_id, "ses-c");
}

#[cfg(test)]
#[tokio::test]
async fn a_clear_hands_over_a_subagent_claim_with_no_folder_recorded() {
    let f = fixture().await;
    seed(&f.store, "t-sub", ("ses-a", Some("agent-1")), "", NOW).await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let moved = claim_of(&f.store, "t-sub").await;
    assert_eq!(moved.holder.session_id, "ses-c", "{reply}");
    assert_eq!(moved.holder.agent_id.as_deref(), Some("agent-1"));
    assert!(moved.ended.is_none());
    // The stored worktree is exactly the seeded shape: no folder stayed
    // no folder, never rewritten to the starting folder (#746 F0537).
    assert_eq!(moved.worktree, None, "no folder must stay no folder");
    assert_eq!(moved.history[0].ended.reason, EndReason::HandedOver);
    // A claim that recorded no folder is written to the starting
    // folder's session file (AC4).
    let ids = sorted_unique(session_file_ids(f.repo.path(), "ses-c"));
    assert_eq!(ids, vec!["t-sub".to_string()], "exact handover cell");
}

#[tokio::test]
async fn a_clear_hands_over_a_subagent_claim_in_another_worktree() {
    let f = fixture().await;
    let other = git_repo();
    let elsewhere = other.path().to_string_lossy().into_owned();
    seed(&f.store, "t-here", ("ses-a", None), &f.root(), NOW).await;
    seed(
        &f.store,
        "t-sub",
        ("ses-a", Some("agent-1")),
        &elsewhere,
        NOW,
    )
    .await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let moved = claim_of(&f.store, "t-sub").await;
    assert_eq!(moved.holder.session_id, "ses-c", "{reply}");
    assert_eq!(moved.worktree.as_deref(), Some(elsewhere.as_str()));
    // The root's session file names only the claim made in the root.
    let ids = sorted_unique(session_file_ids(f.repo.path(), "ses-c"));
    assert_eq!(
        ids,
        vec!["t-here".to_string()],
        "exactly the root claim, never the elsewhere one"
    );
}

#[tokio::test]
async fn a_start_that_replaces_moves_only_that_sessions_claims() {
    let f = fixture().await;
    let other = git_repo();
    seed(&f.store, "t-a", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-b", ("ses-b", None), &f.root(), NOW).await;
    seed(
        &f.store,
        "t-a-elsewhere",
        ("ses-a", None),
        &other.path().to_string_lossy(),
        NOW,
    )
    .await;
    // The daemon records ses-a's end first; that end is the proof.
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let moved = claim_of(&f.store, "t-a").await;
    assert_eq!(moved.holder.session_id, "ses-c");
    assert!(moved.ended.is_none());
    assert_eq!(moved.history[0].holder.session_id, "ses-a");
    assert_eq!(moved.history[0].ended.reason, EndReason::HandedOver);
    assert!(notes(&task_of(&f.store, "t-a").await).contains(&format!(
        "session {} replaced by {} (clear)",
        claim::opaque_session_token("ses-a"),
        claim::opaque_session_token("ses-c")
    )));
    assert_eq!(claim_of(&f.store, "t-b").await.holder.session_id, "ses-b");
    // The replaced session's claim in another folder moves too.
    assert_eq!(
        claim_of(&f.store, "t-a-elsewhere").await.holder.session_id,
        "ses-c"
    );
}

#[tokio::test]
async fn a_clear_hands_over_a_claim_its_end_just_closed() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    send(&f, "admin", ev.clone(), NOW + HANDOVER_GRACE_SECS).await;
    let c = claim_of(&f.store, "t-1").await;
    assert_eq!(c.holder.session_id, "ses-c", "within the grace it moves");
    assert!(c.ended.is_none());

    seed(&f.store, "t-2", ("ses-x", None), &f.root(), NOW).await;
    send(&f, "admin", event("end", "ses-x", &f.root()), NOW).await;
    let mut late = event("start", "ses-y", &f.root());
    late["replaces"] = json!("ses-x");
    send(&f, "admin", late, NOW + HANDOVER_GRACE_SECS + 1).await;
    let c = claim_of(&f.store, "t-2").await;
    assert_eq!(c.holder.session_id, "ses-x", "after the grace it stays");
    assert_eq!(c.ended.unwrap().reason, EndReason::SessionEnded);
}

/// F0292 (#746): a start naming a predecessor whose end was reported by a
/// different authenticated principal must not move the claim.
#[tokio::test]
async fn handover_requires_the_end_reporters_principal() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let ended = claim_of(&f.store, "t-1").await;
    assert_eq!(
        ended.ended.as_ref().and_then(|e| e.by_principal.as_deref()),
        Some("admin"),
        "end records the authenticated principal"
    );
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    let refused = send(&f, "alice", start.clone(), NOW + 1).await;
    assert_eq!(refused["ok"], json!(true), "{refused}");
    let c = claim_of(&f.store, "t-1").await;
    assert_eq!(
        c.holder.session_id, "ses-a",
        "a different principal's start must not move the claim"
    );
    assert_eq!(
        c.ended.as_ref().and_then(|e| e.by_principal.as_deref()),
        Some("admin")
    );
    // The same principal's start still hands over within the grace.
    send(&f, "admin", start, NOW + 2).await;
    let moved = claim_of(&f.store, "t-1").await;
    assert_eq!(moved.holder.session_id, "ses-c");
    assert!(moved.ended.is_none());
}

/// The notes a clear writes by itself do not hide the one an agent left:
/// the new session's file still shows it.
#[cfg(test)]
#[tokio::test]
async fn session_handoff_after_clear_is_the_agents_note() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let (task, vector) = load_task(&f.store, NS, "t-1").await.unwrap();
    let ctx = note_ctx(&task, "ses-a", "Next: run the parser tests".into());
    let noted = annotate(&task, &ctx);
    save_task(&f.store, NS, "t-1", vector, noted.payload)
        .await
        .unwrap();
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    send(&f, "admin", start, NOW + 1).await;

    assert_eq!(notes(&task_of(&f.store, "t-1").await).len(), 3);
    let path = f
        .repo
        .path()
        .join(".NeuroStrata")
        .join("active_session.json");
    let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(file["session_id"], json!("ses-c"), "{file}");
    assert_eq!(
        file["handoff_note"],
        json!("Next: run the parser tests"),
        "{file}"
    );
}

/// The handover, not a fallback, is how a session after `/clear` gets
/// its work: the new session resolves to its predecessor's claim, and a
/// session in another window still gets nothing.
#[cfg(test)]
#[tokio::test]
async fn after_clear_the_new_session_gets_its_predecessors_claim() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut end = event("end", "ses-a", &f.root());
    end["reason"] = json!("clear");
    send(&f, "admin", end, NOW).await;
    let mut start = event("start", "ses-a2", &f.root());
    start["replaces"] = json!("ses-a");
    send(&f, "admin", start, NOW + 1).await;

    let rows = in_progress_tasks(&f.store, NS, NOW + 1).await.unwrap();
    let root = f.root();
    let resolved = |session: &str| {
        let caller = crate::task::resolve::Caller {
            session_id: session,
            folder: Some(root.as_str()),
            agent_id: None,
        };
        crate::task::resolve::active_task_for(&rows, &caller, |_| true).map(|r| r.id.clone())
    };
    assert_eq!(resolved("ses-a2").as_deref(), Some("t-1"));
    assert_eq!(resolved("ses-b"), None, "another window holds nothing");
}

/// Regression (#672 P1-1): a successor's `replaced_ended` assertion is not
/// proof the holder session ended. A live, never-ended claim must not move.
#[tokio::test]
async fn replaced_ended_does_not_manufacture_an_end_or_move_a_live_claim() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["replaced_ended"] = json!(true);
    ev["reason"] = json!("clear");
    send(&f, "admin", ev, NOW + 5).await;
    let task = task_of(&f.store, "t-1").await;
    let c = claim::read_claim(&task).unwrap();
    assert_eq!(
        c.holder.session_id, "ses-a",
        "live claim must not move on successor assertion alone"
    );
    assert!(c.ended.is_none(), "no manufactured end record");
    assert!(
        !notes(&task).iter().any(|n| n.contains(&format!(
            "replaced by {}",
            claim::opaque_session_token("ses-c")
        ))),
        "no handover note"
    );
}

/// P3-15: a start that races the predecessor's in-flight end applies
/// nothing, answers with an `error` reply (kept and retried), and hands over on replay.
#[tokio::test]
async fn a_start_racing_an_in_flight_end_is_retried_not_lost() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    let reply = send(&f, "admin", start.clone(), NOW + 5).await;
    assert!(reply["error"].is_string(), "{reply}");
    assert_eq!(reply["did"], json!([]), "{reply}");
    assert_eq!(claim_of(&f.store, "t-1").await.holder.session_id, "ses-a");

    send(&f, "admin", event("end", "ses-a", &f.root()), NOW + 6).await;
    let reply = send(&f, "admin", start, NOW + 7).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(claim_of(&f.store, "t-1").await.holder.session_id, "ses-c");
}

/// F0404 (#746): a live predecessor claim in another folder must not wedge
/// a start in this folder. The other folder's claim stays with its holder;
/// once ended, the same claim still hands over namespace-wide.
#[tokio::test]
async fn a_live_predecessor_claim_in_another_folder_does_not_wedge_start() {
    let f = fixture().await;
    let other = git_repo();
    seed(
        &f.store,
        "t-elsewhere",
        ("ses-a", None),
        &other.path().to_string_lossy(),
        NOW,
    )
    .await;
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-a");
    let reply = send(&f, "admin", start.clone(), NOW + 2).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["did"], json!([]), "{reply}");
    let elsewhere = claim_of(&f.store, "t-elsewhere").await;
    assert_eq!(
        elsewhere.holder.session_id, "ses-a",
        "the live other-folder claim stays with its holder"
    );
    assert!(elsewhere.ended.is_none());

    // Once ses-a's end lands, the same other-folder claim hands over
    // namespace-wide from a start in this folder.
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW + 3).await;
    let reply = send(&f, "admin", start, NOW + 4).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let moved = claim_of(&f.store, "t-elsewhere").await;
    assert_eq!(moved.holder.session_id, "ses-c");
    assert!(moved.ended.is_none());
}

/// The replacement note and its entry name sessions by token, never by raw id.
#[tokio::test]
async fn the_replacement_note_names_tokens() {
    let f = fixture().await;
    seed(&f.store, "t-a", ("ses-a", None), &f.root(), NOW).await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    send(&f, "admin", ev, NOW + 5).await;
    let task = task_of(&f.store, "t-a").await;
    let want = format!(
        "session {} replaced by {} (clear)",
        claim::opaque_session_token("ses-a"),
        claim::opaque_session_token("ses-c")
    );
    assert!(notes(&task).contains(&want), "{:?}", notes(&task));
    assert!(is_lifecycle_note(&want));
    let last = task["history"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        last["session_token"],
        json!(claim::opaque_session_token("ses-c")),
        "{last}"
    );
    assert!(last.get("session").is_none(), "{last}");
    assert!(!last.to_string().contains("ses-a"), "{last}");
}

/// A takeover after a session end names the old holder and both sessions by
/// token in its notes.
#[tokio::test]
async fn takeover_notes_name_sessions_by_token() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-A", None), &f.root(), NOW).await;
    let reply = send(&f, "admin", event("end", "ses-A", &f.root()), NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let (session, name) = ("ses-B", "agent-b");
    let reply = crate::task::handle_task_claim(
        json!({ "namespace": NS, "id": "t-1", "session_id": session,
                "assignee": name }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let task = task_of(&f.store, "t-1").await;
    let written: Vec<String> = task["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| {
            h["note"]
                .as_str()
                .is_some_and(|n| n.starts_with("release:") || n.contains("took over"))
        })
        .map(|h| h.to_string())
        .collect();
    assert!(!written.is_empty(), "no takeover notes: {task}");
    for entry in &written {
        assert!(
            !entry.contains("ses-A") && !entry.contains("ses-B"),
            "{entry}"
        );
    }
    assert!(
        written
            .iter()
            .any(|e| e.contains(&claim::opaque_session_token("ses-A"))),
        "{written:?}"
    );
}

/// An older row stored the claimer's raw session id as its assignee. A
/// handover entry names the new session by token,
/// and never copies that raw id into new history.
#[cfg(test)]
#[tokio::test]
async fn a_legacy_raw_assignee_never_reaches_new_history() {
    let f = fixture().await;
    seed(&f.store, "t-a", ("ses-a", None), &f.root(), NOW).await;
    let (mut task, vector) = load_task(&f.store, NS, "t-a").await.unwrap();
    claim::set_assignee(task_obj_mut(&mut task.payload), "ses-a");
    save_task(&f.store, NS, "t-a", vector, task.payload)
        .await
        .unwrap();
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    send(&f, "admin", ev, NOW + 5).await;

    let task = task_of(&f.store, "t-a").await;
    let written: Vec<&Value> = task["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h.get("session_token").is_some())
        .collect();
    assert!(!written.is_empty(), "{task}");
    for entry in written {
        assert!(!entry.to_string().contains("\"ses-a\""), "{entry}");
        assert_ne!(entry["by"], "ses-a", "{entry}");
    }
    let last = task["history"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        last["by"],
        json!(claim::opaque_session_token("ses-c")),
        "{last}"
    );
}

/// After a handover the stored assignee can be the earlier holder's raw
/// session id. When that claim goes stale and is taken over, the notes name
/// the holder by token and never copy either raw id.
#[cfg(test)]
#[tokio::test]
async fn takeover_after_a_handover_names_the_holder_by_token() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let (mut task, vector) = load_task(&f.store, NS, "t-1").await.unwrap();
    claim::set_assignee(task_obj_mut(&mut task.payload), "ses-a");
    save_task(&f.store, NS, "t-1", vector, task.payload)
        .await
        .unwrap();
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    send(&f, "admin", ev, NOW + 5).await;

    // Age the handed-over claim so the wall clock sees it stale.
    let long_ago = utc(1_700_000_000);
    let (mut task, vector) = load_task(&f.store, NS, "t-1").await.unwrap();
    let mut c = claim::read_claim(&task.payload.metadata["task"]).expect("claim");
    assert_eq!(c.holder.session_id, "ses-c");
    c.seen_at = Some(long_ago.clone());
    c.claimed_at = Some(long_ago.clone());
    let obj = task_obj_mut(&mut task.payload);
    claim::write_claim(obj, &c, Some("ses-a"));
    obj.insert("updated_at".into(), json!(long_ago));
    save_task(&f.store, NS, "t-1", vector, task.payload)
        .await
        .unwrap();

    let reply = crate::task::handle_task_claim(
        json!({ "namespace": NS, "id": "t-1", "session_id": "ses-b", "assignee": "agent-b" }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let task = task_of(&f.store, "t-1").await;
    let history = task["history"].as_array().unwrap();
    let took = history
        .iter()
        .rev()
        .find(|h| h["note"].as_str().is_some_and(|n| n.contains("took over")))
        .unwrap_or_else(|| panic!("no takeover: {task}"));
    let release = history
        .iter()
        .rev()
        .find(|h| {
            h["note"]
                .as_str()
                .is_some_and(|n| n.starts_with("release:"))
        })
        .unwrap_or_else(|| panic!("no release: {task}"));
    let holder = claim::opaque_session_token("ses-c");
    for entry in [release, took] {
        for raw in ["ses-a", "ses-b", "ses-c"] {
            assert!(
                !entry.to_string().contains(&format!("\"{raw}")),
                "{raw}: {entry}"
            );
            assert!(
                !entry["note"].as_str().unwrap().contains(raw),
                "{raw}: {entry}"
            );
        }
        assert_eq!(
            entry["session_token"],
            json!(claim::opaque_session_token("ses-b")),
            "{entry}"
        );
        assert_eq!(entry["by"], "agent-b", "{entry}");
        assert!(entry["note"].as_str().unwrap().contains(&holder), "{entry}");
    }
}

/// A stale claim whose stored assignee is the incoming caller's own session
/// id: the takeover note names the old holder by token and never copies the
/// caller's raw id.
#[cfg(test)]
#[tokio::test]
async fn takeover_never_names_the_incoming_session_by_its_raw_id() {
    let f = fixture().await;
    // Last seen long ago: stale by the wall clock.
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), 1_700_000_000).await;
    let (mut task, vector) = load_task(&f.store, NS, "t-1").await.unwrap();
    claim::set_assignee(task_obj_mut(&mut task.payload), "ses-b");
    save_task(&f.store, NS, "t-1", vector, task.payload)
        .await
        .unwrap();
    let reply = crate::task::handle_task_claim(
        json!({ "namespace": NS, "id": "t-1", "session_id": "ses-b", "assignee": "agent-b" }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let task = task_of(&f.store, "t-1").await;
    let took = task["history"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|h| h["note"].as_str().is_some_and(|n| n.contains("took over")))
        .cloned()
        .unwrap_or_else(|| panic!("no takeover: {task}"));
    let note = took["note"].as_str().unwrap();
    assert!(!note.contains("ses-b") && !note.contains("ses-a"), "{note}");
    assert!(
        note.contains(&claim::opaque_session_token("ses-a")),
        "{note}"
    );
}

#[tokio::test]
async fn compact_report_extreme_occurred_at_does_not_panic_and_uses_receipt_time() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let mut ev = event("compact", "ses-a", &f.root());
    ev["occurred_at"] = json!("-9223372036854775808");
    ev["excerpt"] = json!("handoff survives i64::MIN");
    let reply = send(&f, "admin", ev, NOW).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let task = task_of(&f.store, "t-1").await;
    let expected_at = chrono::DateTime::from_timestamp(NOW, 0)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let expected_note_stamp = format!("handoff (compact, {expected_at})");
    assert!(
        task["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["note"].as_str().is_some_and(|n| {
                n.contains("handoff survives i64::MIN") && n.contains(&expected_note_stamp)
            })),
        "expected receipt time {expected_at} in {task}"
    );
    assert_eq!(task["claim"]["seen_at"], json!(expected_at), "{task}");
}

#[tokio::test]
async fn task_get_include_history_redacts_legacy_handover_note_while_preserving_stored_note() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-c", None), &f.root(), NOW).await;
    let (mut task, vector) = load_task(&f.store, NS, "t-1").await.unwrap();
    let raw_note = "session ses-a replaced by ses-c (clear)";
    task.payload.metadata["task"]["claim"]["history"] = json!([{
        "holder": { "session_id": "ses-a", "agent_id": null },
        "claimed_at": "2026-01-01T00:00:00Z",
        "seen_at": "2026-01-01T00:00:00Z",
        "ended": {
            "reason": "handed_over",
            "at": "2026-01-01T00:01:00Z",
            "note": raw_note
        }
    }]);
    save_task(&f.store, NS, "t-1", vector, task.payload)
        .await
        .unwrap();

    let reply = crate::task::handle_task_get(
        json!({ "namespace": NS, "id": "t-1", "include_history": true }),
        f.store.clone(),
    )
    .await;
    let parsed: Value = serde_json::from_str(&reply).expect("task_get json");
    let claim_str = serde_json::to_string(&parsed["claim"]).unwrap();
    assert!(
        !claim_str.contains("ses-a") && !claim_str.contains("ses-c"),
        "claim view must redact raw session ids: {claim_str}"
    );
    let stored = task_of(&f.store, "t-1").await;
    assert_eq!(
        stored["claim"]["history"][0]["ended"]["note"],
        json!(raw_note),
        "stored note must remain untouched"
    );
}
