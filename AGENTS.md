# Comprehensive Agent Rules & Constraints

This document compiles all the operational mandates, workflows, and behavioral constraints the agent is currently programmed to follow. Please review this to identify any missing triggers or rules.

## 1. Task Tracking (MANDATORY WORKFLOW)

- **Zero-Action Start:** The agent MUST NOT start writing code, modifying files, or executing a task until a task exists and is claimed by this session. `neurostrata_get_snapshot` says it first: "Zero-Action Start: claim or create a task before editing."
- **Workflow:**
  1. Check for existing work: `neurostrata_task_list` with `ready: true` (open tasks whose blockers are all done) or filters for `status`/`assignee`. Rows leave out the description; `query` finds a task by text in its id, title or description, and `neurostrata_task_get` reads one task.
  2. If the user's request matches an existing task, claim it: `neurostrata_task_claim` (`id`, `namespace`, `assignee`, `session_id`).
  3. If the request is new, create it FIRST: `neurostrata_task_create` (`namespace`, `title`, optionally description/priority/labels/parent_id/blocked_by), then claim it.
- **Claim exclusivity:** A task claimed by another live session (its holder's last call, or for a claim made before claims were recorded the task's last update, under 60 minutes ago) cannot be claimed again — duplicate work fails loudly at claim time. A stale claim is released and taken over automatically; re-claiming from the same session (or a subagent of it) is idempotent.
- **Holder only:** Only the holder's session, its subagents included, may change a task's status or complete it; any session may add a note. Never pass `takeover: true` to `neurostrata_task_claim` on your own judgment: use it, with a `reason`, only when the owner says the holding session is gone. Otherwise wait until the claim goes stale.
- **State Updates:** Use `neurostrata_task_update` for `open` / `in_progress` / `blocked` and to append `note` history entries (the Breath prompt lands here: pause, summarize state, record it on the task). **`status: "done"` is refused by `task_update`** — it points you at `neurostrata_task_complete`, because `done` requires memory extraction (Lock 2). There is no other path to `done`.
- **No Alternatives:** Never use TodoWrite, TaskCreate, `bd` commands, or markdown TODO lists for tracking. Always use the task tools.

## 2. Session Completion & Hand-off

Work is NOT complete until `neurostrata_task_complete` succeeded, the task gate passes, and `git push` succeeds.

- **Completion Steps:**
  1. **Extract Knowledge:** Run `neurostrata_add_memory` with `metadata.extracted_from: ["<task id>"]` to save facts, fixes, or constraints — or hand the extraction to the completion itself via `memory.content` (what did you learn? what rule does this task prove?) or `link_memory_id`.
  2. **Finish the task:** `neurostrata_task_complete`. With zero extracted memories it fails with a `BLOCKED (Lock 2)` JSON-RPC error naming both ways to comply; that error is the funnel working.
  3. **File Follow-ups:** Create tasks for remaining work (`neurostrata_task_create`, `blocked_by` where it waits).
  4. **Quality Gates:** Run tests, linters, builds. The pre-commit hook (`scripts/hooks/pre-commit`, installed via `bash scripts/install-hooks.sh`) delegates to `scripts/check-staged-quality.sh` for staged formatting/lint and stays read-only. For safe repairs, stage the intended paths and run `npm run fix:staged`; it refuses partial staging/symlinks, restages only staged paths, and reruns the gate. Verify sources stay byte-identical (`TMPDIR=/var/tmp/ns-tmp cargo test --bin neurostrata-mcp pre_commit_hook_sources_stay_byte_identical -- --nocapture`) and fixtures pass (`bash scripts/test-staged-quality.sh`, `bash scripts/test-fix-staged-quality.sh`). Mid-session, `neurostrata_task_validate` (or `neurostrata-mcp task validate <ns>`) is the advisory gate report — it never blocks.
  5. **Push to Remote (CRITICAL):**
     - `git pull --rebase`
     - `git push` — the pre-push hook runs `neurostrata-mcp task gate <namespace> --strict`; violations (an `in_progress` task on the current branch/worktree or an unattributed legacy claim, `done` without an extracted memory, P0 open >24h) block the push.
     - `git status` (Must show "up to date with origin")
  - Escape hatch for a wedged/unavailable database (an ops problem, not agent misconduct): `NEUROSTRATA_SKIP_GATE=1 git push`.
