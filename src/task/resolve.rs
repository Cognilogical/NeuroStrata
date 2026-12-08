//! Which in-progress task a call that names its session is working on.
//!
//! Every place that picks "the active task" for a call carrying a session id
//! (snapshot, guard, lookup credit, receipts) asks [`active_task_for`], so they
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

/// The task a caller resolved to. `held_by_another` is true when the caller
/// holds no in-progress task of its own and the answer is the folder's latest
/// task, held by another session. A task nobody holds is not labelled.
#[derive(Debug, Clone, Copy)]
pub struct Resolved<'a> {
    pub row: &'a SearchResult,
    pub held_by_another: bool,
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

/// Whether a caller that holds no task of its own may be shown `row`, the
/// folder's latest in-progress task (design note 1).
///
/// This is the maintainer's #511 rule as #598 ships it: any in-progress task
/// in the folder, whoever holds it, so a session after `/clear` or a restart
/// still finds the work in progress. The stricter alternative, one change
/// away, shows the row only when no other live session holds it:
///
/// ```ignore
/// match claim::holder_session(row) {
///     None => true,
///     Some(s) if s == caller.session_id => true,
///     Some(_) => gate::age_secs(row.payload.metadata.get("task"), &["updated_at"], now)
///         .is_none_or(|age| age >= gate::STALE_AFTER_SECS),
/// }
/// ```
///
/// The session handover replaces this fallback, and removes this function.
pub(crate) fn fallback_allowed(_row: &SearchResult, _caller: &Caller<'_>, _now: i64) -> bool {
    true
}

/// The in-progress task the caller is working on, among the rows
/// `is_active` accepts:
///
/// 1. the caller's own claim in its folder;
/// 2. the caller's own claim anywhere;
///
/// within tiers 1 and 2 a claim held by the caller's own agent (the
/// subagent, or the session itself) comes first;
/// 3. when the caller holds none, the folder's latest claim that
///    [`fallback_allowed`] lets it see (`held_by_another` when another
///    session holds it);
///
/// else none. Within a tier the latest update wins.
pub fn active_task_for<'a>(
    rows: &'a [SearchResult],
    caller: &Caller<'_>,
    now: i64,
    is_active: impl Fn(&SearchResult) -> bool,
) -> Option<Resolved<'a>> {
    let is_active = &is_active;
    let active = move || rows.iter().filter(move |r| is_active(r));
    let in_folder = |r: &SearchResult| {
        caller.folder.is_some_and(|folder| {
            gate::task_in_worktree(r, folder)
                || claim_of(r)
                    .and_then(|c| c.worktree)
                    .is_some_and(|w| crate::paths::same_location(&w, folder))
        })
    };
    let prefer_agent = |tier: &dyn Fn(&SearchResult) -> bool| {
        latest(active().filter(|r| tier(r) && same_agent(r, caller)))
            .or_else(|| latest(active().filter(|r| tier(r))))
    };
    let mine = prefer_agent(&|r| own(r, caller) && in_folder(r))
        .or_else(|| prefer_agent(&|r| own(r, caller)));
    if let Some(row) = mine {
        return Some(Resolved {
            row,
            held_by_another: false,
        });
    }
    latest(active().filter(|r| in_folder(r) && fallback_allowed(r, caller, now))).map(|row| {
        Resolved {
            row,
            held_by_another: claim::holder_session(row).is_some_and(|h| h != caller.session_id),
        }
    })
}

/// Whether a call that names `named_id` as its task may work on it: only
/// when the resolver would give the caller that task. That is a task the
/// caller holds, or, when the caller holds none, the folder's fallback pick
/// from [`active_task_for`]. Any other named task, such as one another
/// session holds in another folder, is refused, so the caller gets the
/// resolver's own answer instead.
pub fn accepts_named(
    rows: &[SearchResult],
    caller: &Caller<'_>,
    now: i64,
    is_active: impl Fn(&SearchResult) -> bool,
    named_id: &str,
) -> bool {
    let Some(named) = rows.iter().find(|r| r.id == named_id && is_active(r)) else {
        return false;
    };
    claim::held_by(named, caller.session_id)
        || active_task_for(rows, caller, now, &is_active)
            .is_some_and(|resolved| resolved.row.id == named_id)
}

/// Whether a call by `caller` should renew its claim on `row`: the claim is
/// its session's, and either `seen_at` is due ([`claim::SEEN_AT_REFRESH_SECS`])
/// or the session's own end closed it. Lets a decider skip the locked write
/// on almost every call.
pub fn renewal_due(row: &SearchResult, caller: &Caller<'_>, now: i64) -> bool {
    let Some(c) = claim_of(row).filter(|c| !c.legacy && c.holder.session_id == caller.session_id)
    else {
        return false;
    };
    match &c.ended {
        None => claim::seen_at_due(&c, now),
        Some(e) => e.reason == claim::EndReason::SessionEnded,
    }
}

