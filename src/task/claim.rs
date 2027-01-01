//! The task claim as a lease object stored at `metadata.task.claim`.
//!
//! The old flat fields (`assignee`, `session_id`, `branch`, `worktree`) stay
//! only as compatibility copies for the push gate and older readers. This
//! module is the single reader and writer of them.

use super::gate::{age_of_timestamp, age_secs, STALE_AFTER_SECS};
use super::machine::Status;
use crate::formal_kernel::{may_change_status, KernelClaimState, KernelHolderRelation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// A holder's repeat claim renews `seen_at` at most this often, so a busy
/// holder does not rewrite its row on every call.
pub const SEEN_AT_REFRESH_SECS: i64 = 300;

/// Who holds a claim. A caller is the holder when the session ids match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Holder {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

impl Holder {
    /// The holder a claiming call names: its session, and its subagent when
    /// the call carries a non-blank `agent_id`. Every claim path builds its
    /// holder here, so a subagent's claim records it whichever tool made it.
    pub fn of_caller(session_id: String, agent_id: Option<&str>) -> Self {
        Self {
            session_id,
            agent_id: agent_id.filter(|a| !a.trim().is_empty()).map(String::from),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Released,
    Completed,
    HandedOver,
    SessionEnded,
    Stale,
    TakenOver,
}

/// How a claim ended. `by` names who ended it: set for `TakenOver`, `HandedOver`
/// and a `Stale` takeover; `note` for `HandedOver` and the reason of an
/// explicit `TakenOver`. `by_principal` records the authenticated principal
/// that authorized the end/takeover when known (F0120, #746).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub reason: EndReason,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<Holder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PastClaim {
    pub holder: Holder,
    #[serde(default)]
    pub claimed_at: Option<String>,
    pub ended: Ended,
}

/// How many repeat claims before the last one a claim keeps.
const EARLIER_CLAIMS_MAX: usize = 16;

/// How many end-report event ids a claim keeps for untimed replay checks.
pub(crate) const END_EVENT_IDS_MAX: usize = 16;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    pub holder: Holder,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub claimed_at: Option<String>,
    /// When the holder last claimed the task again: `claimed_at` keeps the
    /// first time, and this says which of its tasks it turned to last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_claimed_at: Option<String>,
    /// The repeat claims before `last_claimed_at`, oldest first, at most
    /// [`EARLIER_CLAIMS_MAX`]: a report sent late needs the latest claim from
    /// before its event, not the latest of all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_claims: Vec<String>,
    #[serde(default)]
    pub seen_at: Option<String>,
    #[serde(default)]
    pub ended: Option<Ended>,
    /// When the holder's next call brought the claim back after its session
    /// ended: an end from before that must not end the claim again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revived_at: Option<String>,
    /// The event ids of end reports that reached this claim, oldest first,
    /// at most [`END_EVENT_IDS_MAX`]: whether the end ended it or only found
    /// it stale. A resend of one is a replay whatever its stamp, timed or
    /// untimed, and must not end the claim again after a revival or renewal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub end_event_ids: Vec<String>,
    #[serde(default)]
    pub history: Vec<PastClaim>,
    /// Read from the old fields; never serialized.
    #[serde(skip)]
    pub legacy: bool,
    /// A stored `claim` object that could not be read and was downgraded to
    /// the old fields: its history is lost and liveness falls back to main's
    /// rule. Read-only and never serialized; the reply surfaces it so the
    /// downgrade is visible instead of silent.
    #[serde(skip)]
    pub corrupt_downgraded: bool,
}

/// Reads the claim object, else a legacy row with a non-empty `session_id`.
/// A `claim` object that does not deserialize is logged and then treated as
/// absent, so a corrupt row keeps main's behavior through the old fields.
/// Whether the row's `claim` object is present but does not deserialize.
/// Reported even when there is no legacy holder, so corruption is never
/// invisible (#672 F17/F28).
pub fn corrupt_claim_object(task: &Value) -> bool {
    if let Some(c) = task.get("claim").filter(|c| !c.is_null()) {
        serde_json::from_value::<Claim>(c.clone()).is_err()
    } else {
        false
    }
}

pub fn read_claim(task: &Value) -> Option<Claim> {
    let view = legacy_view(task);
    let field = view.session_id.filter(|s| !s.is_empty());
    let mut history = Vec::new();
    let mut corrupt_downgraded = false;
    if let Some(c) = task.get("claim").filter(|c| !c.is_null()) {
        let object = serde_json::from_value::<Claim>(c.clone());
        match object.map(|claim| ended_since(task, claim)) {
            // An older daemon releases, completes and claims through the old
            // fields only, so the fields and the task's moves are newer than
            // an object they contradict.
            Ok(mut claim) => match field {
                // No holder in the fields: a live object was released.
                None => {
                    // Only a readable sighting can date the release: an empty
                    // or unparseable stamp would be stored forever and lock
                    // the claim against every later end.
                    let at = claim
                        .seen_at
                        .clone()
                        .filter(|s| parse_rfc3339_instant(s).is_some());
                    if claim.ended.is_none() {
                        if let Some(at) = at {
                            // No surrounding mutation: the claim is returned
                            // as read, so a suppressed outcome is inert.
                            let outcome =
                                end_claim(&mut claim, EndReason::Released, &at, None, None);
                            if outcome == EndOutcome::Suppressed {
                                tracing::debug!("synthesised release suppressed; claim kept");
                            }
                        }
                    }
                    return Some(claim);
                }
                // The same session, unless the object ended while the task is
                // still in progress: this daemon never writes that, so an
                // older daemon re-claimed through the fields (a done row keeps
                // its ended `completed` object beside the fields).
                Some(s)
                    if s == claim.holder.session_id
                        && (claim.ended.is_none()
                            || task.get("status").and_then(Value::as_str)
                                != Some("in_progress")
                            // F0081 (#746): an end by the holder's own session
                            // is the kernel's resume state, not an older
                            // daemon's contradiction of the fields. The end
                            // itself moved the task's update clock, so judging
                            // the fields' claim by that clock would refuse the
                            // legitimate resume for a whole stale window.
                            || ended_by_holder_session(&claim)) =>
                {
                    return Some(claim);
                }
                // Another session (or the same one, as above) claimed through
                // the fields: it holds the task by main's rules, and the
                // object's record is kept.
                Some(s) => {
                    // A holder the object still names as live was replaced
                    // by the fields' holder; when is unknown, so its last
                    // readable clock stands in (never an empty stamp).
                    let clock = claim
                        .seen_at
                        .clone()
                        .filter(|t| parse_rfc3339_instant(t).is_some())
                        .or_else(|| {
                            claim
                                .claimed_at
                                .clone()
                                .filter(|t| parse_rfc3339_instant(t).is_some())
                        })
                        .or_else(|| {
                            task.get("updated_at")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .filter(|t| parse_rfc3339_instant(t).is_some())
                        });
                    let ended = claim.ended.take().or_else(|| {
                        clock.map(|at| Ended {
                            reason: EndReason::TakenOver,
                            at,
                            by: Some(Holder {
                                session_id: s.to_string(),
                                agent_id: None,
                            }),
                            by_principal: None,
                            note: None,
                        })
                    });
                    if let Some(ended) = ended {
                        archive(&mut claim, ended);
                    }
                    history = claim.history;
                }
            },
            Err(e) => {
                tracing::warn!("task claim object is unreadable, using legacy fields: {e}");
                corrupt_downgraded = true;
            }
        }
    }
    let sid = view.session_id.filter(|s| !s.is_empty())?;
    Some(Claim {
        holder: Holder {
            session_id: sid.to_string(),
            agent_id: None,
        },
        worktree: view.worktree.map(str::to_string),
        branch: view.branch.map(str::to_string),
        claimed_at: None,
        last_claimed_at: None,
        earlier_claims: vec![],
        seen_at: None,
        ended: None,
        revived_at: None,
        end_event_ids: vec![],
        history,
        legacy: true,
        corrupt_downgraded,
    })
}

/// `claim` ended at the first release or completion among the task's moves
/// after it was claimed: this daemon ends a live object on both, so one
/// found beside a live object was an older daemon's, which leaves the object
/// as it was. A move to blocked is not read as an end: older versions kept
/// the claim through it, and such a row stays held until it goes stale.
fn ended_since(task: &Value, mut claim: Claim) -> Claim {
    if claim.ended.is_some() {
        return claim;
    }
    let secs = |t: &str| {
        chrono::DateTime::parse_from_rfc3339(t)
            .ok()
            .map(|d| d.timestamp())
    };
    // Parse each clock before falling back: an unparseable `claimed_at`
    // must not shadow a readable `seen_at` (Option::or would).
    let since = claim
        .claimed_at
        .as_deref()
        .and_then(secs)
        .or_else(|| claim.seen_at.as_deref().and_then(secs));
    let moves = task.get("history").and_then(Value::as_array);
    // Pick the earliest qualifying move after `since`, not the first one in
    // history order: a later same-reason move must not be promoted (#672 F41).
    let mut best: Option<(i64, Ended)> = None;
    for m in moves.into_iter().flatten() {
        let s = |k: &str| m.get(k).and_then(Value::as_str);
        let Some(from) = s("from") else { continue };
        let Some(to) = s("to") else { continue };
        let reason = match (from, to) {
            ("in_progress", "open") => EndReason::Released,
            ("in_progress", "done") => EndReason::Completed,
            _ => continue,
        };
        let at = match s("at") {
            Some(v) => v,
            None => continue,
        };
        let at_secs = match secs(at) {
            Some(v) => v,
            None => continue,
        };
        if !since.is_none_or(|since| at_secs > since) {
            continue;
        }
        let ended = Ended {
            reason,
            at: at.into(),
            by: None,
            by_principal: None,
            note: None,
        };
        // Tie policy for equal stamps: history is append-only, so the later
        // entry is the later event. A completion outranks a release (the
        // terminal fact), and two moves with the same reason keep the later
        // entry.
        let better = match &best {
            None => true,
            Some((best_at, best_ended)) if at_secs == *best_at => {
                (reason == EndReason::Completed && best_ended.reason != EndReason::Completed)
                    || reason == best_ended.reason
            }
            Some((best_at, _)) => at_secs < *best_at,
        };
        if better {
            best = Some((at_secs, ended));
        }
    }
    claim.ended = best.map(|(_, e)| e);
    claim
}

pub struct LegacyView<'a> {
    pub assignee: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub worktree: Option<&'a str>,
}

/// The only reader of the four old fields.
pub fn legacy_view(task: &Value) -> LegacyView<'_> {
    let s = |k: &str| task.get(k).and_then(Value::as_str);
    LegacyView {
        assignee: s("assignee"),
        session_id: s("session_id"),
        branch: s("branch"),
        worktree: s("worktree"),
    }
}

/// [`legacy_view`] of an optional task object; a missing one reads as empty.
pub fn legacy_view_of(task: Option<&Value>) -> LegacyView<'_> {
    match task {
        Some(t) => legacy_view(t),
        None => LegacyView {
            assignee: None,
            session_id: None,
            branch: None,
            worktree: None,
        },
    }
}

/// The branch and worktree `task` was claimed in, each `None` when empty.
/// A live (non-legacy) claim object's scope is authoritative; compat fields
/// fill gaps. An ended claim keeps no compat copy ([`write_claim`]), so its own
/// record supplies them per field: a task left in progress by its session's end
/// still belongs to that worktree, and the push gate must not read it as
/// unattributed. Legacy-synthesised claims are unguarded and ignored here
/// (F0406/F0412) — only their compat fields are trusted.
pub fn scope_of(task: Option<&Value>) -> (Option<String>, Option<String>) {
    let keep = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(str::to_owned);
    let fields = legacy_view_of(task);
    let (compat_branch, compat_worktree) = (keep(fields.branch), keep(fields.worktree));
    // Per field (#672 PR #631 P2-1): a present compat copy for one field must
    // not shadow the ended claim's own record of the other.
    let claim = task.and_then(read_claim).filter(|c| !c.legacy);
    match claim {
        Some(c) if c.ended.is_some() => (
            compat_branch.or_else(|| keep(c.branch.as_deref())),
            compat_worktree.or_else(|| keep(c.worktree.as_deref())),
        ),
        Some(c) => (
            keep(c.branch.as_deref()).or(compat_branch),
            keep(c.worktree.as_deref()).or(compat_worktree),
        ),
        None => (compat_branch, compat_worktree),
    }
}

/// How long after its own session's end a holder's call may still revive its
/// claim (#672 PR #631 P3-1): revival is the holder's next call after an end
/// that did not mean to give the claim up, not a resurrection months later.
pub const REVIVE_MAX_AGE_SECS: i64 = 3600;

/// The kind of call asking about revival (F0407/F0413). A read must never
/// resurrect a claim a successor start may be about to take over; only a
/// working/write call may, and only when the time bound holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviveCall {
    Read,
    Write,
}

impl ReviveCall {
    pub fn allows_revive(self) -> bool {
        matches!(self, Self::Write)
    }
}

/// Whether `claim`'s own-session end is recent enough for its holder's call
/// to revive it: ended by `SessionEnded` within [`REVIVE_MAX_AGE_SECS`], and
/// not future-dated.
pub fn revive_due(claim: &Claim, now: i64) -> bool {
    claim.ended.as_ref().is_some_and(|e| {
        e.reason == EndReason::SessionEnded
            && age_of_timestamp(&e.at, now)
                .is_some_and(|age| (0..=REVIVE_MAX_AGE_SECS).contains(&age))
    })
}

/// The reserved sentinel for an absent/unknown identity (session or assignee).
/// It is never a real session/assignee; callers must omit the field instead of
/// passing it explicitly.
pub const ABSENT_IDENTITY_SENTINEL: &str = "unknown";

/// Kernel + time bound (F0407/F0413): reads never revive; a write revives only
/// a claim whose own `SessionEnded` is within [`REVIVE_MAX_AGE_SECS`].
pub fn may_revive(claim: &Claim, now: i64, call: ReviveCall) -> bool {
    call.allows_revive() && revive_due(claim, now)
}

/// Whether `session` names a session: absent, empty and the absent sentinel do
/// not, and such a caller keeps main's code path.
pub fn is_session(session: Option<&str>) -> bool {
    session.is_some_and(|s| !s.is_empty() && s != ABSENT_IDENTITY_SENTINEL)
}

/// Whether a compatibility value is missing or only whitespace.
pub fn is_blank(value: Option<&str>) -> bool {
    value.is_none_or(|s| s.trim().is_empty())
}

