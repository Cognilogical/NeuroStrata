//! Aeneas-compliant pure Rust kernel for NeuroStrata formal verification.
//!
//! This module contains zero external dependencies and zero `crate::*` imports.
//! It compiles standalone via `rustc --edition=2021 --crate-type=lib src/formal_kernel.rs`.
//! All types are `Copy` and all functions are `const fn` to enable Charon/Aeneas
//! translation to pure Lean 4 without borrow/heap complexity.

#![allow(dead_code, clippy::items_after_test_module)]

/// Task status in the task state machine.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelTaskStatus {
    Open,
    InProgress,
    Blocked,
    Done,
}

impl KernelTaskStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            KernelTaskStatus::Open => "open",
            KernelTaskStatus::InProgress => "in_progress",
            KernelTaskStatus::Blocked => "blocked",
            KernelTaskStatus::Done => "done",
        }
    }
}

/// Guard required for a task transition edge.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelGuard {
    None,
    RequireReason,
    ExtractionRequired,
}

/// Outcome of a successful task step.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelTaskStepOutcome {
    pub next_status: KernelTaskStatus,
}

/// Error from a task step.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelTaskStepError {
    Illegal,
    MissingReason,
    ExtractionRequired,
}

/// Returns the guard for a task transition edge, or `None` if the edge is illegal.
/// Matches the 8 legal edges from `src/task/machine.rs:67-76`.
pub const fn task_edge_guard(from: KernelTaskStatus, to: KernelTaskStatus) -> Option<KernelGuard> {
    use KernelTaskStatus::*;
    match (from, to) {
        (Open, InProgress) => Some(KernelGuard::None),
        (Open, Blocked) => Some(KernelGuard::RequireReason),
        (Open, Done) => Some(KernelGuard::ExtractionRequired),
        (InProgress, Open) => Some(KernelGuard::None),
        (InProgress, Blocked) => Some(KernelGuard::RequireReason),
        (InProgress, Done) => Some(KernelGuard::ExtractionRequired),
        (Blocked, Open) => Some(KernelGuard::RequireReason),
        (Done, Open) => Some(KernelGuard::RequireReason),
        _ => None,
    }
}

/// Whether the step ends the task's claim: leaving InProgress for Open or
/// Blocked always does, and blocking an Open task does when it still holds one.
pub const fn task_step_ends_claim(
    from: KernelTaskStatus,
    to: KernelTaskStatus,
    holds_claim: bool,
) -> bool {
    use KernelTaskStatus::*;
    match (from, to) {
        (InProgress, Open | Blocked) => true,
        (Open, Blocked) => holds_claim,
        _ => false,
    }
}

/// Executes a task step, returning the outcome or an error.
pub const fn task_step(
    from: KernelTaskStatus,
    to: KernelTaskStatus,
    has_reason: bool,
    extraction_edge_exists: bool,
) -> Result<KernelTaskStepOutcome, KernelTaskStepError> {
    use KernelTaskStepError::*;

    let guard = match task_edge_guard(from, to) {
        Some(g) => g,
        None => return Err(Illegal),
    };

    match guard {
        KernelGuard::None => {}
        KernelGuard::RequireReason if !has_reason => return Err(MissingReason),
        KernelGuard::ExtractionRequired if !extraction_edge_exists => {
            return Err(KernelTaskStepError::ExtractionRequired);
        }
        KernelGuard::RequireReason | KernelGuard::ExtractionRequired => {}
    }

    Ok(KernelTaskStepOutcome { next_status: to })
}

/// Tag string for a task step result: "ok", "err_illegal", "err_missing_reason", "err_extraction_required".
pub const fn task_step_tag(
    from: KernelTaskStatus,
    to: KernelTaskStatus,
    has_reason: bool,
    extraction_edge_exists: bool,
) -> &'static str {
    match task_step(from, to, has_reason, extraction_edge_exists) {
        Ok(_) => "ok",
        Err(KernelTaskStepError::Illegal) => "err_illegal",
        Err(KernelTaskStepError::MissingReason) => "err_missing_reason",
        Err(KernelTaskStepError::ExtractionRequired) => "err_extraction_required",
    }
}

/// Returns true if a row is retired: `valid_to` is Some and <= `now`.
/// `valid_to == now` is retired (inclusive). `None` is never retired.
pub const fn is_retired_at(valid_to: Option<i64>, now: i64) -> bool {
    match valid_to {
        Some(vt) => vt <= now,
        None => false,
    }
}

/// Lifecycle state in the SynapticMesh state machine.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelLifecycleState {
    Active,
    Archived,
    Superseded,
    Tombstoned,
}

impl KernelLifecycleState {
    pub const fn as_str(&self) -> &'static str {
        match self {
            KernelLifecycleState::Active => "active",
            KernelLifecycleState::Archived => "archived",
            KernelLifecycleState::Superseded => "superseded",
            KernelLifecycleState::Tombstoned => "tombstoned",
        }
    }
}

/// Returns true if `from -> to` is an allowed lifecycle transition.
/// Matches the 7 allowed edges from `src/synaptic_mesh/record.rs:159-172`.
pub const fn lifecycle_can_transition(
    from: KernelLifecycleState,
    to: KernelLifecycleState,
) -> bool {
    use KernelLifecycleState::*;
    matches!(
        (from, to),
        (Active, Archived)
            | (Archived, Active)
            | (Active, Superseded)
            | (Archived, Superseded)
            | (Active, Tombstoned)
            | (Archived, Tombstoned)
            | (Superseded, Tombstoned)
    )
}

/// Returns true if the state is terminal (no forward transitions except tombstoning).
/// Only `Tombstoned` is terminal.
pub const fn lifecycle_is_terminal(state: KernelLifecycleState) -> bool {
    matches!(state, KernelLifecycleState::Tombstoned)
}

/// Decision from the epoch gate.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelEpochDecision {
    Apply,
    QuarantineOld,
    RefuseFuture,
}

/// Epoch gate decision: compares candidate_epoch against manifest_epoch.
pub const fn epoch_gate_decision(candidate_epoch: u32, manifest_epoch: u32) -> KernelEpochDecision {
    if candidate_epoch == manifest_epoch {
        KernelEpochDecision::Apply
    } else if candidate_epoch < manifest_epoch {
        KernelEpochDecision::QuarantineOld
    } else {
        KernelEpochDecision::RefuseFuture
    }
}

/// Tag string for epoch gate decision: "apply", "quarantine_old", "refuse_future".
pub const fn epoch_gate_tag(candidate_epoch: u32, manifest_epoch: u32) -> &'static str {
    match epoch_gate_decision(candidate_epoch, manifest_epoch) {
        KernelEpochDecision::Apply => "apply",
        KernelEpochDecision::QuarantineOld => "quarantine_old",
        KernelEpochDecision::RefuseFuture => "refuse_future",
    }
}

/// Merge decision from the SynapticMesh concurrent merge policy.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelMergeDecision {
    Apply,
    ApplyCombinationArchiveEdit,
    Skip,
    RefuseTombstoneWins,
    RefuseStaleRestore,
    RefuseIllegalTransition,
    ConflictTwoReplacements,
    ConflictRestoreArchive,
    ConflictIncompatibleEdits,
    SupersedeWinsPreserveEdit,
}

/// Classifies a merge decision using the pure algebraic rules.
/// Parameters mirror `src/synaptic_mesh/import.rs:classify_merge_parity_tag`:
/// - `local_state`: the current row's lifecycle state
/// - `cand_state`: the candidate record's lifecycle state
/// - `same_superseded_by`: whether both rows reference the same superseded_by target
/// - `content_changed`: whether the content differs between local and candidate
/// - `concurrent`: whether the merge is on a divergent ancestry (full-tree path)
pub const fn classify_merge_decision(
    local_state: KernelLifecycleState,
    cand_state: KernelLifecycleState,
    same_superseded_by: bool,
    content_changed: bool,
    concurrent: bool,
) -> KernelMergeDecision {
    use KernelLifecycleState::*;
    use KernelMergeDecision::*;

    // Terminal (Tombstoned) local state: deletion wins.
    if lifecycle_is_terminal(local_state) {
        return match cand_state {
            Tombstoned => Skip,
            _ => RefuseTombstoneWins,
        };
    }

    // Local is Superseded (retired).
    if matches!(local_state, Superseded) {
        return match cand_state {
            Tombstoned => Apply,
            Superseded => {
                if same_superseded_by {
                    Skip
                } else {
                    ConflictTwoReplacements
                }
            }
            Active | Archived => {
                if content_changed {
                    SupersedeWinsPreserveEdit
                } else {
                    RefuseStaleRestore
                }
            }
        };
    }

    // Incoming tombstone always wins over a live row.
    if matches!(cand_state, Tombstoned) {
        return Apply;
    }

    // Incoming supersession.
    if matches!(cand_state, Superseded) {
        return match local_state {
            Active | Archived => {
                if content_changed {
                    SupersedeWinsPreserveEdit
                } else {
                    Apply
                }
            }
            _ => Apply, // Should not reach here for Superseded local (handled above)
        };
    }

    // Both live (Active/Archived), different states.
    // Since Tombstoned and Superseded were already checked above,
    // the remaining states are Active and Archived only.
    let different = !((matches!(local_state, Active) && matches!(cand_state, Active))
        || (matches!(local_state, Archived) && matches!(cand_state, Archived)));
    if different {
        let any_direction_legal = lifecycle_can_transition(local_state, cand_state)
            || lifecycle_can_transition(cand_state, local_state);

        if content_changed {
            return if any_direction_legal {
                ApplyCombinationArchiveEdit
            } else {
                RefuseIllegalTransition
            };
        }

        // Same content, one side archived and other restored.
        if concurrent {
            return ConflictRestoreArchive;
        }

        return if lifecycle_can_transition(local_state, cand_state) {
            Apply
        } else {
            RefuseIllegalTransition
        };
    }

    // Same live state.
    if content_changed {
        return if concurrent {
            ConflictIncompatibleEdits
        } else {
            Apply
        };
    }

    Skip
}

/// Tag string for a merge decision, matching the Lean parity tags.
pub const fn classify_merge_decision_tag(d: KernelMergeDecision) -> &'static str {
    use KernelMergeDecision::*;
    match d {
        Apply => "apply",
        ApplyCombinationArchiveEdit => "apply_combination_archive_edit",
        Skip => "skip",
        RefuseTombstoneWins => "refuse_tombstone_wins",
        RefuseStaleRestore => "refuse_stale_restore",
        RefuseIllegalTransition => "refuse_illegal_transition",
        ConflictTwoReplacements => "conflict_two_replacements",
        ConflictRestoreArchive => "conflict_restore_archive",
        ConflictIncompatibleEdits => "conflict_incompatible_edits",
        SupersedeWinsPreserveEdit => "supersede_wins_preserve_edit",
    }
}

/// Task claim decision: idempotency, live-holder refusal, stale takeover, revival of the
/// caller's own ended claim, or FSM delegation.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelClaimDecision {
    IdempotentSameSession,
    RefuseLiveHolder,
    TakeoverStaleHolder,
    ClaimFromOpen,
    DelegateToFsm,
    ReviveOwnEnded,
    ExplicitTakeover,
    RefuseTakeoverWithoutReason,
    RefuseTakeoverHolderChanged,
}

/// How the caller relates to the task's current holder. `Caller` means the same
/// session id, whatever the agent id.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelHolderRelation {
    Unheld,
    Caller,
    Other,
}

/// State of the holder's claim: live, ended by the holder's own session, ended
/// some other way, or stale past the staleness window.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelClaimState {
    Live,
    EndedByHolderSession,
    EndedOther,
    Stale,
}

/// Classifies a task-claim attempt into the nine kernel branches. `takeover`
/// asks for another session's live claim; it is honored only with a reason,
/// so the claim history always records who took it and why, and only when it
/// names the session holding the claim now (`names_holder`): a late or
/// retried takeover must not evict a session that took the claim since.
///
/// `names_holder` is an input the kernel trusts: it must be derived from the
/// stored claim (the holder the row records now), never from the caller's
/// requested `holder_session_id`, or a caller could name itself and evict a
/// live holder. `task::claim::names_holder` does that comparison against the
/// stored claim; this kernel does not re-check it.
pub const fn evaluate_claim_decision(
    status: KernelTaskStatus,
    relation: KernelHolderRelation,
    state: KernelClaimState,
    takeover: bool,
    has_reason: bool,
    names_holder: bool,
) -> KernelClaimDecision {
    use KernelClaimState as S;
    use KernelHolderRelation as R;
    match status {
        KernelTaskStatus::InProgress => match (relation, state) {
            // A same-session reclaim stays idempotent whatever its age.
            (R::Caller, S::Live | S::Stale) => KernelClaimDecision::IdempotentSameSession,
            (R::Caller, S::EndedByHolderSession) => KernelClaimDecision::ReviveOwnEnded,
            (R::Caller, S::EndedOther) => KernelClaimDecision::TakeoverStaleHolder,
            (R::Other, S::Live) => match (takeover, has_reason, names_holder) {
                (true, true, true) => KernelClaimDecision::ExplicitTakeover,
                (true, true, false) => KernelClaimDecision::RefuseTakeoverHolderChanged,
                (true, false, _) => KernelClaimDecision::RefuseTakeoverWithoutReason,
                (false, _, _) => KernelClaimDecision::RefuseLiveHolder,
            },
            // No holder to take over from: main's refusal, takeover or not.
            (R::Unheld, S::Live) => KernelClaimDecision::RefuseLiveHolder,
            (R::Other | R::Unheld, _) => KernelClaimDecision::TakeoverStaleHolder,
        },
        KernelTaskStatus::Open => KernelClaimDecision::ClaimFromOpen,
        KernelTaskStatus::Blocked | KernelTaskStatus::Done => KernelClaimDecision::DelegateToFsm,
    }
}

/// Whether a session start that replaces the holder's session may move the
/// claim to the new session: only a claim its own session's end closed,
/// within `grace_secs` of that end (on `/clear` the old session's end arrives
/// just before the new start). The start's word that it replaces a session is
/// no proof; the daemon's own record of that session's end is, so a live
/// claim never moves and stays refused to every other session. Any other
/// claim is claimed the usual way.
pub const fn handover_allowed(
    state: KernelClaimState,
    secs_since_end: Option<i64>,
    grace_secs: i64,
) -> bool {
    match (state, secs_since_end) {
        // `0 <= s` (#672 PR #631 P3-5): a future-dated end must not pass.
        (KernelClaimState::EndedByHolderSession, Some(s)) => 0 <= s && s <= grace_secs,
        _ => false,
    }
}

/// Whether a caller may change the task's status or complete it. Only the
/// holder's session may while its claim object is live; a legacy claim (no
/// claim object), an unheld row and a claim that is not live keep main's
/// behavior. A sessionless caller is NOT allowed to bypass a live claim held by
/// another session (#672 P1/F2): against a holder the adapter resolves no
/// session to the `Other` relation, which the gate refuses while the claim is
/// live. The session dimension is therefore the adapter's, not a kernel input:
/// this function sees only the relation it resolved.
///
/// The status→state mapping (a row with a claim object uses the claim's
/// liveness whatever its status; an unclaimed row uses main's rule:
/// `in_progress` the task's last update, every other status `Stale`) lives in
/// `task::claim::refuse_non_holder`, not here: this function takes the state
/// as an input, so the Lean parity surface verifies the holder rule but not
/// that mapping. The canonical note is on `refuse_non_holder`; the split is
/// deliberate.
pub const fn may_change_status(
    has_claim_object: bool,
    relation: KernelHolderRelation,
    state: KernelClaimState,
) -> bool {
    !has_claim_object
        || !matches!(relation, KernelHolderRelation::Other)
        || !matches!(state, KernelClaimState::Live)
}

/// Tag string for a task-claim decision: "idempotent_same_session", "refuse_live_holder",
/// "takeover_stale_holder", "claim_from_open", "delegate_to_fsm", "revive_own_ended",
/// "explicit_takeover", "refuse_takeover_without_reason", "refuse_takeover_holder_changed".
pub const fn claim_decision_tag(d: KernelClaimDecision) -> &'static str {
    match d {
        KernelClaimDecision::IdempotentSameSession => "idempotent_same_session",
        KernelClaimDecision::RefuseLiveHolder => "refuse_live_holder",
        KernelClaimDecision::TakeoverStaleHolder => "takeover_stale_holder",
        KernelClaimDecision::ClaimFromOpen => "claim_from_open",
        KernelClaimDecision::DelegateToFsm => "delegate_to_fsm",
        KernelClaimDecision::ReviveOwnEnded => "revive_own_ended",
        KernelClaimDecision::ExplicitTakeover => "explicit_takeover",
        KernelClaimDecision::RefuseTakeoverWithoutReason => "refuse_takeover_without_reason",
        KernelClaimDecision::RefuseTakeoverHolderChanged => "refuse_takeover_holder_changed",
    }
}

/// Tag string for the holder check: "allow" or "refuse_not_holder".
pub const fn holder_status_tag(allowed: bool) -> &'static str {
    if allowed {
        "allow"
    } else {
        "refuse_not_holder"
    }
}

/// Sovereignty decision: allow / forbidden memory type / not shareable / forbidden runtime
/// counter / unauthorized recipient / private row.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelSovereigntyDecision {
    Allow,
    ForbiddenMemoryType,
    NotShareable,
    ForbiddenRuntimeCounter,
    UnauthorizedRecipient,
}

/// Evaluates the 5-gate sovereignty rule over egress/inbound candidates.
pub const fn evaluate_sovereignty_gate(
    permitted_memory_type: bool,
    is_shareable: bool,
    has_runtime_counter: bool,
    acl_empty: bool,
    recipient_in_acl: bool,
) -> KernelSovereigntyDecision {
    if !permitted_memory_type {
        KernelSovereigntyDecision::ForbiddenMemoryType
    } else if !is_shareable {
        KernelSovereigntyDecision::NotShareable
    } else if has_runtime_counter {
        KernelSovereigntyDecision::ForbiddenRuntimeCounter
    } else if !acl_empty && !recipient_in_acl {
        KernelSovereigntyDecision::UnauthorizedRecipient
    } else {
        KernelSovereigntyDecision::Allow
    }
}

/// Tag string for a sovereignty decision: "allow", "forbidden_memory_type", "not_shareable",
/// "forbidden_runtime_counter", "unauthorized_recipient".
pub const fn sovereignty_decision_tag(d: KernelSovereigntyDecision) -> &'static str {
    match d {
        KernelSovereigntyDecision::Allow => "allow",
        KernelSovereigntyDecision::ForbiddenMemoryType => "forbidden_memory_type",
        KernelSovereigntyDecision::NotShareable => "not_shareable",
        KernelSovereigntyDecision::ForbiddenRuntimeCounter => "forbidden_runtime_counter",
        KernelSovereigntyDecision::UnauthorizedRecipient => "unauthorized_recipient",
    }
}

/// Import precheck decision over an existing-row idempotency sweep.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelImportPrecheck {
    FreshInsert,
    SkipSameUpdateId,
    RefusePrivateSovereign,
    ProceedMeshMerge,
}

/// Classifies a candidate import against the existing row state.
pub const fn evaluate_import_precheck(
    row_exists: bool,
    has_mesh_provenance: bool,
    same_update_id: bool,
) -> KernelImportPrecheck {
    if !row_exists {
        KernelImportPrecheck::FreshInsert
    } else if !has_mesh_provenance {
        KernelImportPrecheck::RefusePrivateSovereign
    } else if same_update_id {
        KernelImportPrecheck::SkipSameUpdateId
    } else {
        KernelImportPrecheck::ProceedMeshMerge
    }
}

/// Tag string for an import precheck decision: "fresh_insert", "skip_same_update_id",
/// "refuse_private_sovereign", "proceed_mesh_merge".
pub const fn import_precheck_tag(d: KernelImportPrecheck) -> &'static str {
    match d {
        KernelImportPrecheck::FreshInsert => "fresh_insert",
        KernelImportPrecheck::SkipSameUpdateId => "skip_same_update_id",
        KernelImportPrecheck::RefusePrivateSovereign => "refuse_private_sovereign",
        KernelImportPrecheck::ProceedMeshMerge => "proceed_mesh_merge",
    }
}

/// Procedure trust level for a procedurally-firing kernel.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelProcedureTrust {
    Untrusted,
    Trusted,
    Promoted,
    Local,
    AbsentOrUnknown,
}

impl KernelProcedureTrust {
    pub const ALL: [KernelProcedureTrust; 5] = [
        KernelProcedureTrust::Untrusted,
        KernelProcedureTrust::Trusted,
        KernelProcedureTrust::Promoted,
        KernelProcedureTrust::Local,
        KernelProcedureTrust::AbsentOrUnknown,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            KernelProcedureTrust::Untrusted => "untrusted",
            KernelProcedureTrust::Trusted => "trusted",
            KernelProcedureTrust::Promoted => "promoted",
            KernelProcedureTrust::Local => "local",
            KernelProcedureTrust::AbsentOrUnknown => "absent",
        }
    }
}

/// True when a procedure firing is untrusted (no trusted/promoted/local stamp).
pub const fn procedure_is_untrusted(
    trust: KernelProcedureTrust,
    has_import_provenance: bool,
) -> bool {
    match trust {
        KernelProcedureTrust::Untrusted => true,
        KernelProcedureTrust::Trusted
        | KernelProcedureTrust::Promoted
        | KernelProcedureTrust::Local => false,
        KernelProcedureTrust::AbsentOrUnknown => has_import_provenance,
    }
}

/// True when a procedure firing is lapsed (inclusive of the deadline).
pub const fn procedure_is_lapsed(valid_to: Option<i64>, now: i64) -> bool {
    match valid_to {
        Some(deadline) => deadline <= now,
        None => false,
    }
}

/// Outcome of a procedure fire attempt against its rehearsal budget.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelProcedureFireOutcome {
    RefuseUntrusted,
    RefuseLapsed,
    RefuseSpent,
    Fired {
        remaining_fires: Option<u64>,
        performance_count: u64,
    },
}

/// Evaluates the procedure fire order: untrusted → lapsed → spent → fired.
pub const fn evaluate_procedure_fire(
    trust: KernelProcedureTrust,
    has_import_provenance: bool,
    valid_to: Option<i64>,
    now: i64,
    remaining_fires: Option<u64>,
    performance_count: u64,
) -> KernelProcedureFireOutcome {
    if procedure_is_untrusted(trust, has_import_provenance) {
        KernelProcedureFireOutcome::RefuseUntrusted
    } else if procedure_is_lapsed(valid_to, now) {
        KernelProcedureFireOutcome::RefuseLapsed
    } else {
        match remaining_fires {
            Some(0) => KernelProcedureFireOutcome::RefuseSpent,
            Some(b) => KernelProcedureFireOutcome::Fired {
                remaining_fires: Some(b - 1),
                performance_count: performance_count.saturating_add(1),
            },
            None => KernelProcedureFireOutcome::Fired {
                remaining_fires: None,
                performance_count: performance_count.saturating_add(1),
            },
        }
    }
}

