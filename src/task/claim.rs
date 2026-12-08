//! The task claim as a lease object stored at `metadata.task.claim`.
//!
//! The old flat fields (`assignee`, `session_id`, `branch`, `worktree`) stay
//! only as compatibility copies for the push gate and older readers. This
//! module is the single reader and writer of them.

use super::gate::{age_of_timestamp, STALE_AFTER_SECS};
use crate::formal_kernel::{KernelClaimState, KernelHolderRelation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Who holds a claim. A caller is the holder when the session ids match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Holder {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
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

/// How a claim ended; `by` and `note` are set for `TakenOver` and `HandedOver`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub reason: EndReason,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<Holder>,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    pub holder: Holder,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub claimed_at: Option<String>,
    #[serde(default)]
    pub seen_at: Option<String>,
    #[serde(default)]
    pub ended: Option<Ended>,
    #[serde(default)]
    pub history: Vec<PastClaim>,
    /// Read from the old fields; never serialized.
    #[serde(skip)]
    pub legacy: bool,
}

/// Reads the claim object, else a legacy row with a non-empty `session_id`.
/// A `claim` object that does not deserialize is logged and then treated as
/// absent, so a corrupt row keeps main's behavior through the old fields.
pub fn read_claim(task: &Value) -> Option<Claim> {
    if let Some(c) = task.get("claim").filter(|c| !c.is_null()) {
        match serde_json::from_value::<Claim>(c.clone()) {
            Ok(claim) => return Some(claim),
            Err(e) => tracing::warn!("task claim object is unreadable, using legacy fields: {e}"),
        }
    }
    let view = legacy_view(task);
    let sid = view.session_id.filter(|s| !s.is_empty())?;
    Some(Claim {
        holder: Holder {
            session_id: sid.to_string(),
            agent_id: None,
        },
        worktree: view.worktree.map(str::to_string),
        branch: view.branch.map(str::to_string),
        claimed_at: None,
        seen_at: None,
        ended: None,
        history: Vec::new(),
        legacy: true,
    })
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

/// Liveness of the claim. A legacy claim follows the task `updated_at` rule;
/// any other claim follows its own `seen_at`.
pub fn state(claim: &Claim, task_updated_at: Option<i64>, now: i64) -> KernelClaimState {
    if claim.legacy {
        return match task_updated_at {
            Some(u) if now.saturating_sub(u) <= STALE_AFTER_SECS => KernelClaimState::Live,
            _ => KernelClaimState::Stale,
        };
    }
    if let Some(e) = &claim.ended {
        let own = e.reason == EndReason::SessionEnded
            && e.by
                .as_ref()
                .is_none_or(|b| b.session_id == claim.holder.session_id);
        return if own {
            KernelClaimState::EndedByHolderSession
        } else {
            KernelClaimState::EndedOther
        };
    }
    match claim.seen_at.as_deref().and_then(|t| age_of_timestamp(t, now)) {
        Some(a) if a <= STALE_AFTER_SECS => KernelClaimState::Live,
        _ => KernelClaimState::Stale,
    }
}

/// Relation of the caller's session to the holder; the agent id is ignored so
/// a subagent of the holder session counts as the holder.
pub fn relation_of(claim: Option<&Claim>, caller_session: Option<&str>) -> KernelHolderRelation {
    let Some(c) = claim.filter(|c| !c.holder.session_id.is_empty()) else {
        return KernelHolderRelation::Unheld;
    };
    match caller_session {
        Some(s) if !s.is_empty() && s != "unknown" && s == c.holder.session_id => {
            KernelHolderRelation::Caller
        }
        _ => KernelHolderRelation::Other,
    }
}

/// Marks the claim ended; the ended holder stays in `holder` until replaced.
pub fn end_claim(
    claim: &mut Claim,
    reason: EndReason,
    at: &str,
    by: Option<Holder>,
    note: Option<String>,
) {
    claim.ended = Some(Ended {
        reason,
        at: at.into(),
        by,
        note,
    });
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
        note: None,
    });
    archive(claim, ended);
    install(claim, new, at);
}

fn install(claim: &mut Claim, holder: Holder, at: &str) {
    claim.holder = holder;
    claim.claimed_at = Some(at.into());
    claim.seen_at = Some(at.into());
    claim.ended = None;
}

