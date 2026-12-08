//! Which in-progress task a call that names its session is working on.
//!
//! Every place that picks "the active task" for a call carrying a session id
//! (snapshot, guard, lookup credit, receipts) asks [`active_task_for`], so they
//! cannot disagree. A call without a session keeps each caller's own code.

use crate::task::gate;
use crate::traits::SearchResult;

/// A call that names its session. Built only when the session id is present.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub session_id: &'a str,
    /// The folder the call works in (its worktree, project root or cwd).
    pub folder: Option<&'a str>,
}

/// The task a caller resolved to. `held_by_another` is true when the caller
/// holds no in-progress task of its own and the answer is the folder's latest
/// task, held by another session. A task nobody holds is not labelled.
#[derive(Debug, Clone, Copy)]
pub struct Resolved<'a> {
    pub row: &'a SearchResult,
    pub held_by_another: bool,
}

fn holder_session(row: &SearchResult) -> Option<&str> {
    row.payload
        .metadata
        .get("task")
        .and_then(|t| t.get("session_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn updated_at(row: &SearchResult) -> &str {
    row.payload
        .metadata
        .get("task")
        .and_then(|t| t.get("updated_at"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

/// Whether `row` is held by the caller's own session.
pub fn held_by(row: &SearchResult, caller: &Caller<'_>) -> bool {
    holder_session(row) == Some(caller.session_id)
}

/// The latest of `rows` by `updated_at` (ISO stamps sort as text), then by
/// id descending, so the answer never depends on the order the store listed.
fn latest<'a>(rows: impl Iterator<Item = &'a SearchResult>) -> Option<&'a SearchResult> {
    rows.max_by(|a, b| {
        updated_at(a)
            .cmp(updated_at(b))
            .then_with(|| a.id.cmp(&b.id))
    })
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
/// match holder_session(row) {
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
        caller
            .folder
            .is_some_and(|folder| gate::task_in_worktree(r, folder))
    };
    let own = latest(active().filter(|r| held_by(r, caller) && in_folder(r)))
        .or_else(|| latest(active().filter(|r| held_by(r, caller))));
    if let Some(row) = own {
        return Some(Resolved {
            row,
            held_by_another: false,
        });
    }
    latest(active().filter(|r| in_folder(r) && fallback_allowed(r, caller, now))).map(|row| {
        Resolved {
            row,
            held_by_another: holder_session(row).is_some_and(|h| h != caller.session_id),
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
    held_by(named, caller)
        || active_task_for(rows, caller, now, &is_active)
            .is_some_and(|resolved| resolved.row.id == named_id)
}

/// #598's last tier for lookup credit and receipts, after [`active_task_for`]
/// found nothing: the namespace's lowest-id in-progress task that
/// [`fallback_allowed`] lets the caller see. It keeps a namespace whose tasks
/// carry no worktree working. The guard and the snapshot never use it.
pub fn namespace_fallback<'a>(
    rows: &'a [SearchResult],
    caller: &Caller<'_>,
    now: i64,
    is_active: impl Fn(&SearchResult) -> bool,
) -> Option<&'a SearchResult> {
    rows.iter()
        .filter(|r| is_active(r) && fallback_allowed(r, caller, now))
        .min_by(|a, b| a.id.cmp(&b.id))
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
        };
        assert!(active_task_for(&rows, &caller, now.timestamp(), in_progress).is_none());
    }

    fn accepts(rows: &[SearchResult], session: &str, named: &str) -> bool {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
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
}