/// The session that holds `task` now, trimmed; `None` when no session holds
/// it. Read from the compatibility copy, not the claim object: [`write_claim`]
/// keeps it in step, a release or end clears it, and it costs no parse on
/// every listed row.
pub fn holder_of(task: Option<&Value>) -> Option<&str> {
    legacy_view_of(task)
        .session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// [`holder_of`] a search row's task.
pub fn holder_session(row: &crate::traits::SearchResult) -> Option<&str> {
    holder_of(row.payload.metadata.get("task"))
}

/// Whether `session` holds the row's task.
pub fn held_by(row: &crate::traits::SearchResult, session: &str) -> bool {
    holder_session(row) == Some(session)
}

/// Main's holder write for a caller without a session: the four fields as
/// main stamped them (a missing scope part stored as `null`), so the row
/// reads as a legacy claim. An existing `claim` object stays as the record
/// of earlier holders: a live one is ended as taken over by the caller, and
/// [`read_claim`] carries its history beside the fields.
pub fn write_legacy_holder(
    task: &mut Map<String, Value>,
    session: &str,
    branch: Option<&str>,
    worktree: Option<&str>,
    assignee: Option<&str>,
    at: &str,
) {
    // The caller's own legacy claim (a backfill) is not taken over.
    if holder_of(Some(&Value::Object(task.clone()))) != Some(session) {
        let by = Holder {
            session_id: session.into(),
            agent_id: None,
        };
        // A holder that has gone stale is recorded as stale, not taken over:
        // the staleness is what released it, and the new holder only picks up
        // the row. A still-live holder is recorded as taken over. The raw
        // claim object's `seen_at` is the evidence.
        //
        // Both clocks must be readable to judge that: `at` dates the write,
        // and a zero stand-in for an unparseable one would make every holder
        // look live. With either clock unreadable no end is invented here:
        // the fields' new holder wins on the next read, and `read_claim`
        // archives the takeover from the last readable clock it finds -- or
        // leaves the history alone when none is.
        let now = chrono::DateTime::parse_from_rfc3339(at)
            .ok()
            .map(|dt| dt.timestamp());
        let stored = task
            .get("claim")
            .cloned()
            .and_then(|c| serde_json::from_value::<Claim>(c).ok());
        if let Some(claim) = stored {
            let seen_age = claim
                .seen_at
                .and_then(|seen| now.and_then(|now| age_of_timestamp(&seen, now)));
            match seen_age {
                Some(age) if age.max(0) > STALE_AFTER_SECS => {
                    end_object(task, EndReason::Stale, at, Some(by))
                }
                Some(_) => end_object(task, EndReason::TakenOver, at, Some(by)),
                None => tracing::warn!(
                    session,
                    at,
                    "legacy holder write: holder clock unreadable, no end recorded"
                ),
            }
        }
    }
    if let Some(a) = assignee {
        task.insert("assignee".into(), json!(a));
    }
    task.insert("session_id".into(), json!(session));
    task.insert("branch".into(), json!(branch));
    task.insert("worktree".into(), json!(worktree));
}

/// Whether the row has no holder to keep: no holder session in the old
/// fields, or only the copy a done row keeps of its ended claim (who
/// finished it). Reopening and resuming such a row is a new claim.
pub fn is_unheld(task: Option<&Value>) -> bool {
    let Some(t) = task else {
        return true;
    };
    is_blank(legacy_view(t).session_id)
        || read_claim(t).is_some_and(|c| !c.legacy && c.ended.is_some())
}

/// Whether `task` is a legacy row (no `claim` object) missing either
/// compatibility scope field (`branch` or `worktree`, absent or blank).
/// Moving such an `Open` row to `InProgress` takes a claim so the strict
/// push gate can scope it (#1088).
pub fn is_legacy_unscoped(task: Option<&Value>) -> bool {
    let Some(t) = task else {
        return false;
    };
    let view = legacy_view(t);
    t.get("claim").is_none_or(Value::is_null) && (is_blank(view.branch) || is_blank(view.worktree))
}

/// Sets `assignee` alone: an assignment that does not change who holds the
/// claim (a compatibility copy, not part of `claim`).
pub fn set_assignee(task: &mut Map<String, Value>, assignee: &str) {
    task.insert("assignee".into(), json!(assignee));
}

/// Ends the live claim with `reason` and leaves the old fields as they are:
/// completion keeps them on the done row, as main does. A row without a
/// `claim` object is left unchanged, and an ended claim keeps its reason.
pub fn end_held(task: &mut Map<String, Value>, reason: EndReason, at: &str) {
    end_object(task, reason, at, None);
}

/// Ends the claim [`read_claim`] reconciles, not the stored object: an older
/// daemon's holder in the fields is the one that ends, and the object's
/// record goes with it. A row whose fields are its only record (no readable
/// object) keeps no object.
fn end_object(task: &mut Map<String, Value>, reason: EndReason, at: &str, by: Option<Holder>) {
    let Some(mut claim) = read_claim(&Value::Object(task.clone())) else {
        return;
    };
    // A repeat end may record the current cycle's reason: a stored end from a
    // previous cycle must not supersede the current one (#672 F16).
    // end_claim applies the cycle discriminator (stale previous-cycle ends do
    // not block the current cycle; stale incoming ends do not supersede it).
    // An end `read_claim` merely synthesised from the fields is provisional:
    // the caller's explicit reason supersedes it when it is recordable.
    let outcome = end_claim(&mut claim, reason, at, by, None);
    if outcome == EndOutcome::Suppressed {
        tracing::debug!(
            reason = ?reason,
            "claim end suppressed by cycle guard; reconciled claim kept"
        );
    }
    // Persisting is outcome-independent: the reconciled claim is the authority
    // (a suppressed explicit end leaves it unchanged, and a provisional
    // release synthesised by read_claim carries a readable stamp, never ""),
    // so the guard's decision is visible instead of silently dropped.
    task.insert(
        "claim".into(),
        serde_json::to_value(&claim).expect("claim serializes"),
    );
}

/// Takes the holder off the row: a live `claim` object is ended with
/// `reason` (and `by`, the caller taking over), and `assignee` and
/// `session_id` go. `branch` and `worktree` go too when `drop_scope`; the ended
/// claim keeps its own record of them ([`scope_of`]). A row without a `claim`
/// object only loses the fields.
pub fn clear_holder(
    task: &mut Map<String, Value>,
    reason: EndReason,
    at: &str,
    by: Option<Holder>,
    drop_scope: bool,
) {
    end_object(task, reason, at, by);
    task.remove("assignee");
    task.remove("session_id");
    if drop_scope {
        task.remove("branch");
        task.remove("worktree");
    }
}

/// The only writer: stores `claim` and keeps the four old fields (compatibility
/// copies of `claim`) in step. An ended claim removes `session_id`, `branch`
/// and `worktree`. `assignee: None` leaves any existing assignee untouched.
pub fn write_claim(task: &mut Map<String, Value>, claim: &Claim, assignee: Option<&str>) {
    // Plain structs of strings and enums: serialization cannot fail, and a
    // silent Null would desync `claim` from the compatibility fields.
    task.insert(
        "claim".into(),
        serde_json::to_value(claim).expect("claim serializes"),
    );
    if let Some(a) = assignee {
        task.insert("assignee".into(), json!(a));
    }
    if claim.ended.is_none() {
        task.insert("session_id".into(), json!(claim.holder.session_id));
        for (k, v) in [("branch", &claim.branch), ("worktree", &claim.worktree)] {
            match v {
                Some(v) => task.insert(k.into(), json!(v)),
                None => task.remove(k),
            };
        }
    } else {
        for k in ["session_id", "branch", "worktree"] {
            task.remove(k);
        }
    }
}

/// Whether `claim` was ended by its holder's own session: the kernel's
/// resume state (`EndedByHolderSession`, revived by `ReviveOwnEnded`). A
/// `SessionEnded` end with no author counts as the holder's, as it did before
/// authorship was recorded. [`state`] judges the end by this, and
/// [`read_claim`] keeps such an object instead of reading the compatibility
/// fields as a fresh legacy claim (F0081, #746).
pub fn ended_by_holder_session(claim: &Claim) -> bool {
    claim.ended.as_ref().is_some_and(|e| {
        e.reason == EndReason::SessionEnded
            && e.by
                .as_ref()
                .is_none_or(|b| b.session_id == claim.holder.session_id)
    })
}

/// Liveness of the claim. A legacy claim follows the task `updated_at` rule;
/// any other claim follows its own `seen_at`.
///
/// `EndedByHolderSession` (the holder's own session revives its claim,
/// `ReviveOwnEnded`) needs an end with reason `SessionEnded`, written when a
/// session ends. The revive is also time-bounded ([`revive_due`]). Every
/// other end (released, completed, stale, taken over) reads as `EndedOther`.
pub fn state(claim: &Claim, task_updated_at: Option<i64>, now: i64) -> KernelClaimState {
    if claim.legacy {
        return by_task_update(task_updated_at, now);
    }
    if claim.ended.is_some() {
        return if ended_by_holder_session(claim) {
            KernelClaimState::EndedByHolderSession
        } else {
            KernelClaimState::EndedOther
        };
    }
    match claim
        .seen_at
        .as_deref()
        .and_then(|t| age_of_timestamp(t, now))
    {
        // A future stamp (negative age) is clamped to zero for liveness, so it
        // reads as Live. That would strand the claim if left unrepaired;
        // [`seen_at_due`] treats a negative age as due so the holder's next call
        // rewrites the stamp to the daemon clock, after which the stamp ages
        // normally and can go stale. The effective bound is therefore
        // STALE_AFTER_SECS from the repair point (not from the future stamp).
        // F0503 (#746): this intentionally differs from outbox freshness
        // (task/mod.rs replay path), which DISTRUSTS a future staged_at (not
        // fresh) because an outbox row has no holder to repair it and a forged
        // future stamp would pin it fresh forever.
        Some(a) if a.max(0) <= STALE_AFTER_SECS => KernelClaimState::Live,
        _ => KernelClaimState::Stale,
    }
}

/// Liveness of whatever the row holds: [`state`] of its claim, else main's
/// rule (the task's last update; a missing one is stale). Every caller,
/// with or without a session, is judged by this one clock.
pub fn liveness(claim: Option<&Claim>, task_updated_at: Option<i64>, now: i64) -> KernelClaimState {
    match claim {
        Some(c) => state(c, task_updated_at, now),
        None => by_task_update(task_updated_at, now),
    }
}

/// The clock [`liveness`] reads, named for messages: a reply that said "no
/// update" would send a caller waiting on the wrong one.
pub fn clock_name(claim: Option<&Claim>) -> &'static str {
    match claim {
        Some(c) if !c.legacy => "the holder's last call",
        _ => "the task's last update",
    }
}

fn by_task_update(task_updated_at: Option<i64>, now: i64) -> KernelClaimState {
    match task_updated_at {
        Some(u) if now.saturating_sub(u).max(0) <= STALE_AFTER_SECS => KernelClaimState::Live,
        _ => KernelClaimState::Stale,
    }
}

/// When the task was last updated, from `updated_at` (else `created_at`): the
/// input [`state`] judges a legacy claim by.
pub fn updated_at_of(task: Option<&Value>, now: i64) -> Option<i64> {
    age_secs(task, &["updated_at", "created_at"], now).map(|age| now.saturating_sub(age))
}

/// Whether the holder's repeat claim renews `seen_at`: once it is
/// `SEEN_AT_REFRESH_SECS` old, or missing or unreadable.
pub fn seen_at_due(claim: &Claim, now: i64) -> bool {
    claim
        .seen_at
        .as_deref()
        .and_then(|t| age_of_timestamp(t, now))
        // A future stamp (negative age — clock rollback or a corrupt
        // clock) is due at once so the holder's next call **repairs** it:
        // `renew_seen_at` rewrites the stored stamp to the daemon's `now`.
        // Leaving it in place would strand the claim, because [`state`]
        // clamps a negative age to zero and keeps reading Live until the
        // wall clock passes the stored stamp plus the stale window. This
        // repair is not a revival: a future-dated `SessionEnded` still
        // fails [`revive_due`]'s `0..=` age range and is refused. (A
        // missing or unreadable stamp is likewise due at once.)
        .is_none_or(|age| !(0..SEEN_AT_REFRESH_SECS).contains(&age))
}

/// Relation of the caller's session to the holder; the agent id is ignored so
/// a subagent of the holder session counts as the holder.
pub fn relation_of(claim: Option<&Claim>, caller_session: Option<&str>) -> KernelHolderRelation {
    let Some(c) = claim.filter(|c| !c.holder.session_id.is_empty()) else {
        return KernelHolderRelation::Unheld;
    };
    match caller_session {
        Some(s) if is_session(Some(s)) && s == c.holder.session_id => KernelHolderRelation::Caller,
        _ => KernelHolderRelation::Other,
    }
}

/// Whether a takeover's `named` session still holds the claim: the claim
/// object's holder, else the row's compatibility copy. A late or retried
/// takeover names a session that has been replaced since, and must not evict
/// the session that replaced it.
pub fn names_holder(claim: Option<&Claim>, row_holder: &str, named: Option<&str>) -> bool {
    let holder = claim_holder(claim, row_holder);
    named.is_some_and(|n| !n.trim().is_empty() && n.trim() == holder)
}

/// Whether a takeover's owner-supplied confirmation matches the stored claim
/// (F0083, #746): the claim's own `claimed_at`, or, for a claim with no claim
/// time (a legacy row), the task's `updated_at`, its lease clock. `supplied`
/// is compared as an instant, so the caller may copy the stamp from
/// `task_get` in any equivalent RFC3339 spelling. The stored row, never the
/// caller's `holder_session_id`, decides what is being confirmed.
pub fn takeover_confirmed(
    claim: Option<&Claim>,
    task_updated_at: Option<i64>,
    supplied: Option<&str>,
) -> bool {
    let Some(supplied) = supplied.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(supplied) = parse_rfc3339_instant(supplied) else {
        return false;
    };
    match claim.and_then(|c| c.claimed_at.as_deref()) {
        Some(at) => parse_rfc3339_instant(at) == Some(supplied),
        None => task_updated_at.is_some_and(|u| supplied.timestamp() == u),
    }
}

/// The session holding the task: the claim object's holder, else the row's
/// compatibility copy (a caller without a session reads no claim object).
///
/// A claim object is authoritative even when its holder id is empty: the empty
/// id names no caller (`names_holder` requires a non-blank name) and
/// `relation_of` reports the claim as `Unheld`, so a malformed claim never
/// revives the row's possibly stale copy.
pub fn claim_holder<'a>(claim: Option<&'a Claim>, row_holder: &'a str) -> &'a str {
    claim.map_or(row_holder, |c| c.holder.session_id.as_str())
}

/// Stable, machine-readable codes for holder refusals (#746 F0087).
///
/// The reply stays plain `ERROR` text (the public API), but ends with a
/// `[code: ...]` token so tests and clients match the code instead of prose
/// that may be reworded. Every variant is produced by production code; the
/// `every_refusal_code_is_produced_in_production_code` test fails when one is
/// not, so a code cannot rot into dead vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalCode {
    HolderLive,
    TakeoverReasonRequired,
    TakeoverHolderMissing,
    TakeoverHolderChanged,
    TakeoverAuthorityRequired,
    TakeoverUnconfirmed,
    StatusHolderOnly,
    UnreadableTaskRow,
}

impl RefusalCode {
    /// Every code, for the census and parser. No production caller needs the
    /// whole set; the match in [`Self::as_str`] keeps it exhaustive.
    #[cfg_attr(not(test), allow(dead_code))]
    pub const ALL: [RefusalCode; 8] = [
        RefusalCode::HolderLive,
        RefusalCode::TakeoverReasonRequired,
        RefusalCode::TakeoverHolderMissing,
        RefusalCode::TakeoverHolderChanged,
        RefusalCode::TakeoverAuthorityRequired,
        RefusalCode::TakeoverUnconfirmed,
        RefusalCode::StatusHolderOnly,
        RefusalCode::UnreadableTaskRow,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            RefusalCode::HolderLive => "holder_live",
            RefusalCode::TakeoverReasonRequired => "takeover_reason_required",
            RefusalCode::TakeoverHolderMissing => "takeover_holder_missing",
            RefusalCode::TakeoverHolderChanged => "takeover_holder_changed",
            RefusalCode::TakeoverAuthorityRequired => "takeover_authority_required",
            RefusalCode::TakeoverUnconfirmed => "takeover_unconfirmed",
            RefusalCode::StatusHolderOnly => "status_holder_only",
            RefusalCode::UnreadableTaskRow => "unreadable_task_row",
        }
    }

    /// The suffix a refusal reply carries for this code.
    pub fn tag(self) -> String {
        format!(" [code: {}]", self.as_str())
    }
}

/// The code a refusal reply carries (`[code: ...]`), if any. The last token
/// wins, so a message may quote an earlier refusal without hiding its own.
/// Clients parse the reply text themselves; in-tree only the tests read it.
#[cfg_attr(not(test), allow(dead_code))]
pub fn refusal_code(reply: &str) -> Option<RefusalCode> {
    const OPEN: &str = "[code: ";
    let start = reply.rfind(OPEN)? + OPEN.len();
    let rest = &reply[start..];
    let name = &rest[..rest.find(']')?];
    RefusalCode::ALL.into_iter().find(|c| c.as_str() == name)
}

/// The holder check on a status change (`task_update`) and on `task_complete`:
/// the refusal text when `caller_session` may not change `task`'s status,
/// else `None`. The message names the holder, when it was last seen, and both
/// ways forward. A live claim protects its holder on every status (#678); an
/// unclaimed non-in-progress row keeps main's behavior.
///
/// The status→state mapping below (a row with a claim object uses the claim's
/// liveness whatever its status; an unclaimed row uses main's rule:
/// `in_progress` reads the task's last update, every other status reads
/// `Stale`) is deliberately outside the kernel `may_change_status`, which
/// takes the state as an input: the Lean parity surface covers the holder
/// rule, not this mapping. This note is the single definition; the kernel
/// function and `docs/vision/product-vision.md` refer here instead of
/// restating it.
pub fn refuse_non_holder(task: &Value, caller_session: Option<&str>, now: i64) -> Option<String> {
    // A missing task row cannot prove it holds no claim, so it must not pass
    // as an unheld one: an absent `metadata.task` would otherwise fail open
    // (#746 P2-5). The caller always has a stored row; only a malformed read
    // reaches this.
    if !task.is_object() {
        return Some(format!(
            "has no readable task row: refusing the status change until it reloads{}",
            RefusalCode::UnreadableTaskRow.tag()
        ));
    }
    let read = read_claim(task);
    let in_progress = task.get("status").and_then(Value::as_str) == Some("in_progress");
    let state = match read.as_ref() {
        Some(_) => liveness(read.as_ref(), updated_at_of(Some(task), now), now),
        None if in_progress => liveness(None, updated_at_of(Some(task), now), now),
        None => KernelClaimState::Stale,
    };
    let allowed = may_change_status(
        read.as_ref().is_some_and(|c| !c.legacy),
        relation_of(read.as_ref(), caller_session),
        state,
    );
    if allowed {
        return None;
    }
    let c = read?;
    let agent = c
        .holder
        .agent_id
        .as_deref()
        .map(|a| format!(", agent '{a}'"))
        .unwrap_or_default();
    // Only a claim object is checked, and [`state`] calls one live only by a
    // readable `seen_at`, so this age is the one liveness used. Clamp: a
    // future-dated stamp is negative in raw seconds but reads as age zero for
    // liveness (state() clamps); the refusal must not print "last seen -60s ago".
    let seen = c
        .seen_at
        .as_deref()
        .and_then(|t| age_of_timestamp(t, now))
        .unwrap_or(0)
        .max(0);
    Some(format!(
        "is held by the current holder{} (last seen {}s ago): only the holder's session may change its status or complete it. A note without a status is open to every session. To go on, wait until the claim goes stale ({} minutes without a call from its holder) and claim it, or, only if the owner says that session is gone, claim it with takeover: true, a reason, and the holder_session_id supplied by the owner (not disclosed here).{}",
        agent,
        seen,
        STALE_AFTER_SECS / 60,
        RefusalCode::StatusHolderOnly.tag()
    ))
}

