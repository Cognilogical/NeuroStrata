//! Legacy claim lease behavior under session lifecycle reports.

use super::*;

/// A claim read from the old fields and one from a claim object, both
/// recorded in the same other folder, are classified alike: `read_claim`
/// folds the legacy row's worktree into the claim, so neither moves into
/// the starting folder's session file.
#[tokio::test]
async fn a_legacy_claim_is_classified_by_its_recorded_folder_like_a_native_one() {
    let f = fixture().await;
    let other = authorized_folder_with_session("ses-a", &["t-native"]);
    let elsewhere = other.path().to_string_lossy().into_owned();
    seed(&f.store, "t-here", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-native", ("ses-a", None), &elsewhere, NOW).await;
    seed_legacy(&f.store, "t-legacy", "ses-a", &elsewhere, NOW).await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    for id in ["t-native", "t-legacy"] {
        assert_eq!(
            claim_of(&f.store, id).await.holder.session_id,
            "ses-c",
            "{id}: {reply}"
        );
    }
    // Both landed in the other folder: its file drops ses-a's entry for
    // them, and the root file names neither.
    assert!(
        session_entry(other.path(), "ses-a").is_none(),
        "both claims are classified into the other folder"
    );
    let root_ids = session_file_ids(f.repo.path(), "ses-c");
    for id in ["t-native", "t-legacy"] {
        assert!(!root_ids.contains(&id.to_string()), "{root_ids:?}");
    }
}

/// An in-progress task with a legacy claim (the old fields only) that
/// `session` took in `worktree`, last updated at `updated`.
#[cfg(test)]
async fn seed_legacy(
    store: &Arc<dyn VectorStore>,
    id: &str,
    session: &str,
    worktree: &str,
    updated: i64,
) {
    let task = json!({
        "status": "in_progress",
        "updated_at": utc(updated),
        "assignee": "agent",
        "session_id": session,
        "worktree": worktree,
    });
    let vector = StubEmbedder.embed(id).await.unwrap();
    store
        .upsert(
            NS,
            id,
            vector,
            MemoryPayload {
                content: format!("title of {id}"),
                user_id: "tester".into(),
                memory_type: "task".into(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "task": task }),
            },
        )
        .await
        .unwrap();
}

async fn legacy_state(store: &Arc<dyn VectorStore>, id: &str, now: i64) -> KernelClaimState {
    let task = task_of(store, id).await;
    let c = claim::read_claim(&task).expect("claim");
    assert!(c.legacy, "{task}");
    claim::liveness(Some(&c), claim::updated_at_of(Some(&task), now), now)
}

/// A legacy claim's lease is the task's last update, so a lifecycle
/// note must not renew it: a stale claim stays stale through its
/// session's end and every replay, and is never handed over.
#[tokio::test]
async fn an_end_never_revives_a_stale_legacy_claim() {
    let f = fixture().await;
    // annotate stamps the wall clock, so the reports run at real time.
    let now = chrono::Utc::now().timestamp();
    let stale = now - gate::STALE_AFTER_SECS - 10;
    seed_legacy(&f.store, "t-old", "ses-a", &f.root(), stale).await;
    let reply = send(&f, "admin", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(
        reply["did"],
        json!([{ "task_id": "t-old", "action": "handoff" }])
    );
    assert_eq!(
        legacy_state(&f.store, "t-old", now).await,
        KernelClaimState::Stale
    );
    let task = task_of(&f.store, "t-old").await;
    assert_eq!(task["updated_at"], json!(utc(stale)));
    assert!(notes(&task).iter().any(|n| n.starts_with("handoff (end, ")));

    // The replayed end and the start that replaces ses-a move nothing.
    send(&f, "admin", event("end", "ses-a", &f.root()), now + 1).await;
    let mut start = event("start", "ses-b", &f.root());
    start["replaces"] = json!("ses-a");
    start["replaced_ended"] = json!(true);
    send(&f, "admin", start, now + 2).await;
    let c = claim_of(&f.store, "t-old").await;
    assert_eq!(c.holder.session_id, "ses-a");
    assert!(c.ended.is_none() && c.legacy);
    assert_eq!(
        legacy_state(&f.store, "t-old", now + 2).await,
        KernelClaimState::Stale
    );
}

/// A compaction note keeps a legacy claim's lease where it was: only the
/// holder's own call renews it.
#[tokio::test]
async fn a_compaction_never_renews_a_legacy_claim() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    let live = now - gate::STALE_AFTER_SECS + 60;
    let stale = now - gate::STALE_AFTER_SECS - 10;
    seed_legacy(&f.store, "t-live", "ses-a", &f.root(), live).await;
    seed_legacy(&f.store, "t-stale", "ses-a", &f.root(), stale).await;
    let reply = send(&f, "admin", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(
        reply["did"],
        json!([{ "task_id": "t-live", "action": "handoff" }]),
        "{reply}"
    );
    let live_task = task_of(&f.store, "t-live").await;
    assert_eq!(live_task["updated_at"], json!(utc(live)));
    assert!(
        notes(&live_task)
            .iter()
            .any(|n| n.starts_with("handoff (compact, "))
    );
    let stale_task = task_of(&f.store, "t-stale").await;
    assert_eq!(stale_task["updated_at"], json!(utc(stale)));
    assert!(
        !notes(&stale_task)
            .iter()
            .any(|n| n.starts_with("handoff ("))
    );
    assert_eq!(
        legacy_state(&f.store, "t-live", now).await,
        KernelClaimState::Live
    );
    // The lease runs out when it would have without the report.
    assert_eq!(
        legacy_state(&f.store, "t-live", now + 61).await,
        KernelClaimState::Stale
    );
    assert_eq!(
        legacy_state(&f.store, "t-stale", now).await,
        KernelClaimState::Stale
    );
}
