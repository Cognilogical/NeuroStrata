import NeuroStrata.TaskMachine

namespace NeuroStrata.TaskClaim

open NeuroStrata.TaskMachine

inductive ClaimDecision where
  | idempotentSameSession
  | refuseLiveHolder
  | takeoverStaleHolder
  | claimFromOpen
  | delegateToFsm
  | reviveOwnEnded
  deriving DecidableEq, Repr

def ClaimDecision.asTag : ClaimDecision → String
  | .idempotentSameSession => "idempotent_same_session"
  | .refuseLiveHolder => "refuse_live_holder"
  | .takeoverStaleHolder => "takeover_stale_holder"
  | .claimFromOpen => "claim_from_open"
  | .delegateToFsm => "delegate_to_fsm"
  | .reviveOwnEnded => "revive_own_ended"

/-- How the caller relates to the holder; `caller` means the same session id. -/
inductive HolderRelation where
  | unheld
  | caller
  | other
  deriving DecidableEq, Repr

def HolderRelation.asStr : HolderRelation → String
  | .unheld => "unheld"
  | .caller => "caller"
  | .other => "other"

inductive ClaimState where
  | live
  | endedByHolderSession
  | endedOther
  | stale
  deriving DecidableEq, Repr

def ClaimState.asStr : ClaimState → String
  | .live => "live"
  | .endedByHolderSession => "ended_by_holder_session"
  | .endedOther => "ended_other"
  | .stale => "stale"

@[simp]
def evaluateClaim (status : Status) (relation : HolderRelation) (state : ClaimState) : ClaimDecision :=
  match status with
  | .inProgress =>
      match relation, state with
      | .caller, .live => .idempotentSameSession
      | .caller, .stale => .idempotentSameSession
      | .caller, .endedByHolderSession => .reviveOwnEnded
      | .caller, .endedOther => .takeoverStaleHolder
      | _, .live => .refuseLiveHolder
      | _, _ => .takeoverStaleHolder
  | .openState => .claimFromOpen
  | .blocked => .delegateToFsm
  | .done => .delegateToFsm

/-- A same-session reclaim of a live or stale claim is idempotent. -/
theorem same_session_in_progress_idempotent :
    ∀ (state : ClaimState),
      state = .live ∨ state = .stale →
      evaluateClaim .inProgress .caller state = .idempotentSameSession := by
  intro state h
  rcases h with h | h <;> subst h <;> rfl

/-- A live claim held by anyone but the caller is refused. -/
theorem live_holder_exclusivity :
    ∀ (relation : HolderRelation),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .live = .refuseLiveHolder := by
  intro relation h
  cases relation <;> simp_all

/-- A stale claim held by anyone but the caller is taken over. -/
theorem stale_holder_recoverable :
    ∀ (relation : HolderRelation),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .stale = .takeoverStaleHolder := by
  intro relation h
  cases relation <;> simp_all

/-- A claim with no usable timestamp counts as stale, so it is recoverable too. -/
theorem missing_timestamp_recoverable :
    ∀ (relation : HolderRelation),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .stale = .takeoverStaleHolder :=
  stale_holder_recoverable

/-- Another session's live claim never yields a claim for the caller. -/
theorem other_live_never_claims :
    ∀ (status : Status),
      evaluateClaim status .other .live ≠ .idempotentSameSession ∧
      evaluateClaim status .other .live ≠ .takeoverStaleHolder ∧
      evaluateClaim status .other .live ≠ .reviveOwnEnded := by
  intro status
  cases status <;> simp

/-- Only the holder's own session revives a claim it ended. -/
theorem revive_only_for_holder_session :
    ∀ (status : Status) (relation : HolderRelation) (state : ClaimState),
      evaluateClaim status relation state = .reviveOwnEnded →
      status = .inProgress ∧ relation = .caller ∧ state = .endedByHolderSession := by
  intro status relation state h
  cases status <;> cases relation <;> cases state <;> simp_all

end NeuroStrata.TaskClaim
