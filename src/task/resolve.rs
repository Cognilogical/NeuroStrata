//! Which in-progress task a call that names its session is working on.
//!
//! Every place that picks "the active task" for a call carrying a session id
//! (snapshot, guard, receipts) asks [`active_task_for`], so they
//! cannot disagree. A call without a session keeps each caller's own code.

use crate::formal_kernel::KernelClaimState;
use crate::task::claim::{self, Claim};
use crate::task::gate;
use crate::traits::{SearchResult, VectorStore};
use serde_json::Value;
use std::sync::Arc;

/// A call that names its session. Built only when the session id is present.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub session_id: &'a str,
    /// The folder the call works in (its worktree, project root or cwd).
    pub folder: Option<&'a str>,
    /// The subagent making the call, absent for the session's own calls.
    pub agent_id: Option<&'a str>,
}

fn updated_at(row: &SearchResult) -> &str {
    row.payload
        .metadata
        .get("task")
        .and_then(|t| t.get("updated_at"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

fn claim_of(row: &SearchResult) -> Option<Claim> {
    row.payload.metadata.get("task").and_then(claim::read_claim)
}

/// Whether `row` is the caller's own work: held by its session, or held
/// until its session's own end closed the claim (the caller's next call
/// revives it, unless another session has claimed the task since).
fn own(row: &SearchResult, caller: &Caller<'_>) -> bool {
    claim::held_by(row, caller.session_id)
        || claim_of(row).is_some_and(|c| {
            c.holder.session_id == caller.session_id
                && c.ended
                    .as_ref()
                    .is_some_and(|e| e.reason == claim::EndReason::SessionEnded)
        })
}

/// Whether the claim on `row` names the same agent as the caller: a
/// subagent's own claim for a subagent, the session's own for the session.
fn same_agent(row: &SearchResult, caller: &Caller<'_>) -> bool {
    claim_of(row).and_then(|c| c.holder.agent_id).as_deref() == caller.agent_id
}

/// The latest of `rows` by when the claim was taken, then `updated_at` (ISO
/// stamps sort as text), then id descending, so the answer never depends on
/// the order the store listed.
fn latest<'a>(rows: impl Iterator<Item = &'a SearchResult>) -> Option<&'a SearchResult> {
    rows.map(|r| (claim_of(r).and_then(|c| c.claimed_at), r))
        .max_by(|(ca, a), (cb, b)| {
            ca.cmp(cb)
                .then_with(|| updated_at(a).cmp(updated_at(b)))
                .then_with(|| a.id.cmp(&b.id))
        })
        .map(|(_, r)| r)
}

/// Whether `row`'s task or claim records `folder` as its worktree.
pub fn in_folder(row: &SearchResult, folder: &str) -> bool {
    gate::task_in_worktree(row, folder)
        || claim_of(row)
            .and_then(|c| c.worktree)
            .is_some_and(|w| crate::paths::same_location(&w, folder))
}

/// The in-progress task the caller is working on, among the rows
/// `is_active` accepts:
///
/// 1. the caller's own claim in its folder;
/// 2. the caller's own claim anywhere;
/// 3. a claim in the caller's folder that its holder's own session ended
///    (the predecessor that left work here, e.g. a `/clear` whose start
///    carried no `replaces` proof to hand the claim over).
///
/// within each, a claim held by the caller's own agent (the subagent, or the
/// session itself) comes first, then the session's own claim (for a subagent
/// that holds none), then the latest claim. A caller that holds
/// none gets none of another window's *live* claim: after `/clear` the
/// session handover gives the new session its predecessor's claims, so the
/// folder's latest live task, likely another window's, is never offered as a
/// guess — but the ended predecessor's task (tier 3) still gives a session
/// that could not hand over its context here. Sessionless callers keep
/// [`super::active_task_for_root`], which has no session to own anything.
pub fn active_task_for<'a>(
    rows: &'a [SearchResult],
    caller: &Caller<'_>,
    is_active: impl Fn(&SearchResult) -> bool,
) -> Option<&'a SearchResult> {
    let is_active = &is_active;
    let active = move || rows.iter().filter(move |r| is_active(r));
    let in_folder = |r: &SearchResult| caller.folder.is_some_and(|folder| in_folder(r, folder));
    // A subagent without a claim of its own works for its session: the
    // session's own claim comes before a sibling subagent's.
    let sessions_own = |r: &SearchResult| claim_of(r).is_some_and(|c| c.holder.agent_id.is_none());
    let prefer_agent = |tier: &dyn Fn(&SearchResult) -> bool| {
        latest(active().filter(|r| tier(r) && same_agent(r, caller)))
            .or_else(|| latest(active().filter(|r| tier(r) && sessions_own(r))))
            .or_else(|| latest(active().filter(|r| tier(r))))
    };
    // Tier 3 (#672 PR #631 P2-2): the folder fallback for a caller whose
    // session never received a handover — only claims nobody live-holds.
    let ended_in_folder = |r: &SearchResult| {
        in_folder(r)
            && claim_of(r).is_some_and(|c| {
                c.ended
                    .as_ref()
                    .is_some_and(|e| e.reason == claim::EndReason::SessionEnded)
            })
    };
    prefer_agent(&|r| own(r, caller) && in_folder(r))
        .or_else(|| prefer_agent(&|r| own(r, caller)))
        .or_else(|| prefer_agent(&ended_in_folder))
}