/// Clears `ended` and renews `seen_at`, keeping `claimed_at`.
pub fn revive(claim: &mut Claim, at: &str) {
    claim.ended = None;
    claim.seen_at = Some(at.into());
}

/// `{holder, live, claimed_at, seen_at, ended, history}` for `task_get`.
pub fn claim_view(claim: Option<&Claim>, state: KernelClaimState) -> Value {
    match claim {
        None => json!({"holder": null, "live": false, "history": []}),
        Some(c) => json!({
            "holder": c.holder,
            "live": state == KernelClaimState::Live,
            "claimed_at": c.claimed_at,
            "seen_at": c.seen_at,
            "ended": c.ended,
            "history": c.history,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            seen_at: Some(ts(seen_ago)),
            ended: None,
            history: vec![],
            legacy: false,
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

    #[test]
    fn a_note_by_another_session_does_not_keep_a_claim_live() {
        let c = claim(2 * 3600);
        // task updated 1 minute ago by someone else's note
        assert_eq!(state(&c, Some(NOW - 60), NOW), KernelClaimState::Stale);
        assert_eq!(state(&claim(60), Some(NOW - 7200), NOW), KernelClaimState::Live);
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
        end_claim(&mut c, EndReason::SessionEnded, &ts(5), None, None);
        assert_eq!(state(&c, None, NOW), KernelClaimState::EndedByHolderSession);
        end_claim(&mut c, EndReason::SessionEnded, &ts(5), Some(holder("B")), None);
        assert_eq!(state(&c, None, NOW), KernelClaimState::EndedOther);
        end_claim(&mut c, EndReason::Released, &ts(5), None, None);
        assert_eq!(state(&c, None, NOW), KernelClaimState::EndedOther);
    }

    #[test]
    fn a_subagent_of_the_holder_is_the_holder() {
        let c = claim(10);
        assert_eq!(relation_of(Some(&c), Some("A")), KernelHolderRelation::Caller);
        assert_eq!(relation_of(Some(&c), Some("B")), KernelHolderRelation::Other);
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
        end_claim(&mut c, EndReason::Released, &ts(1), None, None);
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
        end_claim(&mut c, EndReason::SessionEnded, &ts(5), Some(holder("A")), None);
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
        end_claim(&mut c, EndReason::Released, &ts(0), None, None);
        replace_holder(&mut c, holder("C"), &ts(0), EndReason::TakenOver);
        assert_eq!(c.history[1].holder.session_id, "B");
        assert_eq!(c.history[1].ended.reason, EndReason::Released);
        assert_eq!(c.holder.session_id, "C");
    }

    #[test]
    fn revive_clears_ended_and_keeps_claimed_at() {
        let mut c = claim(100);
        let claimed = c.claimed_at.clone();
        end_claim(&mut c, EndReason::Released, &ts(50), None, None);
        revive(&mut c, &ts(0));
        assert!(c.ended.is_none());
        assert_eq!(c.seen_at, Some(ts(0)));
        assert_eq!(c.claimed_at, claimed);
    }

    #[test]
    fn a_malformed_or_absent_seen_at_is_stale() {
        let mut c = claim(10);
        c.seen_at = Some("not a time".into());
        assert_eq!(state(&c, Some(NOW), NOW), KernelClaimState::Stale);
        c.seen_at = None;
        assert_eq!(state(&c, Some(NOW), NOW), KernelClaimState::Stale);
    }

    #[test]
    fn legacy_view_ignores_non_string_fields() {
        let row = json!({"session_id": 5, "branch": null, "assignee": "me"});
        let v = legacy_view(&row);
        assert_eq!(v.session_id, None);
        assert_eq!(v.branch, None);
        assert_eq!(v.assignee, Some("me"));
    }

    #[test]
    fn claim_view_shows_holder_liveness_and_history() {
        let mut c = claim(10);
        hand_over(&mut c, holder("B"), &ts(0), "n".into());
        let v = claim_view(Some(&c), KernelClaimState::Live);
        assert_eq!(v["holder"]["session_id"], "B");
        assert_eq!(v["live"], true);
        assert_eq!(v["history"].as_array().unwrap().len(), 1);
        assert!(v["ended"].is_null());
        let n = claim_view(None, KernelClaimState::Stale);
        assert_eq!(n["live"], false);
    }
}
