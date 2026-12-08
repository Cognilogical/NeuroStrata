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
  | explicitTakeover
  | refuseTakeoverWithoutReason
  deriving DecidableEq, Repr

def ClaimDecision.asTag : ClaimDecision → String
  | .idempotentSameSession => "idempotent_same_session"
  | .refuseLiveHolder => "refuse_live_holder"
  | .takeoverStaleHolder => "takeover_stale_holder"
  | .claimFromOpen => "claim_from_open"
  | .delegateToFsm => "delegate_to_fsm"
  | .reviveOwnEnded => "revive_own_ended"
  | .explicitTakeover => "explicit_takeover"
  | .refuseTakeoverWithoutReason => "refuse_takeover_without_reason"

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

/-- `takeover` asks for another session's live claim; it is honored only with
a reason, so the claim history records who took it and why. -/
@[simp]
def evaluateClaim (status : Status) (relation : HolderRelation) (state : ClaimState)
    (takeover : Bool) (hasReason : Bool) : ClaimDecision :=
  match status with
  | .inProgress =>
      match relation, state with
      | .caller, .live => .idempotentSameSession
      | .caller, .stale => .idempotentSameSession
      | .caller, .endedByHolderSession => .reviveOwnEnded
      | .caller, .endedOther => .takeoverStaleHolder
      | .other, .live =>
          if takeover then (if hasReason then .explicitTakeover else .refuseTakeoverWithoutReason)
          else .refuseLiveHolder
      | _, .live => .refuseLiveHolder
      | _, _ => .takeoverStaleHolder
  | .openState => .claimFromOpen
  | .blocked => .delegateToFsm
  | .done => .delegateToFsm

/-- Whether a caller may change the task's status or complete it: only the
holder's session while its claim object is live. A caller without a session,
a legacy claim, an unheld row and a claim that is not live keep main's rule. -/
@[simp]
def mayChangeStatus (callerHasSession : Bool) (hasClaimObject : Bool)
    (relation : HolderRelation) (state : ClaimState) : Bool :=
  !callerHasSession || !hasClaimObject || relation != .other || state != .live

/-- A same-session reclaim of a live or stale claim is idempotent. -/
theorem same_session_in_progress_idempotent :
    ∀ (state : ClaimState) (takeover hasReason : Bool),
      state = .live ∨ state = .stale →
      evaluateClaim .inProgress .caller state takeover hasReason = .idempotentSameSession := by
  intro state takeover hasReason h
  rcases h with h | h <;> subst h <;> rfl

/-- Without a takeover, a live claim held by anyone but the caller is refused. -/
theorem live_holder_exclusivity :
    ∀ (relation : HolderRelation) (hasReason : Bool),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .live false hasReason = .refuseLiveHolder := by
  intro relation hasReason h
  cases relation <;> simp_all

/-- A stale claim held by anyone but the caller is taken over. -/
theorem stale_holder_recoverable :
    ∀ (relation : HolderRelation) (takeover hasReason : Bool),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .stale takeover hasReason = .takeoverStaleHolder := by
  intro relation takeover hasReason h
  cases relation <;> simp_all

/-- A claim with no usable timestamp counts as stale, so it is recoverable too.
Now an alias of `stale_holder_recoverable`: the state input folds a missing or
unreadable stamp into `stale`, so there is no separate missing-stamp state. -/
theorem missing_timestamp_recoverable :
    ∀ (relation : HolderRelation) (takeover hasReason : Bool),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .stale takeover hasReason = .takeoverStaleHolder :=
  stale_holder_recoverable

/-- An ended claim is not live, so it is recoverable at once: another session
(or an unheld row) takes over either ended state, and the caller takes over its
own claim when something other than its own session ended it. -/
theorem ended_claim_recoverable :
    ∀ (relation : HolderRelation) (state : ClaimState) (takeover hasReason : Bool),
      (state = .endedByHolderSession ∨ state = .endedOther) →
      (relation = .caller → state = .endedOther) →
      evaluateClaim .inProgress relation state takeover hasReason = .takeoverStaleHolder := by
  intro relation state takeover hasReason h hc
  cases relation <;> cases state <;> simp_all

