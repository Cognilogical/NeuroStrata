# Pluggable Workflow & Lifecycle Connectors

## Formal Workflow State Machine (`WorkflowStage`)

The workflow lifecycle is a finite state machine with 8 stages and 23 legal edges:

| Stage            | Description                                                                   |
| ---------------- | ----------------------------------------------------------------------------- |
| `Unpreflighted`  | Session has not loaded project snapshot/context                               |
| `ContextLoaded`  | Snapshot/memory preflight satisfied; ready to claim a task                    |
| `Claimed`        | Active task claimed in a valid workspace scope; ready to mutate               |
| `Mutating`       | Executing mutations within the Breath budget                                  |
| `BreathRequired` | Mutation budget reached; requires a breath note to return to `Mutating`       |
| `PreCheckpoint`  | Checkpoint trigger fired; validates ledger and receipt binding                |
| `PrePublish`     | Publish trigger fired; evaluates task + documentation gates                   |
| `Completed`      | Task closed via `neurostrata_task_complete` with extraction and clean targets |

`WorkflowEvent` triggers transitions with named guards:

- `claim_task` → `claimed` requires `has_valid_scope`
- `mutate` → `mutating` requires `mutations_since_note_after < breath_limit`
- `mutate` → `breath_required` requires `mutations_since_note_after >= breath_limit`
- `trigger_pre_checkpoint` → `pre_checkpoint` requires `has_receipt`
- `trigger_pre_publish` → `pre_publish` requires `task_gate_ok && doc_gate_ok`
- `complete_task` → `completed` requires `has_extracted_memory && dirty_targets == 0`

The static `WORKFLOW_TABLE` mirrors every legal edge for tooling (`neurostrata-mcp workflow transitions`). The serde-facing layer delegates directly to the const kernel in `crate::formal_kernel` so there is exactly one transition table.

## The `WorkflowConnector` Trait

```rust
pub trait WorkflowConnector: Send + Sync {
    fn connector_id(&self) -> &str;
    fn capture_scope(&self, root: &Path) -> GateScope;
    fn capture_state_digest(&self, root: &Path) -> (String, String);
    fn changed_paths(&self, root: &Path) -> Vec<String>;
    fn install_triggers(&self, root: &Path) -> Result<TriggerInstallReport>;
}
```

A `WorkflowConnector` is a pluggable implementation that knows how to:

1. **Capture scope** — enumerate the workspace files and directories under the task's purview
2. **Capture state digest** — compute a SHA-256 digest of the workspace state for change detection
3. **Detect changed paths** — list files that differ from the last known state
4. **Install triggers** — wire up hooks (pre-commit, pre-push, etc.) for the workspace

The shipped implementations are:

