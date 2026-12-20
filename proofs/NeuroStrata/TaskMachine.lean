namespace NeuroStrata.TaskMachine

inductive Status where
  | openState
  | inProgress
  | blocked
  | done
  deriving DecidableEq, Repr

def Status.asStr : Status → String
  | .openState => "open"
  | .inProgress => "in_progress"
  | .blocked => "blocked"
  | .done => "done"

inductive Guard where
  | none
  | requireReason
  | extractionRequired
  deriving DecidableEq, Repr

structure Transition where
  fromState : Status
  toState : Status
  guard : Guard
  deriving DecidableEq, Repr

def table : List Transition :=
  [ ⟨.openState, .inProgress, .none⟩
  , ⟨.openState, .blocked, .requireReason⟩
  , ⟨.openState, .done, .extractionRequired⟩
  , ⟨.inProgress, .openState, .none⟩
  , ⟨.inProgress, .blocked, .requireReason⟩
  , ⟨.inProgress, .done, .extractionRequired⟩
  , ⟨.blocked, .openState, .requireReason⟩
  , ⟨.done, .openState, .requireReason⟩
  ]

structure Ctx where
  hasReason : Bool
  extractionEdgeExists : Bool
  deriving DecidableEq, Repr

structure TaskState where
  status : Status
  hasAssignee : Bool
  /-- A session holds a claim that has not ended. Rust reads this from the stored
  row (`claim::is_unheld`), which this model does not cover. -/
  hasSession : Bool
  deriving DecidableEq, Repr

inductive TransitionError where
  | illegal (fromState toState : Status) (legal : List Status)
  | missingReason (fromState toState : Status)
  | extractionRequired
  deriving DecidableEq, Repr

@[simp]
def legalTargets (s : Status) : List Status :=
  match s with
  | .openState => [.inProgress, .blocked, .done]
  | .inProgress => [.openState, .blocked, .done]
  | .blocked => [.openState]
  | .done => [.openState]

@[simp]
def edgeGuard (f : Status) (to : Status) : Option Guard :=
  match (f, to) with
  | (.openState, .inProgress) => some .none
  | (.openState, .blocked) => some .requireReason
  | (.openState, .done) => some .extractionRequired
  | (.inProgress, .openState) => some .none
  | (.inProgress, .blocked) => some .requireReason
  | (.inProgress, .done) => some .extractionRequired
  | (.blocked, .openState) => some .requireReason
  | (.done, .openState) => some .requireReason
  | _ => none

/-- Leaving `inProgress` for `open` or `blocked` ends the claim; blocking an
`open` task ends one only if it still holds a session's claim. -/
@[simp]
def endsClaim (f : Status) (to : Status) (holdsClaim : Bool) : Bool :=
  match (f, to) with
  | (.inProgress, .openState) => true
  | (.inProgress, .blocked) => true
  | (.openState, .blocked) => holdsClaim
  | _ => false

@[simp]
def nextState (task : TaskState) (toState : Status) : TaskState :=
  if endsClaim task.status toState task.hasSession then
    { task with status := toState, hasAssignee := false, hasSession := false }
  else
    { task with status := toState }

@[simp]
def apply (task : TaskState) (toState : Status) (ctx : Ctx) : Except TransitionError TaskState :=
  match edgeGuard task.status toState with
  | none => .error (.illegal task.status toState (legalTargets task.status))
  | some .none =>
      .ok (nextState task toState)
  | some .requireReason =>
      if ctx.hasReason then .ok (nextState task toState)
      else .error (.missingReason task.status toState)
  | some .extractionRequired =>
      if ctx.extractionEdgeExists then .ok (nextState task toState)
      else .error .extractionRequired

def applyTag (f : Status) (toState : Status) (hasReason : Bool) (extractionEdgeExists : Bool) : String :=
  match apply ⟨f, true, true⟩ toState ⟨hasReason, extractionEdgeExists⟩ with
  | .ok _ => "ok"
  | .error (.illegal _ _ _) => "err_illegal"
  | .error (.missingReason _ _) => "err_missing_reason"
  | .error .extractionRequired => "err_extraction_required"