/-- From open, any caller claims; the machine moves the task. -/
theorem open_claims :
    ∀ (relation : HolderRelation) (state : ClaimState) (takeover hasReason : Bool),
      evaluateClaim .openState relation state takeover hasReason = .claimFromOpen := by
  intro relation state takeover hasReason
  cases relation <;> cases state <;> rfl

/-- From blocked or done, the claim is left to the task machine. -/
theorem blocked_done_delegate :
    ∀ (status : Status) (relation : HolderRelation) (state : ClaimState)
      (takeover hasReason : Bool),
      (status = .blocked ∨ status = .done) →
      evaluateClaim status relation state takeover hasReason = .delegateToFsm := by
  intro status relation state takeover hasReason h
  rcases h with h | h <;> subst h <;> cases relation <;> cases state <;> rfl

/-- Another session's live claim never yields a claim for the caller except
by an explicit takeover. -/
theorem other_live_never_claims :
    ∀ (status : Status) (takeover hasReason : Bool),
      evaluateClaim status .other .live takeover hasReason ≠ .idempotentSameSession ∧
      evaluateClaim status .other .live takeover hasReason ≠ .takeoverStaleHolder ∧
      evaluateClaim status .other .live takeover hasReason ≠ .reviveOwnEnded := by
  intro status takeover hasReason
  cases status <;> cases takeover <;> cases hasReason <;> simp

/-- Without a takeover, another session's live claim is refused. -/
theorem other_live_never_claims_without_takeover :
    ∀ (hasReason : Bool),
      evaluateClaim .inProgress .other .live false hasReason = .refuseLiveHolder := by
  intro hasReason
  cases hasReason <;> rfl

/-- A takeover is granted only with a reason, and only for another session's
live claim; asked without a reason it is refused. -/
theorem takeover_requires_reason :
    (∀ (status : Status) (relation : HolderRelation) (state : ClaimState) (takeover hasReason : Bool),
      evaluateClaim status relation state takeover hasReason = .explicitTakeover →
      takeover = true ∧ hasReason = true ∧ status = .inProgress ∧
        relation = .other ∧ state = .live) ∧
    evaluateClaim .inProgress .other .live true false = .refuseTakeoverWithoutReason := by
  constructor
  · intro status relation state takeover hasReason h
    cases status <;> cases relation <;> cases state <;> cases takeover <;> cases hasReason <;>
      simp_all
  · rfl

/-- Only the holder's own session revives a claim it ended. -/
theorem revive_only_for_holder_session :
    ∀ (status : Status) (relation : HolderRelation) (state : ClaimState) (takeover hasReason : Bool),
      evaluateClaim status relation state takeover hasReason = .reviveOwnEnded →
      status = .inProgress ∧ relation = .caller ∧ state = .endedByHolderSession := by
  intro status relation state takeover hasReason h
  cases status <;> cases relation <;> cases state <;> cases takeover <;> cases hasReason <;>
    simp_all

/-- A caller without a session keeps main's behavior: never refused. -/
theorem no_session_may_change_status :
    ∀ (hasClaimObject : Bool) (relation : HolderRelation) (state : ClaimState),
      mayChangeStatus false hasClaimObject relation state = true := by
  intro hasClaimObject relation state
  cases hasClaimObject <;> cases relation <;> cases state <;> rfl

/-- On a live claim object, a caller with a session changes the status only
when it is the holder's session (or the row has no holder). -/
theorem only_holder_session_changes_a_live_claimed_status :
    ∀ (relation : HolderRelation),
      mayChangeStatus true true relation .live = true ↔ relation ≠ .other := by
  intro relation
  cases relation <;> simp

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