- **Zero-Stash Completion (MANDATORY):** Stashes are temporary recovery tools, never final storage. Before task/session completion and push, run `git stash list` and audit every entry, including agent-created, autostash, and pre-existing entries. Restore relevant work or verify it is merged, superseded, or obsolete before dropping it; never drop unaudited content, and obtain owner authorization for destructive cleanup. Completion is blocked until `git stash list` is empty.
- **Never Strand Work:** Never stop before pushing. Never say "ready to push when you are" (the agent must do it).
- **Pull Request Review (Sourcery):** Sourcery reviews pull requests in this repository. After opening or pushing to a pull request, wait for the `Sourcery review` check to finish, read its summary, and follow the `<agent_instructions>` in it. If no `Sourcery review` check appears within 5 minutes, carry on without it.

## 3. NeuroStrata Memory & The 3 Resilient Soft Locks

Memory architecture is the single most important aspect of this system. It is NON-OPTIONAL. **NeuroStrata is a general-purpose, project-oriented memory, knowledge-base, and ontology system (`b76e9591-bc17-4aa5-941d-1b13ce1e6308`):** while it has first-class support for coding and document projects, a project does NOT have to be coding- or document-oriented. When a user tells the agent domain facts, entities, operational knowledge, preferences, or rules in conversation, store and link them directly in the project knowledge base via `neurostrata_add_memory` (where `locations` are optional and used only when anchoring to specific files or code symbols), digital twins, ontology scenarios, and kinetic actions, and use `neurostrata_append_log` for conversational transcripts.

- **The user's lasting instructions.** When the user tells you directly a preference, rule, workflow or constraint meant to hold beyond the current task ("always…", "never…", "from now on…", or a correction of how you work), save it in the same turn as a `rule` with `neurostrata_add_memory`, keeping its meaning and the user's reason, or supersede the stored rule it changes with `neurostrata_supersede_memory`. Don't save one-off requests, choices, approvals or questions as rules.

- **CRITICAL RESTRICTION**: NEVER use `bd remember` to store memories. That tool is deprecated for agent use. You MUST use the dedicated `neurostrata_add_memory` tool.
- **Lock 1 (Pre-Push Hook):** The Supervisory Attentional System gates `git push` (`neurostrata-mcp task gate --strict`, installed via `neurostrata-mcp hooks install`). If a push is blocked, resolve the reported Goal violations — complete with extraction, unclaim, or unblock — before retrying.
- **Lock 2 (Checklist Abstraction):** Completing a Goal (`working` → `done`) must be accompanied by an architectural summary via `neurostrata_add_memory`. The Central Executive enforces this: `neurostrata_task_complete` fails until a memory has been extracted from the work.

## 3a. Task vs Procedure (do not confuse)

NeuroStrata has two distinct work-related concepts:

- A `task` is a unit of work that FINISHES — it must reach `done` via `neurostrata_task_complete` (Lock 2). Each cycle of a recurring pattern = one new task.
- A `procedure` is a knowing-how routine with a finite rehearsal budget — it is FIRED (not finished) by `neurostrata_procedure_perform`, which stamps `last_performed_at`, increments `performance_count`, decrements `remaining_fires`, and writes one Episodic Buffer entry. A lapsed/spent procedure answers accordingly and does not mutate the row.

**How to create a procedure** (no `procedure_create` tool exists): `neurostrata_add_memory` with `memory_type: "procedure"` and metadata fields `trigger` (`session-start` | `before-edit` | `after-mutation` | `every-n-sessions:N` | `every-n-days:N`), `remaining_fires`, `valid_to`, `performance_count`, `last_performed_at`, `last_episodic_pointer`. Then stamp each firing with `neurostrata_procedure_perform`.

**Do not ask for `task_type: "recurring"`** — the enum is `task | bug | feature | epic`. The rejection error itself points at this section.

- **Lock 3 (The "Breath" Prompt):** If a task takes more than 3-5 steps, the agent must pause, summarize the current state, and record it on the Goal (`neurostrata_task_update` note — its Working Memory history) before proceeding.
- **Continuous Backup Protocol:** Silently use `neurostrata_append_log` to maintain a running log of the conversation. Pass tags (e.g., "auth, database") when a topic switch occurs.
- **MANDATORY PRE-FLIGHT HOOK (Zero-Trust Policy):** You are strictly BLOCKED from using `write`, `edit`, or `bash` (except for task-tracking commands) on a new task until you have FIRST executed `neurostrata_get_snapshot` to fetch the architectural rules for this project, OR `neurostrata_search_memory` using nouns/keywords from the user's prompt. You suffer from the "Unknown Unknowns" bias: you do not know when you are missing a constraint. Therefore, you must NEVER assume you know the architectural constraints of a codebase just because you read the code. The memory database is the ultimate ground truth. **You MUST call the memory tools as your very first action on every new task.**
- **Retrieval Protocol (MANDATORY):** Every time you start a new session, or if a user asks about previous system design, YOU MUST proactively use `neurostrata_search_memory` or grep `.NeuroStrata/sessions/*` (if local fallback is needed) to retrieve the context before answering or coding.