/// The holder's own call keeps its lease: renews `seen_at` at most once per
/// [`claim::SEEN_AT_REFRESH_SECS`], and revives a claim its own session's
/// end closed (the kernel's `ReviveOwnEnded`) unless another session has
/// claimed the task since. Every decider that resolved a task for a caller
/// with a session calls this. Returns whether the row was written.
pub(crate) async fn renew_seen_at(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    caller_session: &str,
    now: i64,
) -> bool {
    if !claim::is_session(Some(caller_session)) {
        return false;
    }
    let lock = super::claim_lock(task_id);
    let _guard = lock.lock().await;
    let Ok((mut task, vector)) = super::load_task(store, namespace, task_id).await else {
        return false;
    };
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
    let at = chrono::DateTime::from_timestamp(now, 0)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(super::machine::timestamp);
    match claim::state(&c, claim::updated_at_of(Some(&value), now), now) {
        KernelClaimState::EndedByHolderSession => claim::revive(&mut c, &at),
        KernelClaimState::Live | KernelClaimState::Stale
            if c.ended.is_none() && claim::seen_at_due(&c, now) =>
        {
            c.seen_at = Some(at)
        }
        _ => return false,
    }
    claim::write_claim(super::task_obj_mut(&mut task.payload), &c, None);
    if let Err(e) = super::save_task(store, namespace, task_id, vector, task.payload).await {
        tracing::warn!("renewing the claim on {task_id} failed: {e}");
        return false;
    }
    true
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

    fn resolve<'a>(rows: &'a [SearchResult], session: &str) -> Option<Resolved<'a>> {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: None,
        };
        active_task_for(rows, &caller, 0, in_progress)
    }

    #[test]
    fn two_sessions_in_one_folder_each_get_their_own() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        let a = resolve(&rows, "ses-a").unwrap();
        assert_eq!((a.row.id.as_str(), a.held_by_another), ("task-a", false));
        let b = resolve(&rows, "ses-b").unwrap();
        assert_eq!((b.row.id.as_str(), b.held_by_another), ("task-b", false));
    }

    #[test]
    fn the_callers_own_claim_elsewhere_beats_the_folders_task() {
        let rows = vec![
            task("task-a", Some("ses-a"), "/repo/two", "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        let a = resolve(&rows, "ses-a").unwrap();
        assert_eq!((a.row.id.as_str(), a.held_by_another), ("task-a", false));
    }

    /// #511's contract, as #598 ships it: a session that holds nothing is
    /// shown the folder's latest claim, labelled as a fallback.
    #[test]
    fn a_session_holding_nothing_gets_the_folders_latest_claim() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
            task("task-c", Some("ses-c"), "/repo/two", "2026-01-03T00:00:00Z"),
        ];
        let c = resolve(&rows, "ses-new").unwrap();
        assert_eq!((c.row.id.as_str(), c.held_by_another), ("task-b", true));
    }

    /// A task nobody holds (a legacy row, or one moved to in_progress without
    /// a session) is still shown, but not as held by another session.
    #[test]
    fn a_task_nobody_holds_is_not_labelled_as_held_by_another_session() {
        let rows = vec![task("task-a", None, FOLDER, "2026-01-01T00:00:00Z")];
        let a = resolve(&rows, "ses-new").unwrap();
        assert_eq!((a.row.id.as_str(), a.held_by_another), ("task-a", false));
    }

    /// Our assurance (design note 1): restored by changing
    /// [`fallback_allowed`] and removing the ignore.
    #[test]
    #[ignore = "design note 1: maintainer's #511 fallback kept until the session handover"]
    fn the_fallback_never_returns_another_live_sessions_task() {
        let now = chrono::Utc::now();
        let fresh = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let rows = vec![task("task-a", Some("ses-a"), FOLDER, &fresh)];
        let caller = Caller {
            session_id: "ses-new",
            folder: Some(FOLDER),
            agent_id: None,
        };
        assert!(active_task_for(&rows, &caller, now.timestamp(), in_progress).is_none());
    }

    fn accepts(rows: &[SearchResult], session: &str, named: &str) -> bool {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: None,
        };
        accepts_named(rows, &caller, 0, in_progress, named)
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
    fn a_named_task_that_is_the_fallback_pick_is_accepted_when_the_caller_holds_none() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert!(accepts(&rows, "ses-new", "task-b"));
        // Not the latest in the folder, so not the fallback pick.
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
        assert_eq!(resolve(&rows, "ses-a").unwrap().row.id, "task-c");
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
            seen_at: Some(claimed_at.into()),
            ended: None,
            history: vec![],
            legacy: false,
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
        active_task_for(rows, &caller, 0, in_progress).map(|r| r.row.id.as_str())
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
        // A subagent without a claim of its own gets the session's latest.
        assert_eq!(
            resolve_as(&rows, "ses-a", Some("agent-3")),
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
            claim::end_claim(&mut c, claim::EndReason::SessionEnded, seen_at, None, None);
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
        assert!(!renew_seen_at(&store, ns, "task-r", "ses-a", now).await);
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(iso(now - 100)));

        let (store, ns) = renew_store(&iso(now - claim::SEEN_AT_REFRESH_SECS), false).await;
        assert!(
            !renew_seen_at(&store, ns, "task-r", "ses-b", now).await,
            "another session"
        );
        assert!(renew_seen_at(&store, ns, "task-r", "ses-a", now).await);
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(iso(now)));
    }

    #[tokio::test]
    async fn a_call_from_the_holder_revives_its_ended_claim() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now - 30), true).await;
        assert!(!renew_seen_at(&store, ns, "task-r", "ses-b", now).await);
        assert!(stored_claim(&store, ns).await.ended.is_some());
        assert!(renew_seen_at(&store, ns, "task-r", "ses-a", now).await);
        let c = stored_claim(&store, ns).await;
        assert!(c.ended.is_none(), "revived");
        assert_eq!(c.seen_at, Some(iso(now)));
        assert_eq!(c.claimed_at, Some(iso(now - 30)), "the claim time stays");
    }
}