- **`GitWorkflowConnector`** — the default. Its changed paths are the branch's own changes, `<merge-base of refs/remotes/origin/main and HEAD>..HEAD` (git picks one base when there are several; without a merge base, which a shallow or unrelated history may lack, `@{u}..HEAD`, else `refs/remotes/origin/main..HEAD` as a tree diff), plus what `git status` reports as uncommitted (a new untracked folder shows as one entry). A rename reports both its old and new path. The doc gate reads the same range (the task-coverage script also tries `origin/master` and `origin/develop`; the doc gate knows only `origin/main`), so a doc updated earlier on the branch counts, and, in a linear or single-merge-base history, a change from main at or below the fetched `origin/main` is not the branch's (task neurostrata-yayj). At push, the hook gates each pushed commit instead (`task gate --rev`): the doc gate then uses the same range ending at that commit, `committed_diff_range_at`, and leaves out what `git status` reports (#1076). With `--ref`, a range with no merge base is bounded by that branch's own upstream (`<branch>@{u}`) when it resolves, else by `refs/remotes/origin/main`. When the pushed commit has a `docs/manifest.json` (the doc gate runs only then; its file checks run on a copy of that commit's `docs/` folder), a commit with no knowable range, or a range git cannot list (`committed_changed_paths` returns none), refuses the push.
- **`ManifestWorkflowConnector`** — a non-git connector that reads `.NeuroStrata/workflow-connector.json`

## Configuring Non-Git Workspaces (`.NeuroStrata/workflow-connector.json`)

Non-git workspaces declare their connector in `.NeuroStrata/workflow-connector.json` (or via `NEUROSTRATA_WORKFLOW_CONNECTOR_FILE`):

```json
{
  "connector_id": "manifest",
  "stream": "main",
  "workspace": "/workspace/project",
  "revision_id": "rev-001",
  "dirty_state_hash": "clean-001",
  "changed_paths": ["src/workflow/mod.rs"],
  "triggers": {
    "pre-checkpoint": "neurostrata-mcp task validate MyProject",
    "pre-publish": "neurostrata-mcp task gate MyProject --strict && neurostrata-mcp doc-gate"
  }
}
```

`WorkflowConnectorManifest` accepts:

- `connector_id` (or alias `connector`, default `"manifest"`)
- `stream` + `workspace` (or `scope: { "branch": "...", "worktree": "..." }`)
- `revision_id` and `dirty_state_hash` (optional overrides for deterministic state digests)
- `changed_paths` (explicit list of modified paths for surface-diff gates)
- `triggers` as either a stage-to-command map (`{ "pre-checkpoint": "...", "pre-publish": "..." }`) or a list of stage names (`["pre-checkpoint", "pre-publish"]`)

## Writing a Custom Third-Party Workflow Connector

To implement a custom connector, define a struct that implements `WorkflowConnector`. Note that there is **no connector registry**: `resolve_workflow_connector` is a hardcoded two-way switch — it returns a `ManifestWorkflowConnector` when a manifest is configured (via `NEUROSTRATA_WORKFLOW_CONNECTOR_FILE` or `.NeuroStrata/workflow-connector.json`), and `GitWorkflowConnector` otherwise. Wiring a custom connector therefore requires editing `resolve_workflow_connector` in core code; it cannot be registered from outside the crate:

```rust
use crate::workflow::connector::WorkflowConnector;

pub struct MyCustomConnector;

impl WorkflowConnector for MyCustomConnector {
    fn connector_id(&self) -> &str { "my-custom" }
    fn capture_scope(&self, root: &Path) -> GateScope { /* ... */ }
    fn capture_state_digest(&self, root: &Path) -> (String, String) { /* ... */ }
    fn changed_paths(&self, root: &Path) -> Vec<String> { /* ... */ }
    fn install_triggers(&self, root: &Path) -> Result<TriggerInstallReport> { /* ... */ }
}
```

`resolve_workflow_connector` inspects `.NeuroStrata/workflow-connector.json` (or falls back to `git`), constructs the appropriate connector, and returns it for non-trust uses such as `workflow status` display. The connector is **not** used by the workflow state machine: `src/workflow/machine.rs` and `src/workflow/connector.rs` never reference each other, and the machine is evaluated only through `evaluate_workflow_transition` (for example by the `workflow transitions` CLI sample). Trust-bearing consumers — receipt binding (`compute_worktree_state`), retention re-verification, gate scope (`GateScope::capture`), and the documentation gate's changed set — use `GitWorkflowConnector` directly, so a manifest connector cannot attest the state those consumers bind to. When `committed_diff_range` resolves a range but `committed_changed_paths` fails, `GitWorkflowConnector::changed_paths` logs an error and runs conservative fallbacks (`git diff-tree --name-only -r HEAD`, then `git show --name-only`) instead of silently returning an empty committed diff set.

Source of truth: `src/workflow/connector.rs` and `src/workflow/machine.rs`.

## Verification Note — Rust Edition 2024

The workspace moved from Rust edition 2021 to edition 2024. `src/workflow/connector.rs`
has nested `if`s merged into `let` chains and the tree is reformatted, so the
`WorkflowConnector` trait, the `WorkflowStage` transition table and connector
resolution keep the shapes documented above. `src/workflow/machine.rs` changed only
in formatting: its sole diff is the order of names inside one `use`.

`src/workflow/mod.rs` is the other visible change: commit 522dcf3c dropped the
module's unused re-exports. `WorkflowConnector`, `GitWorkflowConnector`,
`ManifestWorkflowConnector`, `TriggerInstallReport`, `WorkflowEdgeSpec` and
`WorkflowTransitionOutcome` are no longer re-exported from `workflow`; read them
from `workflow::connector` and `workflow::machine`. A third-party connector written
against the earlier revision does not compile unchanged.