/// Whether a call that names `named_id` as its task may work on it: only a
/// task the caller holds. Any other named task, such as one another session
/// holds, is refused, so the caller gets the resolver's own answer instead.
pub fn accepts_named(
    rows: &[SearchResult],
    caller: &Caller<'_>,
    is_active: impl Fn(&SearchResult) -> bool,
    named_id: &str,
) -> bool {
    let Some(named) = rows.iter().find(|r| r.id == named_id && is_active(r)) else {
        return false;
    };
    claim::held_by(named, caller.session_id)
        || active_task_for(rows, caller, &is_active).is_some_and(|row| row.id == named_id)
}

/// Whether a call by `caller` should renew its claim on `row`: the claim is
/// its session's, and either `seen_at` is due ([`claim::SEEN_AT_REFRESH_SECS`])
/// or the session's own end closed it recently enough to revive
/// ([`claim::revive_due`]). Reads never revive (F0407/F0413): a read must not
/// resurrect a claim a successor start may be about to take over. Lets a
/// decider skip the locked write on almost every call.
pub fn renewal_due(
    row: &SearchResult,
    caller: &Caller<'_>,
    now: i64,
    call: claim::ReviveCall,
) -> bool {
    let Some(c) = claim_of(row).filter(|c| !c.legacy && c.holder.session_id == caller.session_id)
    else {
        return false;
    };
    match &c.ended {
        None => claim::seen_at_due(&c, now),
        Some(_) => claim::may_revive(&c, now, call),
    }
}

/// The holder's own call keeps its lease: renews `seen_at` at most once per
/// [`claim::SEEN_AT_REFRESH_SECS`], and revives a claim its own session's
/// end closed (the kernel's `ReviveOwnEnded`) unless another session has
/// claimed the task since. Every decider that resolved a task for a caller
/// with a session calls this. Returns whether the row was written.
///
/// `folder` binds the renewal to the claim's recorded folder (#672 PR #631
/// P2-9): naming another session's id from a different folder must not pin
/// or revive its claim there; `scope_of`'s worktree is the claim's folder,
/// and a claim with none recorded (or a call with no folder) is unbound.
/// Reads never revive (F0407/F0413): reviving is a working call's act, and a
/// read must not resurrect a claim a successor start may be about to take
/// over. Revival is also time-bounded ([`claim::revive_due`], P3-1).
pub(crate) async fn renew_seen_at(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    caller_session: &str,
    now: i64,
    folder: Option<&str>,
    call: claim::ReviveCall,
) -> bool {
    renew_seen_at_signing(
        store,
        namespace,
        task_id,
        caller_session,
        now,
        [folder, None],
        call,
    )
    .await
}

