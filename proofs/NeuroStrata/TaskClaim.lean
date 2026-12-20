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
  | refuseTakeoverHolderChanged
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
  | .refuseTakeoverHolderChanged => "refuse_takeover_holder_changed"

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
a reason, so the claim history records who took it and why, and only when it
names the session holding the claim now (`namesHolder`), so a late or retried
takeover never evicts a session that took the claim since. -/
@[simp]
def evaluateClaim (status : Status) (relation : HolderRelation) (state : ClaimState)
    (takeover : Bool) (hasReason : Bool) (namesHolder : Bool) : ClaimDecision :=
  match status with
  | .inProgress =>
      match relation, state with
      | .caller, .live => .idempotentSameSession
      | .caller, .stale => .idempotentSameSession
      | .caller, .endedByHolderSession => .reviveOwnEnded
      | .caller, .endedOther => .takeoverStaleHolder
      | .other, .live =>
          if takeover then
            (if hasReason then
              (if namesHolder then .explicitTakeover else .refuseTakeoverHolderChanged)
            else .refuseTakeoverWithoutReason)
          else .refuseLiveHolder
      | _, .live => .refuseLiveHolder
      | _, _ => .takeoverStaleHolder
  | .openState => .claimFromOpen
  | .blocked => .delegateToFsm
  | .done => .delegateToFsm

/-- Whether a caller may change the task's status or complete it: only the
holder's session while its claim object is live. A sessionless caller may not
bypass a live claim held by another session; a legacy claim (no claim object),
an unheld row and a claim that is not live keep main's rule. The caller's
session is not an input: the adapter resolves it into `relation` (no session
against a holder is `.other`).

