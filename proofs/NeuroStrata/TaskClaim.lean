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

/-- A claim with no usable timestamp counts as stale, so it is recoverable too.
Now an alias of `stale_holder_recoverable`: the state input folds a missing or
unreadable stamp into `stale`, so there is no separate missing-stamp state. -/
theorem missing_timestamp_recoverable :
    ∀ (relation : HolderRelation),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .stale = .takeoverStaleHolder :=
  stale_holder_recoverable

/-- An ended claim is not live, so it is recoverable at once: another session
(or an unheld row) takes over either ended state, and the caller takes over its
own claim when something other than its own session ended it. -/
theorem ended_claim_recoverable :
    ∀ (relation : HolderRelation) (state : ClaimState),
      (state = .endedByHolderSession ∨ state = .endedOther) →
      (relation = .caller → state = .endedOther) →
      evaluateClaim .inProgress relation state = .takeoverStaleHolder := by
  intro relation state h hc
  cases relation <;> cases state <;> simp_all

/-- From open, any caller claims; the machine moves the task. -/
theorem open_claims :
    ∀ (relation : HolderRelation) (state : ClaimState),
      evaluateClaim .openState relation state = .claimFromOpen := by
  intro relation state
  cases relation <;> cases state <;> rfl

/-- From blocked or done, the claim is left to the task machine. -/
theorem blocked_done_delegate :
    ∀ (status : Status) (relation : HolderRelation) (state : ClaimState),
      (status = .blocked ∨ status = .done) →
      evaluateClaim status relation state = .delegateToFsm := by
  intro status relation state h
  rcases h with h | h <;> subst h <;> cases relation <;> cases state <;> rfl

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

/-- Whether a session start that replaces the holder's session may rename the
claim's holder: only a claim its own session's end closed, within `grace`
seconds of that end. A start names the session it replaces, but only the
daemon's own record of that session's end proves the replacement, so a live
claim never moves: it stays refused to every other session. -/
@[simp]
def handoverAllowed (state : ClaimState) (secsSinceEnd : Option Int) (grace : Int) : Bool :=
  match state, secsSinceEnd with
  | .endedByHolderSession, some s => decide (s ≤ grace)
  | _, _ => false

/-- A live claim is never handed over: a start that names its holder's session
cannot take it while that session has not ended. -/
theorem handover_never_for_live :
    ∀ (secs : Option Int) (grace : Int), handoverAllowed .live secs grace = false := by
  intro secs grace
  cases secs <;> simp

/-- A claim its own session ended longer ago than the grace is not handed over. -/
theorem handover_outside_grace_refused :
    ∀ (secs grace : Int), grace < secs →
      handoverAllowed .endedByHolderSession (some secs) grace = false := by
  intro secs grace h
  have hn : ¬ secs ≤ grace := Int.not_le.mpr h
  simp [hn]

/-- A claim that went stale, or that something other than its own session
ended, is never handed over: another session claims it the usual way. -/
theorem handover_never_for_other_ends :
    ∀ (secs : Option Int) (grace : Int),
      handoverAllowed .endedOther secs grace = false ∧
      handoverAllowed .stale secs grace = false := by
  intro secs grace
  cases secs <;> simp

end NeuroStrata.TaskClaim