fn parse_rfc3339_instant(s: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(s).ok()
}

/// What [`end_claim`] did: an end was recorded, or a guard suppressed it.
/// Returned (and `#[must_use]`) so callers cannot silently drop an end.
///
/// `Suppressed` guarantees no end was written; it does not roll back a
/// caller's surrounding mutation. Each call site documents why its mutation
/// is outcome-independent or how it handles the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum EndOutcome {
    Recorded,
    Suppressed,
}

/// Marks the claim ended; the ended holder stays in `holder` until replaced.
///
/// Cycle semantics: the current cycle starts at `claimed_at`. An end stamped
/// strictly before it belongs to a previous cycle; an end exactly at it is
/// the current cycle (instants are compared at full RFC3339 precision, not
/// whole seconds). A previous-cycle stored end never blocks the current
/// cycle's end, and a previous-cycle incoming end never supersedes it.
///
/// With a stored end, any missing or unparseable stamp fails closed: the
/// stored end is preserved. With no stored end, a parseable incoming stamp is
/// recorded (a legacy row without `claimed_at` included), but an unparseable
/// one is suppressed: recording it would create an end that no later call
/// could read, locking the claim.
pub fn end_claim(
    claim: &mut Claim,
    reason: EndReason,
    at: &str,
    by: Option<Holder>,
    note: Option<String>,
) -> EndOutcome {
    end_claim_with_principal(claim, reason, at, by, None, note)
}

/// Like `end_claim` but records the authenticated authorising principal
/// (F0120, #746).
pub fn end_claim_with_principal(
    claim: &mut Claim,
    reason: EndReason,
    at: &str,
    by: Option<Holder>,
    by_principal: Option<String>,
    note: Option<String>,
) -> EndOutcome {
    let claimed = claim.claimed_at.as_deref().and_then(parse_rfc3339_instant);
    let incoming = parse_rfc3339_instant(at);

    if claim.ended.is_some() {
        let existing = claim
            .ended
            .as_ref()
            .and_then(|e| parse_rfc3339_instant(&e.at));
        // Fail closed on any unknown stamp: preserve the stored end (P2-1).
        let (Some(claimed), Some(incoming), Some(existing)) = (claimed, incoming, existing) else {
            return EndOutcome::Suppressed;
        };
        // The incoming end belongs to a previous cycle: it must not supersede.
        if incoming < claimed {
            return EndOutcome::Suppressed;
        }
        // A stored end from a previous cycle must not block the current one.
        let existing_is_previous_cycle = existing < claimed;
        let existing_reason = claim.ended.as_ref().map(|e| e.reason);
        if !existing_is_previous_cycle && existing_reason == Some(EndReason::Completed) {
            return EndOutcome::Suppressed;
        }
        // Within the cycle the later end wins: an earlier incoming end must not
        // overwrite a later stored one (its reason and by included). An equal
        // stamp still records: a repeat end refreshes the reason (#672 F16).
        if incoming < existing {
            return EndOutcome::Suppressed;
        }
    } else {
        // No stored end. An unparseable stamp would be stored verbatim and,
        // being unreadable, would suppress every later end: never record one.
        let Some(incoming) = incoming else {
            return EndOutcome::Suppressed;
        };
        // A legacy row without `claimed_at` still records a parseable stamp.
        if let Some(claimed) = claimed {
            // Never record a previous-cycle end.
            if incoming < claimed {
                return EndOutcome::Suppressed;
            }
        }
    }
    claim.ended = Some(Ended {
        reason,
        at: at.into(),
        by,
        by_principal,
        note,
    });
    EndOutcome::Recorded
}

fn archive(claim: &mut Claim, ended: Ended) {
    claim.history.push(PastClaim {
        holder: claim.holder.clone(),
        claimed_at: claim.claimed_at.clone(),
        ended,
    });
}

/// Moves the claim to `to`, recording the previous holder as handed over.
pub fn hand_over(claim: &mut Claim, to: Holder, at: &str, note: String) {
    let ended = Ended {
        reason: EndReason::HandedOver,
        at: at.into(),
        by: Some(to.clone()),
        by_principal: None,
        note: Some(note),
    };
    archive(claim, ended);
    install(claim, to, at);
}

/// Archives the current holder and installs `new` as the live holder. An
/// existing `ended` is kept as the archived reason (`reason` is then ignored).
pub fn replace_holder(claim: &mut Claim, new: Holder, at: &str, reason: EndReason) {
    let ended = claim.ended.take().unwrap_or(Ended {
        reason,
        at: at.into(),
        by: Some(new.clone()),
        by_principal: None,
        note: None,
    });
    archive(claim, ended);
    install(claim, new, at);
}

fn install(claim: &mut Claim, holder: Holder, at: &str) {
    claim.holder = holder;
    claim.claimed_at = Some(at.into());
    claim.last_claimed_at = None;
    claim.earlier_claims.clear();
    claim.seen_at = Some(at.into());
    claim.ended = None;
    claim.revived_at = None;
    claim.end_event_ids.clear();
}

/// Clears `ended` and renews `seen_at`, keeping `claimed_at`. Also renews a
/// live claim, which has no `ended`: its recorded `revived_at` stays.
pub fn revive(claim: &mut Claim, at: &str) {
    if claim.ended.take().is_some() {
        claim.revived_at = Some(at.into());
    }
    claim.seen_at = Some(at.into());
}

/// Records that the holder claimed the task again at `at`.
pub fn claim_again(claim: &mut Claim, at: &str) {
    if let Some(earlier) = claim.last_claimed_at.replace(at.into()) {
        if earlier != at {
            claim.earlier_claims.push(earlier);
        }
    }
    let extra = claim
        .earlier_claims
        .len()
        .saturating_sub(EARLIER_CLAIMS_MAX);
    claim.earlier_claims.drain(..extra);
}

/// Records that an end report carrying `event_id` reached this claim (ended
/// it, or found it stale); returns whether the claim changed. The caller
/// passes an id the report reader already validated.
pub fn note_end_event(claim: &mut Claim, event_id: &str) -> bool {
    if event_id.is_empty() || claim.end_event_ids.iter().any(|e| e == event_id) {
        return false;
    }
    claim.end_event_ids.push(event_id.to_string());
    let extra = claim.end_event_ids.len().saturating_sub(END_EVENT_IDS_MAX);
    claim.end_event_ids.drain(..extra);
    true
}

/// Whether an end report carrying `event_id` already reached this claim: a
/// resend of it, timed or untimed, must not end the claim again.
pub fn saw_end_event(claim: &Claim, event_id: &str) -> bool {
    claim.end_event_ids.iter().any(|e| e == event_id)
}

/// Whether a timed session-end report repeats an end from before the claim
/// was last taken or revived: `event_at` is when the session ended on the
/// client, and an end from before the claim cycle belongs to a previous one.
/// Stamps are whole seconds, so an end in the revival's own second is a
/// replay unless `new_event` says its event id is one this claim has not
/// seen: a new end in that second ends the claim.
pub fn is_replayed_end(claim: &Claim, event_at: Option<i64>, new_event: bool) -> bool {
    let Some(t) = event_at else {
        return false;
    };
    let epoch = |at: &Option<String>| {
        at.as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at.trim()).ok())
            .map(|at| at.timestamp())
    };
    epoch(&claim.revived_at).is_some_and(|revived| t < revived || (t == revived && !new_event))
        || epoch(&claim.claimed_at).is_some_and(|claimed| t < claimed)
}

/// The claim state with liveness withdrawn: a terminal or unreadable-status
/// row reports no live claim, while the ended states stay as the claim set
/// them.
fn without_live(st: KernelClaimState) -> KernelClaimState {
    match st {
        KernelClaimState::Live => KernelClaimState::Stale,
        other => other,
    }
}

/// The `claim` field of the `task_claim` and `task_get` replies: always an
/// object, so a caller never has to distinguish "no claim" from a missing
/// field. A sessionless claim (an assignee only) shows `holder: null` beside
/// its `assignee`; a held one adds the holder's lease.
pub fn view_of(task: Option<&Value>, now: i64) -> Value {
    let assignee = legacy_view_of(task).assignee.map(str::to_string);
    let corrupt = task.map(corrupt_claim_object).unwrap_or(false);
    let Some(c) = task.and_then(read_claim) else {
        return json!({
            "holder": null,
            "assignee": assignee,
            "live": false,
            "claimed_at": null,
            "seen_at": null,
            "ended": null,
            "history": [],
            "corrupt_downgraded": corrupt,
        });
    };
    // Claim liveness governs active statuses (#678): a live claim protects its
    // holder even when the task is blocked/open. Done rows do not report a live
    // claim (terminal rows are not holder-gated by liveness in the view).
    // Dual-source read: a present top-level `status` is authoritative. A
    // non-string or unparseable top-level value fails closed (None) instead of
    // falling back to the nested `task.status`; the nested copy is read only
    // when the top-level key is absent.
    let status = task.and_then(|t| match t.get("status") {
        Some(v) => v.as_str().and_then(Status::parse),
        None => t
            .get("task")
            .and_then(|x| x.get("status"))
            .and_then(Value::as_str)
            .and_then(Status::parse),
    });
    // A done row is terminal and a row with no parseable status fails closed:
    // neither may report a live claim. The claim state is still read for them
    // -- it is a cheap pure function, and it carries the ended-by-holder vs
    // ended-other distinction the view reports -- so only `Live` is remapped.
    let st = match status {
        Some(Status::Done) | None => without_live(state(&c, updated_at_of(task, now), now)),
        Some(Status::Open) | Some(Status::InProgress) | Some(Status::Blocked) => {
            state(&c, updated_at_of(task, now), now)
        }
    };
    let mut view = claim_view(&c, st);
    if let Some(obj) = view.as_object_mut() {
        obj.insert("assignee".to_string(), json!(assignee));
    }
    view
}

/// The holder's own call keeps its lease: renews `seen_at` when `session`
/// holds the live claim object and the renewal is due. Another session, a
/// legacy row, or an ended claim changes nothing. Returns whether it wrote.
pub fn touch(task: &mut Map<String, Value>, session: &str, now: i64, at: &str) -> bool {
    if !is_session(Some(session)) {
        return false;
    }
    let Some(mut c) = read_claim(&Value::Object(task.clone())) else {
        return false;
    };
    if c.legacy || c.ended.is_some() || c.holder.session_id != session || !seen_at_due(&c, now) {
        return false;
    }
    c.seen_at = Some(at.into());
    write_claim(task, &c, None);
    true
}

/// The token a history entry records for `session`: `None` unless it
/// names a real session (see [`is_session`]).
pub fn history_token(session: Option<&str>) -> Option<String> {
    let s = session?.trim();
    is_session(Some(s)).then(|| opaque_session_token(s))
}

/// The `by` of a new history entry: the first of `names` that is a name,
/// else the token of the real `session`, else `"unknown"`; never the
/// caller's own raw session id. A blank value, `unknown`, `session` itself
/// or its token is not a name.
/// Task tools pass only the names given in the call (owner rule B); the
/// daemon's own entries pass [`stored_name`].
pub fn history_actor(names: &[Option<&str>], session: Option<&str>) -> String {
    let trimmed = session.map(str::trim);
    let token = history_token(session);
    names
        .iter()
        .flatten()
        .map(|n| n.trim())
        .find(|n| {
            !n.is_empty()
                && *n != ABSENT_IDENTITY_SENTINEL
                && Some(*n) != trimmed
                && Some(*n) != token.as_deref()
        })
        .map(String::from)
        .or(token)
        .unwrap_or_else(|| ABSENT_IDENTITY_SENTINEL.to_string())
}

/// The stored assignee when it is an agent's name: not blank, `unknown`, a
/// generated session token, or the raw session id of the claim's holder or
/// of an earlier one. Older rows stored a claimer's raw session id there,
/// and a handover carries it to the next holder.
pub fn stored_name(task: Option<&Value>) -> Option<String> {
    let view = legacy_view_of(task);
    let name = view.assignee.map(str::trim)?;
    if name.is_empty() || name == ABSENT_IDENTITY_SENTINEL || is_session_token(name) {
        return None;
    }
    let a_holder = view.session_id.map(str::trim) == Some(name)
        || task.and_then(read_claim).is_some_and(|c| {
            c.holder.session_id.trim() == name
                || c.history.iter().any(|h| h.holder.session_id.trim() == name)
        })
        || recorded_holder_sessions(task).any(|s| s.trim() == name);
    (!a_holder).then(|| name.to_string())
}

/// Every holder session the stored claim object names, read from the raw
/// JSON: a claim that no longer parses (newer or damaged) still tells which
/// ids were sessions.
fn recorded_holder_sessions(task: Option<&Value>) -> impl Iterator<Item = &str> {
    let claim = task.and_then(|t| t.get("claim"));
    let current = claim.and_then(|c| c.pointer("/holder/session_id"));
    let past = claim
        .and_then(|c| c.get("history"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|h| h.pointer("/holder/session_id"));
    current.into_iter().chain(past).filter_map(Value::as_str)
}

/// Whether `value` has the exact shape [`opaque_session_token`] writes.
pub fn is_session_token(value: &str) -> bool {
    value.strip_prefix("sid:").is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Whether a history `entry` was written by `caller_session`: by its token,
/// or, for an entry written before tokens, by its raw `session`. An entry
/// with a token is never matched by a raw `session` beside it, and a caller
/// that is not a real session matches nothing.
pub fn entry_is_from(entry: &Value, caller_session: &str) -> bool {
    let Some(token) = history_token(Some(caller_session)) else {
        return false;
    };
    match entry.get("session_token") {
        Some(stored) => stored.as_str() == Some(token.as_str()),
        None => entry
            .get("session")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim() == caller_session.trim()),
    }
}

/// Deterministic opaque token for a session id. Lets callers compare session
/// identity without exposing the raw id in task responses.
pub fn opaque_session_token(session_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("neurostrata:session:v1:{session_id}").as_bytes());
    let hex = digest
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    format!("sid:{hex}")
}

fn redacted_holder_view(h: &Holder) -> Value {
    json!({ "agent_id": h.agent_id })
}

fn redact_handover_note_view(note: &str) -> String {
    let Some(rest) = note.strip_prefix("session ") else {
        return note.to_string();
    };
    let Some((old, after_old)) = rest.split_once(" replaced by ") else {
        return note.to_string();
    };
    let (new, suffix) = match after_old.find(' ') {
        Some(idx) => (&after_old[..idx], &after_old[idx..]),
        None => (after_old, ""),
    };
    let tok = |s: &str| {
        if s.starts_with("sid:") {
            s.to_string()
        } else {
            opaque_session_token(s)
        }
    };
    format!("session {} replaced by {}{}", tok(old), tok(new), suffix)
}

fn redacted_ended_view(e: &Ended) -> Value {
    let mut v = serde_json::Map::new();
    v.insert("reason".to_string(), json!(e.reason));
    v.insert("at".to_string(), json!(e.at));
    if let Some(by) = &e.by {
        v.insert("by".to_string(), redacted_holder_view(by));
    }
    if let Some(note) = &e.note {
        v.insert("note".to_string(), json!(redact_handover_note_view(note)));
    }
    Value::Object(v)
}