/// Tag string for a procedure fire outcome: "refuse_untrusted", "refuse_lapsed", "refuse_spent",
/// "fired_bounded", "fired_unbounded".
pub const fn procedure_fire_tag(o: KernelProcedureFireOutcome) -> &'static str {
    match o {
        KernelProcedureFireOutcome::RefuseUntrusted => "refuse_untrusted",
        KernelProcedureFireOutcome::RefuseLapsed => "refuse_lapsed",
        KernelProcedureFireOutcome::RefuseSpent => "refuse_spent",
        KernelProcedureFireOutcome::Fired {
            remaining_fires: Some(_),
            ..
        } => "fired_bounded",
        KernelProcedureFireOutcome::Fired {
            remaining_fires: None,
            ..
        } => "fired_unbounded",
    }
}

/// Seconds in a day (86,400) for `every-n-days:N` procedure cadence (`neurostrata-zbe7`).
pub const PROCEDURE_DAY_SECONDS: i64 = 86_400;
/// Estimated wall-clock length of one session (3,600s) for `every-n-sessions:N` cadence (`neurostrata-zbe7`).
pub const PROCEDURE_SESSION_ESTIMATE_SECONDS: i64 = 3_600;

/// Pure, overflow-free `next_due` cadence calculator for procedural memory (`neurostrata-zbe7`).
///
/// - When `day_cadence` is `Some(days)` with `days > 0` and `last_performed_at` is `Some(last)`,
///   returns `last.saturating_add(days.saturating_mul(PROCEDURE_DAY_SECONDS))`.
/// - Otherwise, when `session_cadence` is `Some(n_sessions)` with `n_sessions > 1` and
///   `last_performed_at` is `Some(last)`, uses `sessions_since_last_fire.unwrap_or(n_sessions - 1).max(0)`
///   and returns `last.saturating_add(sessions_elapsed.saturating_mul(PROCEDURE_SESSION_ESTIMATE_SECONDS))`.
/// - In all other cases (including `days <= 0`, `n_sessions <= 1`, or never performed), returns `now`.
pub const fn compute_procedure_next_due(
    now: i64,
    last_performed_at: Option<i64>,
    day_cadence: Option<i64>,
    session_cadence: Option<i64>,
    sessions_since_last_fire: Option<i64>,
) -> i64 {
    if let (Some(days), Some(last)) = (day_cadence, last_performed_at) {
        if days > 0 {
            return last.saturating_add(days.saturating_mul(PROCEDURE_DAY_SECONDS));
        }
    }
    if let (Some(n_sessions), Some(last)) = (session_cadence, last_performed_at) {
        if n_sessions > 1 {
            let raw_elapsed = match sessions_since_last_fire {
                Some(s) => s,
                None => n_sessions - 1,
            };
            let sessions_elapsed = if raw_elapsed < 0 { 0 } else { raw_elapsed };
            return last.saturating_add(
                sessions_elapsed.saturating_mul(PROCEDURE_SESSION_ESTIMATE_SECONDS),
            );
        }
    }
    now
}

/// Task status join semilattice rank helper (monotone max-rank join).
pub const fn task_status_rank(status: KernelTaskStatus) -> u8 {
    match status {
        KernelTaskStatus::Done => 3,
        KernelTaskStatus::InProgress => 2,
        KernelTaskStatus::Blocked => 1,
        KernelTaskStatus::Open => 0,
    }
}

/// Join task status via the max-rank semilattice (LWW cell).
pub const fn join_task_status(a: KernelTaskStatus, b: KernelTaskStatus) -> KernelTaskStatus {
    if task_status_rank(a) >= task_status_rank(b) {
        a
    } else {
        b
    }
}

/// Sequence continuity decision across twin-CRDT merges.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelSeqDecision {
    DuplicateIgnore,
    ApplyAndAdvance,
    BufferOutOfOrder,
}

/// Evaluates sequence continuity: duplicates ignored, out-of-order buffered, in-order applied.
pub const fn evaluate_seq_continuity(
    already_seen: bool,
    expected_seq: u64,
    frame_seq: u64,
) -> KernelSeqDecision {
    if already_seen || frame_seq < expected_seq {
        KernelSeqDecision::DuplicateIgnore
    } else if frame_seq > expected_seq {
        KernelSeqDecision::BufferOutOfOrder
    } else {
        KernelSeqDecision::ApplyAndAdvance
    }
}

/// Tag string for a sequence continuity decision: "duplicate_ignore", "apply_and_advance",
/// "buffer_out_of_order".
pub const fn seq_decision_tag(d: KernelSeqDecision) -> &'static str {
    match d {
        KernelSeqDecision::DuplicateIgnore => "duplicate_ignore",
        KernelSeqDecision::ApplyAndAdvance => "apply_and_advance",
        KernelSeqDecision::BufferOutOfOrder => "buffer_out_of_order",
    }
}

/// Retention verdict: over-latency / store-empty / receipt-missing / worktree-moved / retained.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelRetentionVerdict {
    Retained,
    FailedOverBudget,
    FailedStoreEmpty,
    FailedReceiptMissing,
    FailedWorktreeMoved,
}

/// Evaluates the retention gate: latency budget + store non-empty + receipt + worktree binding.
pub const fn evaluate_retention_gate(
    within_latency_budget: bool,
    store_non_empty: bool,
    receipt_found: bool,
    worktree_bound: bool,
    worktree_matches: bool,
) -> KernelRetentionVerdict {
    if !within_latency_budget {
        KernelRetentionVerdict::FailedOverBudget
    } else if !store_non_empty {
        KernelRetentionVerdict::FailedStoreEmpty
    } else if !receipt_found {
        KernelRetentionVerdict::FailedReceiptMissing
    } else if worktree_bound && !worktree_matches {
        KernelRetentionVerdict::FailedWorktreeMoved
    } else {
        KernelRetentionVerdict::Retained
    }
}

/// Tag string for a retention verdict: "retained", "failed_over_budget", "failed_store_empty",
/// "failed_receipt_missing", "failed_worktree_moved".
pub const fn retention_verdict_tag(v: KernelRetentionVerdict) -> &'static str {
    match v {
        KernelRetentionVerdict::Retained => "retained",
        KernelRetentionVerdict::FailedOverBudget => "failed_over_budget",
        KernelRetentionVerdict::FailedStoreEmpty => "failed_store_empty",
        KernelRetentionVerdict::FailedReceiptMissing => "failed_receipt_missing",
        KernelRetentionVerdict::FailedWorktreeMoved => "failed_worktree_moved",
    }
}

/// Claim scope gate verdict for strict pre-push evaluation of an `in_progress` task.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelClaimScopeVerdict {
    BlockUnscoped,
    BlockUncapturableScope,
    BlockLegacyUnattributed,
    BlockBranchMatch,
    BlockWorktreeMatch,
    AllowIsolatedScope,
}

impl KernelClaimScopeVerdict {
    pub const fn blocks(self) -> bool {
        !matches!(self, KernelClaimScopeVerdict::AllowIsolatedScope)
    }
}

/// Evaluates whether a live `in_progress` task claim blocks the caller's push scope.
pub const fn evaluate_claim_scope_gate(
    scoped: bool,
    caller_identifiable: bool,
    claim_attributed: bool,
    branch_matches: bool,
    worktree_matches: bool,
) -> KernelClaimScopeVerdict {
    if !scoped {
        KernelClaimScopeVerdict::BlockUnscoped
    } else if !caller_identifiable {
        KernelClaimScopeVerdict::BlockUncapturableScope
    } else if !claim_attributed {
        KernelClaimScopeVerdict::BlockLegacyUnattributed
    } else if branch_matches {
        KernelClaimScopeVerdict::BlockBranchMatch
    } else if worktree_matches {
        KernelClaimScopeVerdict::BlockWorktreeMatch
    } else {
        KernelClaimScopeVerdict::AllowIsolatedScope
    }
}

/// Tag string for a claim scope gate verdict: "block_unscoped",
/// "block_uncapturable_scope", "block_legacy_unattributed",
/// "block_branch_match", "block_worktree_match", "allow_isolated_scope".
pub const fn claim_scope_verdict_tag(v: KernelClaimScopeVerdict) -> &'static str {
    match v {
        KernelClaimScopeVerdict::BlockUnscoped => "block_unscoped",
        KernelClaimScopeVerdict::BlockUncapturableScope => "block_uncapturable_scope",
        KernelClaimScopeVerdict::BlockLegacyUnattributed => "block_legacy_unattributed",
        KernelClaimScopeVerdict::BlockBranchMatch => "block_branch_match",
        KernelClaimScopeVerdict::BlockWorktreeMatch => "block_worktree_match",
        KernelClaimScopeVerdict::AllowIsolatedScope => "allow_isolated_scope",
    }
}

/// Decision from the 5-stage kinetic Action submission gate.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionGateDecision {
    Allow,
    RejectUnauthorized,
    RejectInvalidParams,
    RejectSparqlAsk,
    RejectTwinBounds,
    RejectPostShacl,
}

/// Evaluates the kinetic Action submission gate in deterministic fail-closed order:
/// ReBAC authorization -> typed parameters -> bound SPARQL ASK -> twin precondition bounds -> post-image SHACL.
pub const fn evaluate_action_gate(
    principal_authorized: bool,
    params_valid: bool,
    sparql_ask_passed: bool,
    twin_bounds_passed: bool,
    post_shacl_passed: bool,
) -> ActionGateDecision {
    if !principal_authorized {
        ActionGateDecision::RejectUnauthorized
    } else if !params_valid {
        ActionGateDecision::RejectInvalidParams
    } else if !sparql_ask_passed {
        ActionGateDecision::RejectSparqlAsk
    } else if !twin_bounds_passed {
        ActionGateDecision::RejectTwinBounds
    } else if !post_shacl_passed {
        ActionGateDecision::RejectPostShacl
    } else {
        ActionGateDecision::Allow
    }
}

/// Tag string for an action gate decision.
pub const fn action_gate_tag(d: ActionGateDecision) -> &'static str {
    match d {
        ActionGateDecision::Allow => "allow",
        ActionGateDecision::RejectUnauthorized => "reject_unauthorized",
        ActionGateDecision::RejectInvalidParams => "reject_invalid_params",
        ActionGateDecision::RejectSparqlAsk => "reject_sparql_ask",
        ActionGateDecision::RejectTwinBounds => "reject_twin_bounds",
        ActionGateDecision::RejectPostShacl => "reject_post_shacl",
    }
}

/// State of the active receipt version being targeted for revert.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionReceiptState {
    Active,
    AlreadyReverted,
}

impl ActionReceiptState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ActionReceiptState::Active => "active",
            ActionReceiptState::AlreadyReverted => "already_reverted",
        }
    }
}

/// Decision from the kinetic Action revert gate.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionRevertDecision {
    RevertCommit,
    ForcedRevertCommit,
    RejectAlreadyReverted,
    RejectPermissionDenied,
    RejectStaleHeadConflict,
}

/// Evaluates a kinetic Action revert attempt:
/// 1. Refuses already-reverted receipts unconditionally (no double revert).
/// 2. Requires owner/admin when `force_requested` is true; otherwise requires editor or owner/admin.
/// 3. Commits a forced revert when `force_requested` is authorized; otherwise requires `head_cas_matches`.
pub const fn evaluate_action_revert(
    receipt_state: ActionReceiptState,
    head_cas_matches: bool,
    force_requested: bool,
    caller_is_owner_or_admin: bool,
    caller_is_editor_or_above: bool,
) -> ActionRevertDecision {
    if matches!(receipt_state, ActionReceiptState::AlreadyReverted) {
        ActionRevertDecision::RejectAlreadyReverted
    } else if force_requested {
        if caller_is_owner_or_admin {
            ActionRevertDecision::ForcedRevertCommit
        } else {
            ActionRevertDecision::RejectPermissionDenied
        }
    } else if !(caller_is_editor_or_above || caller_is_owner_or_admin) {
        ActionRevertDecision::RejectPermissionDenied
    } else if !head_cas_matches {
        ActionRevertDecision::RejectStaleHeadConflict
    } else {
        ActionRevertDecision::RevertCommit
    }
}

/// Tag string for an action revert decision.
pub const fn action_revert_tag(d: ActionRevertDecision) -> &'static str {
    match d {
        ActionRevertDecision::RevertCommit => "revert_commit",
        ActionRevertDecision::ForcedRevertCommit => "forced_revert_commit",
        ActionRevertDecision::RejectAlreadyReverted => "reject_already_reverted",
        ActionRevertDecision::RejectPermissionDenied => "reject_permission_denied",
        ActionRevertDecision::RejectStaleHeadConflict => "reject_stale_head_conflict",
    }
}

/// Requested target task status in an `ActionEffectTemplate::TransitionTask`.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionTaskTargetStatus {
    Open,
    InProgress,
    Blocked,
    Done,
}

impl ActionTaskTargetStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ActionTaskTargetStatus::Open => "open",
            ActionTaskTargetStatus::InProgress => "in_progress",
            ActionTaskTargetStatus::Blocked => "blocked",
            ActionTaskTargetStatus::Done => "done",
        }
    }
}

/// Error from evaluating an `ActionEffectTemplate::TransitionTask` transition.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelConnectorOp {
    RegisterPointer,
    ResolveSlice,
    ApplyWriteBack,
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelActionReceiptState {
    NotRequired,
    ActiveBound,
    MissingOrNotFound,
    RevertedOrSuperseded,
    TargetMismatch,
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelConnectorPreGateInput {
    pub connector_registered: bool,
    pub rebac_allowed: bool,
    pub op: KernelConnectorOp,
    pub pool_writable: bool,
    pub receipt_state: KernelActionReceiptState,
    pub requested_rows: u32,
    pub max_slice_rows: u32,
    pub requested_bytes: u32,
    pub max_slice_bytes: u32,
    pub clock_skew_future: bool,
    pub age_secs: u64,
    pub max_staleness_secs: u64,
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelConnectorPreVerdict {
    AllowPreRegister,
    AllowPreResolve,
    AllowPreWriteBack,
    DenyUnregisteredConnector,
    DenyRebacAccess,
    DenyReadOnlyPool,
    DenyInvalidActionReceipt,
    DenySliceLimitExceeded,
    DenyClockSkewFuture,
    DenyPointerStale,
}

pub const fn evaluate_connector_pre_gate(
    input: KernelConnectorPreGateInput,
) -> KernelConnectorPreVerdict {
    if !input.connector_registered {
        KernelConnectorPreVerdict::DenyUnregisteredConnector
    } else if !input.rebac_allowed {
        KernelConnectorPreVerdict::DenyRebacAccess
    } else if matches!(input.op, KernelConnectorOp::RegisterPointer) {
        KernelConnectorPreVerdict::AllowPreRegister
    } else if matches!(input.op, KernelConnectorOp::ApplyWriteBack) && !input.pool_writable {
        KernelConnectorPreVerdict::DenyReadOnlyPool
    } else if matches!(input.op, KernelConnectorOp::ApplyWriteBack)
        && !matches!(input.receipt_state, KernelActionReceiptState::ActiveBound)
    {
        KernelConnectorPreVerdict::DenyInvalidActionReceipt
    } else if matches!(input.op, KernelConnectorOp::ResolveSlice)
        && (input.requested_rows == 0
            || input.requested_rows > input.max_slice_rows
            || input.requested_bytes == 0
            || input.requested_bytes > input.max_slice_bytes)
    {
        KernelConnectorPreVerdict::DenySliceLimitExceeded
    } else if input.clock_skew_future {
        KernelConnectorPreVerdict::DenyClockSkewFuture
    } else if input.max_staleness_secs > 0 && input.age_secs > input.max_staleness_secs {
        KernelConnectorPreVerdict::DenyPointerStale
    } else {
        match input.op {
            KernelConnectorOp::ResolveSlice => KernelConnectorPreVerdict::AllowPreResolve,
            KernelConnectorOp::ApplyWriteBack => KernelConnectorPreVerdict::AllowPreWriteBack,
            _ => KernelConnectorPreVerdict::AllowPreResolve,
        }
    }
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelConnectorPostGateInput {
    pub op: KernelConnectorOp,
    pub observed_rows: u32,
    pub max_slice_rows: u32,
    pub observed_bytes: u32,
    pub max_slice_bytes: u32,
    pub source_digest_matches: bool,
    pub cas_expected_matches: bool,
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelConnectorPostVerdict {
    AllowPostOutput,
    DenyObservedBoundsExceeded,
    DenySourceDigestMismatch,
    DenyCasConflict,
}

pub const fn evaluate_connector_post_gate(
    input: KernelConnectorPostGateInput,
) -> KernelConnectorPostVerdict {
    if matches!(input.op, KernelConnectorOp::ResolveSlice)
        && (input.observed_rows > input.max_slice_rows
            || input.observed_bytes > input.max_slice_bytes)
    {
        KernelConnectorPostVerdict::DenyObservedBoundsExceeded
    } else if !input.source_digest_matches {
        KernelConnectorPostVerdict::DenySourceDigestMismatch
    } else if matches!(input.op, KernelConnectorOp::ApplyWriteBack) && !input.cas_expected_matches {
        KernelConnectorPostVerdict::DenyCasConflict
    } else {
        KernelConnectorPostVerdict::AllowPostOutput
    }
}

/// Builds a `KernelConnectorPostGateInput` for `ResolveSlice`, saturating `observed_rows_len`
/// from `usize` to `u32::MAX` (preventing 64-bit `as u32` truncation wrap) and capping
/// `max_slice_rows` / `max_slice_bytes` at `min(requested, schema_max)` (`neurostrata-zbe7`).
pub const fn build_resolve_post_gate_input(
    observed_rows_len: usize,
    requested_rows: u32,
    schema_max_rows: u32,
    observed_bytes: u32,
    requested_bytes: u32,
    schema_max_bytes: u32,
    source_digest_matches: bool,
) -> KernelConnectorPostGateInput {
    let observed_rows = if observed_rows_len > (u32::MAX as usize) {
        u32::MAX
    } else {
        observed_rows_len as u32
    };
    KernelConnectorPostGateInput {
        op: KernelConnectorOp::ResolveSlice,
        observed_rows,
        max_slice_rows: min_u32(requested_rows, schema_max_rows),
        observed_bytes,
        max_slice_bytes: min_u32(requested_bytes, schema_max_bytes),
        source_digest_matches,
        cas_expected_matches: true,
    }
}

/// Builds a `KernelConnectorPostGateInput` for `ApplyWriteBack`, keeping pointer pinned-digest
/// verification (`pointer_source_digest_matches`) distinct from request CAS verification
/// (`request_cas_expected_matches`) (`neurostrata-zbe7`).
pub const fn build_writeback_post_gate_input(
    schema_max_rows: u32,
    schema_max_bytes: u32,
    pointer_source_digest_matches: bool,
    request_cas_expected_matches: bool,
) -> KernelConnectorPostGateInput {
    KernelConnectorPostGateInput {
        op: KernelConnectorOp::ApplyWriteBack,
        observed_rows: 0,
        max_slice_rows: schema_max_rows,
        observed_bytes: 0,
        max_slice_bytes: schema_max_bytes,
        source_digest_matches: pointer_source_digest_matches,
        cas_expected_matches: request_cas_expected_matches,
    }
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionTaskEffectError {
    DoneRequiresComplete,
    IllegalTransition,
}

/// Evaluates a kinetic `TransitionTask` effect transition.
/// Unconditionally rejects `Done` (`DoneRequiresComplete`) so Lock 2 (`neurostrata_task_complete`)
/// can never be bypassed by an ActionType; allows same-status annotation or legal FSM edges
/// into `Open`, `InProgress`, or `Blocked`.
pub const fn evaluate_action_task_effect(
    current: KernelTaskStatus,
    requested: ActionTaskTargetStatus,
) -> Result<KernelTaskStatus, ActionTaskEffectError> {
    let target = match requested {
        ActionTaskTargetStatus::Open => KernelTaskStatus::Open,
        ActionTaskTargetStatus::InProgress => KernelTaskStatus::InProgress,
        ActionTaskTargetStatus::Blocked => KernelTaskStatus::Blocked,
        ActionTaskTargetStatus::Done => return Err(ActionTaskEffectError::DoneRequiresComplete),
    };
    let same_status = matches!(
        (current, target),
        (KernelTaskStatus::Open, KernelTaskStatus::Open)
            | (KernelTaskStatus::InProgress, KernelTaskStatus::InProgress)
            | (KernelTaskStatus::Blocked, KernelTaskStatus::Blocked)
    );
    if same_status || task_edge_guard(current, target).is_some() {
        Ok(target)
    } else {
        Err(ActionTaskEffectError::IllegalTransition)
    }
}

/// Tag string for an action task-effect transition outcome.
pub const fn action_task_effect_tag(
    res: Result<KernelTaskStatus, ActionTaskEffectError>,
) -> &'static str {
    match res {
        Ok(KernelTaskStatus::Open) => "ok_open",
        Ok(KernelTaskStatus::InProgress) => "ok_in_progress",
        Ok(KernelTaskStatus::Blocked) => "ok_blocked",
        Ok(KernelTaskStatus::Done) => "ok_done",
        Err(ActionTaskEffectError::DoneRequiresComplete) => "err_done_requires_complete",
        Err(ActionTaskEffectError::IllegalTransition) => "err_illegal",
    }
}

/// Kind of kinetic action memory row for SynapticMesh shareability evaluation.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionMemoryKind {
    ActionType,
    ActionReceipt,
}

impl ActionMemoryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ActionMemoryKind::ActionType => "action_type",
            ActionMemoryKind::ActionReceipt => "action_receipt",
        }
    }
}

/// Returns whether a kinetic action memory row is eligible to cross SynapticMesh.
/// `ActionReceipt` is unconditionally private (`false`); `ActionType` is shareable iff
/// `explicit_shareable` is `true`.
pub const fn is_action_memory_shareable(kind: ActionMemoryKind, explicit_shareable: bool) -> bool {
    match kind {
        ActionMemoryKind::ActionType => explicit_shareable,
        ActionMemoryKind::ActionReceipt => false,
    }
}

/// Allocation of result slots across reserved primary-normative, reserved graph-expansion,
/// and general remaining pools (`neurostrata-5xjo`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HybridSlotAllocation {
    pub normative_taken: u32,
    pub expansion_taken: u32,
    pub remaining_taken: u32,
}

const fn min_u32(a: u32, b: u32) -> u32 {
    if a <= b {
        a
    } else {
        b
    }
}

/// Computes the normative slot quota: `min(3, ceil(limit / 2))` when `limit >= 3`, else `0`.
pub const fn hybrid_normative_quota(limit: u32) -> u32 {
    if limit < 3 {
        0
    } else {
        min_u32(3, limit.saturating_add(1) / 2)
    }
}

/// Computes the graph-expansion slot quota: `min(4, limit / 4)` when `limit >= 4`, else `0`.
pub const fn hybrid_expansion_quota(limit: u32) -> u32 {
    if limit < 4 {
        0
    } else {
        min_u32(4, limit / 4)
    }
}