The status→state mapping (a row with a claim object uses the claim's liveness
whatever its status; an unclaimed row uses main's rule: `in_progress` the
task's last update, every other status `Stale`) lives in Rust
`task::claim::refuse_non_holder`, not here. This definition takes the state as
an input, so the Lean parity surface verifies the holder rule but not that
mapping. -/
@[simp]
def mayChangeStatus (hasClaimObject : Bool)
    (relation : HolderRelation) (state : ClaimState) : Bool :=
  !hasClaimObject || relation != .other || state != .live

/-- A same-session reclaim of a live or stale claim is idempotent. -/
theorem same_session_in_progress_idempotent :
    ∀ (state : ClaimState) (takeover hasReason namesHolder : Bool),
      state = .live ∨ state = .stale →
      evaluateClaim .inProgress .caller state takeover hasReason namesHolder = .idempotentSameSession := by
  intro state takeover hasReason namesHolder h
  rcases h with h | h <;> subst h <;> rfl

/-- Without a takeover, a live claim held by anyone but the caller is refused. -/
theorem live_holder_exclusivity :
    ∀ (relation : HolderRelation) (hasReason namesHolder : Bool),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .live false hasReason namesHolder = .refuseLiveHolder := by
  intro relation hasReason namesHolder h
  cases relation <;> simp_all

/-- A stale claim held by anyone but the caller is taken over. -/
theorem stale_holder_recoverable :
    ∀ (relation : HolderRelation) (takeover hasReason namesHolder : Bool),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .stale takeover hasReason namesHolder = .takeoverStaleHolder := by
  intro relation takeover hasReason namesHolder h
  cases relation <;> simp_all

/-- A claim with no usable timestamp counts as stale, so it is recoverable too.
Now an alias of `stale_holder_recoverable`: the state input folds a missing or
unreadable stamp into `stale`, so there is no separate missing-stamp state. -/
theorem missing_timestamp_recoverable :
    ∀ (relation : HolderRelation) (takeover hasReason namesHolder : Bool),
      relation ≠ .caller →
      evaluateClaim .inProgress relation .stale takeover hasReason namesHolder = .takeoverStaleHolder :=
  stale_holder_recoverable

/-- An ended claim is not live, so it is recoverable at once: another session
(or an unheld row) takes over either ended state, and the caller takes over its
own claim when something other than its own session ended it. -/
theorem ended_claim_recoverable :
    ∀ (relation : HolderRelation) (state : ClaimState) (takeover hasReason namesHolder : Bool),
      (state = .endedByHolderSession ∨ state = .endedOther) →
      (relation = .caller → state = .endedOther) →
      evaluateClaim .inProgress relation state takeover hasReason namesHolder = .takeoverStaleHolder := by
  intro relation state takeover hasReason namesHolder h hc
  cases relation <;> cases state <;> simp_all

/-- From open, any caller claims; the machine moves the task. -/
theorem open_claims :
    ∀ (relation : HolderRelation) (state : ClaimState) (takeover hasReason namesHolder : Bool),
      evaluateClaim .openState relation state takeover hasReason namesHolder = .claimFromOpen := by
  intro relation state takeover hasReason namesHolder
  cases relation <;> cases state <;> rfl

/-- From blocked or done, the claim is left to the task machine. -/
theorem blocked_done_delegate :
    ∀ (status : Status) (relation : HolderRelation) (state : ClaimState)
      (takeover hasReason namesHolder : Bool),
      (status = .blocked ∨ status = .done) →
      evaluateClaim status relation state takeover hasReason namesHolder = .delegateToFsm := by
  intro status relation state takeover hasReason namesHolder h
  rcases h with h | h <;> subst h <;> cases relation <;> cases state <;> rfl

/-- Another session's live claim never yields a claim for the caller except
by an explicit takeover. -/
theorem other_live_never_claims :
    ∀ (status : Status) (takeover hasReason namesHolder : Bool),
      evaluateClaim status .other .live takeover hasReason namesHolder ≠ .idempotentSameSession ∧
      evaluateClaim status .other .live takeover hasReason namesHolder ≠ .takeoverStaleHolder ∧
      evaluateClaim status .other .live takeover hasReason namesHolder ≠ .reviveOwnEnded := by
  intro status takeover hasReason namesHolder
  cases status <;> cases takeover <;> cases hasReason <;> cases namesHolder <;> simp

/-- Without a takeover, another session's live claim is refused. -/
theorem other_live_never_claims_without_takeover :
    ∀ (hasReason namesHolder : Bool),
      evaluateClaim .inProgress .other .live false hasReason namesHolder = .refuseLiveHolder := by
  intro hasReason namesHolder
  cases hasReason <;> cases namesHolder <;> rfl

/-- A takeover is granted only with a reason and only when it names the
current holder, and only for another session's live claim; asked without a
reason, or naming a session that no longer holds the claim, it is refused. -/
theorem takeover_requires_reason :
    (∀ (status : Status) (relation : HolderRelation) (state : ClaimState)
      (takeover hasReason namesHolder : Bool),
      evaluateClaim status relation state takeover hasReason namesHolder = .explicitTakeover →
      takeover = true ∧ hasReason = true ∧ namesHolder = true ∧ status = .inProgress ∧
        relation = .other ∧ state = .live) ∧
    (∀ (namesHolder : Bool),
      evaluateClaim .inProgress .other .live true false namesHolder =
        .refuseTakeoverWithoutReason) := by
  constructor
  · intro status relation state takeover hasReason namesHolder h
    cases status <;> cases relation <;> cases state <;> cases takeover <;> cases hasReason <;>
      cases namesHolder <;> simp_all
  · intro namesHolder
    cases namesHolder <;> rfl

/-- A takeover that names a session no longer holding the claim is refused:
a late or retried takeover never evicts the session that took it since. -/
theorem takeover_names_the_current_holder :
    evaluateClaim .inProgress .other .live true true false = .refuseTakeoverHolderChanged := by
  rfl

/-- Only the holder's own session revives a claim it ended. -/
theorem revive_only_for_holder_session :
    ∀ (status : Status) (relation : HolderRelation) (state : ClaimState) (takeover hasReason namesHolder : Bool),
      evaluateClaim status relation state takeover hasReason namesHolder = .reviveOwnEnded →
      status = .inProgress ∧ relation = .caller ∧ state = .endedByHolderSession := by
  intro status relation state takeover hasReason namesHolder h
  cases status <;> cases relation <;> cases state <;> cases takeover <;> cases hasReason <;>
    cases namesHolder <;> simp_all

/-- A sessionless caller may not bypass a live claim held by another session
(#672 F2). -/
theorem no_session_cannot_bypass_live_holder :
    mayChangeStatus true .other .live = false := by
  rfl

/-- For a live claim held by another session, a caller passes only when there
is no claim object (legacy row). Session is no longer a bypass. -/
theorem live_holder_other_session_needs_no_claim_object :
    ∀ (hasClaimObject : Bool),
      mayChangeStatus hasClaimObject .other .live = true ↔
        !hasClaimObject := by
  intro hasClaimObject
  cases hasClaimObject <;> simp

/-- On a live claim object, a caller with a session changes the status only
when it is the holder's session (or the row has no holder). -/
theorem only_holder_session_changes_a_live_claimed_status :
    ∀ (relation : HolderRelation),
      mayChangeStatus true relation .live = true ↔ relation ≠ .other := by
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
  | .endedByHolderSession, some s => decide (0 ≤ s ∧ s ≤ grace)
  | _, _ => false

/-- A live claim is never handed over: a start that names its holder's session
cannot take it while that session has not ended. -/
theorem handover_never_for_live :
    ∀ (secs : Option Int) (grace : Int), handoverAllowed .live secs grace = false := by
  intro secs grace
  cases secs <;> simp

/-- A future-dated end (negative age) is never handed over. -/
theorem handover_negative_age_refused :
    ∀ (secs grace : Int), secs < 0 →
      handoverAllowed .endedByHolderSession (some secs) grace = false := by
  intro secs grace h
  have hn : ¬ (0 ≤ secs ∧ secs ≤ grace) := fun hc => (Int.not_le.mpr h) hc.1
  simp [hn]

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