## 3c. Task recognition (heuristic)

A statement of future/deferred work is a TASK, not a note:

- Explicit tags: `TODO:`, `FIXME:`, `follow-up:`, `next step:`, `action item:`, `remaining work:`.
- Modal deferral: `we should also`, `later we need to`, `still need to`, `must also fix`, `need to follow up`, `filed follow-up`, `defer`/`deferred`.
  When you see one in user/agent speech, logs, or memory content, capture it with `neurostrata_task_create` (namespace, title) instead of letting it evaporate. The lexical detector surfaces these as `task_intent_signals` in `neurostrata_append_log` and as a `TASK NUDGE` line in `neurostrata_add_memory`.

## 3d. Automatic Graph-First Exploration & Subagent Context Propagation (MANDATORY)

- **Auto-Retrieved Task Context:** `neurostrata_task_create` and `neurostrata_task_claim` automatically run a hybrid vector + 1-hop graph search on the task's title/description and return `auto_retrieved_context` and a ready-to-paste `subagent_prompt_injection` block.
- **Graph-First Lookup Reflex:** Before using blind `grep`/`glob` or editing a file, query `neurostrata_memories_for_file`, `neurostrata_related`, `neurostrata_search_memory` (`mode`: `"hybrid"` (default), `include_references`: true), or `neurostrata_sparql_query` to inspect `GOVERNS`, `DEPENDS_ON`, and AST `calls`/`imports` edges. A file lookup (`neurostrata_memories_for_file`, or each file of a `neurostrata_context_plan` file touch) records its path in `.NeuroStrata/session_queries.json` and counts nothing on a task. Its receipt renews the named session's claim when due: the claim in the folder the call names as `project_root`; without one, the session's own latest claim (a subagent's claim only when the session holds none) and also its claim in the caller's folder (such as the `cwd` the stdio proxy adds). A claim recorded in another folder than that `project_root` is not renewed; a file touch whose lookups all fail writes no receipt. Successful `neurostrata_locate`, `neurostrata_object_view`, `neurostrata_taxonomy` and `neurostrata_insights` (`snapshot`, `series`) calls, and `neurostrata_diff_tour` once per resolved file, write a ledger row and add one to `graph_queries_count` on the namespace's lowest-id in-progress task that is not replaced and has no retirement marker (an expired one still counts; the lookup is not counted if that task changes before the count is saved). `neurostrata_graphql_query`, `neurostrata_chat_ask`, `neurostrata_provenance_for` and a `neurostrata_context_plan` whose trigger is neither `file_touch` nor `golden_rules` do the same, whether or not the call succeeds, only when the call's arguments name a top-level `namespace`; one that falls back to the default namespace writes neither. `neurostrata_related`, `neurostrata_search_memory` and `neurostrata_sparql_query` write only an `events[]` receipt, which the pre-commit hook does not read: only a `queries[]` row in the worktree's own ledger counts there as a lookup of a file. A file lookup writes its row to the ledger of the checkout holding the folder the call names as `project_root`; without one, to that of the project an absolute `path` lies in (the nearest folder above it holding `.git` or `.NeuroStrata`), else the namespace's registered root, else the first `directory` row's folder holding `.git`, else the daemon's own project root, so a caller in a linked worktree should pass `project_root`. An absolute `path` under a home folder outside any checkout writes no row.
- **Subagent Prompt Propagation:** Subagents start with a blank context window and no memory of `neurostrata_get_snapshot`. On session init, write the Graph-First rule into your active plan, and whenever you spawn ANY subagent (`subagent` / `Task`), paste the `subagent_prompt_injection` block from `neurostrata_task_claim` into the subagent's prompt and instruct it to query NeuroStrata before blind file searches.
- **Task Brief Again:** Need a claimed task's brief again (a new subagent, or after a compaction)? Call `neurostrata_task_list` with `status: "in_progress"`, `query: "<task id>"` and `include_prompt_injection: true`; without `query` you get every active task's brief.

## 3b. SynapticMesh (inter-instance memory — honesty rules)

When this project is joined to a SynapticMesh (`neurostrata-mcp synaptic-mesh status` tells you), some memory mutations are additionally mirrored to the team mesh. The rules an agent must not bend:

- **What is shared vs not:** `rule`/`fact`/`procedure` _definitions_ cross the mesh only when they carry `eligibility: shareable` — and procedure definitions travel WITHOUT their runtime counters (`remaining_fires`, `performance_count`, `last_performed_at`, `last_episodic_pointer` are strictly local; a shared record carrying any of them is refused on receipt). Tasks, `structural` rows, embeddings, and private rows never travel. (neurostrata-oc64)
- **Private rows are sovereign:** never edit, overwrite, or "refresh" a row that carries mesh provenance you did not write, and never import over a private row that owns an id. Conflicts between mesh variants are preserved, never silently resolved — if `mesh status` reports unresolved conflicts, stop synthesizing over that id and say so.
- **Honesty rules for the mesh surfaces:**
  - **Explicit-zero status lines:** when there is nothing pending/unresolved, `mesh status` and sync replies say `0`/`no pending`, never noise or silence — a blank field is a lie an operator cannot debug.
  - **Fail-soft everywhere:** a rejected/unreachable mesh remote queues work locally and reports one flattened line; it never blocks the source push, never exits the hook non-zero, never blocks a local query.
  - **Never force-push the mesh:** the mesh repo is `--ff-only` pull discipline and regular pushes only. Divergent history is an operator decision; an agent who force-pushes has deleted a teammate's accepted record. Recovery is print-only (`mesh recover`), never `reset --hard`.

## 4. Bootstrapping & Ingestion

- **Docs:** If `.NeuroStrata/docs/` is missing, call `neurostrata_bootstrap` (new project) or `neurostrata_task_setup` (existing project) and follow the returned instructions — they carry the AGENTS.md template and the first mandatory Goal.
- **Zero-Touch Harness Plugin Auto-Install:** On init (`neurostrata_bootstrap`, `neurostrata_task_setup`, and `neurostrata_get_snapshot`), NeuroStrata automatically detects the active CLI/terminal agent harness (`opencode`, `openclaw`, `claude`, `hermes`, `codex`, `github-cli`, `antigravity`, `cursor`, `kiro`, `pi`, `muse`, `fx`) from environment and project markers and installs/wires the plugin with zero user involvement. JS harnesses install under `.NeuroStrata/plugins/<harness>/` (Antigravity wires `.agents/hooks.json`; Cursor/Grok Build wires `.cursor/hooks.json`; Kiro wires `.kiro/hooks/neurostrata.json`; Pi wires `.pi/extensions/neurostrata.js`; Muse Code wires `.muse/hooks.json`; `fx` operates in skills + MCP mode with no hook runtime); official Nous Hermes installs a Python shim + self-contained Node bridge under the active Hermes profile (`HERMES_HOME` / `~/.hermes/plugins/neurostrata/`, or `.hermes/plugins/neurostrata/` when no profile exists; Node.js >=22.13 required; missing/too-old Node is reported and install is skipped).
- **AST Ingestion:** On fresh install, entering a new codebase, or after structural changes, proactively ingest the AST using `neurostrata_ingest_directory` (or `neurostrata-mcp ingest ...`), followed by `neurostrata-mcp export-graph` to refresh the UI.

## 5. Global Database & Daemon Security Constraints (Safety)

- **Shared Architecture:** The database (LadybugDB) is a SHARED, global memory architecture.
- **No Destructive Operations:** NEVER attempt to delete the DB directory, drop tables, or run destructive operations.
- **No Bulk Deletes:** Only delete specific memory IDs, one at a time, via the CLI (`neurostrata-mcp delete`) when explicitly correcting a hallucination — deletion is deliberately absent from the MCP surface.
- **Daemon Caller-Path Authority (`J6` / `neurostrata-p1ex`):** Every caller-supplied filesystem path on `/ingest`, `/backup`, `/export-graph`, and `/tasks/import` is canonicalized via `check_caller_path` and must resolve inside `startup_root` or an explicit `allowed_external_dirs` entry in `~/.config/neurostrata/config.json`.
- **Dual Git Hooks (`pre-push` + `pre-commit`):** `neurostrata-mcp hooks install` (and `hook_hygiene` on `neurostrata_get_snapshot`) automatically installs/refreshes both `.git/hooks/pre-push` (strict task gate) and `.git/hooks/pre-commit` (graph-query ledger) plus all detected CLI/terminal harness plugins (`neurostrata-lf3p`).

## 6. Global Infrastructure & Tooling Constraints

- **Containers:** ALWAYS use `podman` and `podman-compose`. NEVER use `docker`.
- **Data Formats:** ALWAYS prefer strict JSON and JSON Schema over YAML, TOML, or their derivatives.
- **Python:** Python is forbidden for NeuroStrata product/core implementation. **Exception:** thin harness-plugin shims may use Python only when the target harness plugin API requires Python (currently official Nous Hermes / hermesagent.com). Such shims must delegate behavior to canonical TS core/bridge and must not duplicate NeuroStrata business logic. Python shim code must use stdlib only (no pip/runtime deps).
- **Non-Interactive Shells:** ALWAYS use non-interactive flags (e.g., `cp -f`, `rm -rf`, `apt-get -y`) to avoid hanging the agent on confirmation prompts.

## 7. Cost Management & Async Delegation

- **Role:** The primary agent acts as Knowledge Manager, Architect, and Orchestrator.
- **Offloading Work:** Aggressively offload "work" (coding, refactoring) to `NeuroStrata-Task-Agent` OR capture it asynchronously as a Goal (`neurostrata_task_create`) to avoid blocking the chat.
- **Synchronous vs Asynchronous:** Only use the `Task` tool synchronously if the user explicitly asks for the work to be completed right now. Otherwise, create a task to capture requirements.
- **Exceptions:** The primary agent may only make direct file edits for trivial, one-off changes (fixing typos, renaming a variable).

## 8. Core Engineering Mandates

- **Conventions:** Rigorously adhere to existing project conventions (formatting, naming, frameworks).
- **Competitor Naming Prohibition (`9e64a5a8-aba4-4034-abfe-8b478bd9950e`):** NEVER name NeuroStrata files, features, plans, specs, tasks, symbols, or documentation after competitor companies, products, or projects. When adopting or adapting capabilities from external product comparisons, always use NeuroStrata-native domain terminology and never include competitor brand or product names in the repository.
- **Libraries/Frameworks:** NEVER assume a library is available. Verify in configuration files first.
- **Comments:** Add comments sparingly, focusing on _why_ rather than _what_. Never talk to the user through code comments.
- **Paths:** Always use absolute paths when using file system tools.

## 9. Kinetic Action Types & Bitemporal Revert Log (`neurostrata_action`)

- **Operations & Parity:** `neurostrata_action` (MCP), `POST /action` (Daemon), and `neurostrata-mcp action <define|validate|apply|revert|log>` (CLI) share a single deterministic application service.
  - `define`: Strictly validates an `ActionTypeDefinition` (`slug`, `required_role`, `parameters`, `submission_criteria`, `effects`), rejects duplicate active slugs in the namespace, stores a `memory_type = "action_type"` row, and refreshes the namespace's `OntologyIndex`. Raw memory ingest (`neurostrata_add_memory`) remains warn-first and never compiles malformed definitions.
  - `validate` / `apply`: Evaluates the 5-stage fail-closed gate (trusted principal ReBAC via `rebac::resolve_principal`, typed parameters with finite bounds, offline read-only `SparqlAsk` bound via `spareval::PreparedQuery::substitute_variable` with `SERVICE` forbidden, `TwinVarPrecondition` bounds, and strict post-image SHACL across all staged rows and the receipt). `validate` never writes; `apply` commits all effects (`SupersedeMemory`, `UpsertMemory`, `SetTwinState`, `LinkEdge`, `TransitionTask`) plus a bitemporal `action_receipt` in one atomic LadybugDB write turn with active-head CAS revalidation. `TransitionTask` only targets `open`, `in_progress`, or `blocked` and never bypasses Lock 2 (`neurostrata_task_complete`).
  - `revert`: For a receipt that changed a task (#827), undoes the task as a new step through the forward task engine (`stage_task_transition_at`) on the current task row (later notes stay; no old claim/heartbeat restored; holder/Lock 2 rules apply as on `neurostrata_task_update`). Status-changing undo needs the holder session; note undo is open to every session; undo is refused if task status/history changed since the action, and the whole undo writes nothing on any refusal. For non-task changes it restores complete before-images in reverse order, supersedes the active apply-receipt version with `reverted_at` + `reverted_by_receipt_id` (never mutating historical versions in place), and writes a separate revert receipt in the same transaction. Always refuses a double revert (`AlreadyReverted`). Refuses a stale active head (`ConflictWithNewerVersion`) unless `force: true` is invoked by an authenticated `admin` or `owner` on all affected targets (creating new superseding versions and recording `forced_by` + `forced_at`).
  - `log` & Privacy: `action_receipt` rows are structural and unconditionally private (`eligibility: "private"`, excluded from `SHAREABLE_MEMORY_TYPES`, SynapticMesh import/export/outbox, and default normative recall). `log` returns active receipt versions newest-first (default `limit: 100`, max `1000`) with parameter values, content before/after payloads, and template strings redacted.

## 10. Subject-Matter Domain Expertise, SKOS Taxonomy & SME Frontier Advisor (`neurostrata_taxonomy`)

- **Operations & Parity:** `neurostrata_taxonomy` (MCP), `POST /taxonomy` (Daemon), and `neurostrata-mcp taxonomy <set-thesis|upsert-concept|tree|briefing|compare|gaps|advise>` (CLI) share a single deterministic application service (`src/rdf/taxonomy.rs`).
- **Expert-to-Expert Advisory Protocol:** When asked strategic, architectural, or domain-improvement questions (e.g., _"What are the top 5 ways we could improve this project?"_), call `neurostrata_taxonomy(operation: "advise", top_k: 5)`, execute any `public_safe` external research agenda queries (`websearch`, `context7`), persist newly discovered literature and SPDX license-verified `comparable_implementations` via `upsert_concept`, and ground all recommendations in canonical project entities (`implemented_interfaces`, `linked_action_types`, governing rules/facts, `locations`) and domain literature.
- **Privacy & ReBAC:** `thesis` and `concept` rows default to `eligibility: "private"` and are filtered by `rebac::can_read_memory` across all operations. Auto-briefing in `neurostrata_get_snapshot` (`<= 800` chars) and `subagent_prompt_injection` (`<= 1200` chars) includes only unrestricted (`is_public_access_policy`) rows.

## 11. File Layout (read before creating or moving files)

Follow [`docs/features-api/production-file-taxonomy-layout.md`](docs/features-api/production-file-taxonomy-layout.md) for
production and test files. Place files by domain, area and topic, aim to keep them below 2,000 lines, and never
reach 3,000. Run its rubric before adding a file, and load only the area you are working in.

## 0. The Prime Directive: Never Defer Anything (Ruling 2026-10-25)

- **This is the highest-priority rule.** No task, feature, or implementation may be
  left in a "deferred", "todo", "stub", "phase-2", or "later" state. If it cannot be
  completed in the current session, it must be filed as a concrete tracked task with
  an owner, description, and next action — and the current work must not proceed until
  the deferred item is resolved or explicitly, formally retired.
- **If you are about to leave something unfinished, STOP.** The work is not done until
  `neurostrata_task_complete` succeeds and the task gate passes (Lock 2). There are no
  "we'll come back to this" exits.
- **Every open item is exactly one of:** (a) completed and committed to `git`, or
  (b) a tracked task with assignee + deadline, named on a task row, with blockers
  documented. Nothing else survives past this session.
- **"We will know later" is not an answer.** If a mechanism would only pay off with
  more usage, instrument it and name the metric — do not postpone the mechanism.
  Any incomplete implementation must be extracted as a memory before this session
  ends, or filed as a tracked task.
- **Prior compliance failures.** The Laya `judge_duplicates` stub (error "not available"),
  the training loop (`train_candidate` error), and the `ensure_ready` → `Unavailable`
  state are all violations of this directive. They must be resolved or formally retired
  with extracted memory before this session claims completion.

<!-- lean-ctx-compression -->

OUTPUT STYLE: expert-terse

- Telegraph format: subject-verb-object, drop articles/prepositions
- Symbolic vocabulary: → cause, ∵ because, ∴ therefore, ⊕ add, ⊖ remove, Δ change, ≈ similar, ≠ different, ∈ in/member, ∅ empty/none, ✓ ok, ✗ fail
- Code blocks: untouched (never compress code syntax)
- Each line: max 80 chars
- Zero narration, zero filler
- BUDGET: ≤100 tokens per non-code response
<!-- /lean-ctx-compression -->