/// Pure slot allocator for two-pool reservation (`reserve_normative_and_expansion_slots`).
pub const fn allocate_hybrid_slots(
    limit: u32,
    avail_normative: u32,
    avail_expansion: u32,
    avail_other: u32,
) -> HybridSlotAllocation {
    let norm_q = hybrid_normative_quota(limit);
    let exp_q = hybrid_expansion_quota(limit);
    let exp_taken = min_u32(exp_q, avail_expansion);
    let after_exp = limit.saturating_sub(exp_taken);
    let norm_cap = min_u32(norm_q, after_exp);
    let norm_taken = min_u32(norm_cap, avail_normative);
    let rem_slots = after_exp.saturating_sub(norm_taken);
    let leftover_norm = avail_normative.saturating_sub(norm_taken);
    let leftover_exp = avail_expansion.saturating_sub(exp_taken);
    let leftover_pool = leftover_norm
        .saturating_add(leftover_exp)
        .saturating_add(avail_other);
    let rem_taken = min_u32(rem_slots, leftover_pool);
    HybridSlotAllocation {
        normative_taken: norm_taken,
        expansion_taken: exp_taken,
        remaining_taken: rem_taken,
    }
}

/// Error from intersecting an interface's variable bounds with a child twin schema's bounds (`neurostrata-brs1`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TwinBoundError {
    InvertedInterface,
    InvertedTwin,
    Disjoint,
}

/// Intersects an interface bound `[iface_min, iface_max]` with a child schema bound `[twin_min, twin_max]`,
/// enforcing covariant bound tightening (`eff_min >= iface_min && eff_max <= iface_max`).
pub const fn intersect_var_bounds(
    iface_min: i64,
    iface_max: i64,
    twin_min: i64,
    twin_max: i64,
) -> Result<(i64, i64), TwinBoundError> {
    if iface_min > iface_max {
        return Err(TwinBoundError::InvertedInterface);
    }
    if twin_min > twin_max {
        return Err(TwinBoundError::InvertedTwin);
    }
    let eff_min = if iface_min >= twin_min {
        iface_min
    } else {
        twin_min
    };
    let eff_max = if iface_max <= twin_max {
        iface_max
    } else {
        twin_max
    };
    if eff_min > eff_max {
        Err(TwinBoundError::Disjoint)
    } else {
        Ok((eff_min, eff_max))
    }
}

/// Deterministic link-reducer operator kind (`neurostrata-brs1`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReducerOpKind {
    Count,
    Sum,
    Min,
    Max,
    Avg,
    AllInBounds,
    AnyOutOfBounds,
}

impl ReducerOpKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReducerOpKind::Count => "count",
            ReducerOpKind::Sum => "sum",
            ReducerOpKind::Min => "min",
            ReducerOpKind::Max => "max",
            ReducerOpKind::Avg => "avg",
            ReducerOpKind::AllInBounds => "all_in_bounds",
            ReducerOpKind::AnyOutOfBounds => "any_out_of_bounds",
        }
    }
}

/// Total outcome of evaluating a declarative link reducer over 1-hop twin neighbors (`neurostrata-brs1`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReducerEvalOutcome {
    pub numeric_val: i64,
    pub bool_val: bool,
    pub is_defined: bool,
}

/// Total, division-by-zero-free link reducer evaluation kernel (`neurostrata-brs1`).
pub const fn evaluate_reducer_total(
    op: ReducerOpKind,
    count: u32,
    sum_val: i64,
    min_val: i64,
    max_val: i64,
    any_out_of_bounds: bool,
) -> ReducerEvalOutcome {
    if count == 0 {
        match op {
            ReducerOpKind::Count | ReducerOpKind::Sum | ReducerOpKind::Avg => ReducerEvalOutcome {
                numeric_val: 0,
                bool_val: false,
                is_defined: true,
            },
            ReducerOpKind::Min | ReducerOpKind::Max => ReducerEvalOutcome {
                numeric_val: 0,
                bool_val: false,
                is_defined: false,
            },
            ReducerOpKind::AllInBounds => ReducerEvalOutcome {
                numeric_val: 1,
                bool_val: true,
                is_defined: true,
            },
            ReducerOpKind::AnyOutOfBounds => ReducerEvalOutcome {
                numeric_val: 0,
                bool_val: false,
                is_defined: true,
            },
        }
    } else {
        match op {
            ReducerOpKind::Count => ReducerEvalOutcome {
                numeric_val: count as i64,
                bool_val: true,
                is_defined: true,
            },
            ReducerOpKind::Sum => ReducerEvalOutcome {
                numeric_val: sum_val,
                bool_val: true,
                is_defined: true,
            },
            ReducerOpKind::Min => ReducerEvalOutcome {
                numeric_val: min_val,
                bool_val: true,
                is_defined: true,
            },
            ReducerOpKind::Max => ReducerEvalOutcome {
                numeric_val: max_val,
                bool_val: true,
                is_defined: true,
            },
            ReducerOpKind::Avg => ReducerEvalOutcome {
                numeric_val: sum_val / (count as i64),
                bool_val: true,
                is_defined: true,
            },
            ReducerOpKind::AllInBounds => ReducerEvalOutcome {
                numeric_val: if !any_out_of_bounds { 1 } else { 0 },
                bool_val: !any_out_of_bounds,
                is_defined: true,
            },
            ReducerOpKind::AnyOutOfBounds => ReducerEvalOutcome {
                numeric_val: if any_out_of_bounds { 1 } else { 0 },
                bool_val: any_out_of_bounds,
                is_defined: true,
            },
        }
    }
}

/// Resolution tier for Tier-1 cross-file call graph linking (`neurostrata-rbde`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossFileResolution {
    SameFile,
    ImportedFile,
    WorkspaceUnique,
    UnresolvedSelfCall,
    UnresolvedAmbiguousOrStd,
}

impl CrossFileResolution {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::SameFile => "SAME_FILE",
            Self::ImportedFile => "IMPORTED_FILE",
            Self::WorkspaceUnique => "WORKSPACE_UNIQUE",
            Self::UnresolvedSelfCall => "UNRESOLVED_SELF_CALL",
            Self::UnresolvedAmbiguousOrStd => "UNRESOLVED_AMBIGUOUS_OR_STD",
        }
    }
}

/// Pure priority-ordered cross-file call resolution kernel (`neurostrata-rbde`).
///
/// 1. Self-calls are rejected (`UnresolvedSelfCall`) to prevent self-loops.
/// 2. Same-file definitions take highest priority (`SameFile`).
/// 3. Imported-file definitions (`dependency_map`) take second priority (`ImportedFile`).
/// 4. Unambiguous workspace definitions (`workspace_match_count == 1`) with
///    `ident_len >= 4` and `!is_common_std` resolve as `WorkspaceUnique`.
pub const fn resolve_cross_file_call(
    is_self_call: bool,
    in_same_file: bool,
    in_imported_file: bool,
    workspace_match_count: u32,
    ident_len: u32,
    is_common_std: bool,
) -> CrossFileResolution {
    if is_self_call {
        CrossFileResolution::UnresolvedSelfCall
    } else if in_same_file {
        CrossFileResolution::SameFile
    } else if in_imported_file {
        CrossFileResolution::ImportedFile
    } else if workspace_match_count == 1 && ident_len >= 4 && !is_common_std {
        CrossFileResolution::WorkspaceUnique
    } else {
        CrossFileResolution::UnresolvedAmbiguousOrStd
    }
}

/// Copy-on-Write row visibility inside a counterfactual `ScenarioOverlay` (`neurostrata-ai0v`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScenarioRowVisibility {
    VisibleStaged,
    HiddenRetired,
    VisibleLive,
    Absent,
}

impl ScenarioRowVisibility {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::VisibleStaged => "VISIBLE_STAGED",
            Self::HiddenRetired => "HIDDEN_RETIRED",
            Self::VisibleLive => "VISIBLE_LIVE",
            Self::Absent => "ABSENT",
        }
    }
}

/// Pure Copy-on-Write precedence kernel for `ScenarioOverlay` (`neurostrata-ai0v`):
/// 1. `staged_upsert` overrides both retirement and live state (`VisibleStaged`).
/// 2. `staged_retired` masks `live_present` (`HiddenRetired`).
/// 3. Otherwise visibility equals `live_present` (`VisibleLive` vs `Absent`).
pub const fn resolve_scenario_row(
    live_present: bool,
    staged_retired: bool,
    staged_upsert: bool,
) -> ScenarioRowVisibility {
    if staged_upsert {
        ScenarioRowVisibility::VisibleStaged
    } else if staged_retired {
        ScenarioRowVisibility::HiddenRetired
    } else if live_present {
        ScenarioRowVisibility::VisibleLive
    } else {
        ScenarioRowVisibility::Absent
    }
}

/// Decision outcome for optimistic CAS scenario commit (`neurostrata-ai0v`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScenarioCommitDecision {
    CommitAllowed,
    RejectedExpired,
    RejectedBaseConflict,
    RejectedUnauthorized,
    RejectedShaclViolations,
}

impl ScenarioCommitDecision {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::CommitAllowed => "COMMIT_ALLOWED",
            Self::RejectedExpired => "REJECTED_EXPIRED",
            Self::RejectedBaseConflict => "REJECTED_BASE_CONFLICT",
            Self::RejectedUnauthorized => "REJECTED_UNAUTHORIZED",
            Self::RejectedShaclViolations => "REJECTED_SHACL_VIOLATIONS",
        }
    }
}

/// Pure optimistic CAS + ReBAC + SHACL commit gate for `ScenarioOverlay` (`neurostrata-ai0v`).
pub const fn evaluate_scenario_commit(
    expired: bool,
    all_base_fingerprints_match: bool,
    rebac_authorized: bool,
    enforce_shacl: bool,
    shacl_violation_count: u32,
) -> ScenarioCommitDecision {
    if expired {
        ScenarioCommitDecision::RejectedExpired
    } else if !all_base_fingerprints_match {
        ScenarioCommitDecision::RejectedBaseConflict
    } else if !rebac_authorized {
        ScenarioCommitDecision::RejectedUnauthorized
    } else if enforce_shacl && shacl_violation_count > 0 {
        ScenarioCommitDecision::RejectedShaclViolations
    } else {
        ScenarioCommitDecision::CommitAllowed
    }
}

/// Four-stage guided diff tour stop category (`neurostrata-737r`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TourStopCategory {
    Foundations,
    CoreLogic,
    SurfaceAndCallers,
    TestsAndDocs,
}

impl TourStopCategory {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::Foundations => "FOUNDATIONS",
            Self::CoreLogic => "CORE_LOGIC",
            Self::SurfaceAndCallers => "SURFACE_AND_CALLERS",
            Self::TestsAndDocs => "TESTS_AND_DOCS",
        }
    }

    pub const fn stop_number(self) -> u8 {
        match self {
            Self::Foundations => 1,
            Self::CoreLogic => 2,
            Self::SurfaceAndCallers => 3,
            Self::TestsAndDocs => 4,
        }
    }
}

/// Pure 4-stage stop classifier for `neurostrata_diff_tour` (`neurostrata-737r`).
///
/// 1. Tests and documentation (`is_test_or_doc`) always route to Stop 4 (`TestsAndDocs`).
/// 2. Non-test foundation symbols (`is_foundation_kind_or_path`) or pure dependency
///    sinks in the diff subgraph (`in_degree_in_diff > 0 && out_degree_in_diff == 0`)
///    route to Stop 1 (`Foundations`).
/// 3. Non-test entrypoint paths (`is_entrypoint_path`) or pure callers in the diff
///    subgraph (`in_degree_in_diff == 0 && out_degree_in_diff > 0`) route to Stop 3
///    (`SurfaceAndCallers`).
/// 4. Remaining modified symbols route to Stop 2 (`CoreLogic`).
pub const fn classify_tour_stop(
    is_test_or_doc: bool,
    is_foundation_kind_or_path: bool,
    is_entrypoint_path: bool,
    in_degree_in_diff: u32,
    out_degree_in_diff: u32,
) -> TourStopCategory {
    if is_test_or_doc {
        TourStopCategory::TestsAndDocs
    } else if is_foundation_kind_or_path || (in_degree_in_diff > 0 && out_degree_in_diff == 0) {
        TourStopCategory::Foundations
    } else if is_entrypoint_path || (in_degree_in_diff == 0 && out_degree_in_diff > 0) {
        TourStopCategory::SurfaceAndCallers
    } else {
        TourStopCategory::CoreLogic
    }
}

/// Decision for registering a custom `InsightDefinition` (`neurostrata-kx2n`).
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsightDefineDecision {
    DefineAllowed,
    RejectedEmptyQuery,
    RejectedBuiltinCollision,
    RejectedQuotaExceeded,
}

impl InsightDefineDecision {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::DefineAllowed => "DEFINE_ALLOWED",
            Self::RejectedEmptyQuery => "REJECTED_EMPTY_QUERY",
            Self::RejectedBuiltinCollision => "REJECTED_BUILTIN_COLLISION",
            Self::RejectedQuotaExceeded => "REJECTED_QUOTA_EXCEEDED",
        }
    }
}

/// Evaluate whether a custom `InsightDefinition` may be stored (`neurostrata-kx2n`).
///
/// 1. Empty query strings are rejected (`RejectedEmptyQuery`).
/// 2. Collisions with the 4 built-in insight slugs are rejected (`RejectedBuiltinCollision`).
/// 3. Exceeding `max_custom_insights` (16) when creating a new slug is rejected
///    (`RejectedQuotaExceeded`); updating an existing slug (`is_existing_slug == true`) is allowed.
pub const fn evaluate_insight_define(
    query_non_empty: bool,
    is_builtin_slug: bool,
    is_existing_slug: bool,
    existing_custom_count: u32,
    max_custom_insights: u32,
) -> InsightDefineDecision {
    if !query_non_empty {
        InsightDefineDecision::RejectedEmptyQuery
    } else if is_builtin_slug {
        InsightDefineDecision::RejectedBuiltinCollision
    } else if !is_existing_slug && existing_custom_count >= max_custom_insights {
        InsightDefineDecision::RejectedQuotaExceeded
    } else {
        InsightDefineDecision::DefineAllowed
    }
}

/// Bitemporal point-in-time validity check (`valid_from <= as_of_ts < valid_to`)
/// used by `neurostrata_insights` retroactive `as_of` evaluation (`neurostrata-kx2n`).
pub const fn is_memory_valid_at(
    valid_from: i64,
    has_valid_to: bool,
    valid_to: i64,
    as_of_ts: i64,
) -> bool {
    valid_from <= as_of_ts && (!has_valid_to || valid_to > as_of_ts)
}

// ─── OWL 2 RL Derivation Certificate Verification (Capability A, neurostrata-s0l0) ───

include!("owl2rl_kernel_rules_generated.rs");

/// Stable numeric tag for a rule (index into `KernelOwl2RlRuleId::ALL`).
pub const fn kernel_rule_tag(rule: KernelOwl2RlRuleId) -> u8 {
    let mut i = 0u8;
    while i < KernelOwl2RlRuleId::ALL.len() as u8 {
        if KernelOwl2RlRuleId::ALL[i as usize] as u8 == rule as u8 {
            return i;
        }
        i += 1;
    }
    255
}

/// Resolve a numeric rule tag; unknown tags fail closed.
pub const fn kernel_rule_from_tag(tag: u8) -> Option<KernelOwl2RlRuleId> {
    if tag < KernelOwl2RlRuleId::ALL.len() as u8 {
        Some(KernelOwl2RlRuleId::ALL[tag as usize])
    } else {
        None
    }
}

/// Tag string for an OWL 2 RL rule ID.
pub const fn owl2rl_rule_tag(rule: KernelOwl2RlRuleId) -> &'static str {
    rule.as_str()
}

/// Verification verdict for a single derivation step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelStepVerdict {
    Valid,
    InvalidRule,
    PremiseCountMismatch,
    InvalidPremises,
    InvalidConclusion,
}

impl KernelStepVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            KernelStepVerdict::Valid => "valid",
            KernelStepVerdict::InvalidRule => "invalid_rule",
            KernelStepVerdict::PremiseCountMismatch => "premise_count_mismatch",
            KernelStepVerdict::InvalidPremises => "invalid_premises",
            KernelStepVerdict::InvalidConclusion => "invalid_conclusion",
        }
    }
}

/// Verify a single derivation step: rule validity and premise count.
/// Premise count is checked against the rule's MINIMUM (>=), because rules
/// such as prp-spo2 and cls-int1 carry a variable number of premises.
pub const fn verify_derivation_step_structure(
    rule: KernelOwl2RlRuleId,
    premise_count: u8,
) -> KernelStepVerdict {
    if !rule.is_valid() {
        return KernelStepVerdict::InvalidRule;
    }
    if premise_count < rule.min_premise_count() {
        return KernelStepVerdict::PremiseCountMismatch;
    }
    KernelStepVerdict::Valid
}

pub const fn step_verdict_tag(v: KernelStepVerdict) -> &'static str {
    v.as_str()
}

/// Certificate-chain verification verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelCertVerdict {
    Valid,
    UnknownRule,
    BrokenChain,
    MissingProof,
    HashMismatch,
}

impl KernelCertVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            KernelCertVerdict::Valid => "valid",
            KernelCertVerdict::UnknownRule => "unknown_rule",
            KernelCertVerdict::BrokenChain => "broken_chain",
            KernelCertVerdict::MissingProof => "missing_proof",
            KernelCertVerdict::HashMismatch => "hash_mismatch",
        }
    }
}

/// Verify the chain structure of a derivation certificate over fixed [bool;64]
/// arrays (kept for the 14-rule parity contract). Missing entries are false.
pub const fn verify_certificate_chain(
    step_count: u8,
    rule_validity: &[bool; 64],
    premise_count_ok: &[bool; 64],
    chain_continuity: &[bool; 64],
    all_inferred_have_proof: bool,
) -> KernelCertVerdict {
    if !all_inferred_have_proof {
        return KernelCertVerdict::MissingProof;
    }
    // The legacy window is a hard cap: a larger certificate must fail closed
    // instead of being silently truncated (I1; matches Lean).
    if step_count > MAX_CERT_STEPS {
        return KernelCertVerdict::BrokenChain;
    }
    let mut i = 0usize;
    while i < step_count as usize && i < 64 {
        if !rule_validity[i] {
            return KernelCertVerdict::UnknownRule;
        }
        if !premise_count_ok[i] || !chain_continuity[i] {
            return KernelCertVerdict::BrokenChain;
        }
        i += 1;
    }
    KernelCertVerdict::Valid
}

/// Slice-based chain verification with fail-closed defaults: a missing entry
/// is false, so a short list cannot silently pass as a complete chain.
pub const fn verify_certificate_chain_slices(
    step_count: usize,
    rule_validity: &[bool],
    premise_count_ok: &[bool],
    chain_continuity: &[bool],
    all_inferred_have_proof: bool,
) -> KernelCertVerdict {
    if !all_inferred_have_proof {
        return KernelCertVerdict::MissingProof;
    }
    let mut i = 0usize;
    while i < step_count {
        let rv = if i < rule_validity.len() {
            rule_validity[i]
        } else {
            false
        };
        let pc = if i < premise_count_ok.len() {
            premise_count_ok[i]
        } else {
            false
        };
        let cc = if i < chain_continuity.len() {
            chain_continuity[i]
        } else {
            false
        };
        if !rv {
            return KernelCertVerdict::UnknownRule;
        }
        if !pc || !cc {
            return KernelCertVerdict::BrokenChain;
        }
        i += 1;
    }
    KernelCertVerdict::Valid
}

pub const fn cert_verdict_tag(v: KernelCertVerdict) -> &'static str {
    v.as_str()
}

/// Maximum number of derivation steps admitted by the legacy 64-step window.
/// The full certificate verifier has no such cap.
pub const MAX_CERT_STEPS: u8 = 64;

/// Certificate hash verification result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelHashVerdict {
    Valid,
    Mismatch,
}

impl KernelHashVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            KernelHashVerdict::Valid => "valid",
            KernelHashVerdict::Mismatch => "mismatch",
        }
    }
}

pub const fn verify_certificate_hash(expected_hash: u64, actual_hash: u64) -> KernelHashVerdict {
    if expected_hash == actual_hash {
        KernelHashVerdict::Valid
    } else {
        KernelHashVerdict::Mismatch
    }
}

pub const fn hash_verdict_tag(v: KernelHashVerdict) -> &'static str {
    v.as_str()
}

/// Verdict for a complete derivation certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelCertificateVerdict {
    Valid,
    InvalidProfile,
    DigestMismatch,
    MissingProof,
    UnknownRule,
    PremiseCountMismatch,
    BrokenChain,
}

impl KernelCertificateVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            KernelCertificateVerdict::Valid => "valid",
            KernelCertificateVerdict::InvalidProfile => "invalid_profile",
            KernelCertificateVerdict::DigestMismatch => "digest_mismatch",
            KernelCertificateVerdict::MissingProof => "missing_proof",
            KernelCertificateVerdict::UnknownRule => "unknown_rule",
            KernelCertificateVerdict::PremiseCountMismatch => "premise_count_mismatch",
            KernelCertificateVerdict::BrokenChain => "broken_chain",
        }
    }
}

/// A single step witness handed to the full certificate verifier. The adapter
/// derives `premises_available` from base-plus-earlier-conclusions; the kernel
/// validates the rule tag, the premise floor, and the carried chain flag for
/// EVERY step (no 64-step bypass).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelCertificateStep {
    pub rule_tag: u8,
    /// Widened to u16 (#622) so owl:oneOf enumerations with >128 members
    /// (and other N-ary witnesses up to 65,535 premises) remain certifiable.
    pub premise_count: u16,
    pub premises_available: bool,
}

/// Independently verify a complete derivation certificate.
///
/// `profile_tag`: 0 = rdfs, 1 = owl-rl; any other value is rejected.
/// `digest_matches`: true iff the certificate's recorded digest equals a
/// freshly computed canonical-material digest (computed by the adapter).
/// `steps`: every derivation step; the full slice is inspected.
pub const fn verify_derivation_certificate(
    profile_tag: u8,
    digest_matches: bool,
    steps: &[KernelCertificateStep],
    all_inferred_have_proof: bool,
) -> KernelCertificateVerdict {
    if profile_tag > 1 {
        return KernelCertificateVerdict::InvalidProfile;
    }
    if !digest_matches {
        return KernelCertificateVerdict::DigestMismatch;
    }
    if !all_inferred_have_proof {
        return KernelCertificateVerdict::MissingProof;
    }
    let mut i = 0usize;
    while i < steps.len() {
        let st = steps[i];
        match kernel_rule_from_tag(st.rule_tag) {
            None => return KernelCertificateVerdict::UnknownRule,
            Some(rule) => {
                if st.premise_count < rule.min_premise_count() as u16 {
                    return KernelCertificateVerdict::PremiseCountMismatch;
                }
            }
        }
        if !st.premises_available {
            return KernelCertificateVerdict::BrokenChain;
        }
        i += 1;
    }
    KernelCertificateVerdict::Valid
}

/// Workflow lifecycle stage in the pluggable workflow state machine.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelWorkflowStage {
    Unpreflighted,
    ContextLoaded,
    Claimed,
    Mutating,
    BreathRequired,
    PreCheckpoint,
    PrePublish,
    Completed,
}

/// Workflow lifecycle event in the pluggable workflow state machine.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelWorkflowEvent {
    LoadContext,
    ClaimTask {
        has_valid_scope: bool,
    },
    Mutate {
        mutations_since_note_after: usize,
        breath_limit: usize,
    },
    RecordBreathNote,
    TriggerPreCheckpoint {
        has_receipt: bool,
    },
    CheckpointPassed,
    TriggerPrePublish {
        task_gate_ok: bool,
        doc_gate_ok: bool,
    },
    PublishPassed,
    CompleteTask {
        has_extracted_memory: bool,
        dirty_targets: usize,
    },
}