theorem nextState_status (t : TaskState) (toState : Status) : (nextState t toState).status = toState := by
  rcases t with ⟨st, a, b⟩
  cases st <;> cases b <;> cases toState <;> rfl

theorem no_self_transitions : ∀ (t : TaskState) (ctx : Ctx),
    ∃ legal, apply t t.status ctx = .error (.illegal t.status t.status legal) := by
  intro t ctx
  rcases t with ⟨st, a, b⟩
  rcases ctx with ⟨hasReason, extractionEdgeExists⟩
  refine ⟨legalTargets st, ?_⟩
  cases st <;> rfl

theorem lock2_soundness : ∀ (t : TaskState) (toState : Status) (ctx : Ctx) (t' : TaskState),
    apply t toState ctx = .ok t' → t'.status = .done →
    ctx.extractionEdgeExists = true ∧ (t.status = .openState ∨ t.status = .inProgress) := by
  intro t toState ctx t'
  rcases t with ⟨st, a, b⟩
  rcases ctx with ⟨hasR, hasE⟩
  cases st <;> cases a <;> cases b <;> cases toState <;> cases hasR <;> cases hasE <;> intro hok hdone <;> cases hok <;> cases hdone <;> decide

theorem done_only_reopens_to_open_with_reason : ∀ (t : TaskState) (toState : Status) (ctx : Ctx) (t' : TaskState),
    t.status = .done → apply t toState ctx = .ok t' →
    toState = .openState ∧ ctx.hasReason = true ∧ t'.hasAssignee = t.hasAssignee ∧ t'.hasSession = t.hasSession := by
  intro t toState ctx t'
  rcases t with ⟨st, a, b⟩
  rcases ctx with ⟨hasR, hasE⟩
  cases st <;> cases a <;> cases b <;> cases toState <;> cases hasR <;> cases hasE <;> intro hst hok <;> cases hst <;> cases hok <;> decide

theorem block_requires_reason : ∀ (t : TaskState) (ctx : Ctx) (t' : TaskState),
    apply t .blocked ctx = .ok t' →
    ctx.hasReason = true ∧ (t.status = .openState ∨ t.status = .inProgress) := by
  intro t ctx t'
  rcases t with ⟨st, a, b⟩
  rcases ctx with ⟨hasR, hasE⟩
  cases st <;> cases a <;> cases b <;> cases hasR <;> cases hasE <;> intro hok <;> cases hok <;> decide

theorem unclaim_clears_claim_exclusively : ∀ (t : TaskState) (toState : Status) (ctx : Ctx) (t' : TaskState),
    apply t toState ctx = .ok t' →
    (endsClaim t.status toState t.hasSession = true → t'.hasAssignee = false ∧ t'.hasSession = false) ∧
    (endsClaim t.status toState t.hasSession = false → t'.hasAssignee = t.hasAssignee ∧ t'.hasSession = t.hasSession) := by
  intro t toState ctx t'
  rcases t with ⟨st, a, b⟩
  rcases ctx with ⟨hasR, hasE⟩
  cases st <;> cases a <;> cases b <;> cases toState <;> cases hasR <;> cases hasE <;>
    intro hok <;> cases hok <;> decide

theorem blocked_holds_no_claim : ∀ (t : TaskState) (ctx : Ctx) (t' : TaskState),
    apply t .blocked ctx = .ok t' → t'.hasSession = false := by
  intro t ctx t'
  rcases t with ⟨st, a, b⟩
  rcases ctx with ⟨hasR, hasE⟩
  cases st <;> cases a <;> cases b <;> cases hasR <;> cases hasE <;> intro hok <;> cases hok <;> decide

end NeuroStrata.TaskMachine