/// [`renew_seen_at`] with `[folder, session_folder]`: `folder` binds the
/// renewal as there, and `session_folder` is the folder the session runs in
/// (the stdio proxy's `cwd`), which its end reports come from. A revive signs
/// the session there too when it is another folder than the claim's.
pub(crate) async fn renew_seen_at_signing(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    caller_session: &str,
    now: i64,
    [folder, session_folder]: [Option<&str>; 2],
    call: claim::ReviveCall,
) -> bool {
    if !claim::is_session(Some(caller_session)) {
        return false;
    }
    let lock = super::claim_lock(task_id);
    let _guard = lock.lock().await;
    let Ok((mut task, vector)) = super::load_task(store, namespace, task_id).await else {
        return false;
    };
    // A replaced row is closed; its claim lives on in the replacement.
    if super::gate::is_retired(&task.payload.metadata, now) {
        return false;
    }
    if task.status() != super::machine::Status::InProgress {
        return false;
    }
    let value = task
        .payload
        .metadata
        .get("task")
        .cloned()
        .unwrap_or(Value::Null);
    let Some(mut c) = claim::read_claim(&value) else {
        return false;
    };
    if c.legacy || c.holder.session_id != caller_session {
        return false;
    }
    if let Some(folder) = folder.filter(|f| !f.is_empty()) {
        let (_, recorded) = claim::scope_of(Some(&value));
        let foreign = recorded
            .filter(|w| !w.is_empty())
            .is_some_and(|w| !crate::paths::same_location(&w, folder));
        if foreign {
            return false;
        }
    }
    let at = chrono::DateTime::from_timestamp(now, 0)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(super::machine::timestamp);
    let mut revived = false;
    match claim::state(&c, claim::updated_at_of(Some(&value), now), now) {
        KernelClaimState::EndedByHolderSession if claim::may_revive(&c, now, call) => {
            claim::revive(&mut c, &at);
            revived = true;
        }
        KernelClaimState::Live | KernelClaimState::Stale
            if c.ended.is_none() && claim::seen_at_due(&c, now) =>
        {
            c.seen_at = Some(at)
        }
        _ => return false,
    }
    claim::write_claim(super::task_obj_mut(&mut task.payload), &c, None);
    let payload = task.payload.clone();
    if let Err(e) = super::save_task(store, namespace, task_id, vector, task.payload).await {
        tracing::warn!("renewing the claim on {task_id} failed: {e}");
        return false;
    }
    // A live renewal by the holder signs again only when the folder the
    // session runs in has no valid proof for it (a revive's write that failed,
    // or one that expired), so its next end report from there passes.
    let unproven = || {
        session_folder
            .filter(|f| !f.trim().is_empty())
            .is_some_and(|f| {
                let root = super::resolve_session_root_dir(std::path::Path::new(f));
                super::session_events::session_proof_valid_in(&root, namespace, caller_session)
                    == Some(false)
            })
    };
    if revived || unproven() {
        let folders = [session_folder, folder];
        sign_revived_session(
            store,
            namespace,
            task_id,
            caller_session,
            &payload,
            &value,
            &folders,
        )
        .await;
    }
    true
}