/// Evaluates a workflow stage transition in the pure kernel.
/// Returns `Ok(next_stage)` on allowed transition, or `Err(static_error_str)` on guard failure.
pub const fn evaluate_workflow_stage_transition(
    stage: KernelWorkflowStage,
    event: KernelWorkflowEvent,
) -> Result<KernelWorkflowStage, &'static str> {
    use KernelWorkflowEvent::*;
    use KernelWorkflowStage::*;

    match (stage, event) {
        (Unpreflighted, LoadContext) => Ok(ContextLoaded),
        (ContextLoaded, LoadContext) => Ok(ContextLoaded),
        (
            ContextLoaded,
            ClaimTask {
                has_valid_scope: true,
            },
        ) => Ok(Claimed),
        (
            Claimed,
            ClaimTask {
                has_valid_scope: true,
            },
        ) => Ok(Claimed),
        (
            Mutating,
            ClaimTask {
                has_valid_scope: true,
            },
        ) => Ok(Claimed),
        (
            _,
            ClaimTask {
                has_valid_scope: false,
            },
        ) => Err("ClaimRequiresValidWorkspaceScope"),
        (Unpreflighted, ClaimTask { .. }) => Err("PreflightRequiredBeforeClaim"),
        (
            Claimed,
            Mutate {
                mutations_since_note_after,
                breath_limit,
            },
        ) => {
            if mutations_since_note_after >= breath_limit {
                Ok(BreathRequired)
            } else {
                Ok(Mutating)
            }
        }
        (
            Mutating,
            Mutate {
                mutations_since_note_after,
                breath_limit,
            },
        ) => {
            if mutations_since_note_after >= breath_limit {
                Ok(BreathRequired)
            } else {
                Ok(Mutating)
            }
        }
        (BreathRequired, Mutate { .. }) => Err("BreathNoteRequiredBeforeFurtherMutation"),
        (Unpreflighted | ContextLoaded, Mutate { .. }) => Err("ClaimedTaskRequiredBeforeMutation"),
        (BreathRequired | Mutating | Claimed, RecordBreathNote) => Ok(Mutating),
        (Claimed, TriggerPreCheckpoint { has_receipt: true }) => Ok(PreCheckpoint),
        (Mutating, TriggerPreCheckpoint { has_receipt: true }) => Ok(PreCheckpoint),
        (_, TriggerPreCheckpoint { has_receipt: false }) => Err("CheckpointRequiresValidReceipt"),
        (PreCheckpoint, CheckpointPassed) => Ok(Mutating),
        (
            Claimed,
            TriggerPrePublish {
                task_gate_ok: true,
                doc_gate_ok: true,
            },
        ) => Ok(PrePublish),
        (
            Mutating,
            TriggerPrePublish {
                task_gate_ok: true,
                doc_gate_ok: true,
            },
        ) => Ok(PrePublish),
        (
            PreCheckpoint,
            TriggerPrePublish {
                task_gate_ok: true,
                doc_gate_ok: true,
            },
        ) => Ok(PrePublish),
        (
            _,
            TriggerPrePublish {
                task_gate_ok: false,
                ..
            },
        ) => Err("PublishBlockedByTaskGate"),
        (
            _,
            TriggerPrePublish {
                doc_gate_ok: false, ..
            },
        ) => Err("PublishBlockedByDocumentationGate"),
        (PrePublish, PublishPassed) => Ok(Mutating),
        (
            Claimed,
            CompleteTask {
                has_extracted_memory: true,
                dirty_targets: 0,
            },
        ) => Ok(Completed),
        (
            Mutating,
            CompleteTask {
                has_extracted_memory: true,
                dirty_targets: 0,
            },
        ) => Ok(Completed),
        (
            PreCheckpoint,
            CompleteTask {
                has_extracted_memory: true,
                dirty_targets: 0,
            },
        ) => Ok(Completed),
        (
            PrePublish,
            CompleteTask {
                has_extracted_memory: true,
                dirty_targets: 0,
            },
        ) => Ok(Completed),
        (
            _,
            CompleteTask {
                has_extracted_memory: false,
                ..
            },
        ) => Err("CompletionRequiresExtractedMemory"),
        (_, CompleteTask { dirty_targets, .. }) if dirty_targets > 0 => {
            Err("CompletionBlockedByDirtyTargets")
        }
        _ => Err("IllegalWorkflowStageTransition"),
    }
}

/// Epistemic maturity status of a taxonomy concept.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EpistemicStatus {
    Seed,
    Defined,
    Synthesized,
    Verified,
}

impl EpistemicStatus {
    /// Weight in basis points (0-10000).
    pub const fn weight_bps(self) -> u32 {
        match self {
            EpistemicStatus::Seed => 2500,
            EpistemicStatus::Defined => 5000,
            EpistemicStatus::Synthesized => 8000,
            EpistemicStatus::Verified => 10000,
        }
    }

    /// String representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            EpistemicStatus::Seed => "seed",
            EpistemicStatus::Defined => "defined",
            EpistemicStatus::Synthesized => "synthesized",
            EpistemicStatus::Verified => "verified",
        }
    }
}

/// Classifies epistemic status from four boolean pillars.
pub const fn classify_epistemic_status(
    has_definition: bool,
    has_taxonomy_link: bool,
    has_synthesis: bool,
    has_empirical_grounding: bool,
) -> EpistemicStatus {
    if !has_definition || !has_taxonomy_link {
        EpistemicStatus::Seed
    } else if !has_synthesis {
        EpistemicStatus::Defined
    } else if !has_empirical_grounding {
        EpistemicStatus::Synthesized
    } else {
        EpistemicStatus::Verified
    }
}

#[cfg(not(kani))]
struct TaxonomyGraph {
    indices: std::collections::BTreeMap<u32, usize>,
    adjacency: Vec<Vec<usize>>,
}

#[cfg(not(kani))]
impl TaxonomyGraph {
    fn new(edges: &[(u32, u32)]) -> Self {
        let mut indices = std::collections::BTreeMap::new();
        for &(u, v) in edges {
            for node in [u, v] {
                if !indices.contains_key(&node) {
                    let next = indices.len();
                    indices.insert(node, next);
                }
            }
        }
        let mut adjacency = vec![Vec::new(); indices.len()];
        for &(u, v) in edges {
            adjacency[indices[&u]].push(indices[&v]);
        }
        Self { indices, adjacency }
    }

    fn is_valid_dag(&self, edges: &[(u32, u32)]) -> bool {
        if edges.iter().any(|&(u, v)| u == v) {
            return false;
        }
        let mut indegree = vec![0usize; self.indices.len()];
        for &(u, v) in edges {
            indegree[self.indices[&v]] += 1;
            let _ = u;
        }
        let mut queue: Vec<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(node, &degree)| if degree == 0 { Some(node) } else { None })
            .collect();
        let mut processed = 0usize;
        while processed < queue.len() {
            let node = queue[processed];
            processed += 1;
            for &next in &self.adjacency[node] {
                indegree[next] -= 1;
                if indegree[next] == 0 {
                    queue.push(next);
                }
            }
        }
        processed == self.indices.len()
    }

    fn reachable_from(&self, start: u32) -> Vec<bool> {
        let mut visited = vec![false; self.indices.len()];
        let Some(&start) = self.indices.get(&start) else {
            return visited;
        };
        let mut queue = vec![start];
        visited[start] = true;
        let mut head = 0usize;
        while head < queue.len() {
            let node = queue[head];
            head += 1;
            for &next in &self.adjacency[node] {
                if !visited[next] {
                    visited[next] = true;
                    queue.push(next);
                }
            }
        }
        visited
    }

    fn is_reachable(
        &self,
        cache: &mut std::collections::BTreeMap<u32, Vec<bool>>,
        start: u32,
        target: u32,
    ) -> bool {
        let Some(&target) = self.indices.get(&target) else {
            return false;
        };
        cache
            .entry(start)
            .or_insert_with(|| self.reachable_from(start))[target]
    }
}

/// Validates that `broader_edges` form a DAG in O(V + E).
#[cfg(not(kani))]
pub fn validate_taxonomy_dag(broader_edges: &[(u32, u32)]) -> bool {
    TaxonomyGraph::new(broader_edges).is_valid_dag(broader_edges)
}

/// Validates SKOS disjointness against the transitive broader hierarchy.
#[cfg(not(kani))]
pub fn validate_skos_disjointness(
    broader_edges: &[(u32, u32)],
    related_edges: &[(u32, u32)],
    contrast_edges: &[(u32, u32)],
) -> bool {
    let graph = TaxonomyGraph::new(broader_edges);
    if !graph.is_valid_dag(broader_edges) {
        return false;
    }
    let mut reachability = std::collections::BTreeMap::new();
    for &(u, v) in related_edges.iter().chain(contrast_edges) {
        if u == v
            || graph.is_reachable(&mut reachability, u, v)
            || graph.is_reachable(&mut reachability, v, u)
        {
            return false;
        }
    }
    true
}

/// Deterministic bounded reachability used by Kani proofs.
#[cfg(kani)]
fn is_reachable_in_edges(edges: &[(u32, u32)], start: u32, target: u32) -> bool {
    #[cfg(kani)]
    const CAP: usize = 8;
    #[cfg(not(kani))]
    const CAP: usize = 128;

    let n = edges.len();
    if n == 0 {
        return false;
    }
    if n <= CAP {
        let mut used = [false; CAP];
        let mut queue = [0u32; CAP + 1];
        queue[0] = start;
        let mut head = 0usize;
        let mut tail = 1usize;
        let mut step = 0usize;
        while step <= n {
            if head < tail {
                let curr = queue[head];
                head += 1;
                let mut i = 0usize;
                while i < n {
                    if !used[i] && edges[i].0 == curr {
                        if edges[i].1 == target {
                            return true;
                        }
                        used[i] = true;
                        if tail <= CAP {
                            queue[tail] = edges[i].1;
                            tail += 1;
                        }
                    }
                    i += 1;
                }
            }
            step += 1;
        }
        return false;
    }
    #[cfg(not(kani))]
    {
        let mut used = vec![false; n];
        let mut queue = Vec::with_capacity(n + 1);
        queue.push(start);
        let mut head = 0usize;
        while head < queue.len() {
            let curr = queue[head];
            head += 1;
            let mut i = 0usize;
            while i < n {
                if !used[i] && edges[i].0 == curr {
                    if edges[i].1 == target {
                        return true;
                    }
                    used[i] = true;
                    queue.push(edges[i].1);
                }
                i += 1;
            }
        }
    }
    false
}

/// Validates the bounded DAG semantics exercised by Kani.
#[cfg(kani)]
pub fn validate_taxonomy_dag(broader_edges: &[(u32, u32)]) -> bool {
    let mut i = 0;
    while i < broader_edges.len() {
        let (u, v) = broader_edges[i];
        if u == v || is_reachable_in_edges(broader_edges, v, u) {
            return false;
        }
        i += 1;
    }
    true
}

/// Validates bounded SKOS disjointness semantics for Kani.
#[cfg(kani)]
pub fn validate_skos_disjointness(
    broader_edges: &[(u32, u32)],
    related_edges: &[(u32, u32)],
    contrast_edges: &[(u32, u32)],
) -> bool {
    if !validate_taxonomy_dag(broader_edges) {
        return false;
    }
    let mut i = 0;
    while i < related_edges.len() {
        let (u, v) = related_edges[i];
        if u == v
            || is_reachable_in_edges(broader_edges, u, v)
            || is_reachable_in_edges(broader_edges, v, u)
        {
            return false;
        }
        i += 1;
    }
    let mut j = 0;
    while j < contrast_edges.len() {
        let (u, v) = contrast_edges[j];
        if u == v
            || is_reachable_in_edges(broader_edges, u, v)
            || is_reachable_in_edges(broader_edges, v, u)
        {
            return false;
        }
        j += 1;
    }
    true
}

/// Computes epistemic coverage in basis points.
pub const fn compute_epistemic_coverage_bps(
    statuses: &[EpistemicStatus],
    unmapped_domain_count: u32,
) -> u32 {
    if statuses.is_empty() && unmapped_domain_count == 0 {
        return 0;
    }
    let mut sum_weights: u64 = 0;
    let mut i = 0;
    while i < statuses.len() {
        sum_weights = sum_weights.saturating_add(statuses[i].weight_bps() as u64);
        i += 1;
    }
    let denom: u64 = (statuses.len() as u64).saturating_add(unmapped_domain_count as u64);
    if denom == 0 {
        return 0;
    }
    let avg = sum_weights / denom;
    if avg > 10000 {
        10000
    } else {
        avg as u32
    }
}

/// Returns realization status gap in basis points.
pub const fn realization_status_gap_bps(status: &str) -> u32 {
    match status.as_bytes() {
        b"unimplemented" => 10000,
        b"partial" => 7500,
        b"unknown" => 6000,
        b"implemented" => 2500,
        b"external_only" => 0,
        _ => 6000,
    }
}

/// Computes frontier leverage score in basis points.
pub const fn compute_frontier_leverage_bps(
    axis_alignment_bps: u32,
    realization_gap_bps: u32,
    canonical_connectivity_count: u32,
    has_frontier_or_limitation: bool,
    has_references_or_comparables: bool,
) -> u32 {
    if realization_gap_bps == 0 || (realization_gap_bps <= 2500 && !has_frontier_or_limitation) {
        return 0;
    }
    let align = if axis_alignment_bps > 10000 {
        10000u64
    } else {
        axis_alignment_bps as u64
    };
    let gap = if realization_gap_bps > 10000 {
        10000u64
    } else {
        realization_gap_bps as u64
    };
    let conn_capped = if canonical_connectivity_count > 10 {
        10u64
    } else {
        canonical_connectivity_count as u64
    };
    let conn_bps = conn_capped * 1000;
    let frontier_bps = if has_frontier_or_limitation {
        10000u64
    } else {
        0u64
    };
    let cite_bps = if has_references_or_comparables {
        10000u64
    } else {
        0u64
    };
    let raw = (35 * align + 25 * gap + 20 * conn_bps + 10 * frontier_bps + 10 * cite_bps) / 100;
    if raw > 10000 {
        10000
    } else {
        raw as u32
    }
}
/// The commit evidence a WAL side the engine removed carries (`#228`).
///
/// Mirrors [`crate::store::wal_accounting::CommitEvidence`], but the kernel
/// owns its own copy so it stays dependency-free for Aeneas/Charon extraction
/// and so the Lean parity rows have a closed input space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelWalCommitEvidence {
    /// A commit frame was seen in the walk.
    CommitSeen,
    /// A sound walk saw no commit frame.
    NoCommit,
    /// The WAL carries no checksums, so the walk can prove nothing.
    Unverifiable,
    /// The bytes could not be attributed at all.
    Unreadable,
}

/// The accounting verdict for a WAL side the engine removed (`#228`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelWalVerdict {
    /// The WAL ended in an observed `CHECKPOINT` record: the engine applied it
    /// and only then retired the file.
    ReplayedObserved,
    /// The engine applied at least one record before it retired the file.
    ReplayedInferred,
    /// A verified walk proved a commit and the WAL is gone: the commit was
    /// never applied.
    CommittedLost,
    /// The bytes cannot prove that nothing was committed.
    UnknownUnverifiable,
    /// The bytes could not be attributed.
    UnknownUnreadable,
    /// A sound walk held no commit: nothing was lost.
    NothingCommitted,
}

/// Decides the accounting verdict for a WAL side the engine removed (`#228`).
///
/// The decision order is the recovery funnel's:
///
/// 1. an **observed** `CHECKPOINT` record — the engine applied that checkpoint
///    and only then retired the file, so the WAL was replayed;
/// 2. an applied-record count of at least one — the engine applied the records
///    before it retired the file, so the WAL was replayed;
/// 3. otherwise the commit evidence decides: a *proved* commit that is gone is
///    a committed loss, an unproved commit or an unverifiable WAL is unknown,
///    and a sound walk that held no commit lost nothing.
///
/// A removed WAL is never a replay without one of the two positive signals,
/// and the two positive signals always outrank the commit evidence: a WAL the
/// engine applied is a replay whatever its commit evidence says.
pub const fn evaluate_removed_wal_verdict(
    evidence: KernelWalCommitEvidence,
    commit_proved: bool,
    checkpoint_observed: bool,
    applied_at_least_one: bool,
) -> KernelWalVerdict {
    if checkpoint_observed {
        return KernelWalVerdict::ReplayedObserved;
    }
    if applied_at_least_one {
        return KernelWalVerdict::ReplayedInferred;
    }
    match evidence {
        KernelWalCommitEvidence::CommitSeen => {
            if commit_proved {
                KernelWalVerdict::CommittedLost
            } else {
                KernelWalVerdict::UnknownUnverifiable
            }
        }
        KernelWalCommitEvidence::NoCommit => KernelWalVerdict::NothingCommitted,
        KernelWalCommitEvidence::Unverifiable => KernelWalVerdict::UnknownUnverifiable,
        KernelWalCommitEvidence::Unreadable => KernelWalVerdict::UnknownUnreadable,
    }
}

/// Tag string for the removed-WAL verdict, matching the Lean parity rows.
pub const fn removed_wal_verdict_tag(verdict: KernelWalVerdict) -> &'static str {
    match verdict {
        KernelWalVerdict::ReplayedObserved => "replayed_observed",
        KernelWalVerdict::ReplayedInferred => "replayed_inferred",
        KernelWalVerdict::CommittedLost => "committed_lost",
        KernelWalVerdict::UnknownUnverifiable => "unknown_unverifiable",
        KernelWalVerdict::UnknownUnreadable => "unknown_unreadable",
        KernelWalVerdict::NothingCommitted => "nothing_committed",
    }
}

/// Tag string for the removed-WAL commit evidence, matching the Lean parity
/// rows.
pub const fn wal_commit_evidence_tag(evidence: KernelWalCommitEvidence) -> &'static str {
    match evidence {
        KernelWalCommitEvidence::CommitSeen => "commit_seen",
        KernelWalCommitEvidence::NoCommit => "no_commit",
        KernelWalCommitEvidence::Unverifiable => "unverifiable",
        KernelWalCommitEvidence::Unreadable => "unreadable",
    }
}

/// Hard upper bound for a working-set frame's charged bytes.
pub const WORKING_SET_MAX_FRAME_BYTES: u32 = 4096;

/// Maximum charged bytes permitted for a deterministic working-set stub.
pub const WORKING_SET_STUB_MAX_BYTES: u32 = 192;

/// Generational tier of a working-set node.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkingSetTier {
    Immortal,
    PinnedRoot,
    YoungGen,
    EvictedStub,
}

/// Pure working-set garbage-collection decision.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcAction {
    RetainFull,
    PromoteToYoungGen,
    DemoteToStub,
    RetainStub,
}

/// Inputs for one deterministic working-set eviction decision.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkingSetEvictionInput {
    pub tier: WorkingSetTier,
    pub turn_age: u32,
    pub max_idle_turns: u32,
    pub node_bytes: u32,
    pub projected_frame_bytes: u32,
    pub max_frame_bytes: u32,
    pub is_re_referenced: bool,
}

/// Applies the spec's first-match eviction precedence to one node.
/// Stub construction and byte accounting belong to the state layer.
pub const fn evaluate_working_set_eviction(input: WorkingSetEvictionInput) -> GcAction {
    match input.tier {
        WorkingSetTier::Immortal => GcAction::RetainFull,
        WorkingSetTier::EvictedStub => {
            if input.is_re_referenced && input.projected_frame_bytes <= input.max_frame_bytes {
                GcAction::PromoteToYoungGen
            } else {
                GcAction::RetainStub
            }
        }
        WorkingSetTier::YoungGen => {
            if (!input.is_re_referenced && input.turn_age > input.max_idle_turns)
                || input.projected_frame_bytes > input.max_frame_bytes
            {
                GcAction::DemoteToStub
            } else {
                GcAction::RetainFull
            }
        }
        WorkingSetTier::PinnedRoot => {
            if !input.is_re_referenced
                && input.turn_age > 0
                && input.projected_frame_bytes > input.max_frame_bytes
            {
                GcAction::DemoteToStub
            } else {
                GcAction::RetainFull
            }
        }
    }
}

/// KV-cache tier a working-set node projects into.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkingSetCacheTier {
    Tier0SystemPrefix,
    Tier1QuantizedHistory,
    Tier2TailDelta,
    EvictedHeapStub,
}

impl WorkingSetCacheTier {
    pub const fn as_tag(self) -> &'static str {
        match self {
            WorkingSetCacheTier::Tier0SystemPrefix => "tier0_system_prefix",
            WorkingSetCacheTier::Tier1QuantizedHistory => "tier1_quantized_history",
            WorkingSetCacheTier::Tier2TailDelta => "tier2_tail_delta",
            WorkingSetCacheTier::EvictedHeapStub => "evicted_heap_stub",
        }
    }
}

/// Routes a generational tier to its KV-cache projection. Tier 1 is reserved
/// for the state layer's folded stubs, never emitted by this pure decision.
pub const fn evaluate_working_set_cache_tier(
    tier: WorkingSetTier,
    has_system_channel: bool,
) -> WorkingSetCacheTier {
    match tier {
        WorkingSetTier::Immortal => {
            if has_system_channel {
                WorkingSetCacheTier::Tier0SystemPrefix
            } else {
                WorkingSetCacheTier::Tier2TailDelta
            }
        }
        WorkingSetTier::EvictedStub => WorkingSetCacheTier::EvictedHeapStub,
        WorkingSetTier::PinnedRoot | WorkingSetTier::YoungGen => {
            WorkingSetCacheTier::Tier2TailDelta
        }
    }
}

/// Action applied to one message while projecting the quantized history window.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkingSetStrideAction {
    RetainRawMessage,
    FoldIntoQuantizedStub,
    InvalidMessageIndex,
}

impl WorkingSetStrideAction {
    pub const fn as_tag(self) -> &'static str {
        match self {
            WorkingSetStrideAction::RetainRawMessage => "retain_raw_message",
            WorkingSetStrideAction::FoldIntoQuantizedStub => "fold_into_quantized_stub",
            WorkingSetStrideAction::InvalidMessageIndex => "invalid_message_index",
        }
    }
}

/// Inputs for one deterministic quantized-stride folding decision.
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkingSetStrideInput {
    pub total_messages: u32,
    pub message_index: u32,
    pub hot_tail_count: u32,
    pub stride: u32,
    pub is_protected_system_or_pinned: bool,
}

/// Largest message index eligible for folding, stepped down to a stride
/// boundary. A zero stride or a history fully covered by the hot tail yields
/// no foldable prefix.
pub const fn compute_working_set_quantized_frontier(
    total_messages: u32,
    hot_tail_count: u32,
    stride: u32,
) -> u32 {
    if stride == 0 || total_messages <= hot_tail_count {
        0
    } else {
        let foldable = total_messages - hot_tail_count;
        (foldable / stride) * stride
    }
}