fn redacted_history_view(history: &[PastClaim]) -> Vec<Value> {
    history
        .iter()
        .map(|p| {
            json!({
                "holder": redacted_holder_view(&p.holder),
                "claimed_at": p.claimed_at,
                "ended": redacted_ended_view(&p.ended),
            })
        })
        .collect()
}

/// `{holder, live, claimed_at, seen_at, ended, history, corrupt_downgraded}`
/// for `task_get`; [`leave_out_history`] trims it for the default replies.
pub fn claim_view(c: &Claim, state: KernelClaimState) -> Value {
    json!({
        "holder": redacted_holder_view(&c.holder),
        "live": state == KernelClaimState::Live,
        "claimed_at": c.claimed_at,
        "seen_at": c.seen_at,
        "ended": c.ended.as_ref().map(redacted_ended_view),
        "history": redacted_history_view(&c.history),
        // True when the stored object was unreadable and this view is the
        // old fields' downgrade: the caller can tell it lost the history.
        "corrupt_downgraded": c.corrupt_downgraded,
    })
}

/// Replaces a claim view's `history` (past holders) with `history_count`.
/// task_claim and task_get send the view this way by default: agents did not
/// use the past holders, which cost every reply (owner, 29 Dec 2026;
/// task neurostrata-bmdc). task_get with `include_history: true` returns them.
pub fn leave_out_history(view: &mut Value) {
    if let Some(obj) = view.as_object_mut() {
        let count = obj
            .remove("history")
            .and_then(|h| h.as_array().map(Vec::len))
            .unwrap_or(0);
        obj.insert("history_count".to_string(), json!(count));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_is_from_matches_token_or_old_raw_session_and_never_blank() {
        let tok = opaque_session_token("ses-1");
        assert!(entry_is_from(&json!({"session_token": tok}), "ses-1"));
        assert!(entry_is_from(&json!({"session": "ses-1"}), " ses-1"));
        assert!(!entry_is_from(&json!({"session_token": tok}), "ses-2"));
        // A token decides alone, whatever raw session sits beside it.
        let both = json!({"session_token": tok, "session": "ses-2"});
        assert!(entry_is_from(&both, "ses-1"));
        assert!(!entry_is_from(&both, "ses-2"));
        for anon in ["", "  ", "unknown"] {
            let t = opaque_session_token(anon);
            assert!(
                !entry_is_from(&json!({"session_token": t}), anon),
                "{anon:?}"
            );
            assert!(!entry_is_from(&json!({"session": anon}), anon), "{anon:?}");
        }
    }

    #[test]
    fn history_actor_is_the_name_else_the_token_else_unknown() {
        let tok = opaque_session_token("ses-1");
        assert_eq!(history_actor(&[Some("agent-a")], Some("ses-1")), "agent-a");
        assert_eq!(history_actor(&[], Some("ses-1")), tok);
        for not_a_name in ["", "  ", "unknown", "ses-1", tok.as_str()] {
            assert_eq!(
                history_actor(&[Some(not_a_name)], Some("ses-1")),
                tok,
                "{not_a_name:?}"
            );
            // An unusable first name does not hide a valid later one.
            assert_eq!(
                history_actor(&[Some(not_a_name), Some("sub-1")], Some("ses-1")),
                "sub-1",
                "{not_a_name:?}"
            );
        }
        assert_eq!(
            history_actor(&[None, Some("sub-1")], Some("ses-1")),
            "sub-1"
        );
        assert_eq!(history_actor(&[], None), "unknown");
        assert_eq!(history_actor(&[], Some("unknown")), "unknown");
        assert_eq!(history_actor(&[Some("agent-a")], None), "agent-a");
    }

    #[test]
    fn stored_name_skips_placeholders_and_holder_sessions() {
        let row = |assignee: &str| {
            json!({
                "assignee": assignee,
                "claim": {
                    "holder": { "session_id": "ses-c" },
                    "claimed_at": "2026-12-30T00:00:00Z",
                    "history": [{
                        "holder": { "session_id": "ses-a" },
                        "ended": { "reason": "handed_over", "at": "2026-12-30T00:00:00Z" }
                    }]
                }
            })
        };
        assert_eq!(stored_name(Some(&row("agent-a"))), Some("agent-a".into()));
        // A name that only starts like a token is still a name.
        assert_eq!(
            stored_name(Some(&row("sid:reviewer"))),
            Some("sid:reviewer".into())
        );
        // Tokens are lowercase hex; an uppercase look-alike is a name.
        assert_eq!(
            stored_name(Some(&row("sid:ABCDEF0123456789"))),
            Some("sid:ABCDEF0123456789".into())
        );
        // A raw id of a session that never held the claim cannot be told
        // from a name: it is kept as one.
        assert_eq!(stored_name(Some(&row("ses-z"))), Some("ses-z".into()));
        // A claim object that no longer parses still marks its sessions.
        let mut damaged = row("ses-a");
        damaged["claim"]["history"][0]["ended"]["reason"] = json!("from_the_future");
        assert_eq!(stored_name(Some(&damaged)), None);
        for placeholder in ["", "unknown", "ses-a", "ses-c", "sid:0123456789abcdef"] {
            assert_eq!(
                stored_name(Some(&row(placeholder))),
                None,
                "{placeholder:?}"
            );
        }
    }

    const NOW: i64 = 1_800_000_000;

    fn ts(offset_secs: i64) -> String {
        chrono::DateTime::from_timestamp(NOW - offset_secs, 0)
            .unwrap()
            .to_rfc3339()
    }

    fn holder(s: &str) -> Holder {
        Holder {
            session_id: s.into(),
            agent_id: None,
        }
    }

    fn claim(seen_ago: i64) -> Claim {
        Claim {
            holder: holder("A"),
            worktree: Some("/w".into()),
            branch: Some("b".into()),
            claimed_at: Some(ts(seen_ago)),
            last_claimed_at: None,
            earlier_claims: vec![],
            seen_at: Some(ts(seen_ago)),
            ended: None,
            revived_at: None,
            end_event_ids: vec![],
            history: vec![],
            legacy: false,
            corrupt_downgraded: false,
        }
    }

    #[test]
    fn a_legacy_row_reads_as_a_claim_without_times() {
        let row = json!({"assignee": "me", "session_id": "S1", "branch": "b", "worktree": "/w"});
        let c = read_claim(&row).unwrap();
        assert!(c.legacy);
        assert_eq!(c.holder.session_id, "S1");
        assert_eq!(c.seen_at, None);
        assert_eq!(c.claimed_at, None);
        assert!(read_claim(&json!({"assignee": "me", "session_id": ""})).is_none());
        assert!(read_claim(&json!({})).is_none());
    }

    /// An older daemon claims through the old fields only: a live holder the
    /// object still names was replaced, and stays on the record.
    #[test]
    fn an_older_daemons_takeover_keeps_the_live_holder_in_history() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        task.insert("session_id".into(), json!("B"));
        let c = read_claim(&Value::Object(task)).unwrap();
        assert!(c.legacy);
        assert_eq!(c.holder, holder("B"));
        assert_eq!(c.history.len(), 1, "{:?}", c.history);
        assert_eq!(c.history[0].holder, holder("A"));
        assert_eq!(c.history[0].claimed_at, Some(ts(10)));
        assert_eq!(c.history[0].ended.reason, EndReason::TakenOver);
        assert_eq!(c.history[0].ended.by, Some(holder("B")));
    }

    #[test]
    fn a_note_by_another_session_does_not_keep_a_claim_live() {
        let c = claim(2 * 3600);
        // task updated 1 minute ago by someone else's note
        assert_eq!(state(&c, Some(NOW - 60), NOW), KernelClaimState::Stale);
        assert_eq!(
            state(&claim(60), Some(NOW - 7200), NOW),
            KernelClaimState::Live
        );
    }

    #[test]
    fn a_legacy_claim_keeps_the_task_update_rule() {
        let c = read_claim(&json!({"session_id": "S1"})).unwrap();
        assert_eq!(state(&c, Some(NOW - 60), NOW), KernelClaimState::Live);
        assert_eq!(state(&c, Some(NOW - 7200), NOW), KernelClaimState::Stale);
        assert_eq!(state(&c, None, NOW), KernelClaimState::Stale);
    }

    #[test]
    fn an_ended_claim_is_never_live() {
        let mut c = claim(10);
        let _ = end_claim(&mut c, EndReason::SessionEnded, &ts(5), None, None);
        assert_eq!(state(&c, None, NOW), KernelClaimState::EndedByHolderSession);
        let _ = end_claim(
            &mut c,
            EndReason::SessionEnded,
            &ts(5),
            Some(holder("B")),
            None,
        );
        assert_eq!(state(&c, None, NOW), KernelClaimState::EndedOther);
        let _ = end_claim(&mut c, EndReason::Released, &ts(5), None, None);
        assert_eq!(state(&c, None, NOW), KernelClaimState::EndedOther);
    }

    /// F0120 (#746): takeover/end history records the authenticated principal.
    #[test]
    fn end_claim_records_authorizing_principal() {
        let mut c = claim(10);
        let _ = end_claim_with_principal(
            &mut c,
            EndReason::TakenOver,
            &ts(5),
            Some(holder("B")),
            Some("admin:alice".into()),
            Some("gone".into()),
        );
        let e = c.ended.as_ref().expect("ended");
        assert_eq!(e.reason, EndReason::TakenOver);
        assert_eq!(e.by, Some(holder("B")));
        assert_eq!(e.by_principal.as_deref(), Some("admin:alice"));
        assert_eq!(e.note.as_deref(), Some("gone"));
    }

    /// P2-1: one compat field present must not discard the ended claim's
    /// record of the other field.
    #[test]
    fn scope_of_merges_each_field_independently() {
        let mut task = Map::new();
        let mut c = claim(10);
        c.branch = Some("feat/x".into());
        c.worktree = Some("/repo/one".into());
        let _ = end_claim(&mut c, EndReason::SessionEnded, &ts(5), None, None);
        write_claim(&mut task, &c, Some("A"));
        // write_claim clears the compat scope of an ended claim; restore one
        // field as an older daemon would leave it beside the object.
        task.insert("branch".into(), json!("feat/compat"));
        assert_eq!(
            scope_of(Some(&Value::Object(task))),
            (Some("feat/compat".into()), Some("/repo/one".into()))
        );
    }

    /// F0406/F0412: a legacy-synthesised claim is not trusted for scope; the
    /// compat fields remain the source of truth.
    #[test]
    fn scope_of_ignores_legacy_claim_object_scope() {
        let task = json!({
            "session_id": "S1",
            "branch": "feat/compat",
            "worktree": "/repo/compat"
        });
        assert_eq!(
            scope_of(Some(&task)),
            (Some("feat/compat".into()), Some("/repo/compat".into()))
        );
    }

    /// F0412: a live non-legacy claim object's scope is authoritative; compat
    /// fields only fill gaps.
    #[test]
    fn scope_of_prefers_live_claim_object_scope() {
        let mut task = Map::new();
        let mut c = claim(10);
        c.branch = Some("feat/claim".into());
        c.worktree = Some("/repo/claim".into());
        write_claim(&mut task, &c, Some("A"));
        task.insert("branch".into(), json!("feat/compat"));
        task.insert("worktree".into(), json!("/repo/compat"));
        assert_eq!(
            scope_of(Some(&Value::Object(task))),
            (Some("feat/claim".into()), Some("/repo/claim".into()))
        );
    }

    #[test]
    fn revive_due_only_within_the_bound_and_never_for_a_future_end() {
        let mut c = claim(10);
        let _ = end_claim(&mut c, EndReason::SessionEnded, &ts(10), None, None);
        assert!(revive_due(&c, NOW));
        let mut old = claim(10);
        let _ = end_claim(
            &mut old,
            EndReason::SessionEnded,
            &ts(REVIVE_MAX_AGE_SECS + 1),
            None,
            None,
        );
        assert!(!revive_due(&old, NOW), "an ancient end does not revive");
        let mut future = claim(10);
        let _ = end_claim(&mut future, EndReason::SessionEnded, &ts(-60), None, None);
        assert!(
            !revive_due(&future, NOW),
            "a future-dated end does not revive"
        );
    }

    /// F0407/F0413: revive composes call kind (read never revives) with the
    /// time bound. Pins the Rust parity row for the kernel's ReviveOwnEnded
    /// shape plus the external age guard.
    #[test]
    fn may_revive_composes_call_kind_and_time_bound() {
        let mut c = claim(10);
        let _ = end_claim(&mut c, EndReason::SessionEnded, &ts(10), None, None);
        assert!(may_revive(&c, NOW, ReviveCall::Write));
        assert!(
            !may_revive(&c, NOW, ReviveCall::Read),
            "a read path must not revive"
        );
        let mut old = claim(10);
        let _ = end_claim(
            &mut old,
            EndReason::SessionEnded,
            &ts(REVIVE_MAX_AGE_SECS + 1),
            None,
            None,
        );
        assert!(
            !may_revive(&old, NOW, ReviveCall::Write),
            "an ancient end does not revive"
        );
    }

    /// F0362: touch() must not rewrite claimed_at.
    #[test]
    fn touch_does_not_rewrite_claimed_at() {
        let mut task = serde_json::Map::new();
        task.insert("status".into(), json!("in_progress"));
        task.insert("updated_at".into(), json!(ts(10)));
        let mut c = claim(10);
        let claimed_at = ts(5000);
        c.holder = holder("ses_A");
        c.claimed_at = Some(claimed_at.clone());
        c.seen_at = Some(ts(2000));
        write_claim(&mut task, &c, Some("ses_A"));
        assert!(touch(&mut task, "ses_A", NOW, "2026-11-24T11:00:00Z"));
        let after = read_claim(&Value::Object(task)).expect("claim");
        assert_eq!(after.claimed_at.as_deref(), Some(claimed_at.as_str()));
        assert_eq!(after.seen_at.as_deref(), Some("2026-11-24T11:00:00Z"));
    }

    #[test]
    fn seen_at_due_repairs_a_future_stamp_and_renews_an_aged_one() {
        assert!(
            seen_at_due(&claim(-60), NOW),
            "a future-dated seen_at is due so the holder's call repairs it to the daemon clock"
        );
        assert!(!seen_at_due(&claim(10), NOW), "a fresh seen_at is not due");
        assert!(
            seen_at_due(&claim(SEEN_AT_REFRESH_SECS + 1), NOW),
            "an aged seen_at renews"
        );
        let mut missing = claim(10);
        missing.seen_at = None;
        assert!(seen_at_due(&missing, NOW), "a missing seen_at renews");
        assert_eq!(
            state(&missing, Some(NOW - 10), NOW),
            KernelClaimState::Stale,
            "missing seen_at is stale via the liveness path (not just the boolean helper)"
        );
    }

    /// F0362: a future-dated seen_at must not print a negative age.
    #[test]
    fn refuse_non_holder_clamps_a_future_seen_age() {
        let mut task = serde_json::Map::new();
        task.insert("status".into(), json!("in_progress"));
        task.insert("updated_at".into(), json!(ts(10)));
        let mut c = claim(-60);
        c.holder = holder("A");
        write_claim(&mut task, &c, Some("A"));
        let msg = refuse_non_holder(&Value::Object(task), Some("B"), NOW)
            .expect("other session must be refused");
        assert!(msg.contains("last seen 0s ago"), "{msg}");
        assert!(!msg.contains("last seen -"), "{msg}");
    }

    /// F0360: boundary and malformed-seen_at pins for seen_at_due.
    #[test]
    fn seen_at_due_boundary_and_malformed() {
        assert!(
            seen_at_due(&claim(SEEN_AT_REFRESH_SECS), NOW),
            "age == SEEN_AT_REFRESH_SECS is due (exclusive upper bound)"
        );
        let mut bad = claim(10);
        bad.seen_at = Some("not-a-timestamp".into());
        assert!(seen_at_due(&bad, NOW), "malformed seen_at is due");
    }

    /// F0360: state() + touch() composition repairs a future-stamped claim.
    #[test]
    fn touch_repairs_future_stamp_and_keeps_state_live() {
        let mut c = claim(-60);
        c.holder = holder("A");
        let mut task = serde_json::Map::new();
        write_claim(&mut task, &c, Some("A"));
        assert!(seen_at_due(&c, NOW));
        assert_eq!(state(&c, None, NOW), KernelClaimState::Live);
        let changed = touch(&mut task, "A", NOW, &ts(0));
        assert!(changed, "future stamp should be repaired");
        let repaired = read_claim(&Value::Object(task)).expect("claim");
        assert_eq!(repaired.seen_at.as_deref(), Some(ts(0).as_str()));
        assert!(!seen_at_due(&repaired, NOW));
        assert_eq!(state(&repaired, None, NOW), KernelClaimState::Live);
    }

    /// A claim object is authoritative even when its holder id is empty: the
    /// row's compatibility copy does not revive it. An empty holder id names
    /// no caller (`names_holder` requires a non-blank name), so the relation
    /// is `Unheld` rather than a holder invented from the row copy.
    #[test]
    fn an_empty_claim_holder_does_not_fall_back_to_the_row_copy() {
        let mut c = claim(10);
        c.holder.session_id = String::new();
        assert_eq!(claim_holder(Some(&c), "row-session"), "");
        assert!(!names_holder(Some(&c), "row-session", Some("row-session")));
        assert_eq!(
            relation_of(Some(&c), Some("row-session")),
            KernelHolderRelation::Unheld
        );
        assert_eq!(claim_holder(None, "row-session"), "row-session");
        assert!(names_holder(None, "row-session", Some("row-session")));
    }

    #[test]
    fn a_subagent_of_the_holder_is_the_holder() {
        let c = claim(10);
        assert_eq!(
            relation_of(Some(&c), Some("A")),
            KernelHolderRelation::Caller
        );
        assert_eq!(
            relation_of(Some(&c), Some("B")),
            KernelHolderRelation::Other
        );
        assert_eq!(relation_of(Some(&c), None), KernelHolderRelation::Other);
        assert_eq!(
            relation_of(Some(&c), Some("unknown")),
            KernelHolderRelation::Other
        );
        assert_eq!(relation_of(None, Some("A")), KernelHolderRelation::Unheld);
    }

    #[test]
    fn hand_over_records_the_previous_holder() {
        let mut c = claim(100);
        let claimed = c.claimed_at.clone();
        hand_over(&mut c, holder("B"), &ts(0), "pass on".into());
        assert_eq!(c.holder.session_id, "B");
        assert_eq!(c.seen_at, Some(ts(0)));
        assert!(c.ended.is_none());
        assert_eq!(c.history.len(), 1);
        let p = &c.history[0];
        assert_eq!(p.holder.session_id, "A");
        assert_eq!(p.claimed_at, claimed);
        assert_eq!(p.ended.reason, EndReason::HandedOver);
        assert_eq!(p.ended.by.as_ref().unwrap().session_id, "B");
        assert_eq!(p.ended.note.as_deref(), Some("pass on"));
    }

    #[test]
    fn write_claim_keeps_the_legacy_fields_in_step() {
        let mut task = Map::new();
        let mut c = claim(10);
        write_claim(&mut task, &c, Some("me"));
        assert_eq!(task["session_id"], "A");
        assert_eq!(task["branch"], "b");
        assert_eq!(task["worktree"], "/w");
        assert_eq!(task["assignee"], "me");
        assert!(task["claim"].get("legacy").is_none());
        let back = read_claim(&Value::Object(task.clone())).unwrap();
        assert!(!back.legacy);
        assert_eq!(back, c);
        let _ = end_claim(&mut c, EndReason::Released, &ts(1), None, None);
        write_claim(&mut task, &c, None);
        assert!(task.get("session_id").is_none());
        assert!(task.get("branch").is_none());
        assert!(task.get("worktree").is_none());
        assert_eq!(task["assignee"], "me");
        assert!(task["claim"]["ended"].is_object());
    }

    #[test]
    fn an_end_by_the_holders_own_session_is_ended_by_holder_session() {
        let mut c = claim(10);
        let _ = end_claim(
            &mut c,
            EndReason::SessionEnded,
            &ts(5),
            Some(holder("A")),
            None,
        );
        assert_eq!(state(&c, None, NOW), KernelClaimState::EndedByHolderSession);
    }

    #[test]
    fn replace_holder_archives_and_installs() {
        let mut c = claim(100);
        replace_holder(&mut c, holder("B"), &ts(0), EndReason::Stale);
        assert_eq!(c.holder.session_id, "B");
        assert_eq!(c.history[0].ended.reason, EndReason::Stale);
        assert!(c.ended.is_none());
        assert_eq!(c.seen_at, Some(ts(0)));
        let _ = end_claim(&mut c, EndReason::Released, &ts(0), None, None);
        replace_holder(&mut c, holder("C"), &ts(0), EndReason::TakenOver);
        assert_eq!(c.history[1].holder.session_id, "B");
        assert_eq!(c.history[1].ended.reason, EndReason::Released);
        assert_eq!(c.holder.session_id, "C");
    }

    #[test]
    fn revive_clears_ended_and_keeps_claimed_at() {
        let mut c = claim(100);
        let claimed = c.claimed_at.clone();
        let _ = end_claim(&mut c, EndReason::Released, &ts(50), None, None);
        revive(&mut c, &ts(0));
        assert!(c.ended.is_none());
        assert_eq!(c.seen_at, Some(ts(0)));
        assert_eq!(c.claimed_at, claimed);
        assert_eq!(c.revived_at, Some(ts(0)), "a revival is recorded");
    }

    #[test]
    fn renewing_a_live_claim_does_not_record_a_revival() {
        let mut c = claim(10);
        c.revived_at = Some(ts(20));
        revive(&mut c, &ts(0));
        assert_eq!(c.seen_at, Some(ts(0)));
        assert_eq!(c.revived_at, Some(ts(20)), "a live renewal keeps it");
        let mut fresh = claim(10);
        revive(&mut fresh, &ts(0));
        assert!(fresh.revived_at.is_none());
    }

    #[test]
    fn an_end_before_the_revival_is_a_replay() {
        let mut c = claim(100);
        let _ = end_claim(&mut c, EndReason::SessionEnded, &ts(90), None, None);
        revive(&mut c, &ts(50));
        assert!(is_replayed_end(&c, Some(NOW - 90), false), "old end");
        assert!(is_replayed_end(&c, Some(NOW - 90), true), "new id, old");
        assert!(is_replayed_end(&c, Some(NOW - 50), false), "at revival");
        assert!(!is_replayed_end(&c, Some(NOW - 50), true), "new in sec");
        assert!(!is_replayed_end(&c, Some(NOW - 40), false), "later end");
        assert!(!is_replayed_end(&c, None, false), "untimed not judged");
    }

    #[test]
    fn repeat_claims_are_kept_up_to_the_cap_and_go_with_the_holder() {
        let mut c = claim(100);
        claim_again(&mut c, &ts(90));
        claim_again(&mut c, &ts(90));
        assert!(c.earlier_claims.is_empty(), "one claim, not two");
        for ago in (0..=EARLIER_CLAIMS_MAX as i64 + 1).rev() {
            claim_again(&mut c, &ts(ago));
        }
        assert_eq!(c.last_claimed_at, Some(ts(0)));
        assert_eq!(c.earlier_claims.len(), EARLIER_CLAIMS_MAX);
        assert_eq!(c.earlier_claims.last(), Some(&ts(1)), "latest stay");
        replace_holder(&mut c, holder("B"), &ts(0), EndReason::TakenOver);
        assert!(c.last_claimed_at.is_none() && c.earlier_claims.is_empty());
        assert!(c.revived_at.is_none());
    }

    #[test]
    fn a_malformed_or_absent_seen_at_is_stale() {
        let mut c = claim(10);
        for v in [Some("not a time".into()), None] {
            c.seen_at = v;
            assert_eq!(state(&c, Some(NOW), NOW), KernelClaimState::Stale);
        }
    }

    #[test]
    fn a_missing_task_row_is_refused_not_read_as_unclaimed() {
        // Malformed read (metadata.task absent) must not fail open; refuse.
        assert!(refuse_non_holder(&Value::Null, Some("B"), NOW).is_some());
        let row = json!({"status": "in_progress"});
        assert!(refuse_non_holder(&row, Some("B"), NOW).is_none());
    }

    #[test]
    fn a_blocked_row_with_a_live_claim_still_protects_its_holder() {
        // The claim's liveness governs every status, not only in_progress: a
        // blocked row's live claim refuses another session (and would be let
        // through if the mapping forced `Stale` for non-in-progress).
        let mut task = Map::new();
        task.insert("status".into(), json!("blocked"));
        write_claim(&mut task, &claim(10), Some("A"));
        let live = Value::Object(task);
        assert!(refuse_non_holder(&live, Some("B"), NOW).is_some());
        assert!(refuse_non_holder(&live, Some("A"), NOW).is_none());
        // A stale claim on the same blocked row is free to another session.
        let mut stale = Map::new();
        stale.insert("status".into(), json!("blocked"));
        write_claim(&mut stale, &claim(STALE_AFTER_SECS + 1), Some("A"));
        assert!(refuse_non_holder(&Value::Object(stale), Some("B"), NOW).is_none());
    }

    #[test]
    fn fields_that_contradict_the_object_win() {
        let mut task = Map::new();
        let mut c = claim(10);
        c.history.push(PastClaim {
            holder: holder("Z"),
            claimed_at: None,
            ended: Ended {
                reason: EndReason::Stale,
                at: ts(500),
                by: None,
                by_principal: None,
                note: None,
            },
        });
        write_claim(&mut task, &c, Some("me"));
        // An older daemon claimed for C through the fields only.
        task.insert("session_id".into(), json!("C"));
        let read = read_claim(&Value::Object(task.clone())).unwrap();
        assert!(read.legacy);
        assert_eq!(read.holder.session_id, "C");
        assert_eq!(read.history.len(), 2);
        assert_eq!(read.history[0].holder.session_id, "Z");
        // The live holder that C replaced stays on record.
        assert_eq!(read.history[1].holder.session_id, "A");
        assert_eq!(read.history[1].ended.reason, EndReason::TakenOver);

        // An ended object stays on record when the fields name C.
        let _ = end_claim(&mut c, EndReason::Released, &ts(5), None, None);
        write_claim(&mut task, &c, None);
        task.insert("session_id".into(), json!("C"));
        let read = read_claim(&Value::Object(task.clone())).unwrap();
        assert_eq!(read.holder.session_id, "C");
        assert_eq!(read.history.len(), 2);
        assert_eq!(read.history[1].holder.session_id, "A");
        assert_eq!(read.history[1].ended.reason, EndReason::Released);

        // A live object with no holder in the fields was released.
        let mut live = Map::new();
        write_claim(&mut live, &claim(10), None);
        live.remove("session_id");
        let read = read_claim(&Value::Object(live)).unwrap();
        assert_eq!(read.ended.unwrap().reason, EndReason::Released);
    }

    #[test]
    fn an_older_daemons_reclaim_by_the_same_session_is_not_taken_over() {
        use crate::formal_kernel::{
            evaluate_claim_decision, KernelClaimDecision, KernelTaskStatus,
        };
        // A released on this daemon; an older daemon then claimed for A again
        // through the fields only, so the object is ended but the task is held.
        let mut task = Map::new();
        let mut c = claim(4000);
        let _ = end_claim(&mut c, EndReason::Released, &ts(3900), None, None);
        write_claim(&mut task, &c, Some("me"));
        task.insert("status".into(), json!("in_progress"));
        task.insert("session_id".into(), json!("A"));
        let row = Value::Object(task.clone());
        let read = read_claim(&row).unwrap();
        assert!(read.legacy, "the fields' claim is read by main's rule");
        assert_eq!(read.holder.session_id, "A");
        assert!(read.ended.is_none());
        assert_eq!(read.history.len(), 1);
        assert_eq!(read.history[0].ended.reason, EndReason::Released);
        // Live by main's rule (task updated a minute ago): B is refused.
        let st = state(&read, Some(NOW - 60), NOW);
        assert_eq!(st, KernelClaimState::Live);
        let rel = relation_of(Some(&read), Some("B"));
        assert_eq!(
            evaluate_claim_decision(KernelTaskStatus::InProgress, rel, st, false, false, false),
            KernelClaimDecision::RefuseLiveHolder
        );

        // A done row keeps its ended `completed` object beside the kept fields.
        let mut done = Map::new();
        let mut c = claim(10);
        write_claim(&mut done, &c, Some("me"));
        let _ = end_claim(&mut c, EndReason::Completed, &ts(5), None, None);
        done.insert("claim".into(), serde_json::to_value(&c).unwrap());
        done.insert("status".into(), json!("done"));
        let read = read_claim(&Value::Object(done)).unwrap();
        assert!(!read.legacy);
        assert_eq!(read.ended.unwrap().reason, EndReason::Completed);
    }

    fn moved(task: &mut Map<String, Value>, from: &str, to: &str, ago: i64) {
        let entry =
            json!({"from": from, "to": to, "at": ts(ago), "by": "x", "session": "A", "note": ""});
        let mut history = task
            .get("history")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        history.push(entry);
        task.insert("history".into(), Value::Array(history));
        task.insert("status".into(), json!(to));
        task.insert("updated_at".into(), json!(ts(ago)));
    }

    /// An older daemon released A's live claim and claimed it again for A
    /// through the old fields: the object's clock is the old lease's, so the
    /// fresh claim is judged by the task's update, as main judges it.
    #[test]
    fn an_older_daemons_release_and_reclaim_by_the_same_session_is_a_new_claim() {
        use crate::formal_kernel::{
            evaluate_claim_decision, KernelClaimDecision, KernelTaskStatus,
        };
        let mut task = Map::new();
        moved(&mut task, "open", "in_progress", 7200);
        write_claim(&mut task, &claim(7200), Some("me"));
        moved(&mut task, "in_progress", "open", 120);
        moved(&mut task, "open", "in_progress", 60);
        let read = read_claim(&Value::Object(task)).unwrap();
        assert!(read.legacy, "{read:?}");
        assert_eq!(read.holder, holder("A"));
        assert_eq!(read.history.len(), 1, "{:?}", read.history);
        assert_eq!(read.history[0].ended.reason, EndReason::Released);
        assert_eq!(read.history[0].ended.at, ts(120));
        let st = state(&read, Some(NOW - 60), NOW);
        assert_eq!(
            evaluate_claim_decision(
                KernelTaskStatus::InProgress,
                relation_of(Some(&read), Some("B")),
                st,
                false,
                false,
                false
            ),
            KernelClaimDecision::RefuseLiveHolder
        );
    }

    /// F0081 (#746): a claim its own session ended is the kernel's resume
    /// state, not an older daemon's contradiction of the fields. The end
    /// itself moved the task's update clock, so judging the fields' claim by
    /// that clock refuses the legitimate resume for a whole stale window; the
    /// claim's own record decides.
    #[test]
    fn a_session_ended_claim_resumes_through_its_own_record() {
        use crate::formal_kernel::{
            evaluate_claim_decision, KernelClaimDecision, KernelTaskStatus,
        };
        let mut task = Map::new();
        let mut c = claim(10);
        let _ = end_claim(&mut c, EndReason::SessionEnded, &ts(5), None, None);
        write_claim(&mut task, &c, Some("A"));
        // The compatibility copy beside the ended object still names the
        // session that ended (an older reader, or a crash before it dropped).
        task.insert("session_id".into(), json!("A"));
        task.insert("status".into(), json!("in_progress"));
        // The end's own write, a moment ago: the update clock is not quiet.
        task.insert("updated_at".into(), json!(ts(5)));
        let row = Value::Object(task);
        let read = read_claim(&row).expect("a claim");
        assert!(
            !read.legacy,
            "an end by the holder's own session is the claim's record: {read:?}"
        );
        assert_eq!(
            read.ended.as_ref().map(|e| e.reason),
            Some(EndReason::SessionEnded)
        );
        let st = state(&read, updated_at_of(Some(&row), NOW), NOW);
        assert_eq!(st, KernelClaimState::EndedByHolderSession);
        assert_eq!(
            evaluate_claim_decision(
                KernelTaskStatus::InProgress,
                relation_of(Some(&read), Some("B")),
                st,
                false,
                false,
                false
            ),
            KernelClaimDecision::TakeoverStaleHolder,
            "the successor resumes instead of being refused a live claim"
        );
    }

    /// An older daemon finished A's live claim: the done row's claim ended as
    /// completed then, so reopening it is a new claim.
    #[test]
    fn an_older_daemons_completion_ends_the_live_object() {
        let mut task = Map::new();
        moved(&mut task, "open", "in_progress", 7200);
        write_claim(&mut task, &claim(7200), Some("me"));
        moved(&mut task, "in_progress", "done", 30);
        let row = Value::Object(task);
        let read = read_claim(&row).unwrap();
        assert!(!read.legacy);
        let ended = read.ended.unwrap();
        assert_eq!(ended.reason, EndReason::Completed);
        assert_eq!(ended.at, ts(30));
        assert!(is_unheld(Some(&row)));
    }

    /// The holder this daemon's own claim installed is not ended by the
    /// release that came before it (a takeover releases, then claims).
    #[test]
    fn a_release_before_the_claim_does_not_end_it() {
        let mut task = Map::new();
        moved(&mut task, "open", "in_progress", 7200);
        moved(&mut task, "in_progress", "open", 10);
        moved(&mut task, "open", "in_progress", 10);
        write_claim(&mut task, &claim(10), Some("me"));
        let read = read_claim(&Value::Object(task)).unwrap();
        assert!(!read.legacy);
        assert!(read.ended.is_none());
        assert!(read.history.is_empty());
    }

    /// A version before blocking released the claim left it live on the
    /// blocked row: it still protects the task until it goes stale.
    #[test]
    fn a_claim_an_older_version_left_on_a_blocked_row_stays_live() {
        let mut task = Map::new();
        moved(&mut task, "open", "in_progress", 60);
        write_claim(&mut task, &claim(60), Some("me"));
        moved(&mut task, "in_progress", "blocked", 30);
        task.insert("status".into(), json!("blocked"));
        let task = Value::Object(task);
        assert!(read_claim(&task).unwrap().ended.is_none());
        assert!(refuse_non_holder(&task, Some("B"), NOW).is_some());
        assert!(refuse_non_holder(&task, Some("A"), NOW).is_none());
        assert!(refuse_non_holder(&task, Some("B"), NOW + STALE_AFTER_SECS).is_none());
    }

    /// An older daemon replaced A with B through the fields: ending the
    /// claim ends B's, and A's takeover stays on record.
    #[test]
    fn ending_a_claim_ends_the_fields_holder_and_keeps_the_takeover() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        task.insert("session_id".into(), json!("B"));
        let mut released = task.clone();
        clear_holder(&mut released, EndReason::Released, &ts(0), None, true);
        let read = read_claim(&Value::Object(released)).unwrap();
        assert_eq!(read.holder, holder("B"));
        assert_eq!(read.ended.as_ref().unwrap().reason, EndReason::Released);
        assert_eq!(read.history.len(), 1, "{:?}", read.history);
        assert_eq!(read.history[0].holder, holder("A"));
        assert_eq!(read.history[0].ended.reason, EndReason::TakenOver);

        let mut done = task.clone();
        done.insert("status".into(), json!("done"));
        end_held(&mut done, EndReason::Completed, &ts(0));
        let read = read_claim(&Value::Object(done)).unwrap();
        assert!(!read.legacy);
        assert_eq!(read.holder, holder("B"));
        assert_eq!(read.ended.as_ref().unwrap().reason, EndReason::Completed);
        assert_eq!(read.history[0].holder, holder("A"));

        // A caller without a session taking over keeps B on record too.
        let mut taken = task;
        write_legacy_holder(&mut taken, "C", None, None, None, &ts(0));
        let read = read_claim(&Value::Object(taken)).unwrap();
        assert_eq!(read.holder, holder("C"));
        let past: Vec<_> = read
            .history
            .iter()
            .map(|p| p.holder.session_id.as_str())
            .collect();
        assert_eq!(past, ["A", "B"], "{:?}", read.history);
        assert_eq!(read.history[1].ended.reason, EndReason::TakenOver);
        assert_eq!(read.history[1].ended.by, Some(holder("C")));
    }

    /// Neither an unparseable write stamp nor an unreadable holder clock may
    /// be turned into a fabricated takeover: with no readable evidence, no
    /// end is recorded, and the fields' holder still wins on read (#746 F0510).
    #[test]
    fn a_legacy_holder_write_without_a_readable_clock_invents_no_end() {
        // Unparseable `at`: the end cannot be dated.
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        let before = task.get("claim").cloned();
        write_legacy_holder(&mut task, "C", None, None, None, "not a time");
        assert_eq!(
            task.get("claim").cloned(),
            before,
            "an undatable end must not be invented"
        );
        assert_eq!(task["session_id"], json!("C"), "the holder still moves");
        let read = read_claim(&Value::Object(task)).unwrap();
        assert_eq!(read.holder, holder("C"), "the fields' holder wins");

        // Unreadable `seen_at`: live vs stale is unknown, so no reason is
        // asserted (the old chain defaulted to TakenOver at now = 0).
        let mut task = Map::new();
        let mut c = claim(10);
        c.seen_at = Some("not a time".into());
        write_claim(&mut task, &c, Some("me"));
        let before = task.get("claim").cloned();
        write_legacy_holder(&mut task, "C", None, None, None, &ts(0));
        assert_eq!(
            task.get("claim").cloned(),
            before,
            "an unjudgeable holder must not be labelled"
        );
    }

    /// A sessionless caller backfilling its own legacy claim does not end it.
    #[test]
    fn a_legacy_holders_own_backfill_keeps_its_claim() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        task.insert("session_id".into(), json!("B"));
        task.insert("status".into(), json!("in_progress"));
        write_legacy_holder(&mut task, "B", Some("b2"), Some("/w2"), None, &ts(0));
        let read = read_claim(&Value::Object(task)).unwrap();
        assert!(read.legacy);
        assert!(read.ended.is_none());
        assert_eq!(read.holder, holder("B"));
        assert_eq!(read.history.len(), 1, "{:?}", read.history);
    }

    #[test]
    fn a_malformed_seen_at_lets_another_session_take_over() {
        use crate::formal_kernel::{
            evaluate_claim_decision, KernelClaimDecision, KernelTaskStatus,
        };
        let mut task = Map::new();
        let mut c = claim(10);
        c.seen_at = Some("not a time".into());
        write_claim(&mut task, &c, None);
        let read = read_claim(&Value::Object(task)).unwrap();
        // The task's own update time does not keep a claim object live.
        let st = state(&read, Some(NOW), NOW);
        assert_eq!(st, KernelClaimState::Stale);
        assert_eq!(
            evaluate_claim_decision(
                KernelTaskStatus::InProgress,
                relation_of(Some(&read), Some("B")),
                st,
                false,
                false,
                false
            ),
            KernelClaimDecision::TakeoverStaleHolder
        );
    }

    #[test]
    fn touch_renews_only_the_holders_due_lease() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(SEEN_AT_REFRESH_SECS + 1), None);
        assert!(!touch(&mut task, "B", NOW, &ts(0)));
        assert!(touch(&mut task, "A", NOW, &ts(0)));
        assert_eq!(task["claim"]["seen_at"], json!(ts(0)));
        assert!(!touch(&mut task, "A", NOW, &ts(0)), "not due again");
    }

    /// #598's holder read: a padded id is the session it names, and a blank
    /// or missing one is no holder.
    #[test]
    fn the_holder_session_is_trimmed_and_blank_is_unheld() {
        let padded = json!({ "session_id": " ses-a " });
        assert_eq!(holder_of(Some(&padded)), Some("ses-a"));
        assert_eq!(holder_of(Some(&json!({ "session_id": "  " }))), None);
        assert_eq!(holder_of(Some(&json!({}))), None);
        assert_eq!(holder_of(None), None);
    }

    #[test]
    fn legacy_view_ignores_non_string_fields() {
        let row = json!({"session_id": 5, "branch": null, "assignee": "me"});
        let v = legacy_view(&row);
        assert_eq!(v.session_id, None);
        assert_eq!(v.branch, None);
        assert_eq!(v.assignee, Some("me"));
    }

    /// Blanks comments and, in `skeleton`, the contents of string and char
    /// literals, keeping every char position; returns `(text, skeleton)`.
    fn lex(src: &str) -> (Vec<char>, Vec<char>) {
        let c: Vec<char> = src.chars().collect();
        let mut text = c.clone();
        let mut skel = c.clone();
        let blank = |v: &mut Vec<char>, from: usize, to: usize| {
            for ch in &mut v[from..to] {
                if *ch != '\n' {
                    *ch = ' ';
                }
            }
        };
        let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
        let mut i = 0;
        while i < c.len() {
            if c[i] == '/' && c.get(i + 1) == Some(&'/') {
                let end = c[i..]
                    .iter()
                    .position(|&x| x == '\n')
                    .map_or(c.len(), |p| i + p);
                blank(&mut text, i, end);
                blank(&mut skel, i, end);
                i = end;
            } else if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                let (mut depth, mut j) = (1, i + 2);
                while j < c.len() && depth > 0 {
                    if c[j] == '/' && c.get(j + 1) == Some(&'*') {
                        depth += 1;
                        j += 1;
                    } else if c[j] == '*' && c.get(j + 1) == Some(&'/') {
                        depth -= 1;
                        j += 1;
                    }
                    j += 1;
                }
                let j = j.min(c.len());
                blank(&mut text, i, j);
                blank(&mut skel, i, j);
                i = j;
            } else if c[i] == 'r'
                && (i == 0 || !ident(c[i - 1]) || (c[i - 1] == 'b' && (i < 2 || !ident(c[i - 2]))))
                && matches!(c.get(i + 1), Some('#') | Some('"'))
            {
                let mut j = i + 1;
                let mut hashes = 0;
                while c.get(j) == Some(&'#') {
                    hashes += 1;
                    j += 1;
                }
                if c.get(j) != Some(&'"') {
                    i += 1;
                    continue;
                }
                let start = j + 1;
                let mut k = start;
                while k < c.len() {
                    if c[k] == '"' && (0..hashes).all(|h| c.get(k + 1 + h) == Some(&'#')) {
                        break;
                    }
                    k += 1;
                }
                blank(&mut skel, start, k.min(c.len()));
                i = k + 1 + hashes;
            } else if c[i] == '"' {
                let mut k = i + 1;
                while k < c.len() && c[k] != '"' {
                    if c[k] == '\\' {
                        k += 1;
                    }
                    k += 1;
                }
                blank(&mut skel, i + 1, k.min(c.len()));
                i = k + 1;
            } else if c[i] == '\'' {
                let close = if c.get(i + 1) == Some(&'\\') {
                    // The escaped char may itself be a quote, as in '\''.
                    c[(i + 3).min(c.len())..]
                        .iter()
                        .position(|&x| x == '\'')
                        .map(|p| i + 3 + p)
                } else if c.get(i + 2) == Some(&'\'') {
                    Some(i + 2)
                } else {
                    None // a lifetime
                };
                match close {
                    Some(end) => {
                        blank(&mut skel, i + 1, end);
                        i = end + 1;
                    }
                    None => i += 1,
                }
            } else {
                i += 1;
            }
        }
        (text, skel)
    }

    /// Source text with comments and `#[cfg(test)]` items blanked: tests may
    /// build and inspect rows in the old shape to prove compatibility.
    fn production_code(src: &str) -> String {
        let (mut text, skel) = lex(src);
        let marker: Vec<char> = "#[cfg(test)]".chars().collect();
        let mut i = 0;
        while i + marker.len() <= skel.len() {
            if skel[i..i + marker.len()] != marker[..] {
                i += 1;
                continue;
            }
            let mut j = i + marker.len();
            let mut depth = 0usize;
            while j < skel.len() {
                match skel[j] {
                    ';' if depth == 0 => break,
                    '{' => depth += 1,
                    '}' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            let end = (j + 1).min(text.len());
            for ch in &mut text[i..end] {
                if *ch != '\n' {
                    *ch = ' ';
                }
            }
            i = end;
        }
        text.into_iter().collect()
    }

    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && !path.ends_with("tests") {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// Map accesses with one of the four keys on maps that are not task rows,
    /// by file, as `receiver.method("key")` with whitespace removed.
    const NOT_TASK_ROWS: &[(&str, &str, &str)] = &[
        (
            "src/server.rs",
            r#"arguments.get("session_id")"#,
            "tool arguments",
        ),
        (
            "src/server.rs",
            r#"arguments.get("worktree")"#,
            "tool arguments",
        ),
        (
            "src/server.rs",
            r#"a.get("worktree")"#,
            "tool arguments (args_ref), the caller root",
        ),
        (
            "src/server.rs",
            r#"a.get("session_id")"#,
            "tool arguments (receipt_session), the caller's own session",
        ),
        (
            "src/task/session_events.rs",
            r#"query.get("session_id")"#,
            "a queries[] row of the session ledger (session_queries.json)",
        ),
        (
            "src/synaptic_mesh/attention.rs",
            r#"arguments.get("session_id")"#,
            "tool arguments of a recorded MCP call",
        ),
        (
            "src/context/golden_rules.rs",
            r#"object.get("session_id")"#,
            "tool arguments: the golden_rules trigger refuses a non-string session_id (arg_str would read it as absent)",
        ),
        (
            "src/task/mod.rs",
            r#"args.get("assignee")"#,
            "tool arguments (task_list's assignee filter), not a task row",
        ),
        (
            "src/task/mod.rs",
            r#"value.get("session_id")"#,
            "session file (active_session.json)",
        ),
        (
            "src/task/mod.rs",
            r#"active.get("session_id")"#,
            "session file (active_session.json)",
        ),
        (
            "src/task/mod.rs",
            r#"active.insert("session_id")"#,
            "session file (active_session.json)",
        ),
        (
            "src/task/mod.rs",
            r#"active.remove("session_id")"#,
            "session file (active_session.json)",
        ),
        (
            "src/task/session_events.rs",
            r#"obj.get("session_id")"#,
            "active_session.json read (session_evidenced_in_root), not a task-row compatibility field",
        ),
        (
            "src/task/mod.rs",
            r#"claim_scan.insert("assignee")"#,
            "secret scan of task_claim's arguments",
        ),
        (
            "src/task/mod.rs",
            r#"claim_scan.insert("session_id")"#,
            "secret scan of task_claim's arguments",
        ),
        (
            "src/task/mod.rs",
            r#"payload.insert("assignee")"#,
            "secret scan of task_update's arguments",
        ),
        (
            "src/task/mod.rs",
            r#"payload.insert("session_id")"#,
            "secret scan of task_update's arguments",
        ),
        (
            "src/task/mod.rs",
            r#"payload.insert("branch")"#,
            "secret scan of task_update's arguments and of the resolved scope",
        ),
        (
            "src/task/mod.rs",
            r#"payload.insert("worktree")"#,
            "secret scan of task_update's arguments and of the resolved scope",
        ),
    ];

    /// `"key": "value"` literals with one of the four keys that are not
    /// task-row writes, by file, whitespace removed.
    const NOT_ROW_WRITES: &[(&str, &str, &str)] = &[
        (
            "src/task/gate.rs",
            r#""assignee":"agent-self""#,
            "gate self-test fixture: a row in main's shape the gate must still judge",
        ),
        (
            "src/task/mod.rs",
            r#""assignee":"this-session""#,
            "task_claim arguments in the setup instructions",
        ),
        (
            "src/task/mod.rs",
            r#""session_id":"this-session""#,
            "task_claim arguments in the setup instructions",
        ),
    ];

    /// Functions whose `(receiver, "key")` call reads a tool call's
    /// arguments, not a task row.
    const ARGUMENT_READERS: &[&str] = &["arg_str", "required_str"];

    /// The holder helpers. A function or closure of that name outside
    /// claim.rs is a second copy of who holds a task (as #598's resolver and
    /// the guard once had).
    const HOLDER_HELPERS: &str = "holder_of|holder_session|held_by|row_session|row_holder";

    /// Every task-row access to the compatibility fields in `code`, the
    /// production code of the file at `rel`, as `rel:line: access`.
    fn field_sites(rel: &str, code: &str) -> Vec<String> {
        const KEYS: &str = "assignee|session_id|branch|worktree";
        // A map access with a literal key (`t.get("session_id")`, also split
        // over lines), the task accessor, the summary's field reader, and
        // index or pointer access.
        let method = regex::Regex::new(&format!(
            r#"(\w+|\))\s*\.\s*(get|get_mut|remove|insert|contains_key|entry)\(\s*"({KEYS})""#
        ))
        .unwrap();
        let helper = regex::Regex::new(&format!(
            r#"\b(task_field|field)\(\s*"({KEYS})"|\[\s*"({KEYS})"\s*\]|\bpointer(_mut)?\(\s*"/task/({KEYS})""#
        ))
        .unwrap();
        // Any per-row helper that takes the key as its second argument
        // (`task_meta_str(r, "session_id")`), unless it reads arguments.
        let keyed =
            regex::Regex::new(&format!(r#"\b(\w+)\(\s*[^,()]+,\s*"({KEYS})"\s*[,)]"#)).unwrap();
        let copy = regex::Regex::new(&format!(
            r#"\bfn\s+({HOLDER_HELPERS})\b|\blet\s+({HOLDER_HELPERS})\s*=\s*(move\s*)?\|"#
        ))
        .unwrap();
        // A row written as a literal: `"session_id": "..."`.
        let literal = regex::Regex::new(&format!(r#""({KEYS})"\s*:\s*"[^"]*""#)).unwrap();
        let line_of = |at: usize| code[..at].matches('\n').count() + 1;
        let compact = |m: regex::Match<'_>| m.as_str().split_whitespace().collect::<String>();
        let mut sites = Vec::new();
        for m in method.find_iter(code) {
            let access = format!("{})", compact(m));
            if NOT_TASK_ROWS
                .iter()
                .any(|(file, allowed, _)| *file == rel && *allowed == access)
            {
                continue;
            }
            sites.push(format!("{rel}:{}: {access}", line_of(m.start())));
        }
        for m in helper.find_iter(code).chain(copy.find_iter(code)) {
            sites.push(format!("{rel}:{}: {}", line_of(m.start()), compact(m)));
        }
        for c in keyed.captures_iter(code) {
            if ARGUMENT_READERS.contains(&&c[1]) {
                continue;
            }
            let m = c.get(0).unwrap();
            sites.push(format!("{rel}:{}: {}", line_of(m.start()), compact(m)));
        }
        for m in literal.find_iter(code) {
            let access = compact(m);
            if NOT_ROW_WRITES
                .iter()
                .any(|(file, allowed, _)| *file == rel && *allowed == access)
            {
                continue;
            }
            sites.push(format!("{rel}:{}: {access}", line_of(m.start())));
        }
        sites
    }

    #[test]
    fn the_compatibility_fields_are_touched_only_in_claim_rs() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        rust_files(&root.join("src"), &mut files);
        let mut sites = Vec::new();
        for path in files {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel == "src/task/claim.rs" {
                continue;
            }
            let code = production_code(&std::fs::read_to_string(&path).unwrap());
            sites.extend(field_sites(&rel, &code));
        }
        assert!(
            sites.is_empty(),
            "task-row access to the compatibility fields, or a copy of a holder \
             helper, outside claim.rs; use holder_session/held_by/read_claim/\
             legacy_view/write_claim:\n{}",
            sites.join("\n")
        );
    }

    /// The scan finds #598's old shapes of a holder read and leaves argument
    /// reads alone.
    #[test]
    fn the_field_scan_finds_holder_reads_and_helper_copies() {
        let found = |code: &str| field_sites("src/x.rs", code);
        for code in [
            r#"t.get("session_id")"#,
            r#"task_meta_str(r, "session_id")"#,
            r#"task_meta(r, "assignee")"#,
            r#"fn holder_session(row: &SearchResult) -> Option<&str> { None }"#,
            r#"fn held_by(row: &SearchResult, caller: &Caller<'_>) -> bool { false }"#,
            r#"let held_by = |m: &SearchResult, s: &str| false;"#,
        ] {
            assert_eq!(found(code).len(), 1, "{code}");
        }
        for code in [
            r#"arg_str(&args, "session_id")"#,
            r#"required_str(&args, "session_id")"#,
            r#"task_meta_str(r, "updated_at")"#,
            r#"claim::held_by(r, caller.session_id)"#,
        ] {
            assert!(found(code).is_empty(), "{code}");
        }
    }

    /// Every allowance names a real access in its file, and no access is
    /// allowed twice: an entry that matches nothing (or a duplicate) widens
    /// the scan's exemption list silently.
    #[test]
    fn every_not_task_rows_allowance_matches_one_real_access() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut seen = std::collections::HashSet::new();
        for (rel, allowed, why) in NOT_TASK_ROWS {
            assert!(
                seen.insert((*rel, *allowed)),
                "duplicate allowance for {rel} {allowed} ({why})"
            );
            let code = production_code(&std::fs::read_to_string(root.join(rel)).unwrap());
            let compact = code.split_whitespace().collect::<String>();
            // The scan's access appends the closing paren; the source may go
            // on with an argument list (insert("session_id".to_string(), ...)).
            let needle = allowed.strip_suffix(')').unwrap_or(allowed);
            assert!(
                compact.contains(needle),
                "allowance matches no access in {rel}: {allowed} ({why})"
            );
        }
    }

    #[test]
    fn the_source_scan_skips_tests_comments_and_strings() {
        let src = "fn a(t: &V) { t.get(\"x\"); } // t.get(\"session_id\")\n\
                   #[cfg(test)]\nmod tests { fn b() { let c = '{'; t.get(\"session_id\"); } }\n\
                   /* t.get(\"session_id\") */ fn c<'a>() { let s = \"}\"; t.get(\"session_id\"); }\n\
                   #[cfg(test)]\nfn d() { let q = ('\\'','{'); t[\"worktree\"]; }\n\
                   fn e() { t[\"branch\"]; }";
        let code = production_code(src);
        assert_eq!(code.matches("session_id").count(), 1);
        assert!(code.contains("t.get(\"session_id\"); }"));
        // The escaped quote does not hide the `{` after it, so the test item
        // ends where it should.
        assert!(!code.contains("worktree"));
        assert!(code.contains("t[\"branch\"]"));
    }

    /// The agent fragment of a claim: `Holder.agent_id`, the subagent id
    /// that makes a subagent's claim its own. Every production site that
    /// stores, copies, compares or exposes it, as `file`, compact access,
    /// how many times, and why it is there. The census test asserts the scan
    /// finds exactly this multiset: a new site must be added here with a
    /// reason, and a removed one must leave.
    const AGENT_FRAGMENT_SITES: &[(&str, &str, usize, &str)] = &[
        // The fragment's definition and the only caller write.
        (
            "src/task/claim.rs",
            "agent_id:",
            6,
            "Holder field; of_caller's parameter and write (blank filtered); the holders built with no agent: a synthesized taken-over end, the legacy fallback, and a backfilled holder",
        ),
        (
            "src/task/claim.rs",
            "\"agent_id\"",
            1,
            "redacted_holder_view exposes the agent and never the session id",
        ),
        (
            "src/task/claim.rs",
            "h.agent_id",
            1,
            "redacted_holder_view exposes the agent and never the session id",
        ),
        (
            "src/task/claim.rs",
            "c.holder.agent_id",
            1,
            "the holder-only refusal names the agent the task is held by",
        ),
        // The claim paths that record the caller's agent.
        (
            "src/task/mod.rs",
            "\"agent_id\"",
            9,
            "three tool schemas declare it and six paths read it (claim, update's claim, update's takeover, and the caller-context actor of claim, update and completion)",
        ),
        (
            "src/task/receipt_renewal.rs",
            "agent_id:",
            1,
            "a resolver Caller with no agent: the row is attributed by session alone",
        ),
        (
            "src/task/mod.rs",
            "c.holder.agent_id",
            1,
            "repeat-claim tracking compares the existing holder's agent with the caller's",
        ),
        (
            "src/task/mod.rs",
            "held.holder.agent_id",
            1,
            "repeat-claim tracking ignores a subagent's call on the session's claim",
        ),
        (
            "src/task/mod.rs",
            "holder.agent_id",
            2,
            "repeat-claim tracking compares the caller's agent on the idempotent and open-task claim paths",
        ),
        // Handover carries the fragment to the new session's holder.
        (
            "src/task/session_events.rs",
            "c.holder.agent_id",
            3,
            "handover sorts the session's own claim first, copies the agent to the new holder, and worked_on prefers the session's own claim",
        ),
        (
            "src/task/session_events.rs",
            "agent_id:",
            2,
            "the handover's new Holder carries it; the session-file refresh resolves as the session, not an agent",
        ),
        // The resolver reads it to prefer a subagent's own claim.
        (
            "src/task/resolve.rs",
            "agent_id:",
            1,
            "Caller carries the fragment into the resolver",
        ),
        (
            "src/task/resolve.rs",
            "caller.agent_id",
            1,
            "same_agent compares the claim's agent with the caller's",
        ),
        (
            "src/task/resolve.rs",
            "c.holder.agent_id",
            2,
            "same_agent compares; sessions_own prefers a claim held by the session itself",
        ),
        // The delivery scope keys a subagent's context by it.
        (
            "src/context/delivered.rs",
            "agent_id:",
            4,
            "SessionScope field, constructor parameter and init; has_ended names a subagent's session scope",
        ),
        (
            "src/context/delivered.rs",
            "scope.agent_id",
            1,
            "a subagent's scope has also ended when its session's scope has",
        ),
        (
            "src/context/delivered.rs",
            "\"agent_id\"",
            2,
            "file_touch validates and reads the scope's agent argument",
        ),
        (
            "src/context/delivered.rs",
            "s.agent_id",
            1,
            "a lifecycle report reaches its principal's subagent scopes",
        ),
        (
            "src/context/golden_rules.rs",
            "\"agent_id\"",
            1,
            "the golden_rules trigger refuses a blank or non-string agent argument before open_reply reads it",
        ),
        (
            "src/server.rs",
            "\"agent_id\"",
            10,
            "seven tool schema properties, text_arg into the delivery scope, and two task paths reading the argument",
        ),
        (
            "src/server.rs",
            "agent_id:",
            3,
            "the claim and update paths build the holder from the argument; one resolver caller carries no agent",
        ),
    ];

    /// Accesses to the agent fragment in `code`: a field read or chain
    /// (`c.holder.agent_id`), a declaration or struct-literal initializer
    /// (`agent_id: ...`), or a quoted key (`"agent_id"`). Whitespace is
    /// collapsed first so a chain split over lines reads as one access, and
    /// identifiers are never glued together. Prose that merely mentions
    /// `agent_id` in a string does not match.
    fn agent_fragment_sites(code: &str) -> Vec<String> {
        let spaced = code.split_whitespace().collect::<Vec<_>>().join(" ");
        let pattern = regex::Regex::new(
            r#"[A-Za-z0-9_]+(?:\s*\.\s*[A-Za-z0-9_]+)*\s*\.\s*agent_id\b|\bagent_id\s*:|\"agent_id\""#,
        )
        .unwrap();
        pattern
            .find_iter(&spaced)
            .map(|m| m.as_str().split_whitespace().collect::<String>())
            .collect()
    }

    /// F0118 (#746): the census above is the complete table of agent-fragment
    /// sites. A site the scan finds but the table does not name fails here,
    /// so the fragment cannot spread to a new file or access unnoticed.
    #[test]
    fn the_agent_fragment_is_touched_only_at_the_censused_sites() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        rust_files(&root.join("src"), &mut files);
        let mut found: std::collections::BTreeMap<String, usize> = Default::default();
        for path in files {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let code = production_code(&std::fs::read_to_string(&path).unwrap());
            for access in agent_fragment_sites(&code) {
                *found.entry(format!("{rel}: {access}")).or_default() += 1;
            }
        }
        let mut expected: std::collections::BTreeMap<String, usize> = Default::default();
        for (rel, access, count, why) in AGENT_FRAGMENT_SITES {
            let previous = expected.insert(format!("{rel}: {access}"), *count);
            assert!(
                previous.is_none(),
                "duplicate census entry for {rel} {access} ({why}); raise its count"
            );
            assert!(*count > 0, "{rel} {access} ({why}) censuses nothing");
        }
        assert_eq!(
            found, expected,
            "agent-fragment sites changed; add or remove census entries \
             (AGENT_FRAGMENT_SITES) with a reason"
        );
    }

    /// The agent-fragment scan finds accesses and leaves prose alone.
    #[test]
    fn the_agent_fragment_scan_finds_accesses_not_prose() {
        for code in [
            r#"let a = c.holder.agent_id.clone();"#,
            r#"json!({ "agent_id": h.agent_id })"#,
            r#"agent_id: None"#,
            r#"arg_str(&args, "agent_id")"#,
        ] {
            assert!(!agent_fragment_sites(code).is_empty(), "{code}");
        }
        for code in [
            r#""a subagent (agent_id) always gets everything""#,
            r#""agent_id must be a string""#,
            r#"holder_session(row)"#,
        ] {
            assert!(agent_fragment_sites(code).is_empty(), "{code}");
        }
    }

    /// F0087 (#746): every refusal code is produced by production code, and
    /// every tag it can produce parses back. A code with no producer is dead
    /// vocabulary a test could keep asserting forever.
    #[test]
    fn every_refusal_code_is_produced_in_production_code() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let src: String = ["src/task/claim.rs", "src/task/mod.rs"]
            .iter()
            .map(|rel| production_code(&std::fs::read_to_string(root.join(rel)).unwrap()))
            .collect();
        for code in RefusalCode::ALL {
            let site = format!("RefusalCode::{code:?}.tag()");
            assert!(src.contains(&site), "no refusal produces {site}");
            assert_eq!(
                refusal_code(&format!("ERROR: something went wrong{}", code.tag())),
                Some(code)
            );
        }
        assert_eq!(refusal_code("ERROR: no code here"), None);
        // The last token wins, so a quoted refusal cannot mask the real code.
        assert_eq!(
            refusal_code(&format!(
                "ERROR: [code: b] was earlier{}",
                RefusalCode::HolderLive.tag()
            )),
            Some(RefusalCode::HolderLive)
        );
    }

    /// F0282 (#746) edge 1: a `claim` value that does not deserialize
    /// downgrades to the fields once, is reported as corrupt, and never
    /// panics -- with or without fields to fall back on.
    #[test]
    fn a_corrupt_claim_downgrades_to_the_fields_and_is_reported() {
        let row = json!({"claim": {"holder": 7}, "assignee": "me",
                         "session_id": "S1", "updated_at": ts(5)});
        assert!(corrupt_claim_object(&row));
        let c = read_claim(&row).expect("the fields keep main's behavior");
        assert!(c.legacy && c.corrupt_downgraded, "{c:?}");
        assert_eq!(c.holder.session_id, "S1");
        assert_eq!(view_of(Some(&row), NOW)["corrupt_downgraded"], true);

        let bare = json!({"claim": {"holder": 7}});
        assert!(read_claim(&bare).is_none());
        assert_eq!(view_of(Some(&bare), NOW)["corrupt_downgraded"], true);
    }

    /// F0282 (#746) edge 2: the release read_claim synthesizes is guarded.
    /// A claim whose `seen_at` predates its `claimed_at` would get a release
    /// stamped before the claim started; end_claim suppresses it, so the
    /// claim comes back untouched instead of carrying a previous-cycle end.
    #[test]
    fn a_synthesized_release_before_the_claim_started_is_suppressed() {
        let mut task = Map::new();
        let mut c = claim(10);
        c.claimed_at = Some(ts(0));
        c.seen_at = Some(ts(20));
        write_claim(&mut task, &c, None);
        task.remove("session_id"); // the fields say released
        let read = read_claim(&Value::Object(task)).expect("the object is readable");
        assert!(read.ended.is_none(), "{read:?}");
        assert!(read.history.is_empty(), "{read:?}");
        assert_eq!(read.seen_at, Some(ts(20)));
    }

    #[test]
    fn clear_holder_ends_the_claim_and_keeps_the_scope_unless_asked() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        clear_holder(&mut task, EndReason::Released, &ts(0), None, false);
        assert!(task.get("assignee").is_none());
        assert!(task.get("session_id").is_none());
        assert_eq!(task["branch"], "b");
        assert_eq!(task["worktree"], "/w");
        assert_eq!(task["claim"]["ended"]["reason"], "released");
        // A repeat end records the current cycle's reason (#672 F16).
        clear_holder(&mut task, EndReason::Stale, &ts(0), None, true);
        assert_eq!(task["claim"]["ended"]["reason"], "stale");
        assert!(task.get("branch").is_none());
        assert!(task.get("worktree").is_none());

        let mut legacy = json!({"assignee": "me", "session_id": "S", "branch": "b"})
            .as_object()
            .unwrap()
            .clone();
        clear_holder(&mut legacy, EndReason::Released, &ts(0), None, false);
        assert!(legacy.get("assignee").is_none());
        assert!(legacy.get("session_id").is_none());
        assert_eq!(legacy["branch"], "b");
        // A row whose fields were its only record gets the end recorded as a
        // claim object: the holder and its end stay readable, not dropped.
        assert_eq!(legacy["claim"]["holder"]["session_id"], "S");
        assert_eq!(legacy["claim"]["ended"]["reason"], "released");
    }

    #[test]
    fn same_cycle_completed_end_is_terminal() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(100), Some("me")); // claimed_at = ts(100)
        end_held(&mut task, EndReason::Completed, &ts(50)); // same-cycle completion
        assert_eq!(task["claim"]["ended"]["reason"], "completed");
        // A later non-completed end in the same cycle must not clobber Completed (F16).
        end_held(&mut task, EndReason::Released, &ts(0));
        assert_eq!(task["claim"]["ended"]["reason"], "completed");
    }

    #[test]
    fn previous_cycle_stale_end_does_not_block_current_cycle_end() {
        let mut c = claim(10); // claimed_at = ts(10), this cycle
                               // Stale end record from a previous cycle (ended before this claim started).
        c.ended = Some(Ended {
            reason: EndReason::SessionEnded,
            at: ts(100), // older than claimed_at
            by: None,
            by_principal: None,
            note: None,
        });
        // Current cycle end must be recorded; stale previous-cycle end must not block it (F16).
        let _ = end_claim(&mut c, EndReason::Released, &ts(0), None, None);
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::Released);
    }

    #[test]
    fn previous_cycle_completed_stale_end_does_not_block_current_cycle_end() {
        let mut c = claim(10); // claimed_at = ts(10), this cycle
                               // Stale Completed end from a previous cycle.
        c.ended = Some(Ended {
            reason: EndReason::Completed,
            at: ts(100), // older than claimed_at
            by: None,
            by_principal: None,
            note: None,
        });
        // Current cycle end must still be recordable.
        let _ = end_claim(&mut c, EndReason::Released, &ts(0), None, None);
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::Released);
    }

    #[test]
    fn incoming_previous_cycle_end_does_not_supersede_current_cycle_end() {
        let mut c = claim(100); // claimed_at = ts(100), current cycle started long ago
        c.ended = Some(Ended {
            reason: EndReason::SessionEnded,
            at: ts(10), // current-cycle end (after claimed_at)
            by: None,
            by_principal: None,
            note: None,
        });
        // An incoming end stamped before this cycle started is stale and must not overwrite.
        let _ = end_claim(&mut c, EndReason::Released, &ts(200), None, None);
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::SessionEnded);
    }
    #[test]
    fn earlier_end_does_not_overwrite_a_later_stored_end() {
        let mut c = claim(100); // claimed_at = ts(100)
        assert_eq!(
            end_claim(
                &mut c,
                EndReason::Released,
                &ts(10), // released 10s ago; the incoming end is older
                Some(holder("A")),
                Some("first".into()),
            ),
            EndOutcome::Recorded
        );
        let stored = c.ended.clone();
        let outcome = end_claim(
            &mut c,
            EndReason::Stale,
            &ts(50),
            Some(holder("B")),
            Some("late call".into()),
        );
        assert_eq!(outcome, EndOutcome::Suppressed);
        assert_eq!(c.ended, stored);
        let ended = c.ended.as_ref().unwrap();
        assert_eq!(ended.reason, EndReason::Released);
        assert_eq!(ended.by.as_ref().unwrap().session_id, "A");
    }

    #[test]
    fn later_end_still_replaces_an_earlier_stored_end() {
        let mut c = claim(100); // claimed_at = ts(100)
        assert_eq!(
            end_claim(
                &mut c,
                EndReason::Released,
                &ts(50),
                Some(holder("A")),
                None,
            ),
            EndOutcome::Recorded
        );
        let outcome = end_claim(&mut c, EndReason::Stale, &ts(10), Some(holder("B")), None);
        assert_eq!(outcome, EndOutcome::Recorded);
        let ended = c.ended.as_ref().unwrap();
        assert_eq!(ended.reason, EndReason::Stale);
        assert_eq!(ended.at, ts(10));
        assert_eq!(ended.by.as_ref().unwrap().session_id, "B");
    }

    fn with_stored_end(reason: EndReason, at: String) -> Claim {
        let mut c = claim(10);
        c.ended = Some(Ended {
            reason,
            at,
            by: None,
            by_principal: None,
            note: None,
        });
        c
    }

    #[test]
    fn end_fails_closed_when_claimed_at_is_missing() {
        let mut c = with_stored_end(EndReason::SessionEnded, ts(10));
        c.claimed_at = None;
        assert_eq!(
            end_claim(&mut c, EndReason::Released, &ts(0), None, None),
            EndOutcome::Suppressed
        );
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::SessionEnded);
    }

    #[test]
    fn end_fails_closed_when_claimed_at_is_unparseable() {
        let mut c = with_stored_end(EndReason::SessionEnded, ts(10));
        c.claimed_at = Some("not-a-timestamp".into());
        assert_eq!(
            end_claim(&mut c, EndReason::Released, &ts(0), None, None),
            EndOutcome::Suppressed
        );
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::SessionEnded);
    }

    #[test]
    fn end_fails_closed_when_incoming_stamp_is_unparseable() {
        let mut c = with_stored_end(EndReason::SessionEnded, ts(10));
        assert_eq!(
            end_claim(&mut c, EndReason::Released, "not-a-timestamp", None, None),
            EndOutcome::Suppressed
        );
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::SessionEnded);
    }

    #[test]
    fn end_fails_closed_when_stored_end_stamp_is_unparseable() {
        let mut c = with_stored_end(EndReason::SessionEnded, "not-a-timestamp".into());
        assert_eq!(
            end_claim(&mut c, EndReason::Released, &ts(0), None, None),
            EndOutcome::Suppressed
        );
        assert_eq!(c.ended.as_ref().unwrap().at, "not-a-timestamp");
    }

    #[test]
    fn end_compares_full_instants_not_whole_seconds() {
        // Same whole second: stored Completed at B.100 predates the claim at
        // B.900, so it is a previous-cycle end and must not block the new end.
        // A seconds-only comparison would see them as equal and suppress.
        let base = chrono::DateTime::from_timestamp(NOW - 10, 0).unwrap();
        let at_millis = |ms: i64| (base + chrono::Duration::milliseconds(ms)).to_rfc3339();
        let mut c = claim(10);
        c.claimed_at = Some(at_millis(900));
        c.ended = Some(Ended {
            reason: EndReason::Completed,
            at: at_millis(100),
            by: None,
            by_principal: None,
            note: None,
        });
        let incoming = at_millis(950);
        assert_eq!(
            end_claim(&mut c, EndReason::Released, &incoming, None, None),
            EndOutcome::Recorded
        );
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::Released);
    }

    #[test]
    fn end_exactly_at_claimed_at_is_same_cycle() {
        let stamp = ts(10);
        let mut c = claim(10);
        c.claimed_at = Some(stamp.clone());
        c.ended = Some(Ended {
            reason: EndReason::Completed,
            at: stamp.clone(),
            by: None,
            by_principal: None,
            note: None,
        });
        // Equal instants are the current cycle: Completed stays terminal. The
        // incoming stamp is after claimed_at, so a `<=` previous-cycle rule
        // would overwrite and fail this assertion.
        assert_eq!(
            end_claim(&mut c, EndReason::Released, &ts(9), None, None),
            EndOutcome::Suppressed
        );
        assert_eq!(c.ended.as_ref().unwrap().reason, EndReason::Completed);
    }

    #[test]
    fn suppressed_end_leaves_state_unchanged_and_is_distinguishable() {
        let mut c = with_stored_end(EndReason::Completed, ts(5));
        let before = c.clone();
        let outcome = end_claim(&mut c, EndReason::Released, &ts(0), Some(holder("B")), None);
        assert_eq!(outcome, EndOutcome::Suppressed);
        assert_eq!(c, before);
    }

    #[test]
    fn ended_since_tie_prefers_completion_then_the_later_history_entry() {
        let read = |moves: &[(&str, &str, &str)]| {
            let mut task = Map::new();
            write_claim(&mut task, &claim(10), Some("me"));
            task.insert(
                "history".into(),
                json!(moves
                    .iter()
                    .map(|(from, to, at)| json!({"from": from, "to": to, "at": at}))
                    .collect::<Vec<_>>()),
            );
            read_claim(&Value::Object(task))
                .unwrap()
                .ended
                .map(|e| (e.reason, e.at))
        };
        let stamp = ts(5);
        // Release first, completion second: the completion wins the tie even
        // though the release is earlier in history order.
        assert_eq!(
            read(&[
                ("in_progress", "open", &stamp),
                ("in_progress", "done", &stamp)
            ]),
            Some((EndReason::Completed, stamp.clone()))
        );
        // Completion first, release second: the completion still wins.
        assert_eq!(
            read(&[
                ("in_progress", "done", &stamp),
                ("in_progress", "open", &stamp)
            ]),
            Some((EndReason::Completed, stamp.clone()))
        );
        // Same reason twice at the same instant: the later history entry is
        // the kept one (the two spellings make the choice visible).
        let z_form = chrono::DateTime::from_timestamp(NOW - 5, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        assert_ne!(z_form, stamp, "the two spellings must differ");
        assert_eq!(
            read(&[
                ("in_progress", "open", &stamp),
                ("in_progress", "open", &z_form)
            ]),
            Some((EndReason::Released, z_form))
        );
    }

    #[test]
    fn no_stored_end_never_records_an_unparseable_stamp() {
        let mut c = claim(10);
        assert_eq!(
            end_claim(&mut c, EndReason::Released, "", None, None),
            EndOutcome::Suppressed
        );
        assert!(c.ended.is_none(), "empty stamp must not be stored");
        assert_eq!(
            end_claim(&mut c, EndReason::Released, "not-a-timestamp", None, None),
            EndOutcome::Suppressed
        );
        assert!(c.ended.is_none(), "garbage stamp must not be stored");
        // A later legitimate end is not locked out.
        assert_eq!(
            end_claim(&mut c, EndReason::Completed, &ts(0), None, None),
            EndOutcome::Recorded
        );
        assert_eq!(c.ended.unwrap().reason, EndReason::Completed);
    }

    #[test]
    fn no_stored_end_and_no_claimed_at_records_a_parseable_stamp() {
        // Legacy allowance: without an anchor, a readable stamp still records.
        let mut c = claim(10);
        c.claimed_at = None;
        assert_eq!(
            end_claim(&mut c, EndReason::Released, &ts(0), None, None),
            EndOutcome::Recorded
        );
    }

    #[test]
    fn read_claim_fabricates_no_end_without_a_readable_clock() {
        for seen in [None, Some("not a time".to_string())] {
            let mut c = claim(10);
            c.seen_at = seen;
            let mut task = Map::new();
            write_claim(&mut task, &c, None);
            // No holder in the fields: the object looks released.
            task.remove("session_id");
            let read = read_claim(&Value::Object(task)).unwrap();
            assert!(
                read.ended.is_none(),
                "no readable seen_at must not become Ended{{at: \"\"}}: {:?}",
                read.ended
            );
        }
    }

    #[test]
    fn read_claim_archives_no_end_without_a_readable_clock() {
        let mut c = claim(10);
        c.seen_at = None;
        c.claimed_at = None;
        let mut task = Map::new();
        write_claim(&mut task, &c, Some("me"));
        // Another holder claimed through the fields, replacing A.
        task.insert("session_id".into(), json!("B"));
        let read = read_claim(&Value::Object(task)).unwrap();
        assert_eq!(read.holder, holder("B"));
        assert!(read.history.is_empty(), "{:?}", read.history);
    }

    #[test]
    fn end_object_keeps_the_reconciled_release_when_the_explicit_end_is_suppressed() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), None);
        task.remove("session_id");
        // read_claim dates a release from seen_at; the unparseable explicit
        // end is suppressed and must not replace it with an empty stamp.
        end_held(&mut task, EndReason::Completed, "");
        let stored = read_claim(&Value::Object(task)).unwrap().ended.unwrap();
        assert_eq!(stored.reason, EndReason::Released);
        assert_eq!(stored.at, ts(10));
    }

    #[test]
    fn view_of_fails_closed_when_top_level_status_is_not_a_string() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        // Non-string top-level status must not fall back to a live nested one.
        task.insert("status".into(), json!(42));
        task.insert("task".into(), json!({"status": "in_progress"}));
        let v = view_of(Some(&Value::Object(task)), NOW);
        assert_eq!(
            v["live"], false,
            "non-string top-level must fail closed: {v}"
        );
    }

    #[test]
    fn view_of_fails_closed_when_top_level_status_is_a_bogus_string() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        // A present but unparseable top-level status must not fall back.
        task.insert("status".into(), json!("not-a-status"));
        task.insert("task".into(), json!({"status": "in_progress"}));
        let v = view_of(Some(&Value::Object(task)), NOW);
        assert_eq!(v["live"], false, "bogus top-level must fail closed: {v}");
    }

    #[test]
    fn view_of_falls_back_to_nested_only_when_top_level_is_absent() {
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        task.insert("task".into(), json!({"status": "in_progress"}));
        let v = view_of(Some(&Value::Object(task)), NOW);
        assert_eq!(
            v["live"], true,
            "nested arm used when top-level absent: {v}"
        );
    }

    #[test]
    fn view_of_fails_closed_on_none_or_unparseable_status() {
        // Live claim but missing status -> fail closed (not live).
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        let v = view_of(Some(&Value::Object(task.clone())), NOW);
        assert_eq!(v["live"], false, "missing status must fail closed: {v}");

        // Unparseable status -> fail closed.
        task.insert("status".into(), json!("bogus"));
        let v = view_of(Some(&Value::Object(task.clone())), NOW);
        assert_eq!(v["live"], false, "unparseable status must fail closed: {v}");
    }

    #[test]
    fn view_of_uses_dual_source_status_precedence() {
        // Nested task.status is used when top-level is absent.
        let mut task = Map::new();
        write_claim(&mut task, &claim(10), Some("me"));
        task.insert("task".into(), json!({"status": "in_progress"}));
        let v = view_of(Some(&Value::Object(task.clone())), NOW);
        assert_eq!(v["live"], true, "nested in_progress should be live: {v}");

        // Top-level status wins over nested.
        task.insert("status".into(), json!("done"));
        let v = view_of(Some(&Value::Object(task.clone())), NOW);
        assert_eq!(v["live"], false, "top-level done wins over nested: {v}");

        // A done row still reports how the claim ended: the state read is not
        // skipped, only Live is remapped.
        let mut ended = claim(10);
        ended.ended = Some(Ended {
            reason: EndReason::Released,
            at: ts(0),
            by: None,
            by_principal: None,
            note: None,
        });
        let mut task = Map::new();
        write_claim(&mut task, &ended, Some("me"));
        task.insert("status".into(), json!("done"));
        let v = view_of(Some(&Value::Object(task)), NOW);
        assert_eq!(v["live"], false, "a done row never shows a live claim: {v}");
        assert_eq!(
            v["ended"]["reason"],
            json!("released"),
            "the ended state must survive the done remap: {v}"
        );
    }

    #[test]
    fn claim_view_shows_holder_liveness_and_history() {
        let mut c = claim(10);
        hand_over(&mut c, holder("B"), &ts(0), "n".into());
        let v = claim_view(&c, KernelClaimState::Live);
        assert!(
            v["holder"].get("session_id").is_none(),
            "session_id must not be disclosed: {v}"
        );
        assert_eq!(v["holder"]["agent_id"], Value::Null);
        assert_eq!(v["live"], true);
        assert_eq!(v["history"].as_array().unwrap().len(), 1);
        assert!(v["ended"].is_null());
    }

    #[test]
    fn claim_view_redacts_holder_session_id_but_keeps_lease_fields() {
        let mut c = claim(10);
        c.holder.agent_id = Some("sub-1".into());
        hand_over(&mut c, holder("B"), &ts(0), "n".into());
        // give current holder and ended.by agent_ids so we can assert they survive redaction
        c.holder.agent_id = Some("sub-current".into());
        c.history[0].ended.by.as_mut().unwrap().agent_id = Some("sub-2".into());

        let v = claim_view(&c, KernelClaimState::Live);
        assert_eq!(v["holder"]["agent_id"], "sub-current");
        assert!(
            v["holder"].get("session_id").is_none(),
            "holder session_id must not be disclosed: {v}"
        );
        assert_eq!(v["live"], true);
        assert_eq!(v["claimed_at"].as_str(), c.claimed_at.as_deref());
        assert_eq!(v["seen_at"].as_str(), c.seen_at.as_deref());
        assert!(v["ended"].is_null());
        assert_eq!(v["corrupt_downgraded"], false);

        let history = v["history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["holder"]["agent_id"], "sub-1");
        assert!(
            history[0]["holder"].get("session_id").is_none(),
            "history holder session_id leaked: {v}"
        );
        assert!(
            history[0]["ended"]["by"].get("session_id").is_none(),
            "ended.by session_id leaked: {v}"
        );
        assert_eq!(history[0]["ended"]["by"]["agent_id"], "sub-2");
        assert_eq!(history[0]["ended"]["reason"], "handed_over");
    }

    #[test]
    fn is_legacy_unscoped_checks_absent_claim_and_blank_scope_fields() {
        assert!(!is_legacy_unscoped(None));
        assert!(is_legacy_unscoped(Some(&json!({"session_id": "s1"}))));
        assert!(is_legacy_unscoped(Some(&json!({
            "claim": null,
            "branch": "main",
            "worktree": "   "
        }))));
        assert!(is_legacy_unscoped(Some(&json!({
            "branch": "",
            "worktree": "/wt"
        }))));
        assert!(!is_legacy_unscoped(Some(&json!({
            "branch": "main",
            "worktree": "/wt"
        }))));
        assert!(!is_legacy_unscoped(Some(&json!({
            "claim": { "holder": { "session_id": "s1" } },
            "branch": "",
            "worktree": ""
        }))));
    }
}