/// The session's end dropped its signed entry from the session file, so a
/// revived claim (or a live one whose session has no valid proof where it
/// runs) signs the session again, as a repeat claim does: in the
/// folder the claim is recorded for, and in the caller's folder when that is
/// another one (where the session runs, or the folder the call named). A
/// session id is no credential: only the principal the claim was taken under
/// (or an admin/owner) has a folder signed. Runs under the claim's guard,
/// before the file lock (the lock order of `SESSION_FILE_LOCK`). A failed or
/// refused write is logged and leaves the revived claim as it is.
async fn sign_revived_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    session: &str,
    payload: &crate::traits::MemoryPayload,
    value: &Value,
    folders: &[Option<&str>],
) {
    let principal = crate::server::current_authenticated_principal();
    if !super::may_act_for_claim(&principal, payload) {
        tracing::warn!(
            task_id = %task_id,
            "revived by another principal than the claim's: no session proof written"
        );
        return;
    }
    let registry_root = match super::registry_project_root(store, namespace).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(task_id = %task_id, error = %e, "no session proof written: the registry root is ambiguous or unreadable");
            return;
        }
    };
    // As a repeat claim: the folder the claim is recorded for, else the
    // namespace's registry root.
    let root = claim::scope_of(Some(value))
        .1
        .filter(|w| !w.trim().is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| registry_root.clone());
    // The caller's folders (where the session runs, and the folder the call
    // named), each signed once, as a repeat claim signs its caller's folder.
    let mut signed: Vec<std::path::PathBuf> = root.iter().cloned().collect();
    for folder in folders.iter().flatten().filter(|f| !f.trim().is_empty()) {
        let caller = super::resolve_session_root_dir(std::path::Path::new(folder));
        let seen = signed
            .iter()
            .any(|s| crate::paths::same_location(&s.to_string_lossy(), &caller.to_string_lossy()));
        if !seen {
            super::write_session_proof(store, &caller, namespace, &[task_id], session).await;
            signed.push(caller);
        }
    }
    // The refresh checks the root itself, and logs a refusal.
    let Some(root) = root else {
        return;
    };
    let golden = match super::try_collect_golden_rules_public(store, namespace).await {
        Ok(golden) => Some(golden),
        Err(err) => {
            tracing::warn!(
                operation = "claim_revive",
                task_id = %task_id,
                error = %err,
                "could not read Golden Rules; the session file keeps its rules"
            );
            None
        }
    };
    super::refresh_active_session_file_or_keep_rules(
        store,
        &root,
        namespace,
        golden.as_deref(),
        Some((task_id, payload)),
        None,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MemoryPayload;
    use serde_json::json;

    const FOLDER: &str = "/repo/one";

    fn task(id: &str, session: Option<&str>, worktree: &str, updated: &str) -> SearchResult {
        let mut task = json!({
            "status": "in_progress",
            "worktree": worktree,
            "updated_at": updated,
        });
        if let Some(s) = session {
            task["session_id"] = json!(s);
        }
        SearchResult {
            id: id.to_string(),
            score: 0.0,
            payload: MemoryPayload {
                content: String::new(),
                user_id: String::new(),
                memory_type: "task".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "task": task }),
            },
            evidence: None,
        }
    }

    fn in_progress(r: &SearchResult) -> bool {
        gate::task_status(r) == crate::task::machine::Status::InProgress
    }

    fn resolve<'a>(rows: &'a [SearchResult], session: &str) -> Option<&'a SearchResult> {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: None,
        };
        active_task_for(rows, &caller, in_progress)
    }

    #[test]
    fn two_sessions_in_one_folder_each_get_their_own() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(
            resolve(&rows, "ses-a").map(|r| r.id.as_str()),
            Some("task-a")
        );
        assert_eq!(
            resolve(&rows, "ses-b").map(|r| r.id.as_str()),
            Some("task-b")
        );
    }

    #[test]
    fn the_callers_own_claim_elsewhere_beats_the_folders_task() {
        let rows = vec![
            task("task-a", Some("ses-a"), "/repo/two", "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(
            resolve(&rows, "ses-a").map(|r| r.id.as_str()),
            Some("task-a")
        );
    }

    /// The resolver's first tier is the caller's own claim in its folder, so
    /// a subagent's claim there is primary even when the session's own legacy
    /// row elsewhere is newer.
    #[test]
    fn a_subagents_claim_in_the_folder_outranks_the_sessions_own_legacy_claim_elsewhere() {
        let rows = vec![
            task(
                "task-elsewhere",
                Some("ses-a"),
                "/repo/two",
                "2026-01-02T00:00:00Z",
            ),
            claimed(
                "task-sub-here",
                "ses-a",
                Some("agent-1"),
                "2026-01-01T00:00:00Z",
            ),
        ];
        assert_eq!(
            resolve(&rows, "ses-a").map(|r| r.id.as_str()),
            Some("task-sub-here")
        );
        // Control: without the subagent's here claim, the session's own
        // elsewhere row wins, so the assertion above discriminates.
        let control = vec![task(
            "task-elsewhere",
            Some("ses-a"),
            "/repo/two",
            "2026-01-02T00:00:00Z",
        )];
        assert_eq!(
            resolve(&control, "ses-a").map(|r| r.id.as_str()),
            Some("task-elsewhere")
        );
    }

    /// A session that holds nothing gets no task, whoever holds the
    /// folder's tasks: after `/clear` the handover gives the new session its
    /// predecessor's claims, so nothing needs a guess.
    #[test]
    fn a_session_holding_nothing_gets_no_task() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
            task("task-c", None, FOLDER, "2026-01-03T00:00:00Z"),
        ];
        assert!(resolve(&rows, "ses-new").is_none());
    }

    fn accepts(rows: &[SearchResult], session: &str, named: &str) -> bool {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: None,
        };
        accepts_named(rows, &caller, in_progress, named)
    }

    #[test]
    fn a_named_task_another_session_holds_is_refused_when_the_caller_holds_its_own() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert!(!accepts(&rows, "ses-a", "task-b"));
    }

    #[test]
    fn a_named_task_is_refused_when_the_caller_holds_none() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert!(!accepts(&rows, "ses-new", "task-b"));
        assert!(!accepts(&rows, "ses-new", "task-a"));
    }

    #[test]
    fn a_named_task_in_another_folder_held_by_another_session_is_refused() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-c", Some("ses-c"), "/repo/two", "2026-01-03T00:00:00Z"),
        ];
        assert!(!accepts(&rows, "ses-new", "task-c"));
    }

    #[test]
    fn a_named_task_the_caller_holds_is_accepted() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-02T00:00:00Z"),
            task("task-b", Some("ses-a"), "/repo/two", "2026-01-01T00:00:00Z"),
        ];
        assert!(accepts(&rows, "ses-a", "task-a"));
        // Held by the caller in another folder, though the resolver picks task-a.
        assert!(accepts(&rows, "ses-a", "task-b"));
    }

    #[test]
    fn a_named_task_that_is_not_active_is_refused() {
        let rows = vec![task(
            "task-a",
            Some("ses-a"),
            FOLDER,
            "2026-01-01T00:00:00Z",
        )];
        assert!(!accepts(&rows, "ses-a", "task-missing"));
    }

    #[test]
    fn ties_go_to_the_latest_update_not_the_lowest_id() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-02T00:00:00Z"),
            task("task-b", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-c", Some("ses-a"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(resolve(&rows, "ses-a").unwrap().id, "task-c");
    }

    #[test]
    fn nothing_in_the_folder_and_nothing_held_resolves_to_none() {
        let rows = vec![task(
            "task-a",
            Some("ses-a"),
            "/repo/two",
            "2026-01-01T00:00:00Z",
        )];
        assert!(resolve(&rows, "ses-new").is_none());
    }

    /// A row whose claim object names `agent` and was taken at `claimed_at`.
    fn claimed(id: &str, session: &str, agent: Option<&str>, claimed_at: &str) -> SearchResult {
        let mut row = task(id, Some(session), FOLDER, "2026-01-01T00:00:00Z");
        let c = Claim {
            holder: claim::Holder {
                session_id: session.into(),
                agent_id: agent.map(str::to_string),
            },
            worktree: Some(FOLDER.into()),
            branch: None,
            claimed_at: Some(claimed_at.into()),
            last_claimed_at: None,
            earlier_claims: vec![],
            seen_at: Some(claimed_at.into()),
            ended: None,
            revived_at: None,
            end_event_ids: vec![],
            history: vec![],
            legacy: false,
            corrupt_downgraded: false,
        };
        let obj = row.payload.metadata["task"].as_object_mut().unwrap();
        claim::write_claim(obj, &c, None);
        row
    }

    fn resolve_as<'a>(
        rows: &'a [SearchResult],
        session: &str,
        agent: Option<&str>,
    ) -> Option<&'a str> {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: agent,
        };
        active_task_for(rows, &caller, in_progress).map(|r| r.id.as_str())
    }

    #[test]
    fn a_subagent_prefers_its_own_claim_else_its_sessions() {
        let rows = vec![
            claimed("task-sub", "ses-a", Some("agent-1"), "2026-01-01T00:00:00Z"),
            claimed("task-main", "ses-a", None, "2026-01-02T00:00:00Z"),
            claimed(
                "task-sub-new",
                "ses-a",
                Some("agent-2"),
                "2026-01-03T00:00:00Z",
            ),
        ];
        assert_eq!(
            resolve_as(&rows, "ses-a", Some("agent-1")),
            Some("task-sub")
        );
        // The session's own calls prefer the claim no subagent holds.
        assert_eq!(resolve_as(&rows, "ses-a", None), Some("task-main"));
        // A subagent without a claim of its own gets the session's own
        // claim, not a sibling subagent's newer one.
        assert_eq!(
            resolve_as(&rows, "ses-a", Some("agent-3")),
            Some("task-main")
        );
        // Only when the session holds nothing itself does it get the
        // latest of its subagents' claims.
        let subagents_only = vec![rows[0].clone(), rows[2].clone()];
        assert_eq!(
            resolve_as(&subagents_only, "ses-a", Some("agent-3")),
            Some("task-sub-new")
        );
    }

    #[test]
    fn ties_go_to_the_latest_claim() {
        let mut older_update = claimed("task-a", "ses-a", None, "2026-01-02T00:00:00Z");
        older_update.payload.metadata["task"]["updated_at"] = json!("2026-01-01T00:00:00Z");
        let mut newer_update = claimed("task-b", "ses-a", None, "2026-01-01T00:00:00Z");
        newer_update.payload.metadata["task"]["updated_at"] = json!("2026-01-05T00:00:00Z");
        let rows = vec![older_update, newer_update];
        // The later claim wins over the later update.
        assert_eq!(resolve_as(&rows, "ses-a", None), Some("task-a"));
        // Same claim time: the later update, then the higher id.
        let rows = vec![
            claimed("task-c", "ses-a", None, "2026-01-02T00:00:00Z"),
            claimed("task-d", "ses-a", None, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(resolve_as(&rows, "ses-a", None), Some("task-d"));
    }

    async fn renew_store(seen_at: &str, ended: bool) -> (Arc<dyn VectorStore>, &'static str) {
        use crate::traits::Embedder;
        let ns = "RenewNs";
        let dir = std::env::temp_dir().join(format!("ns-renew-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        store.init("global").await.unwrap();
        store.init(ns).await.unwrap();
        let mut row = claimed("task-r", "ses-a", None, seen_at);
        if ended {
            let obj = row.payload.metadata["task"].as_object_mut().unwrap();
            let mut c = claim::read_claim(&Value::Object(obj.clone())).unwrap();
            let _ = claim::end_claim(&mut c, claim::EndReason::SessionEnded, seen_at, None, None);
            claim::write_claim(obj, &c, None);
        }
        let vector = crate::guard::testkit::StubEmbedder
            .embed("task-r")
            .await
            .unwrap();
        store
            .upsert(ns, "task-r", vector, row.payload)
            .await
            .unwrap();
        (store, ns)
    }

    async fn stored_claim(store: &Arc<dyn VectorStore>, ns: &str) -> Claim {
        let (_, p) = store.get(ns, "task-r").await.unwrap().unwrap();
        claim::read_claim(&p.metadata["task"]).unwrap()
    }

    fn iso(ts: i64) -> String {
        chrono::DateTime::from_timestamp(ts, 0)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    #[tokio::test]
    async fn seen_at_renews_at_most_every_five_minutes() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now - 100), false).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await
        );
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(iso(now - 100)));

        let (store, ns) = renew_store(&iso(now - claim::SEEN_AT_REFRESH_SECS), false).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-b",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await,
            "another session"
        );
        assert!(
            renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await
        );
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(iso(now)));
    }

    /// Clock rollback: a claim whose `seen_at` sits ahead of the daemon
    /// clock must not strand — `state` clamps the negative age to Live —
    /// until the stored stamp ages out. The holder's next call repairs
    /// the stamp to the daemon clock, after which the claim goes stale
    /// on the normal window and another session can take over. Repair
    /// is not revival: a future-dated `SessionEnded` is still refused.
    #[tokio::test]
    async fn a_future_seen_at_is_repaired_so_the_claim_can_go_stale() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now + 7200), false).await;
        assert!(
            renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await,
            "the holder's call repairs the future stamp"
        );
        let repaired = stored_claim(&store, ns).await;
        assert_eq!(
            repaired.seen_at,
            Some(iso(now)),
            "the stored stamp is the daemon clock, not the future one"
        );
        assert_eq!(
            claim::state(
                &repaired,
                Some(now),
                now + crate::task::gate::STALE_AFTER_SECS + 1,
            ),
            KernelClaimState::Stale,
            "after repair the claim goes stale on the normal window, so another session can take over"
        );

        let (store, ns) = renew_store(&iso(now + 7200), true).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await,
            "a future-dated end is not revived by a renewal call"
        );
        assert!(
            stored_claim(&store, ns).await.ended.is_some(),
            "the future-dated end stands"
        );
    }

    #[tokio::test]
    async fn a_call_from_the_holder_revives_its_ended_claim() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now - 30), true).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-b",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await
        );
        assert!(stored_claim(&store, ns).await.ended.is_some());
        assert!(
            renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await
        );
        let c = stored_claim(&store, ns).await;
        assert!(c.ended.is_none(), "revived");
        assert_eq!(c.seen_at, Some(iso(now)));
        assert_eq!(c.claimed_at, Some(iso(now - 30)), "the claim time stays");
    }

    /// P3-1 + P2-6: revival is bounded in time and refused on read paths,
    /// even from the holder's own session id.
    #[tokio::test]
    async fn revival_is_bounded_and_refused_for_read_calls() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now - 30), true).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                None,
                crate::task::claim::ReviveCall::Read
            )
            .await,
            "a read path must not revive"
        );
        assert!(stored_claim(&store, ns).await.ended.is_some());

        let old_end = iso(now - claim::REVIVE_MAX_AGE_SECS - 1);
        let (store, ns) = renew_store(&old_end, true).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                None,
                crate::task::claim::ReviveCall::Write
            )
            .await,
            "an end older than the bound does not revive"
        );
        assert!(stored_claim(&store, ns).await.ended.is_some());
    }

    /// A replaced task is closed: its old claim is not renewed, since the
    /// claim lives on in the replacement.
    #[tokio::test]
    async fn a_replaced_task_is_not_renewed() {
        let now = 1_800_000_000;
        let seen = iso(now - claim::SEEN_AT_REFRESH_SECS);
        let (store, ns) = renew_store(&seen, false).await;
        let (vector, mut row) = store.get(ns, "task-r").await.unwrap().unwrap();
        row.metadata["valid_to"] = json!(now - 10);
        row.metadata["superseded_by"] = json!("task-r2");
        store.upsert(ns, "task-r", vector, row).await.unwrap();
        let (_, before) = store.get(ns, "task-r").await.unwrap().unwrap();
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                Some(FOLDER),
                crate::task::claim::ReviveCall::Write
            )
            .await
        );
        let (_, after) = store.get(ns, "task-r").await.unwrap().unwrap();
        assert_eq!(after.metadata, before.metadata);
    }

    /// P2-9: naming the holder's id from another folder neither renews nor
    /// revives the claim recorded in this folder.
    #[tokio::test]
    async fn renewal_is_bound_to_the_claims_folder() {
        let now = 1_800_000_000;
        let seen = iso(now - claim::SEEN_AT_REFRESH_SECS);
        let (store, ns) = renew_store(&seen, false).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                Some("/repo/two"),
                crate::task::claim::ReviveCall::Write
            )
            .await,
            "a foreign folder does not renew"
        );
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(seen.clone()));
        assert!(
            renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                Some(FOLDER),
                crate::task::claim::ReviveCall::Write
            )
            .await,
            "the claim's own folder renews"
        );

        let (store, ns) = renew_store(&iso(now - 30), true).await;
        assert!(
            !renew_seen_at(
                &store,
                ns,
                "task-r",
                "ses-a",
                now,
                Some("/repo/two"),
                crate::task::claim::ReviveCall::Write
            )
            .await,
            "a foreign folder does not revive"
        );
        assert!(stored_claim(&store, ns).await.ended.is_some());
    }

    /// P2-2: a session that received no handover still resolves its
    /// folder's ended predecessor task — never another window's live one.
    #[test]
    fn an_ended_predecessor_in_the_folder_resolves_but_a_live_one_does_not() {
        let mut ended = claimed("task-old", "ses-a", None, "2026-01-01T00:00:00Z");
        let obj = ended.payload.metadata["task"].as_object_mut().unwrap();
        let mut c = claim::read_claim(&Value::Object(obj.clone())).unwrap();
        let _ = claim::end_claim(
            &mut c,
            claim::EndReason::SessionEnded,
            "2026-01-01T00:01:00Z",
            None,
            None,
        );
        claim::write_claim(obj, &c, None);
        // The same ended row claimed in another folder is not this caller's
        // folder fallback: removing the folder check must fail this.
        let mut foreign = ended.clone();
        {
            let obj = foreign.payload.metadata["task"].as_object_mut().unwrap();
            // An ended claim's legacy worktree field is removed, so insert.
            obj.insert("worktree".into(), json!("/repo/two"));
            let mut c = claim::read_claim(&Value::Object(obj.clone())).unwrap();
            c.worktree = Some("/repo/two".into());
            claim::write_claim(obj, &c, None);
        }
        let rows = vec![ended];
        assert_eq!(resolve_as(&rows, "ses-new", None), Some("task-old"));
        let rows = vec![foreign];
        assert_eq!(
            resolve_as(&rows, "ses-new", None),
            None,
            "an ended predecessor in another folder does not resolve"
        );
        let rows = vec![claimed("task-live", "ses-a", None, "2026-01-01T00:00:00Z")];
        assert_eq!(resolve_as(&rows, "ses-new", None), None);
    }
}