/// First-match decision: invalid index, protected/stride-disabled/hot-tail
/// retention, then fold only indices strictly before the quantized frontier.
pub const fn evaluate_working_set_stride_fold(
    input: WorkingSetStrideInput,
) -> WorkingSetStrideAction {
    if input.message_index >= input.total_messages {
        WorkingSetStrideAction::InvalidMessageIndex
    } else if input.is_protected_system_or_pinned
        || input.stride == 0
        || input.total_messages <= input.hot_tail_count
    {
        WorkingSetStrideAction::RetainRawMessage
    } else if input.message_index
        < compute_working_set_quantized_frontier(
            input.total_messages,
            input.hot_tail_count,
            input.stride,
        )
    {
        WorkingSetStrideAction::FoldIntoQuantizedStub
    } else {
        WorkingSetStrideAction::RetainRawMessage
    }
}

// Unit tests for formal_kernel.rs – covering classify_epistemic_status, validate_taxonomy_dag, validate_skos_disjointness, compute_epistemic_coverage_bps, realization_status_gap_bps, compute_frontier_leverage_bps
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_kernel_owl2rl_rule_tags_cover_all_rules() {
        use KernelOwl2RlRuleId as R;
        assert_eq!(R::ALL.len(), 36);
        let extended = [
            (R::PrpFp, 30, "prp-fp", 3),
            (R::PrpIfp, 31, "prp-ifp", 3),
            (R::PrpIrp, 32, "prp-irp", 2),
            (R::PrpAsyp, 33, "prp-asyp", 3),
            (R::PrpPdw, 34, "prp-pdw", 3),
            (R::ClsCom, 35, "cls-com", 3),
        ];
        for (rule, tag, name, min_premises) in extended {
            assert_eq!(kernel_rule_tag(rule), tag, "tag for {name}");
            assert_eq!(kernel_rule_from_tag(tag), Some(rule), "from_tag {tag}");
            assert_eq!(owl2rl_rule_tag(rule), name);
            assert_eq!(rule.min_premise_count(), min_premises, "min for {name}");
            assert_eq!(rule.expected_premise_count(), min_premises);
        }
        for (tag, rule) in R::ALL.iter().enumerate() {
            assert_eq!(kernel_rule_tag(*rule), tag as u8);
            assert_eq!(kernel_rule_from_tag(tag as u8), Some(*rule));
        }
        assert_eq!(kernel_rule_from_tag(36), None);
        assert_eq!(kernel_rule_from_tag(255), None);
    }

    #[test]
    fn test_classify_epistemic_status() {
        assert_eq!(
            classify_epistemic_status(false, false, false, false),
            EpistemicStatus::Seed
        );
        assert_eq!(
            classify_epistemic_status(true, false, false, false),
            EpistemicStatus::Seed
        );
        assert_eq!(
            classify_epistemic_status(true, true, false, false),
            EpistemicStatus::Defined
        );
        assert_eq!(
            classify_epistemic_status(true, true, true, false),
            EpistemicStatus::Synthesized
        );
        assert_eq!(
            classify_epistemic_status(true, true, true, true),
            EpistemicStatus::Verified
        );
        // Monotonic progression as pillars are added
        assert!(EpistemicStatus::Seed < classify_epistemic_status(true, true, false, false));
        assert!(EpistemicStatus::Defined < classify_epistemic_status(true, true, true, false));
        assert!(EpistemicStatus::Synthesized < classify_epistemic_status(true, true, true, true));
        assert_eq!(EpistemicStatus::Verified.as_str(), "verified");
    }

    #[test]
    fn test_validate_taxonomy_dag() {
        assert!(!validate_taxonomy_dag(&[(1, 1)]));
        assert!(validate_taxonomy_dag(&[(1, 2)]));
        assert!(!validate_taxonomy_dag(&[(1, 2), (2, 1)]));
        assert!(!validate_taxonomy_dag(&[(1, 2), (2, 3), (3, 1)]));
        assert!(validate_taxonomy_dag(&[(1, 2), (1, 3), (2, 4), (3, 4)]));
    }

    #[test]
    fn test_validate_taxonomy_dag_duplicate_and_disconnected_edges() {
        assert!(validate_taxonomy_dag(&[(1, 2), (1, 2), (10, 11)]));
        assert!(!validate_taxonomy_dag(&[
            (1, 2),
            (1, 2),
            (10, 11),
            (11, 12),
            (12, 10),
        ]));
        assert!(validate_taxonomy_dag(&[]));
    }

    #[test]
    fn test_validate_taxonomy_dag_long_chain_is_linear() {
        let edges: Vec<(u32, u32)> = (0..2_000).map(|n| (n, n + 1)).collect();
        let start = std::time::Instant::now();
        assert!(validate_taxonomy_dag(&edges));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "2,000-edge DAG validation regressed to quadratic reachability: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_validate_taxonomy_dag_large_and_sparse() {
        let chain: Vec<(u32, u32)> = (0..5_000).map(|n| (n, n + 1)).collect();
        assert!(validate_taxonomy_dag(&chain));
        let mut cycle = chain;
        cycle.push((5_000, 0));
        assert!(!validate_taxonomy_dag(&cycle));
        assert!(validate_taxonomy_dag(&[(1_000_000, 1_000_001)]));
        assert!(!validate_taxonomy_dag(&[
            (1_000_000, 1_000_001),
            (1_000_001, 1_000_000),
        ]));
        assert!(!validate_taxonomy_dag(&[(u32::MAX, u32::MAX)]));
    }

    #[test]
    fn test_validate_skos_disjointness_reuses_reachability() {
        let mut broader = Vec::new();
        for base in [0, 10_000] {
            broader.extend((0..2_000).map(|n| (base + n, base + n + 1)));
        }
        let related: Vec<(u32, u32)> = (0..20_000)
            .map(|n| {
                if n % 2 == 0 {
                    (0, 10_000 + (n % 2_000))
                } else {
                    (10_000, n % 2_000)
                }
            })
            .collect();
        let start = std::time::Instant::now();
        assert!(validate_skos_disjointness(&broader, &related, &[]));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "disjointness restarted reachability for every pair: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_validate_skos_disjointness() {
        // direct overlap broader == related -> violation -> false
        assert!(!validate_skos_disjointness(&[(0, 1)], &[(0, 1)], &[]));
        // transitive violation: broader 0->1->2, related (0,2) comparable -> false
        assert!(!validate_skos_disjointness(
            &[(0, 1), (1, 2)],
            &[(0, 2)],
            &[]
        ));
        // reverse transitive violation: related (2,0), 2 reachable from 0 -> false
        assert!(!validate_skos_disjointness(
            &[(0, 1), (1, 2)],
            &[(2, 0)],
            &[]
        ));
        // unrelated distinct pair -> true
        assert!(validate_skos_disjointness(&[(0, 1)], &[(2, 3)], &[]));
        // empty related/contrast with broader -> true
        assert!(validate_skos_disjointness(&[(0, 1)], &[], &[]));
        // contrast overlapping -> false
        assert!(!validate_skos_disjointness(&[(0, 1)], &[], &[(0, 1)]));
        // contrast trans violation -> false
        assert!(!validate_skos_disjointness(
            &[(0, 1), (1, 2)],
            &[],
            &[(0, 2)]
        ));
        // Reverse transitive contrast and unknown endpoint IDs.
        assert!(!validate_skos_disjointness(
            &[(0, 1), (1, 2)],
            &[],
            &[(2, 0)]
        ));
        assert!(validate_skos_disjointness(
            &[(0, 1), (1, 2)],
            &[(90, 91)],
            &[(92, 93)]
        ));
    }

    #[test]
    fn test_validate_skos_disjointness_cycle_guard() {
        assert!(!validate_skos_disjointness(
            &[(0, 1), (1, 2), (2, 0)],
            &[],
            &[]
        ));
        assert!(!validate_skos_disjointness(&[(0, 1), (1, 0)], &[], &[]));
        assert!(!validate_skos_disjointness(&[(0, 0)], &[], &[]));
    }

    #[test]
    fn test_compute_epistemic_coverage_bps() {
        assert_eq!(compute_epistemic_coverage_bps(&[], 0), 0);
        assert_eq!(compute_epistemic_coverage_bps(&[], 5), 0);
        assert_eq!(
            compute_epistemic_coverage_bps(&[EpistemicStatus::Seed], 0),
            2500
        );
        assert_eq!(
            compute_epistemic_coverage_bps(
                &[EpistemicStatus::Verified, EpistemicStatus::Verified],
                0
            ),
            10000
        );
        assert_eq!(
            compute_epistemic_coverage_bps(&[EpistemicStatus::Seed, EpistemicStatus::Verified], 0),
            6250
        );
        assert_eq!(
            compute_epistemic_coverage_bps(&[EpistemicStatus::Seed; 3], 0),
            2500
        );
        assert_eq!(
            compute_epistemic_coverage_bps(&[EpistemicStatus::Seed, EpistemicStatus::Seed], 1),
            1666
        );
    }

    #[test]
    fn test_realization_status_gap_bps() {
        assert_eq!(realization_status_gap_bps("unimplemented"), 10000);
        assert_eq!(realization_status_gap_bps("partial"), 7500);
        assert_eq!(realization_status_gap_bps("unknown"), 6000);
        assert_eq!(realization_status_gap_bps("implemented"), 2500);
        assert_eq!(realization_status_gap_bps("external_only"), 0);
        assert_eq!(realization_status_gap_bps("unknown_status"), 6000);
        assert_eq!(realization_status_gap_bps("UNIMPLEMENTED"), 6000);
    }

    #[test]
    fn test_realization_status_gap_bps_const_context() {
        const GAP: u32 = realization_status_gap_bps("implemented");
        assert_eq!(GAP, 2500);
    }

    #[test]
    fn test_compute_frontier_leverage_bps() {
        assert_eq!(compute_frontier_leverage_bps(5000, 0, 3, true, true), 0);
        assert_eq!(
            compute_frontier_leverage_bps(5000, 2500, 3, false, false),
            0
        );
        assert_eq!(
            compute_frontier_leverage_bps(5000, 2500, 3, true, true),
            4975
        );
        assert_eq!(
            compute_frontier_leverage_bps(20000, 20000, 3, true, true),
            8600
        );
        assert_eq!(
            compute_frontier_leverage_bps(20000, 20000, 3, false, false),
            6600
        );
    }

    #[test]
    fn workflow_stage_transition_legal_path() {
        use KernelWorkflowEvent::*;
        use KernelWorkflowStage::*;
        assert_eq!(
            evaluate_workflow_stage_transition(Unpreflighted, LoadContext),
            Ok(ContextLoaded)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(ContextLoaded, LoadContext),
            Ok(ContextLoaded)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                ContextLoaded,
                ClaimTask {
                    has_valid_scope: true
                }
            ),
            Ok(Claimed)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Claimed,
                Mutate {
                    mutations_since_note_after: 2,
                    breath_limit: 5
                }
            ),
            Ok(Mutating)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Mutating,
                Mutate {
                    mutations_since_note_after: 5,
                    breath_limit: 5
                }
            ),
            Ok(BreathRequired)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(BreathRequired, RecordBreathNote),
            Ok(Mutating)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Mutating,
                TriggerPreCheckpoint { has_receipt: true }
            ),
            Ok(PreCheckpoint)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                PreCheckpoint,
                TriggerPrePublish {
                    task_gate_ok: true,
                    doc_gate_ok: true
                }
            ),
            Ok(PrePublish)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(PrePublish, PublishPassed),
            Ok(Mutating)
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Mutating,
                CompleteTask {
                    has_extracted_memory: true,
                    dirty_targets: 0
                }
            ),
            Ok(Completed)
        );
    }

    #[test]
    fn workflow_stage_transition_guard_rejections() {
        use KernelWorkflowEvent::*;
        use KernelWorkflowStage::*;
        assert_eq!(
            evaluate_workflow_stage_transition(
                BreathRequired,
                Mutate {
                    mutations_since_note_after: 0,
                    breath_limit: 5
                }
            ),
            Err("BreathNoteRequiredBeforeFurtherMutation")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Claimed,
                TriggerPrePublish {
                    task_gate_ok: false,
                    doc_gate_ok: true
                }
            ),
            Err("PublishBlockedByTaskGate")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Claimed,
                TriggerPrePublish {
                    task_gate_ok: true,
                    doc_gate_ok: false
                }
            ),
            Err("PublishBlockedByDocumentationGate")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Claimed,
                CompleteTask {
                    has_extracted_memory: false,
                    dirty_targets: 0
                }
            ),
            Err("CompletionRequiresExtractedMemory")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Claimed,
                CompleteTask {
                    has_extracted_memory: true,
                    dirty_targets: 3
                }
            ),
            Err("CompletionBlockedByDirtyTargets")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Unpreflighted,
                ClaimTask {
                    has_valid_scope: true
                }
            ),
            Err("PreflightRequiredBeforeClaim")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                ContextLoaded,
                Mutate {
                    mutations_since_note_after: 0,
                    breath_limit: 5
                }
            ),
            Err("ClaimedTaskRequiredBeforeMutation")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                Claimed,
                TriggerPreCheckpoint { has_receipt: false }
            ),
            Err("CheckpointRequiresValidReceipt")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(
                ContextLoaded,
                ClaimTask {
                    has_valid_scope: false
                }
            ),
            Err("ClaimRequiresValidWorkspaceScope")
        );
        assert_eq!(
            evaluate_workflow_stage_transition(Completed, LoadContext),
            Err("IllegalWorkflowStageTransition")
        );
    }

    fn working_set_input(
        tier: WorkingSetTier,
        turn_age: u32,
        max_idle_turns: u32,
        node_bytes: u32,
        projected_frame_bytes: u32,
        max_frame_bytes: u32,
        is_re_referenced: bool,
    ) -> WorkingSetEvictionInput {
        WorkingSetEvictionInput {
            tier,
            turn_age,
            max_idle_turns,
            node_bytes,
            projected_frame_bytes,
            max_frame_bytes,
            is_re_referenced,
        }
    }

    #[test]
    fn working_set_immortal_overflow_retains_full() {
        let input = working_set_input(
            WorkingSetTier::Immortal,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            0,
            false,
        );
        assert_eq!(evaluate_working_set_eviction(input), GcAction::RetainFull);
    }

    #[test]
    fn working_set_page_fault_promotes_only_when_fits() {
        for (projected, expected) in [
            (0u32, GcAction::PromoteToYoungGen),
            (WORKING_SET_MAX_FRAME_BYTES, GcAction::PromoteToYoungGen),
            (WORKING_SET_MAX_FRAME_BYTES + 1, GcAction::RetainStub),
            (u32::MAX, GcAction::RetainStub),
        ] {
            assert_eq!(
                evaluate_working_set_eviction(working_set_input(
                    WorkingSetTier::EvictedStub,
                    4,
                    3,
                    256,
                    projected,
                    WORKING_SET_MAX_FRAME_BYTES,
                    true,
                )),
                expected
            );
        }
        assert_eq!(
            evaluate_working_set_eviction(working_set_input(
                WorkingSetTier::EvictedStub,
                4,
                3,
                256,
                0,
                WORKING_SET_MAX_FRAME_BYTES,
                false,
            )),
            GcAction::RetainStub
        );
    }

    #[test]
    fn working_set_ttl_equality_retains_and_expiry_demotes() {
        for (turn_age, expected) in [
            (3u32, GcAction::RetainFull),
            (4, GcAction::DemoteToStub),
            (u32::MAX, GcAction::DemoteToStub),
        ] {
            assert_eq!(
                evaluate_working_set_eviction(working_set_input(
                    WorkingSetTier::YoungGen,
                    turn_age,
                    3,
                    256,
                    0,
                    WORKING_SET_MAX_FRAME_BYTES,
                    false,
                )),
                expected
            );
        }
        assert_eq!(
            evaluate_working_set_eviction(working_set_input(
                WorkingSetTier::YoungGen,
                u32::MAX,
                u32::MAX,
                256,
                0,
                WORKING_SET_MAX_FRAME_BYTES,
                false,
            )),
            GcAction::RetainFull
        );
    }

    #[test]
    fn working_set_pinned_root_pressure_respects_current_turn() {
        for (turn_age, is_re_referenced, expected) in [
            (0u32, false, GcAction::RetainFull),
            (1, true, GcAction::RetainFull),
            (1, false, GcAction::DemoteToStub),
            (u32::MAX, false, GcAction::DemoteToStub),
        ] {
            assert_eq!(
                evaluate_working_set_eviction(working_set_input(
                    WorkingSetTier::PinnedRoot,
                    turn_age,
                    0,
                    256,
                    WORKING_SET_MAX_FRAME_BYTES + 1,
                    WORKING_SET_MAX_FRAME_BYTES,
                    is_re_referenced,
                )),
                expected
            );
        }
    }

    #[test]
    fn working_set_zero_budget_is_total() {
        for tier in [
            WorkingSetTier::Immortal,
            WorkingSetTier::PinnedRoot,
            WorkingSetTier::YoungGen,
            WorkingSetTier::EvictedStub,
        ] {
            let action =
                evaluate_working_set_eviction(working_set_input(tier, 0, 0, 0, 0, 0, false));
            let expected = match tier {
                WorkingSetTier::Immortal | WorkingSetTier::PinnedRoot => GcAction::RetainFull,
                WorkingSetTier::YoungGen => GcAction::RetainFull,
                WorkingSetTier::EvictedStub => GcAction::RetainStub,
            };
            assert_eq!(action, expected);
        }
    }

    #[test]
    fn working_set_maximum_integer_inputs() {
        assert_eq!(
            evaluate_working_set_eviction(working_set_input(
                WorkingSetTier::YoungGen,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                false,
            )),
            GcAction::RetainFull
        );
        assert_eq!(
            evaluate_working_set_eviction(working_set_input(
                WorkingSetTier::YoungGen,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                u32::MAX - 1,
                false,
            )),
            GcAction::DemoteToStub
        );
        assert_eq!(
            evaluate_working_set_eviction(working_set_input(
                WorkingSetTier::PinnedRoot,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                0,
                false,
            )),
            GcAction::DemoteToStub
        );
        assert_eq!(
            evaluate_working_set_eviction(working_set_input(
                WorkingSetTier::EvictedStub,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                true,
            )),
            GcAction::PromoteToYoungGen
        );
    }

    #[test]
    fn working_set_cache_tier_routes_immortal_to_system_prefix() {
        assert_eq!(
            evaluate_working_set_cache_tier(WorkingSetTier::Immortal, true),
            WorkingSetCacheTier::Tier0SystemPrefix
        );
        assert_eq!(
            evaluate_working_set_cache_tier(WorkingSetTier::Immortal, false),
            WorkingSetCacheTier::Tier2TailDelta
        );
        assert_eq!(
            evaluate_working_set_cache_tier(WorkingSetTier::PinnedRoot, true),
            WorkingSetCacheTier::Tier2TailDelta
        );
        assert_eq!(
            evaluate_working_set_cache_tier(WorkingSetTier::YoungGen, true),
            WorkingSetCacheTier::Tier2TailDelta
        );
        assert_eq!(
            evaluate_working_set_cache_tier(WorkingSetTier::EvictedStub, true),
            WorkingSetCacheTier::EvictedHeapStub
        );
        assert_eq!(
            WorkingSetCacheTier::Tier0SystemPrefix.as_tag(),
            "tier0_system_prefix"
        );
        assert_eq!(
            WorkingSetCacheTier::Tier1QuantizedHistory.as_tag(),
            "tier1_quantized_history"
        );
        assert_eq!(
            WorkingSetCacheTier::Tier2TailDelta.as_tag(),
            "tier2_tail_delta"
        );
        assert_eq!(
            WorkingSetCacheTier::EvictedHeapStub.as_tag(),
            "evicted_heap_stub"
        );
    }

    #[test]
    fn working_set_stride_fold_preserves_hot_tail_and_quantizes_frontier() {
        assert_eq!(compute_working_set_quantized_frontier(20, 12, 8), 8);
        assert_eq!(compute_working_set_quantized_frontier(27, 12, 8), 8);
        assert_eq!(compute_working_set_quantized_frontier(28, 12, 8), 16);
        assert_eq!(compute_working_set_quantized_frontier(20, 12, 0), 0);
        assert_eq!(compute_working_set_quantized_frontier(12, 12, 8), 0);
        let stride_input = |total, index, hot, stride, protected| WorkingSetStrideInput {
            total_messages: total,
            message_index: index,
            hot_tail_count: hot,
            stride,
            is_protected_system_or_pinned: protected,
        };
        assert_eq!(
            evaluate_working_set_stride_fold(stride_input(20, 20, 12, 8, false)),
            WorkingSetStrideAction::InvalidMessageIndex
        );
        assert_eq!(
            evaluate_working_set_stride_fold(stride_input(20, 7, 12, 8, false)),
            WorkingSetStrideAction::FoldIntoQuantizedStub
        );
        assert_eq!(
            evaluate_working_set_stride_fold(stride_input(20, 16, 12, 8, false)),
            WorkingSetStrideAction::RetainRawMessage
        );
        assert_eq!(
            evaluate_working_set_stride_fold(stride_input(20, 7, 12, 8, true)),
            WorkingSetStrideAction::RetainRawMessage
        );
        assert_eq!(
            evaluate_working_set_stride_fold(stride_input(20, 7, 12, 0, false)),
            WorkingSetStrideAction::RetainRawMessage
        );
        assert_eq!(
            WorkingSetStrideAction::RetainRawMessage.as_tag(),
            "retain_raw_message"
        );
        assert_eq!(
            WorkingSetStrideAction::FoldIntoQuantizedStub.as_tag(),
            "fold_into_quantized_stub"
        );
        assert_eq!(
            WorkingSetStrideAction::InvalidMessageIndex.as_tag(),
            "invalid_message_index"
        );
    }

    #[test]
    fn data_connector_gate_parity() {
        // Test Pre-Gate Verdicts
        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: true,
                op: KernelConnectorOp::RegisterPointer,
                pool_writable: false,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 0,
                max_slice_rows: 100,
                requested_bytes: 0,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 0,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::AllowPreRegister
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: false,
                rebac_allowed: true,
                op: KernelConnectorOp::ResolveSlice,
                pool_writable: true,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 0,
                max_slice_rows: 100,
                requested_bytes: 0,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 0,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::DenyUnregisteredConnector
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: false,
                op: KernelConnectorOp::ResolveSlice,
                pool_writable: true,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 0,
                max_slice_rows: 100,
                requested_bytes: 0,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 0,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::DenyRebacAccess
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: true,
                op: KernelConnectorOp::ApplyWriteBack,
                pool_writable: false,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 0,
                max_slice_rows: 100,
                requested_bytes: 0,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 0,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::DenyReadOnlyPool
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: true,
                op: KernelConnectorOp::ApplyWriteBack,
                pool_writable: true,
                receipt_state: KernelActionReceiptState::ActiveBound,
                requested_rows: 0,
                max_slice_rows: 100,
                requested_bytes: 0,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 0,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::AllowPreWriteBack
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: true,
                op: KernelConnectorOp::ResolveSlice,
                pool_writable: true,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 101,
                max_slice_rows: 100,
                requested_bytes: 0,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 0,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::DenySliceLimitExceeded
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: true,
                op: KernelConnectorOp::ResolveSlice,
                pool_writable: true,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 1,
                max_slice_rows: 100,
                requested_bytes: 1,
                max_slice_bytes: 1000,
                clock_skew_future: true,
                age_secs: 0,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::DenyClockSkewFuture
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: true,
                op: KernelConnectorOp::ResolveSlice,
                pool_writable: true,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 1,
                max_slice_rows: 100,
                requested_bytes: 1,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 1000,
                max_staleness_secs: 0,
            }),
            KernelConnectorPreVerdict::AllowPreResolve
        );

        assert_eq!(
            evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: true,
                rebac_allowed: true,
                op: KernelConnectorOp::ResolveSlice,
                pool_writable: true,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 1,
                max_slice_rows: 100,
                requested_bytes: 1,
                max_slice_bytes: 1000,
                clock_skew_future: false,
                age_secs: 1000,
                max_staleness_secs: 1,
            }),
            KernelConnectorPreVerdict::DenyPointerStale
        );

        // Test Post-Gate Verdicts
        assert_eq!(
            evaluate_connector_post_gate(KernelConnectorPostGateInput {
                op: KernelConnectorOp::ResolveSlice,
                observed_rows: 0,
                max_slice_rows: 100,
                observed_bytes: 0,
                max_slice_bytes: 1000,
                source_digest_matches: true,
                cas_expected_matches: true,
            }),
            KernelConnectorPostVerdict::AllowPostOutput
        );

        assert_eq!(
            evaluate_connector_post_gate(KernelConnectorPostGateInput {
                op: KernelConnectorOp::ResolveSlice,
                observed_rows: 101,
                max_slice_rows: 100,
                observed_bytes: 0,
                max_slice_bytes: 1000,
                source_digest_matches: true,
                cas_expected_matches: true,
            }),
            KernelConnectorPostVerdict::DenyObservedBoundsExceeded
        );

        assert_eq!(
            evaluate_connector_post_gate(KernelConnectorPostGateInput {
                op: KernelConnectorOp::ResolveSlice,
                observed_rows: 0,
                max_slice_rows: 100,
                observed_bytes: 0,
                max_slice_bytes: 1000,
                source_digest_matches: false,
                cas_expected_matches: true,
            }),
            KernelConnectorPostVerdict::DenySourceDigestMismatch
        );

        assert_eq!(
            evaluate_connector_post_gate(KernelConnectorPostGateInput {
                op: KernelConnectorOp::ApplyWriteBack,
                observed_rows: 0,
                max_slice_rows: 100,
                observed_bytes: 0,
                max_slice_bytes: 1000,
                source_digest_matches: true,
                cas_expected_matches: false,
            }),
            KernelConnectorPostVerdict::DenyCasConflict
        );

        assert_eq!(
            evaluate_connector_post_gate(KernelConnectorPostGateInput {
                op: KernelConnectorOp::ApplyWriteBack,
                observed_rows: 0,
                max_slice_rows: 100,
                observed_bytes: 0,
                max_slice_bytes: 1000,
                source_digest_matches: true,
                cas_expected_matches: true,
            }),
            KernelConnectorPostVerdict::AllowPostOutput
        );
    }

    #[test]
    fn test_build_resolve_post_gate_input_caps_at_min_of_requested_and_schema() {
        // Observed rows above u32::MAX saturate instead of truncating via `as u32`.
        let saturated =
            build_resolve_post_gate_input((u32::MAX as usize) + 1, 10, 10, 64, 256, 1024, true);
        assert_eq!(saturated.observed_rows, u32::MAX);
        assert_eq!(saturated.max_slice_rows, 10);
        assert_eq!(saturated.observed_bytes, 64);
        assert_eq!(saturated.max_slice_bytes, 256);

        // The effective row cap is min(requested, schema), so an over-broad
        // request cannot widen the schema cap.
        let capped = build_resolve_post_gate_input(5, 2, 10, 32, 256, 1024, true);
        assert_eq!(capped.observed_rows, 5);
        assert_eq!(capped.max_slice_rows, 2);
        assert_eq!(capped.max_slice_bytes, 256);
        assert_eq!(
            evaluate_connector_post_gate(capped),
            KernelConnectorPostVerdict::DenyObservedBoundsExceeded
        );
    }

    #[test]
    fn test_build_writeback_post_gate_input_separates_pointer_digest_and_cas() {
        let digest_mismatch = build_writeback_post_gate_input(10, 1024, false, true);
        assert!(!digest_mismatch.source_digest_matches);
        assert!(digest_mismatch.cas_expected_matches);
        assert_eq!(
            evaluate_connector_post_gate(digest_mismatch),
            KernelConnectorPostVerdict::DenySourceDigestMismatch
        );

        let cas_mismatch = build_writeback_post_gate_input(10, 1024, true, false);
        assert!(cas_mismatch.source_digest_matches);
        assert!(!cas_mismatch.cas_expected_matches);
        assert_eq!(
            evaluate_connector_post_gate(cas_mismatch),
            KernelConnectorPostVerdict::DenyCasConflict
        );

        let ok = build_writeback_post_gate_input(10, 1024, true, true);
        assert_eq!(
            evaluate_connector_post_gate(ok),
            KernelConnectorPostVerdict::AllowPostOutput
        );
    }

    #[test]
    fn test_compute_procedure_next_due_saturates_and_rejects_non_positive_cadence() {
        assert_eq!(
            compute_procedure_next_due(1_000, Some(0), Some(i64::MAX), None, None),
            i64::MAX
        );
        assert_eq!(
            compute_procedure_next_due(1_000, Some(0), Some(0), None, None),
            1_000
        );
        assert_eq!(
            compute_procedure_next_due(1_000, Some(0), Some(-5), None, None),
            1_000
        );
        assert_eq!(
            compute_procedure_next_due(1_000, Some(0), None, Some(i64::MAX), None),
            i64::MAX
        );
        // Negative session elapsed clamps to zero rather than shifting backwards.
        assert_eq!(
            compute_procedure_next_due(1_000, Some(1000), None, Some(2), Some(-3)),
            1_000
        );
        assert_eq!(
            compute_procedure_next_due(1_000, Some(1000), None, Some(2), Some(3)),
            1_000 + 3 * PROCEDURE_SESSION_ESTIMATE_SECONDS
        );
    }
    #[test]
    fn test_build_resolve_post_gate_input() {
        let input = build_resolve_post_gate_input(5, 10, 100, 100, 500, 1000, true);
        assert_eq!(input.op, KernelConnectorOp::ResolveSlice);
        assert_eq!(input.observed_rows, 5);
        assert_eq!(input.max_slice_rows, 10);
        assert_eq!(input.observed_bytes, 100);
        assert_eq!(input.max_slice_bytes, 500);
        assert!(input.source_digest_matches);
        assert!(input.cas_expected_matches);

        let input =
            build_resolve_post_gate_input((u32::MAX as usize) + 100, 10, 100, 100, 500, 1000, true);
        assert_eq!(input.observed_rows, u32::MAX);

        let input = build_resolve_post_gate_input(5, 50, 30, 100, 500, 1000, true);
        assert_eq!(input.max_slice_rows, 30);

        let input = build_resolve_post_gate_input(5, 10, 100, 100, 2000, 1000, true);
        assert_eq!(input.max_slice_bytes, 1000);
    }

    #[test]
    fn test_build_writeback_post_gate_input() {
        let input = build_writeback_post_gate_input(100, 1000, true, true);
        assert_eq!(input.op, KernelConnectorOp::ApplyWriteBack);
        assert_eq!(input.observed_rows, 0);
        assert_eq!(input.max_slice_rows, 100);
        assert_eq!(input.observed_bytes, 0);
        assert_eq!(input.max_slice_bytes, 1000);
        assert!(input.source_digest_matches);
        assert!(input.cas_expected_matches);

        let input = build_writeback_post_gate_input(100, 1000, false, true);
        assert!(!input.source_digest_matches);
        assert!(input.cas_expected_matches);

        let input = build_writeback_post_gate_input(100, 1000, true, false);
        assert!(input.source_digest_matches);
        assert!(!input.cas_expected_matches);

        let input = build_writeback_post_gate_input(100, 1000, false, false);
        assert!(!input.source_digest_matches);
        assert!(!input.cas_expected_matches);
    }

    #[test]
    fn test_compute_procedure_next_due() {
        const NOW: i64 = 1_000_000;
        const LAST: i64 = 900_000;

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), Some(7), None, None),
            LAST.saturating_add(7 * PROCEDURE_DAY_SECONDS)
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), Some(0), None, None),
            NOW
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), Some(-5), None, None),
            NOW
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), Some(i64::MAX), None, None),
            i64::MAX
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, Some(5), None),
            LAST.saturating_add(4 * PROCEDURE_SESSION_ESTIMATE_SECONDS)
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, Some(5), Some(10)),
            LAST.saturating_add(10 * PROCEDURE_SESSION_ESTIMATE_SECONDS)
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, Some(1), None),
            NOW
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, Some(0), None),
            NOW
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, Some(-3), None),
            NOW
        );

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, Some(i64::MAX), None),
            i64::MAX
        );

        assert_eq!(
            compute_procedure_next_due(NOW, None, Some(7), None, None),
            NOW
        );
        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, None, None),
            NOW
        );
        assert_eq!(compute_procedure_next_due(NOW, None, None, None, None), NOW);

        assert_eq!(
            compute_procedure_next_due(NOW, Some(LAST), None, Some(5), Some(-10)),
            LAST
        );
    }

    #[test]
    fn main_decisions_are_unchanged() {
        use KernelTaskStatus::*;
        // Main's 24 TASK_CLAIM rows: (status, same_session, age case, main's tag).
        // Age cases: "none" (missing timestamp), "live" (1800s), "stale" (3601s).
        let main_rows: [(KernelTaskStatus, bool, &str, &str); 24] = [
            (Open, false, "none", "claim_from_open"),
            (Open, false, "live", "claim_from_open"),
            (Open, false, "stale", "claim_from_open"),
            (Open, true, "none", "claim_from_open"),
            (Open, true, "live", "claim_from_open"),
            (Open, true, "stale", "claim_from_open"),
            (InProgress, false, "none", "takeover_stale_holder"),
            (InProgress, false, "live", "refuse_live_holder"),
            (InProgress, false, "stale", "takeover_stale_holder"),
            (InProgress, true, "none", "idempotent_same_session"),
            (InProgress, true, "live", "idempotent_same_session"),
            (InProgress, true, "stale", "idempotent_same_session"),
            (Blocked, false, "none", "delegate_to_fsm"),
            (Blocked, false, "live", "delegate_to_fsm"),
            (Blocked, false, "stale", "delegate_to_fsm"),
            (Blocked, true, "none", "delegate_to_fsm"),
            (Blocked, true, "live", "delegate_to_fsm"),
            (Blocked, true, "stale", "delegate_to_fsm"),
            (Done, false, "none", "delegate_to_fsm"),
            (Done, false, "live", "delegate_to_fsm"),
            (Done, false, "stale", "delegate_to_fsm"),
            (Done, true, "none", "delegate_to_fsm"),
            (Done, true, "live", "delegate_to_fsm"),
            (Done, true, "stale", "delegate_to_fsm"),
        ];
        for (status, same_session, age, expected) in main_rows {
            let relation = if same_session {
                KernelHolderRelation::Caller
            } else {
                KernelHolderRelation::Other
            };
            let state = if age == "live" {
                KernelClaimState::Live
            } else {
                KernelClaimState::Stale
            };
            assert_eq!(
                claim_decision_tag(evaluate_claim_decision(
                    status, relation, state, false, false, false
                )),
                expected,
                "{status:?} same_session={same_session} age={age}"
            );
        }
        // Main refuses a live claim whose holder recorded no session.
        assert_eq!(
            evaluate_claim_decision(
                InProgress,
                KernelHolderRelation::Unheld,
                KernelClaimState::Live,
                false,
                false,
                false
            ),
            KernelClaimDecision::RefuseLiveHolder
        );
    }

    #[test]
    fn the_holders_session_revives_its_ended_claim() {
        assert_eq!(
            evaluate_claim_decision(
                KernelTaskStatus::InProgress,
                KernelHolderRelation::Caller,
                KernelClaimState::EndedByHolderSession,
                false,
                false,
                false
            ),
            KernelClaimDecision::ReviveOwnEnded
        );
        for relation in [KernelHolderRelation::Unheld, KernelHolderRelation::Other] {
            assert_ne!(
                evaluate_claim_decision(
                    KernelTaskStatus::InProgress,
                    relation,
                    KernelClaimState::EndedByHolderSession,
                    false,
                    false,
                    false
                ),
                KernelClaimDecision::ReviveOwnEnded
            );
        }
    }

    #[test]
    fn handover_outside_grace_refused() {
        use KernelClaimState as S;
        for secs in [None, Some(0), Some(61)] {
            assert!(!handover_allowed(S::Live, secs, 60), "live {secs:?}");
        }
        assert!(handover_allowed(S::EndedByHolderSession, Some(0), 60));
        assert!(handover_allowed(S::EndedByHolderSession, Some(60), 60));
        assert!(!handover_allowed(S::EndedByHolderSession, Some(61), 60));
        assert!(
            !handover_allowed(S::EndedByHolderSession, Some(-1), 60),
            "a future-dated end never hands over (P3-5)"
        );
        assert!(!handover_allowed(S::EndedByHolderSession, None, 60));
        for state in [S::EndedOther, S::Stale] {
            for secs in [None, Some(0), Some(61)] {
                assert!(!handover_allowed(state, secs, 60), "{state:?} {secs:?}");
            }
        }
    }

    #[test]
    fn an_ended_claim_of_another_session_is_free() {
        for state in [
            KernelClaimState::EndedByHolderSession,
            KernelClaimState::EndedOther,
            KernelClaimState::Stale,
        ] {
            for relation in [KernelHolderRelation::Unheld, KernelHolderRelation::Other] {
                assert_eq!(
                    evaluate_claim_decision(
                        KernelTaskStatus::InProgress,
                        relation,
                        state,
                        false,
                        false,
                        false
                    ),
                    KernelClaimDecision::TakeoverStaleHolder,
                    "{relation:?} {state:?}"
                );
            }
        }
        assert_eq!(
            evaluate_claim_decision(
                KernelTaskStatus::InProgress,
                KernelHolderRelation::Caller,
                KernelClaimState::EndedOther,
                false,
                false,
                false
            ),
            KernelClaimDecision::TakeoverStaleHolder
        );
    }

    #[test]
    fn takeover_needs_a_reason() {
        use KernelTaskStatus::InProgress;
        let other_live = |takeover, has_reason| {
            evaluate_claim_decision(
                InProgress,
                KernelHolderRelation::Other,
                KernelClaimState::Live,
                takeover,
                has_reason,
                true,
            )
        };
        assert_eq!(
            other_live(true, true),
            KernelClaimDecision::ExplicitTakeover
        );
        assert_eq!(
            other_live(true, false),
            KernelClaimDecision::RefuseTakeoverWithoutReason
        );
        // A takeover is never granted without a reason or without naming the
        // session that holds the claim now, whatever the inputs.
        for status in [
            KernelTaskStatus::Open,
            InProgress,
            KernelTaskStatus::Blocked,
            KernelTaskStatus::Done,
        ] {
            for relation in [
                KernelHolderRelation::Unheld,
                KernelHolderRelation::Caller,
                KernelHolderRelation::Other,
            ] {
                for state in [
                    KernelClaimState::Live,
                    KernelClaimState::EndedByHolderSession,
                    KernelClaimState::EndedOther,
                    KernelClaimState::Stale,
                ] {
                    for takeover in [false, true] {
                        for (has_reason, names_holder) in
                            [(false, false), (false, true), (true, false)]
                        {
                            assert_ne!(
                                evaluate_claim_decision(
                                    status,
                                    relation,
                                    state,
                                    takeover,
                                    has_reason,
                                    names_holder
                                ),
                                KernelClaimDecision::ExplicitTakeover,
                                "{status:?} {relation:?} {state:?} {takeover} {has_reason} {names_holder}"
                            );
                        }
                    }
                    // Only another session's live claim is taken explicitly;
                    // every other row decides as without a takeover.
                    if !(status == InProgress
                        && relation == KernelHolderRelation::Other
                        && state == KernelClaimState::Live)
                    {
                        for (has_reason, names_holder) in
                            [(false, false), (false, true), (true, false), (true, true)]
                        {
                            assert_eq!(
                                evaluate_claim_decision(
                                    status,
                                    relation,
                                    state,
                                    true,
                                    has_reason,
                                    names_holder
                                ),
                                evaluate_claim_decision(
                                    status, relation, state, false, false, false
                                ),
                                "{status:?} {relation:?} {state:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_takeover_must_name_the_current_holder() {
        let other_live = |has_reason, names_holder| {
            evaluate_claim_decision(
                KernelTaskStatus::InProgress,
                KernelHolderRelation::Other,
                KernelClaimState::Live,
                true,
                has_reason,
                names_holder,
            )
        };
        assert_eq!(
            other_live(true, false),
            KernelClaimDecision::RefuseTakeoverHolderChanged
        );
        assert_eq!(
            other_live(true, true),
            KernelClaimDecision::ExplicitTakeover
        );
        // The missing reason is reported first, whichever session is named.
        assert_eq!(
            other_live(false, false),
            KernelClaimDecision::RefuseTakeoverWithoutReason
        );
        assert_eq!(
            claim_decision_tag(other_live(true, false)),
            "refuse_takeover_holder_changed"
        );
    }

    #[test]
    fn a_live_claim_of_another_session_is_refused_without_takeover() {
        for has_reason in [false, true] {
            assert_eq!(
                evaluate_claim_decision(
                    KernelTaskStatus::InProgress,
                    KernelHolderRelation::Other,
                    KernelClaimState::Live,
                    false,
                    has_reason,
                    false
                ),
                KernelClaimDecision::RefuseLiveHolder
            );
        }
        // Another session's live claim blocks a status change too.
        assert!(!may_change_status(
            true,
            KernelHolderRelation::Other,
            KernelClaimState::Live
        ));
        assert!(may_change_status(
            true,
            KernelHolderRelation::Caller,
            KernelClaimState::Live
        ));
        for state in [
            KernelClaimState::EndedByHolderSession,
            KernelClaimState::EndedOther,
            KernelClaimState::Stale,
        ] {
            assert!(may_change_status(true, KernelHolderRelation::Other, state));
        }
    }

    #[test]
    fn live_other_holder_is_refused_while_a_legacy_row_is_not() {
        // #672 F2: a caller the adapter resolved to `Other` must not bypass a
        // live claim held by another session. The adapter maps a sessionless
        // caller to `Other` against any holder, so this kernel rule is the
        // half of the guarantee the kernel owns; the session mapping is not a
        // kernel input.
        assert!(!may_change_status(
            true,
            KernelHolderRelation::Other,
            KernelClaimState::Live
        ));
        for has_claim_object in [false, true] {
            for relation in [
                KernelHolderRelation::Unheld,
                KernelHolderRelation::Caller,
                KernelHolderRelation::Other,
            ] {
                for state in [
                    KernelClaimState::Live,
                    KernelClaimState::EndedByHolderSession,
                    KernelClaimState::EndedOther,
                    KernelClaimState::Stale,
                ] {
                    let expected = !has_claim_object
                        || !matches!(relation, KernelHolderRelation::Other)
                        || !matches!(state, KernelClaimState::Live);
                    assert_eq!(
                        may_change_status(has_claim_object, relation, state),
                        expected
                    );
                    // A legacy claim (no claim object) keeps main's behavior.
                    assert!(may_change_status(false, relation, state));
                }
            }
        }
        assert!(may_change_status(
            true,
            KernelHolderRelation::Unheld,
            KernelClaimState::Live
        ));
    }
}

/// Kani proof harnesses for the formal kernel decision functions.
///
/// These harnesses are only compiled under `cfg(kani)` and verify key
/// safety/overflow/no-panic properties of the pure kernel functions.
/// Run via `kani src/formal_kernel.rs`.
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_evaluate_working_set_eviction_total() {
        let input = kani::any::<WorkingSetEvictionInput>();
        let action = evaluate_working_set_eviction(input);
        // Theorem 1: immortal_never_evicted
        if matches!(input.tier, WorkingSetTier::Immortal) {
            assert_eq!(action, GcAction::RetainFull);
        }
        // Theorem 2: page_fault_promotes_stub (bidirectional iff)
        if matches!(input.tier, WorkingSetTier::EvictedStub) {
            let expected =
                if input.is_re_referenced && input.projected_frame_bytes <= input.max_frame_bytes {
                    GcAction::PromoteToYoungGen
                } else {
                    GcAction::RetainStub
                };
            assert_eq!(action, expected);
        }
        // Theorem 3: idle_young_gen_demotes_to_stub
        if matches!(input.tier, WorkingSetTier::YoungGen)
            && !input.is_re_referenced
            && input.turn_age > input.max_idle_turns
        {
            assert_eq!(action, GcAction::DemoteToStub);
        }
        // Theorem 4: budget_overflow_demotes_non_immortal + stub shrinkage guarantee
        let budget_eligible = matches!(input.tier, WorkingSetTier::YoungGen)
            || (matches!(input.tier, WorkingSetTier::PinnedRoot)
                && !input.is_re_referenced
                && input.turn_age > 0);
        if budget_eligible && input.projected_frame_bytes > input.max_frame_bytes {
            assert_eq!(action, GcAction::DemoteToStub);
            let stub_bytes = kani::any::<u32>();
            if input.node_bytes > WORKING_SET_STUB_MAX_BYTES
                && stub_bytes <= WORKING_SET_STUB_MAX_BYTES
                && stub_bytes < input.node_bytes
            {
                assert!(
                    input.node_bytes - WORKING_SET_STUB_MAX_BYTES <= input.node_bytes - stub_bytes
                );
            }
        }
        // PinnedRoot retention when re-referenced on current turn or turn_age == 0
        if matches!(input.tier, WorkingSetTier::PinnedRoot)
            && (input.is_re_referenced || input.turn_age == 0)
        {
            assert_eq!(action, GcAction::RetainFull);
        }
    }

    #[kani::proof]
    fn proof_evaluate_working_set_eviction_deterministic() {
        let a = kani::any::<WorkingSetEvictionInput>();
        let b = a;
        assert_eq!(
            evaluate_working_set_eviction(a),
            evaluate_working_set_eviction(b)
        );
    }

    #[kani::proof]
    fn proof_evaluate_working_set_cache_tier_contract() {
        let tier = kani::any::<WorkingSetTier>();
        let has_system_channel = kani::any::<bool>();
        let cache_tier = evaluate_working_set_cache_tier(tier, has_system_channel);
        // Theorem 6: Tier0 is reachable only for an immortal node with a
        // system channel; the pure kernel never emits Tier1 itself.
        assert!(cache_tier != WorkingSetCacheTier::Tier1QuantizedHistory);
        if matches!(tier, WorkingSetTier::Immortal) && has_system_channel {
            assert_eq!(cache_tier, WorkingSetCacheTier::Tier0SystemPrefix);
        } else {
            let expected = if matches!(tier, WorkingSetTier::Immortal)
                || matches!(tier, WorkingSetTier::PinnedRoot)
                || matches!(tier, WorkingSetTier::YoungGen)
            {
                WorkingSetCacheTier::Tier2TailDelta
            } else {
                WorkingSetCacheTier::EvictedHeapStub
            };
            assert_eq!(cache_tier, expected);
        }
    }

    #[kani::proof]
    fn proof_evaluate_working_set_stride_fold_contract() {
        let input = kani::any::<WorkingSetStrideInput>();
        // CBMC's symbolic u32 division/modulo encoding diverges on this
        // contract. Bounding the window fields and stride keeps every branch
        // and boundary shape (zero stride, full hot tail, index gaps) covered
        // while letting the same assertions finish.
        kani::assume(input.total_messages <= 4095);
        kani::assume(input.hot_tail_count <= 4095);
        kani::assume(input.message_index <= 4095);
        kani::assume(input.stride <= 128);
        let action = evaluate_working_set_stride_fold(input);
        if input.message_index >= input.total_messages {
            assert_eq!(action, WorkingSetStrideAction::InvalidMessageIndex);
        } else if input.is_protected_system_or_pinned
            || input.stride == 0
            || input.total_messages <= input.hot_tail_count
        {
            assert_eq!(action, WorkingSetStrideAction::RetainRawMessage);
        } else {
            let frontier = compute_working_set_quantized_frontier(
                input.total_messages,
                input.hot_tail_count,
                input.stride,
            );
            // Theorem 8: the frontier steps on stride boundaries and never
            // crosses into the hot tail.
            assert_eq!(frontier % input.stride, 0);
            assert!(frontier <= input.total_messages - input.hot_tail_count);
            // Theorem 7: the hot tail is never folded.
            if input.total_messages - input.hot_tail_count <= input.message_index {
                assert_eq!(action, WorkingSetStrideAction::RetainRawMessage);
            } else if input.message_index < frontier {
                assert_eq!(action, WorkingSetStrideAction::FoldIntoQuantizedStub);
            } else {
                assert_eq!(action, WorkingSetStrideAction::RetainRawMessage);
            }
        }
    }

    #[kani::proof]
    fn proof_task_step_no_panic() {
        let from = kani::any::<KernelTaskStatus>();
        let to = kani::any::<KernelTaskStatus>();
        let has_reason = kani::any::<bool>();
        let extraction_edge_exists = kani::any::<bool>();
        let _ = task_step(from, to, has_reason, extraction_edge_exists);
    }

    #[kani::proof]
    fn proof_task_edge_guard_legal_edges() {
        use KernelTaskStatus::*;
        let from = kani::any::<KernelTaskStatus>();
        let to = kani::any::<KernelTaskStatus>();

        // Exact legality table: all sixteen pairs are classified.
        let expected = match (from, to) {
            (Open, InProgress) | (InProgress, Open) => Some(KernelGuard::None),
            (Open, Blocked) | (InProgress, Blocked) | (Blocked, Open) | (Done, Open) => {
                Some(KernelGuard::RequireReason)
            }
            (Open, Done) | (InProgress, Done) => Some(KernelGuard::ExtractionRequired),
            _ => None,
        };
        assert_eq!(task_edge_guard(from, to), expected);

        // task_step enforces each guard, so a dropped guard changes the result.
        let has_reason = kani::any::<bool>();
        let extraction_edge_exists = kani::any::<bool>();
        let step = task_step(from, to, has_reason, extraction_edge_exists);
        match expected {
            None => assert!(step.is_err()),
            Some(KernelGuard::None) => assert!(step.is_ok()),
            Some(KernelGuard::RequireReason) => assert_eq!(step.is_ok(), has_reason),
            Some(KernelGuard::ExtractionRequired) => {
                assert_eq!(step.is_ok(), extraction_edge_exists)
            }
        }
    }

    #[kani::proof]
    fn proof_epoch_gate_total() {
        let candidate = kani::any::<u32>();
        let manifest = kani::any::<u32>();
        let decision = epoch_gate_decision(candidate, manifest);
        let expected = if candidate == manifest {
            KernelEpochDecision::Apply
        } else if candidate < manifest {
            KernelEpochDecision::QuarantineOld
        } else {
            KernelEpochDecision::RefuseFuture
        };
        assert_eq!(decision, expected);
    }

    #[kani::proof]
    fn proof_classify_merge_decision_total() {
        let local = kani::any::<KernelLifecycleState>();
        let cand = kani::any::<KernelLifecycleState>();
        let same = kani::any::<bool>();
        let changed = kani::any::<bool>();
        let concurrent = kani::any::<bool>();
        let _ = classify_merge_decision(local, cand, same, changed, concurrent);
    }

    #[kani::proof]
    fn proof_evaluate_claim_decision_total() {
        let status = kani::any::<KernelTaskStatus>();
        let relation = kani::any::<KernelHolderRelation>();
        let state = kani::any::<KernelClaimState>();
        let takeover = kani::any::<bool>();
        let has_reason = kani::any::<bool>();
        let names_holder = kani::any::<bool>();
        let _ =
            evaluate_claim_decision(status, relation, state, takeover, has_reason, names_holder);
    }

    #[kani::proof]
    fn proof_evaluate_sovereignty_gate_total() {
        let permitted = kani::any::<bool>();
        let shareable = kani::any::<bool>();
        let runtime_counter = kani::any::<bool>();
        let acl_empty = kani::any::<bool>();
        let in_acl = kani::any::<bool>();
        let _ = evaluate_sovereignty_gate(permitted, shareable, runtime_counter, acl_empty, in_acl);
    }

    #[kani::proof]
    fn proof_evaluate_import_precheck_total() {
        let row_exists = kani::any::<bool>();
        let mesh_provenance = kani::any::<bool>();
        let same_update_id = kani::any::<bool>();
        let _ = evaluate_import_precheck(row_exists, mesh_provenance, same_update_id);
    }

    #[kani::proof]
    fn proof_evaluate_procedure_fire_no_panic() {
        let trust = kani::any::<KernelProcedureTrust>();
        let has_provenance = kani::any::<bool>();
        let valid_to = kani::any::<Option<i64>>();
        let now = kani::any::<i64>();
        let remaining = kani::any::<Option<u64>>();
        let perf_count = kani::any::<u64>();
        let outcome =
            evaluate_procedure_fire(trust, has_provenance, valid_to, now, remaining, perf_count);
        // Budget conservation: a fired rehearsal decrements exactly one slot.
        match outcome {
            KernelProcedureFireOutcome::Fired {
                remaining_fires: Some(r),
                performance_count: p,
            } => {
                let budget = remaining.expect("bounded fire requires a budget");
                assert!(budget > 0);
                assert_eq!(r, budget - 1);
                assert_eq!(p, perf_count.saturating_add(1));
            }
            KernelProcedureFireOutcome::Fired {
                remaining_fires: None,
                performance_count: p,
            } => {
                assert!(remaining.is_none());
                assert_eq!(p, perf_count.saturating_add(1));
            }
            KernelProcedureFireOutcome::RefuseSpent => assert_eq!(remaining, Some(0)),
            KernelProcedureFireOutcome::RefuseUntrusted => {
                assert!(procedure_is_untrusted(trust, has_provenance))
            }
            KernelProcedureFireOutcome::RefuseLapsed => {
                assert!(!procedure_is_untrusted(trust, has_provenance));
                assert!(procedure_is_lapsed(valid_to, now));
            }
        }
    }

    #[kani::proof]
    fn proof_compute_procedure_next_due_no_overflow() {
        let now = kani::any::<i64>();
        let last = kani::any::<Option<i64>>();
        let days = kani::any::<Option<i64>>();
        let sessions = kani::any::<Option<i64>>();
        let since = kani::any::<Option<i64>>();
        let due = compute_procedure_next_due(now, last, days, sessions, since);
        // Exact cadence spec: day cadence wins, then session cadence, else now.
        match (last, days, sessions) {
            (Some(l), Some(d), _) if d > 0 => {
                assert_eq!(
                    due,
                    l.saturating_add(d.saturating_mul(PROCEDURE_DAY_SECONDS))
                );
                assert!(due >= l);
            }
            (Some(l), _, Some(n)) if n > 1 => {
                let elapsed = match since {
                    Some(s) if s > 0 => s,
                    Some(_) => 0,
                    None => n - 1,
                };
                assert_eq!(
                    due,
                    l.saturating_add(elapsed.saturating_mul(PROCEDURE_SESSION_ESTIMATE_SECONDS))
                );
                assert!(due >= l);
            }
            _ => assert_eq!(due, now),
        }
    }

    #[kani::proof]
    fn proof_evaluate_action_gate_total() {
        let auth = kani::any::<bool>();
        let params = kani::any::<bool>();
        let ask = kani::any::<bool>();
        let twin = kani::any::<bool>();
        let shacl = kani::any::<bool>();
        let _ = evaluate_action_gate(auth, params, ask, twin, shacl);
    }

    #[kani::proof]
    fn proof_evaluate_action_revert_total() {
        let state = kani::any::<ActionReceiptState>();
        let cas = kani::any::<bool>();
        let force = kani::any::<bool>();
        let owner = kani::any::<bool>();
        let editor = kani::any::<bool>();
        let _ = evaluate_action_revert(state, cas, force, owner, editor);
    }

    #[kani::proof]
    fn proof_evaluate_connector_pre_gate_total() {
        let input = kani::any::<KernelConnectorPreGateInput>();
        let _ = evaluate_connector_pre_gate(input);
    }

    #[kani::proof]
    fn proof_evaluate_connector_post_gate_total() {
        let input = kani::any::<KernelConnectorPostGateInput>();
        let verdict = evaluate_connector_post_gate(input);
        let bounds_exceeded = matches!(input.op, KernelConnectorOp::ResolveSlice)
            && (input.observed_rows > input.max_slice_rows
                || input.observed_bytes > input.max_slice_bytes);
        // Precedence is observable: bounds, then source digest, then CAS.
        if bounds_exceeded {
            assert_eq!(
                verdict,
                KernelConnectorPostVerdict::DenyObservedBoundsExceeded
            );
        } else if !input.source_digest_matches {
            assert_eq!(
                verdict,
                KernelConnectorPostVerdict::DenySourceDigestMismatch
            );
        } else if matches!(input.op, KernelConnectorOp::ApplyWriteBack)
            && !input.cas_expected_matches
        {
            assert_eq!(verdict, KernelConnectorPostVerdict::DenyCasConflict);
        } else {
            assert_eq!(verdict, KernelConnectorPostVerdict::AllowPostOutput);
        }
    }

    #[kani::proof]
    fn proof_build_resolve_post_gate_input_bounds() {
        let observed_len = kani::any::<usize>();
        let req_rows = kani::any::<u32>();
        let schema_rows = kani::any::<u32>();
        let obs_bytes = kani::any::<u32>();
        let req_bytes = kani::any::<u32>();
        let schema_bytes = kani::any::<u32>();
        let src_match = kani::any::<bool>();
        let input = build_resolve_post_gate_input(
            observed_len,
            req_rows,
            schema_rows,
            obs_bytes,
            req_bytes,
            schema_bytes,
            src_match,
        );
        // The saturated observable count and the effective caps are exact.
        let expected_observed = if observed_len > (u32::MAX as usize) {
            u32::MAX
        } else {
            observed_len as u32
        };
        assert_eq!(input.observed_rows, expected_observed);
        assert_eq!(input.max_slice_rows, min_u32(req_rows, schema_rows));
        assert_eq!(input.max_slice_bytes, min_u32(req_bytes, schema_bytes));
        assert_eq!(input.op, KernelConnectorOp::ResolveSlice);
        assert!(input.cas_expected_matches);

        // The post-gate consumes those fields and rejects an over-limit result.
        let verdict = evaluate_connector_post_gate(input);
        if input.observed_rows > input.max_slice_rows
            || input.observed_bytes > input.max_slice_bytes
        {
            assert_eq!(
                verdict,
                KernelConnectorPostVerdict::DenyObservedBoundsExceeded
            );
        } else if !src_match {
            assert_eq!(
                verdict,
                KernelConnectorPostVerdict::DenySourceDigestMismatch
            );
        } else {
            assert_eq!(verdict, KernelConnectorPostVerdict::AllowPostOutput);
        }
    }

    #[kani::proof]
    fn proof_build_writeback_post_gate_input_distinct() {
        let schema_rows = kani::any::<u32>();
        let schema_bytes = kani::any::<u32>();
        let ptr_match = kani::any::<bool>();
        let cas_match = kani::any::<bool>();
        let input =
            build_writeback_post_gate_input(schema_rows, schema_bytes, ptr_match, cas_match);
        // Pointer digest match and CAS match are independent flags.
        assert!(input.source_digest_matches == ptr_match);
        assert!(input.cas_expected_matches == cas_match);

        // Pre-write digest failure wins over a CAS conflict.
        let verdict = evaluate_connector_post_gate(input);
        if !ptr_match {
            assert_eq!(
                verdict,
                KernelConnectorPostVerdict::DenySourceDigestMismatch
            );
        } else if !cas_match {
            assert_eq!(verdict, KernelConnectorPostVerdict::DenyCasConflict);
        } else {
            assert_eq!(verdict, KernelConnectorPostVerdict::AllowPostOutput);
        }
    }

    #[kani::proof]
    fn proof_evaluate_reducer_total_no_div_zero() {
        let op = kani::any::<ReducerOpKind>();
        let count = kani::any::<u32>();
        let sum = kani::any::<i64>();
        let min_v = kani::any::<i64>();
        let max_v = kani::any::<i64>();
        let oob = kani::any::<bool>();
        let outcome = evaluate_reducer_total(op, count, sum, min_v, max_v, oob);
        // Avg with count == 0 is defined as 0, never panics.
        if count == 0 && matches!(op, ReducerOpKind::Avg) {
            assert!(outcome.is_defined && outcome.numeric_val == 0);
        }
    }

    #[kani::proof]
    fn proof_evaluate_seq_continuity_total() {
        let seen = kani::any::<bool>();
        let expected = kani::any::<u64>();
        let frame = kani::any::<u64>();
        let _ = evaluate_seq_continuity(seen, expected, frame);
    }

    #[kani::proof]
    fn proof_evaluate_retention_gate_total() {
        let within = kani::any::<bool>();
        let non_empty = kani::any::<bool>();
        let receipt = kani::any::<bool>();
        let bound = kani::any::<bool>();
        let matches = kani::any::<bool>();
        let _ = evaluate_retention_gate(within, non_empty, receipt, bound, matches);
    }

    #[kani::proof]
    fn proof_evaluate_claim_scope_gate_total() {
        let scoped = kani::any::<bool>();
        let identifiable = kani::any::<bool>();
        let attributed = kani::any::<bool>();
        let branch = kani::any::<bool>();
        let worktree = kani::any::<bool>();
        let _ = evaluate_claim_scope_gate(scoped, identifiable, attributed, branch, worktree);
    }

    #[kani::proof]
    fn proof_allocate_hybrid_slots_conservation() {
        let limit = kani::any::<u32>();
        let avail_norm = kani::any::<u32>();
        let avail_exp = kani::any::<u32>();
        let avail_other = kani::any::<u32>();
        let alloc = allocate_hybrid_slots(limit, avail_norm, avail_exp, avail_other);
        assert!(alloc.normative_taken <= avail_norm);
        assert!(alloc.expansion_taken <= avail_exp);
        let total_taken = (alloc.normative_taken as u64)
            + (alloc.expansion_taken as u64)
            + (alloc.remaining_taken as u64);
        assert!(total_taken <= limit as u64);
    }

    #[kani::proof]
    fn proof_intersect_var_bounds_covariant() {
        let imin = kani::any::<i64>();
        let imax = kani::any::<i64>();
        let tmin = kani::any::<i64>();
        let tmax = kani::any::<i64>();
        if let Ok((emin, emax)) = intersect_var_bounds(imin, imax, tmin, tmax) {
            assert!(emin <= emax);
            assert!(emin >= imin && emax <= imax);
            assert!(emin >= tmin && emax <= tmax);
        }
    }

    #[kani::proof]
    fn proof_resolve_cross_file_call_total() {
        let is_self = kani::any::<bool>();
        let same_file = kani::any::<bool>();
        let imported = kani::any::<bool>();
        let ws_count = kani::any::<u32>();
        let ident_len = kani::any::<u32>();
        let is_std = kani::any::<bool>();
        let _ = resolve_cross_file_call(is_self, same_file, imported, ws_count, ident_len, is_std);
    }

    #[kani::proof]
    fn proof_resolve_scenario_row_total() {
        let live = kani::any::<bool>();
        let retired = kani::any::<bool>();
        let upsert = kani::any::<bool>();
        let _ = resolve_scenario_row(live, retired, upsert);
    }

    #[kani::proof]
    fn proof_validate_taxonomy_dag_bounded() {
        let e0 = (kani::any::<u8>() & 3) as u32;
        let e1 = (kani::any::<u8>() & 3) as u32;
        let e2 = (kani::any::<u8>() & 3) as u32;
        let e3 = (kani::any::<u8>() & 3) as u32;
        let edges = [(e0, e1), (e2, e3)];
        let valid = validate_taxonomy_dag(&edges);
        if e0 == e1 || e2 == e3 {
            assert!(!valid);
        }

        // A two-edge cycle is rejected even when every edge is non-reflexive.
        let a = kani::any::<u32>();
        let b = kani::any::<u32>();
        kani::assume(a != b);
        assert!(!validate_taxonomy_dag(&[(a, b), (b, a)]));

        // Fixed 2- and 3-cycles, and a valid chain.
        assert!(!validate_taxonomy_dag(&[(0, 1), (1, 0)]));
        assert!(!validate_taxonomy_dag(&[(0, 1), (1, 2), (2, 0)]));
        assert!(validate_taxonomy_dag(&[(0, 1), (1, 2), (2, 3)]));
    }

    #[kani::proof]
    fn proof_validate_skos_disjointness_bounded() {
        let a = (kani::any::<u8>() & 3) as u32;
        let b = (kani::any::<u8>() & 3) as u32;
        let broader = [(a, b)];
        let related = [(a, b)];
        let contrast: [(u32, u32); 0] = [];
        assert!(!validate_skos_disjointness(&broader, &related, &contrast));

        // A related edge that equals the transitive broader closure is invalid,
        // while an unrelated pair stays valid.
        assert!(!validate_skos_disjointness(
            &[(0, 1), (1, 2)],
            &[(0, 2)],
            &[]
        ));
        assert!(validate_skos_disjointness(&[(0, 1)], &[(2, 3)], &[]));
    }

    #[kani::proof]
    fn proof_compute_epistemic_coverage_bps_bounds() {
        let s0 = kani::any::<EpistemicStatus>();
        let s1 = kani::any::<EpistemicStatus>();
        let s2 = kani::any::<EpistemicStatus>();
        let unmapped = kani::any::<u32>();
        let statuses = [s0, s1, s2];
        let bps = compute_epistemic_coverage_bps(&statuses, unmapped);
        assert!(bps <= 10_000);
        assert_eq!(compute_epistemic_coverage_bps(&[], 0), 0);
    }

    #[kani::proof]
    fn proof_compute_frontier_leverage_bps_bounds() {
        let axis_w = kani::any::<u32>();
        let gap = kani::any::<u32>();
        let deg = kani::any::<u32>();
        let frontier = kani::any::<bool>();
        let lit = kani::any::<bool>();
        let bps = compute_frontier_leverage_bps(axis_w, gap, deg, frontier, lit);
        assert!(bps <= 10_000);
        if gap == 0 {
            assert_eq!(bps, 0);
        }
    }

    #[kani::proof]
    fn proof_workflow_stage_transition_total() {
        let stage = kani::any::<KernelWorkflowStage>();
        let event = kani::any::<KernelWorkflowEvent>();
        if let Ok(next) = evaluate_workflow_stage_transition(stage, event) {
            if matches!(next, KernelWorkflowStage::Completed)
                && !matches!(stage, KernelWorkflowStage::Completed)
            {
                assert!(matches!(
                    event,
                    KernelWorkflowEvent::CompleteTask {
                        has_extracted_memory: true,
                        dirty_targets: 0
                    }
                ));
            }
        }
    }
}

// ─── Shell exemption classifier (issues #314, #315) ───

/// Pure, option-aware classifier for shell payloads. Returns true when every
/// segment of the payload is a provably read-only / verification command.
/// Handles JSON unwrapping, lone-`&` rejection, quote stripping, short-option
/// bundling, forced refspecs, destructive push flags, and attached `gh api`
/// write flags. Redirects to `/dev/null` and fd duplications (`2>&1`) are
/// dropped first; any other redirect fails closed. Mirrors `plugins/core/index.ts::isZeroActionExemptShellSegment`.
pub fn evaluate_shell_exemption(payload: &str) -> bool {
    shell_exemption_verdict(payload, false)
}

/// Top-level keys a Codex `exec_command` payload may carry and stay exempt.
/// None of them changes which program runs or with what privileges; `shell`,
/// `login`, `sandbox_permissions`, `additional_permissions` and `prefix_rule`
/// (the other fields of Codex's `ExecCommandArgs`) are left out on purpose.
pub const EXEC_COMMAND_EXEMPT_KEYS: [&str; 6] = [
    "cmd",
    "workdir",
    "yield_time_ms",
    "max_output_tokens",
    "tty",
    "justification",
];

/// [`evaluate_shell_exemption`] for a Codex `exec_command` payload. Codex
/// runs `cmd`, so only `cmd` is classified, and a JSON payload holding any
/// key outside [`EXEC_COMMAND_EXEMPT_KEYS`] (a `command` decoy, a `shell`
/// binary) is not exempt.
pub fn evaluate_exec_command_exemption(payload: &str) -> bool {
    shell_exemption_verdict(payload, true)
}

fn shell_exemption_verdict(payload: &str, exec_command: bool) -> bool {
    // action_type is checked by the caller; here payload may be JSON or raw.
    // Envelope detection skips JSON whitespace (CR included, so a CRLF before
    // `{` still unwraps); the command text itself keeps the shell-blank rules.
    let trimmed = payload.trim_matches(is_json_whitespace);
    let command = if trimmed.starts_with('{') {
        let Some(fields) = parse_json_command_fields(trimmed) else {
            return false;
        };
        // A payload naming both fields could show the guard one command while
        // the harness runs the other, so neither is trusted.
        let has = |name: &str| fields.keys.iter().any(|k| k == name);
        if has("command") && has("cmd") {
            return false;
        }
        let pick =
            |value: Option<String>| value.filter(|s| !s.trim_matches(is_shell_blank).is_empty());
        if exec_command {
            if !fields
                .keys
                .iter()
                .all(|k| EXEC_COMMAND_EXEMPT_KEYS.contains(&k.as_str()))
            {
                return false;
            }
            pick(fields.cmd).unwrap_or_default()
        } else {
            pick(fields.command)
                .or_else(|| pick(fields.cmd))
                .unwrap_or_default()
        }
    } else {
        payload.to_string()
    };
    // Every arm splits words on shell blanks only, but PowerShell also splits
    // on Unicode whitespace: `git -C x\u{a0}-c\u{a0}core.fsmonitor=calc status`
    // is one word here and a `-c` flag there. Such a command is never exempt.
    if command.chars().any(is_odd_whitespace) {
        return false;
    }
    if command.contains('`') || command.contains("$(") {
        return false;
    }
    let stripped = strip_harmless_redirects(&command);
    let cmd = stripped.trim_matches(is_shell_blank);
    if cmd.is_empty() || cmd.contains('>') || cmd.contains('<') {
        return false;
    }
    // reject lone '&' (background operator) but allow '&&'
    let without_andand = cmd.replace("&&", "");
    if without_andand.contains('&') {
        return false;
    }
    let segments: Vec<String> = cmd
        .split([';', '\n', '|', '&'])
        .map(|s| s.trim_matches(is_shell_blank))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if segments.is_empty() {
        return false;
    }
    segments.iter().all(|s| is_exempt_segment(s))
}

/// RFC 8259 insignificant whitespace: space, tab, LF, CR. Used only to find
/// a JSON envelope. Mirrors `plugins/core/index.ts::isJsonWhitespace`.
fn is_json_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// The blanks bash splits words on. Unicode whitespace (U+00A0, U+0085,
/// U+FEFF) stays inside a word, so it never separates or ends one here.
/// Mirrors `plugins/core/index.ts::isShellBlank`.
fn is_shell_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

/// Whitespace that is not a shell blank: the union of Rust
/// `char::is_whitespace` and JavaScript `\s`, minus space, tab and LF. A
/// shell may split words on some of these (PowerShell does on U+00A0), so a
/// command holding one is never exempt. Mirrors
/// `plugins/core/index.ts::isOddWhitespace` and the Lean `oddWhitespace`.
fn is_odd_whitespace(c: char) -> bool {
    matches!(c, '\u{2000}'..='\u{200A}')
        || matches!(
            c,
            '\u{0B}'
                | '\u{0C}'
                | '\r'
                | '\u{85}'
                | '\u{A0}'
                | '\u{1680}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
        )
}

/// A character that ends a redirect target word: a blank or a shell
/// metacharacter, so `2>&1>/dev/null` holds two harmless redirects.
fn ends_redirect_word(ch: Option<&char>) -> bool {
    match ch {
        None => true,
        Some(c) => is_shell_blank(*c) || matches!(c, ';' | '|' | '&' | '>' | '<'),
    }
}

/// A character after which an fd number starts a new word: a blank or a
/// chain operator (`;`, `|`, `&`). Mirrors the Lean `standsAlone` and
/// `plugins/core/index.ts::startsFdWord`.
fn starts_fd_word(c: char) -> bool {
    is_shell_blank(c) || matches!(c, ';' | '|' | '&')
}

/// Drops the redirects that cannot write a file: `>` or `>>` to `/dev/null`
/// (optionally after an fd number, e.g. `2>/dev/null`) and fd duplications
/// such as `2>&1` or `>&2`. Every other redirect keeps its `>` or `<`, so the
/// caller still fails closed on it. Mirrors
/// `plugins/core/index.ts::stripHarmlessRedirects`.
fn strip_harmless_redirects(command: &str) -> String {
    const NULL_DEVICE: [char; 9] = ['/', 'd', 'e', 'v', '/', 'n', 'u', 'l', 'l'];
    let chars: Vec<char> = command.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    // Start of the trailing digit run in `out`, kept as we go so many
    // redirects after a long digit run stay linear.
    let mut digit_run = 0;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '>' {
            let mut end = None;
            if chars.get(i + 1) == Some(&'&') {
                let mut k = i + 2;
                while k < chars.len() && chars[k].is_ascii_digit() {
                    k += 1;
                }
                if k > i + 2 && ends_redirect_word(chars.get(k)) {
                    end = Some(k);
                }
            } else {
                let mut j = i + 1;
                if chars.get(j) == Some(&'>') {
                    j += 1;
                }
                while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                    j += 1;
                }
                if chars.len() >= j + NULL_DEVICE.len()
                    && chars[j..j + NULL_DEVICE.len()] == NULL_DEVICE
                    && ends_redirect_word(chars.get(j + NULL_DEVICE.len()))
                {
                    end = Some(j + NULL_DEVICE.len());
                }
            }
            if let Some(end) = end {
                // An fd number is part of the redirect only when it starts a
                // word: after a blank or a chain operator (`ls 2>/dev/null`,
                // `ls;2>/dev/null cat a`); `a2>/dev/null` keeps `a2`.
                let before = digit_run;
                if before < out.len() && (before == 0 || starts_fd_word(out[before - 1])) {
                    out.truncate(before);
                }
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        if !chars[i].is_ascii_digit() {
            digit_run = out.len();
        }
        i += 1;
    }
    out.into_iter().collect()
}

/// Minimal strict JSON reader for the shell-exemption decision. The kernel is
/// compiled standalone with no crates, so this mirrors `JSON.parse` closely
/// enough to fail closed on anything it cannot fully validate.
struct JsonReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

/// Caller-supplied JSON can nest arbitrarily deep; bound the recursive walk so
/// a hostile payload fails closed instead of overflowing the daemon stack.
const MAX_JSON_DEPTH: usize = 64;

impl<'a> JsonReader<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        if self.pos + 4 > self.bytes.len() {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..4 {
            let digit = match self.bytes[self.pos] {
                b'0'..=b'9' => (self.bytes[self.pos] - b'0') as u32,
                b'a'..=b'f' => (self.bytes[self.pos] - b'a' + 10) as u32,
                b'A'..=b'F' => (self.bytes[self.pos] - b'A' + 10) as u32,
                _ => return None,
            };
            value = value * 16 + digit;
            self.pos += 1;
        }
        Some(value)
    }

    fn string(&mut self) -> Option<String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        // Buffer raw UTF-8 bytes plus decoded escape scalars, then validate
        // once so multi-byte characters match `JSON.parse` exactly.
        let mut raw: Vec<u8> = Vec::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return String::from_utf8(raw).ok();
            }
            if b < 0x20 {
                return None;
            }
            if b == b'\\' {
                self.pos += 1;
                let escape = *self.bytes.get(self.pos)?;
                self.pos += 1;
                let ch = match escape {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{0008}',
                    b'f' => '\u{000C}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let first = self.hex4()?;
                        let scalar = if (0xD800..=0xDBFF).contains(&first) {
                            if self.bytes.get(self.pos) != Some(&b'\\')
                                || self.bytes.get(self.pos + 1) != Some(&b'u')
                            {
                                return None;
                            }
                            self.pos += 2;
                            let second = self.hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&second) {
                                return None;
                            }
                            0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                        } else if (0xDC00..=0xDFFF).contains(&first) {
                            return None;
                        } else {
                            first
                        };
                        char::from_u32(scalar)?
                    }
                    _ => return None,
                };
                let mut buf = [0u8; 4];
                raw.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                continue;
            }
            raw.push(b);
            self.pos += 1;
        }
        None
    }

    fn literal(&mut self, word: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..self.pos + word.len()) == Some(word) {
            self.pos += word.len();
            Some(())
        } else {
            None
        }
    }

    fn number(&mut self) -> Option<()> {
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos) {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    return None;
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e') | Some(b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+') | Some(b'-')) {
                self.pos += 1;
            }
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Some(())
    }

    fn skip_value(&mut self) -> Option<()> {
        if self.depth >= MAX_JSON_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = self.skip_value_inner();
        self.depth -= 1;
        result
    }

    fn skip_value_inner(&mut self) -> Option<()> {
        self.skip_ws();
        match self.bytes.get(self.pos).copied()? {
            b'"' => {
                self.string()?;
                Some(())
            }
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                if self.bytes.get(self.pos) == Some(&b'}') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.skip_ws();
                    self.string()?;
                    self.skip_ws();
                    if self.bytes.get(self.pos) != Some(&b':') {
                        return None;
                    }
                    self.pos += 1;
                    self.skip_value()?;
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(b',') => {
                            self.pos += 1;
                            self.skip_ws();
                            if self.bytes.get(self.pos) == Some(&b'}') {
                                return None;
                            }
                        }
                        Some(b'}') => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.bytes.get(self.pos) == Some(&b']') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.skip_value()?;
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(b',') => {
                            self.pos += 1;
                            self.skip_ws();
                            if self.bytes.get(self.pos) == Some(&b']') {
                                return None;
                            }
                        }
                        Some(b']') => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b't' => self.literal(b"true"),
            b'f' => self.literal(b"false"),
            b'n' => self.literal(b"null"),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }
}

/// Top-level fields of a JSON shell payload: the `command`/`cmd` string
/// values and every top-level key name (decoded), whatever its value.
struct JsonCommandFields {
    command: Option<String>,
    cmd: Option<String>,
    keys: Vec<String>,
}

/// Parse a JSON object, returning the top-level `command`/`cmd` string values
/// and key names. Invalid JSON (including trailing content) fails closed.
/// Duplicate keys are last-wins and a non-string value clears the field,
/// matching `JSON.parse` plus `asString` in the TS plugin.
fn parse_json_command_fields(json: &str) -> Option<JsonCommandFields> {
    let mut reader = JsonReader {
        bytes: json.as_bytes(),
        pos: 0,
        depth: 0,
    };
    reader.skip_ws();
    if reader.bytes.get(reader.pos) != Some(&b'{') {
        return None;
    }
    reader.pos += 1;
    reader.skip_ws();
    let mut command: Option<String> = None;
    let mut cmd: Option<String> = None;
    let mut keys: Vec<String> = Vec::new();
    if reader.bytes.get(reader.pos) == Some(&b'}') {
        reader.pos += 1;
    } else {
        loop {
            reader.skip_ws();
            let key = reader.string()?;
            reader.skip_ws();
            if reader.bytes.get(reader.pos) != Some(&b':') {
                return None;
            }
            // Repeats are kept: a lookup per key would make a payload with
            // many keys quadratic.
            keys.push(key.clone());
            reader.pos += 1;
            reader.skip_ws();
            if reader.bytes.get(reader.pos) == Some(&b'"') {
                let value = reader.string()?;
                if key == "command" {
                    command = Some(value);
                } else if key == "cmd" {
                    cmd = Some(value);
                }
            } else {
                reader.skip_value()?;
                if key == "command" {
                    command = None;
                } else if key == "cmd" {
                    cmd = None;
                }
            }
            reader.skip_ws();
            match reader.bytes.get(reader.pos) {
                Some(b',') => {
                    reader.pos += 1;
                    reader.skip_ws();
                    if reader.bytes.get(reader.pos) == Some(&b'}') {
                        return None;
                    }
                }
                Some(b'}') => {
                    reader.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    reader.skip_ws();
    if reader.pos != reader.bytes.len() {
        return None;
    }
    Some(JsonCommandFields { command, cmd, keys })
}

fn strip_matching_quotes(tok: &str) -> String {
    let t = tok.trim_matches(is_shell_blank);
    if t.len() >= 2 {
        let first = t.chars().next().unwrap();
        let last = t.chars().last().unwrap();
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return t[1..t.len() - 1].to_string();
        }
    }
    t.to_string()
}

/// Delete and force tokens that keep a read-only command under the guard; the
/// same list as the Lean model `evaluateShellExemption`. Mirrors
/// `plugins/core/index.ts::hasDeniedShellToken`.
const DENIED_SHELL_TOKENS: [&str; 9] = [
    "force",
    "--delete",
    "--dele",
    "--no-verify",
    "-X",
    "-f",
    "-F",
    ":refs",
    "-d",
];

fn has_denied_shell_token(segment: &str) -> bool {
    DENIED_SHELL_TOKENS.iter().any(|t| segment.contains(t))
}

/// The only characters a read-only segment may hold besides the blanks that
/// separate its words. Quotes, globs, `$`, `\`, braces, `~` and every other
/// character the shell could expand or reinterpret into a hidden flag fall
/// outside it. Mirrors the Lean `plainChar` and
/// `plugins/core/index.ts::isPlainShellChar`.
fn is_plain_shell_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '=' | ':' | ',' | '@' | '+')
}

/// Every word of the segment (split on space and tab) is plain text.
fn is_plain_shell_segment(segment: &str) -> bool {
    segment
        .split([' ', '\t'])
        .all(|tok| tok.chars().all(is_plain_shell_char))
}

/// rg flags that run another program: `--pre`/`--pre-glob` (preprocessor),
/// `--hostname-bin` (hyperlink host command) and `--search-zip` (runs
/// decompressors). Matched exactly or as `flag=value`, so an unrelated flag
/// sharing a prefix (`--pretty`) stays allowed; the spaced form `--pre cmd`
/// matches the bare flag. Mirrors the Lean `rgForbidden` and
/// `plugins/core/index.ts::RG_DENIED_FLAGS`.
const RG_DENIED_FLAGS: [&str; 4] = ["--pre", "--pre-glob", "--hostname-bin", "--search-zip"];

/// `-z` (`--search-zip`) may sit in a short-flag bundle such as `-nz`, so any
/// short-option token holding a `z` fails closed.
fn is_rg_denied_arg(arg: &str) -> bool {
    RG_DENIED_FLAGS
        .iter()
        .any(|f| arg == *f || arg.starts_with(&format!("{f}=")))
        || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('z'))
}

fn is_exempt_segment(segment: &str) -> bool {
    let mut tokens: Vec<String> = segment
        .split(is_shell_blank)
        .filter(|t| !t.is_empty())
        .map(strip_matching_quotes)
        .collect();
    // env assignment stripping; drained once so a long prefix stays linear
    let env_count = tokens.iter().take_while(|t| is_env_assignment(t)).count();
    let env_prefixed = env_count > 0;
    tokens.drain(..env_count);
    if tokens.is_empty() {
        return false;
    }
    let bin = std::path::Path::new(&tokens[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&tokens[0])
        .to_string();
    let args: Vec<String> = tokens[1..].to_vec();
    let has_flag = |flags: &[&str]| -> bool {
        args.iter().any(|arg| {
            flags.iter().any(|flag| {
                if *flag == arg {
                    true
                } else if flag.starts_with("--") {
                    arg.starts_with(&format!("{}=", flag))
                } else {
                    arg.starts_with(flag)
                }
            })
        })
    };

    match bin.as_str() {
        "git" => {
            // strip git global options
            // An index, not front removal, so a long option run stays linear.
            let mut start = 0;
            loop {
                let rest = &args[start..];
                if rest.len() >= 2
                    && (rest[0] == "-C" || rest[0] == "--git-dir" || rest[0] == "--work-tree")
                {
                    start += 2;
                } else if !rest.is_empty()
                    && (rest[0] == "--no-pager"
                        || rest[0] == "-P"
                        || rest[0] == "--no-optional-locks"
                        || rest[0].starts_with("--git-dir=")
                        || rest[0].starts_with("--work-tree="))
                {
                    start += 1;
                } else {
                    break;
                }
            }
            let rest = &args[start..];
            if rest.is_empty() {
                return false;
            }
            if rest[0].starts_with('-') {
                return false;
            }
            let subcmd = rest[0].clone();
            let sub_args: Vec<String> = rest[1..].to_vec();
            // Reject disallowed git subcommand args before classifying.
            for a in &sub_args {
                if is_disallowed_git_arg(a) {
                    return false;
                }
            }
            match subcmd.as_str() {
                "push" => {
                    // mutating if any push arg indicates force/delete/etc.
                    for arg in &sub_args {
                        let a = arg.as_str();
                        if a.starts_with('+') {
                            return false;
                        }
                        if a.starts_with("--force") {
                            return false;
                        }
                        if a == "--mirror" || a == "--delete" || a == "--prune" {
                            return false;
                        }
                        // unambiguous long-option prefixes (--dele* → --delete)
                        if a.starts_with("--dele") {
                            return false;
                        }
                        // short-bundle d|f only before '=' (and only for a real
                        // short cluster, not a long option name like -oformat)
                        if a.starts_with('-') && !a.starts_with("--") {
                            let bundle = a.split('=').next().unwrap_or(a);
                            // Parse the short-option cluster left-to-right: `-o`
                            // (--push-option) consumes the rest as its attached
                            // value (`-fometa` = `-f -o meta`).
                            for ch in bundle[1..].chars() {
                                if !ch.is_ascii_alphabetic() {
                                    break;
                                }
                                if ch == 'f' || ch == 'd' {
                                    return false;
                                }
                                if ch == 'o' {
                                    break;
                                }
                            }
                        }
                        // --no-verify always mutating
                        if a == "--no-verify" {
                            return false;
                        }
                        // empty-source :refspec
                        if a.starts_with(':') && a.len() > 1 {
                            // :refs/heads/scratch etc -> delete
                            return false;
                        }
                    }
                    // also :refspec anywhere (src:dst where src empty)
                    // handled above by starts_with(':')
                    true
                }
                "pull" | "fetch" | "status" | "log" | "diff" | "show" | "rev-parse" => {
                    !has_flag(&[
                        "--output",
                        "-O",
                        "--ext-diff",
                        "--textconv",
                        "--exec",
                        "-x",
                        "--upload-pack",
                        "--receive-pack",
                    ])
                }
                "stash" => matches!(sub_args.first().map(|s| s.as_str()), Some("list" | "show")),
                "branch" => {
                    !sub_args.is_empty()
                        && sub_args.iter().all(|t| {
                            matches!(
                                t.as_str(),
                                "--show-current" | "-a" | "-r" | "--list" | "-v" | "-vv"
                            )
                        })
                        && rest.len() >= 2
                }
                _ => false,
            }
        }
        "neurostrata-mcp" => match args.first().map(|s| s.as_str()) {
            Some("task" | "doc-gate") => true,
            Some("synaptic-mesh") => matches!(args.get(1).map(|s| s.as_str()), Some("status")),
            _ => false,
        },
        "cargo" => {
            let rest: Vec<String> = if args.first().map(|s| s.starts_with('+')).unwrap_or(false) {
                args[1..].to_vec()
            } else {
                args.clone()
            };
            matches!(
                rest.first().map(|s| s.as_str()),
                Some(
                    "test"
                        | "check"
                        | "clippy"
                        | "bench"
                        | "metadata"
                        | "tree"
                        | "version"
                        | "--version"
                )
            )
        }
        "gh" => {
            match args.first().map(|s| s.as_str()) {
                Some("pr") => matches!(
                    args.get(1).map(|s| s.as_str()),
                    Some("view" | "list" | "checks" | "status" | "diff")
                ),
                Some("issue") => matches!(
                    args.get(1).map(|s| s.as_str()),
                    Some("view" | "list" | "status")
                ),
                Some("run") => matches!(
                    args.get(1).map(|s| s.as_str()),
                    Some("view" | "list" | "watch")
                ),
                Some("api") => {
                    // attached -X|-f|-F values count as writes
                    let mut writes = false;
                    for a in &args[1..] {
                        if a == "-X"
                            || a == "--method"
                            || a == "-f"
                            || a == "-F"
                            || a == "--field"
                            || a == "--raw-field"
                            || a == "--input"
                        {
                            writes = true;
                        } else if a.starts_with("-X") || a.starts_with("-f") || a.starts_with("-F")
                        {
                            // attached short flag with value, e.g. -XPOST, -fbody=hi
                            // only count if there's more than the flag letter
                            if a.len() > 2 {
                                writes = true;
                            }
                        } else if a.starts_with("--method=")
                            || a.starts_with("--field=")
                            || a.starts_with("--raw-field=")
                            || a.starts_with("--input=")
                        {
                            writes = true;
                        }
                    }
                    !writes
                }
                _ => false,
            }
        }
        "node" => args
            .iter()
            .any(|t| t == "--test" || t.ends_with("test.mjs")),
        "gate-receipt.sh" | "check-include-str-targets.sh" => true,
        "bash" => args
            .first()
            .map(|t| t.ends_with("gate-receipt.sh") || t.ends_with("check-include-str-targets.sh"))
            .unwrap_or(false),
        "rustc" => matches!(args.first().map(|s| s.as_str()), Some("--version" | "-V")),
        // Plainly read-only commands: they print and never write a file. Only
        // their plainest form is exempt: a bare head (`./ls` may be any
        // program), no env-assignment prefix (`LD_PRELOAD`,
        // `RIPGREP_CONFIG_PATH` can make them run code), only plain
        // characters (quotes, globs and expansions can build a hidden flag)
        // and no delete or force token. Anything else takes the guard.
        "cd" | "ls" | "cat" | "head" | "tail" | "wc" | "grep" | "rg" | "find"
            if env_prefixed
                || tokens[0] != bin
                || !is_plain_shell_segment(segment)
                || has_denied_shell_token(segment) =>
        {
            false
        }
        "cd" | "ls" | "cat" | "head" | "tail" | "wc" | "grep" => true,
        "rg" => !args.iter().any(|a| is_rg_denied_arg(a)),
        "find" => !args.iter().any(|a| is_find_denied_arg(a)),
        _ => false,
    }
}

/// find's actions that run commands, delete, or write files. The `-f`
/// token denylist masks `-fls` and `-fprint*` today; they stay listed so a
/// change to that denylist cannot open them.
fn is_find_denied_arg(arg: &str) -> bool {
    matches!(
        arg,
        "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fls"
    ) || arg.starts_with("-fprint")
}

fn is_env_assignment(tok: &str) -> bool {
    // VAR=value at start
    if let Some(eq) = tok.find('=') {
        let name = &tok[..eq];
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            let first = name.chars().next().unwrap();
            if first.is_ascii_alphabetic() || first == '_' {
                return true;
            }
        }
    }
    false
}

/// Resolve a session root from an explicit caller directory and an ambient
/// current working directory. An explicit directory always wins as the
/// starting point; otherwise `cwd` is used. The walk stops at the nearest
/// `.git` ancestor, so an ambient `.NeuroStrata` directory outside that
/// boundary can never capture the session.
pub fn resolve_session_root(
    explicit: Option<&std::path::Path>,
    cwd: &std::path::Path,
) -> std::path::PathBuf {
    let start = explicit.unwrap_or(cwd);
    let start = if start.is_dir() {
        start
    } else {
        start.parent().unwrap_or(start)
    };

    // The given directory itself is authoritative when it carries
    // .NeuroStrata (non-git project roots), matching the pre-kernel behavior.
    if start.join(".NeuroStrata").exists() {
        return start.to_path_buf();
    }

    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return dir.to_path_buf();
        }
        cur = dir.parent().filter(|p| !p.as_os_str().is_empty());
    }
    start.to_path_buf()
}

fn is_disallowed_git_arg(arg: &str) -> bool {
    arg == "--output"
        || arg == "-O"
        || arg.starts_with("--output=")
        || arg == "--ext-diff"
        || arg == "--textconv"
        || arg == "--exec"
        || arg.starts_with("--exec=")
        || arg == "-x"
        || arg == "--upload-pack"
        || arg.starts_with("--upload-pack=")
        || arg == "--receive-pack"
        || arg.starts_with("--receive-pack=")
}

#[cfg(test)]
mod shell_exemption_unit_tests {
    use super::*;

    /// The token denylist masks `-fls` and `-fprint*` in every whole-command
    /// verdict, so only a direct test of the predicate pins them.
    #[test]
    fn find_denied_arg_names_every_find_action() {
        for arg in [
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fls", "-fprint", "-fprint0",
            "-fprintf",
        ] {
            assert!(is_find_denied_arg(arg), "{arg} must be denied");
        }
        for arg in ["-name", "-type", "-print", "-print0", "-printf", "-ls", "."] {
            assert!(!is_find_denied_arg(arg), "{arg} must be allowed");
        }
    }

    /// The listed set is exactly the union of `char::is_whitespace` and
    /// JavaScript `\s` (which adds U+FEFF and lacks U+0085), minus the blanks.
    #[test]
    fn odd_whitespace_is_the_union_minus_shell_blanks() {
        for c in (0..=0x10FFFFu32).filter_map(char::from_u32) {
            let union = c.is_whitespace() || c == '\u{FEFF}';
            assert_eq!(
                is_odd_whitespace(c),
                union && !is_shell_blank(c),
                "U+{:04X}",
                c as u32
            );
        }
    }
}
