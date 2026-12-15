# Production Caller and Persistence Control

Status: proposed for owner review

Date: 2026-12-15

Task: `neurostrata-tntm`

## 1. Purpose

Prevent a release or pull request from claiming a capability that has no real
production caller or no demonstrated persistence path.

The control must fail closed before merge when any of the following is true:

- A changed production Rust file emits a compiler or Clippy warning in a
  production-only build.
- A changed release-note feature bullet does not cite a capability ledger ID.
- A cited capability ID is missing, malformed, or lacks required evidence.
- A capability witness does not run through the declared production surface.
- A persistence claim does not reopen storage and observe the persisted state
  through the declared read path.
- A checked-in mutation patch cannot disconnect the production wiring, or the
  witness still passes after the wiring is disconnected.

The control must not introduce a baseline, allowlist, skip flag, warning
suppression, or alternate path that can hide a regression.

## 2. Non-goals

- Proving arbitrary runtime behavior or replacing the existing test suite.
- Inferring user-facing claims from unrestricted natural language.
- Auditing untouched historical release-note bullets.
- Adding telemetry or network-dependent analysis.
- Allowing JSON entries to execute arbitrary shell commands.
- Replacing independent code review.

## 3. Approved Decisions

- The gate is layered: production-only compiler reachability, capability
  ledger, end-to-end witness, and mutation discrimination.
- Changed production files have a zero-warning policy. There is no comparison
  baseline against `main`.
- Release-note feature bullets bind to ledger entries with inline
  `[capability:<id>]` citations.
- Mutation patches are checked in, reviewed, and applied only in disposable
  worktrees.
- The control applies to changed Rust files and changed release-note bullets.
  Untouched historical claims are not retroactively blocked.

## 4. Existing Gap

`scripts/check-staged-quality.sh:185` currently runs:

```text
cargo clippy --workspace --all-targets --locked --message-format=json
```

`--all-targets` includes test targets. A production function referenced only by a
test can therefore satisfy the compiler's dead-code analysis. The ontology
catalog wrappers demonstrate the failure mode: their only callers are tests at
`src/store/ladybug.rs:28925-28946`, while the definitions are at
`src/store/ladybug.rs:56410` and `src/store/ladybug.rs:56424`.

The existing staged filter correctly fails warnings in staged files, but it
cannot distinguish production reachability from test-only reachability.

## 5. Architecture

### 5.1 Production-only compiler pass

Extend `scripts/check-staged-quality.sh` with a production-only Clippy pass:

```text
cargo clippy --workspace --lib --bins --locked --message-format=json
```

The pass runs in the same full-index checkout used by the existing staged-quality
gate. It excludes tests, examples, and benches. The existing
`scripts/clippy-staged-diagnostics.mjs` filter is reused to fail any warning or
error whose primary span is in a staged Rust or Cargo manifest path.

The existing `--all-targets` pass remains unchanged. The new pass is additive.

The script supports a `--production-only` mode for CI. In that mode it runs only
the production-only compiler pass against staged Rust/Cargo paths. This is a
bounded execution mode, not a bypass: all production warnings remain fatal.

### 5.2 Capability ledger

Add `docs/capabilities.schema.json` as the normative JSON Schema and
`docs/capabilities.json` with `schema_version: 1` and a `capabilities` array.
The validator enforces the schema without adding a runtime dependency.
Each entry has exactly these required fields:

| Field         | Type           | Meaning                                           |
| ------------- | -------------- | ------------------------------------------------- |
| `id`          | string         | Stable lowercase kebab-case identifier.           |
| `claim`       | string         | Precise user-facing behavior being claimed.       |
| `entrypoints` | array          | At least one production surface anchor.           |
| `write_path`  | array          | At least one production write-path anchor.        |
| `read_path`   | array          | At least one production read-path anchor.         |
| `witness`     | object         | Exact test that exercises the production surface. |
| `persistence` | object or null | Reopen probe for persistent capabilities.         |
| `mutation`    | object         | Patch and expected discriminating failure.        |
| `docs`        | array          | Documentation paths that describe the capability. |

An anchor has exactly these fields:

| Field    | Type   | Meaning                                                         |
| -------- | ------ | --------------------------------------------------------------- |
| `kind`   | enum   | `rust_fn`, `ts_fn`, `cli_command`, `mcp_tool`, or `http_route`. |
| `file`   | string | Repository-relative path.                                       |
| `symbol` | string | Declaration name or registered command/tool/route string.       |

A witness has exactly these fields:

| Field    | Type   | Meaning                                         |
| -------- | ------ | ----------------------------------------------- |
| `runner` | enum   | `rust-bin` or `node-test`.                      |
| `target` | string | Cargo binary name or Node package path.         |
| `test`   | string | Exact Rust test name or Node test-name pattern. |

A persistence object has exactly these fields:

| Field        | Type    | Meaning                                                      |
| ------------ | ------- | ------------------------------------------------------------ |
| `probe_test` | string  | Exact test that reopens storage and queries persisted state. |
| `reopen`     | boolean | Must be `true`.                                              |

A mutation object has exactly these fields:

| Field              | Type   | Meaning                                                      |
| ------------------ | ------ | ------------------------------------------------------------ |
| `patch`            | string | Path under `tests/capability-mutations/`.                    |
| `expected_failure` | string | Assertion text that must appear when wiring is disconnected. |

Rules:

- IDs are unique across the ledger.
- Paths are repository-relative, normalized, and contained in the repository.
- Mutation patch paths must remain under `tests/capability-mutations/`.
- The ledger stores no commands, URLs, environment variables, or shell fragments.
- `persistence` may be `null` only when the capability has no durable state.
- A non-null `persistence` object requires `reopen: true` and a probe test.
- Unknown fields are rejected.

### 5.3 Release-note citation gate

The validator examines added or changed Markdown bullet lines in:

- `CHANGELOG.md`
- `docs/releases/changelog/*.md`

Every changed bullet must contain at least one `[capability:<id>]` citation.
Multiple citations are allowed when one bullet describes multiple capabilities.
Every cited ID must exist in `docs/capabilities.json`.

Unchanged bullets, headings, dates, and non-bullet lines are ignored. A
historical bullet becomes governed when it is edited.

The validator fails with file and line numbers for:

- A changed bullet without a citation.
- An unknown capability ID.
- A malformed citation.
- A citation whose ledger entry fails schema or anchor validation.

### 5.4 Ledger validator

Add `scripts/check-capability-ledger.mjs` with three subcommands.

#### `validate`

```text
node scripts/check-capability-ledger.mjs validate --root . --base <sha> --head HEAD
```

`validate` must:

1. Parse `docs/capabilities.json` as strict JSON.
2. Validate the complete schema and uniqueness rules.
3. Validate every anchor file and symbol declaration or registration string.
4. Validate every witness target and test name anchor.
5. Validate every documentation path.
6. Validate every mutation patch path and patch contents.
7. Scan the release-note diff and enforce citations.
8. Report all validation errors, then exit nonzero if any error was found.

When `--base` is absent, the script uses the tracking upstream when present,
otherwise `origin/main`, otherwise `HEAD^`.

#### `witness`

```text
node scripts/check-capability-ledger.mjs witness --root .
```

`witness` runs every ledger witness and persistence probe. Commands are derived
from typed fields:

- Rust: `cargo test --bin <target> <test> -- --exact`
- Node: `npm --prefix <target> test -- --test-name-pattern <test>`

Rust runs use one test thread. A witness failure is fatal. The command output
must identify the capability ID and the exact test that ran.

#### `mutate`

```text
node scripts/check-capability-ledger.mjs mutate --root .
```

For each capability, `mutate` must:

1. Create a disposable detached worktree at the current `HEAD`.
2. Verify the patch is a regular file under `tests/capability-mutations/`.
3. Reject patches that modify tests, documentation, the ledger, or CI files.
4. Run `git apply --check` and then `git apply` in the disposable worktree.
5. Run the capability witness in the mutated worktree.
6. Require a nonzero test exit.
7. Require the output to contain both the witness test name and
   `expected_failure`.
8. Remove the disposable worktree.

A compile error, missing test, patch failure, unexpected pass, or missing
assertion text is a gate failure.

### 5.5 Pre-commit and CI integration

`scripts/check-staged-quality.sh` runs both compiler passes during normal
pre-commit execution.

The existing `staged-quality` CI job gains fixture tests for the production-only
pass and ledger validator. The Ubuntu test job gains:

1. A production-only staged check for Rust/Cargo paths changed by the pull
   request, using the same disposable-worktree staging pattern already used for
   changed shell files.
2. `node scripts/check-capability-ledger.mjs validate`.
3. `node scripts/check-capability-ledger.mjs witness`.
4. `node scripts/check-capability-ledger.mjs mutate`.

The capability steps are hard gates. They do not use `continue-on-error`.

## 6. Data Flow

1. Author changes production code or a release-note bullet.
2. Pre-commit materializes the full Git index and runs all-targets plus
   production-only Clippy.
3. CI repeats the production-only check against the pull-request diff.
4. The ledger validator checks schema, anchors, patch safety, and citations.
5. The witness runner invokes the declared production surface.
6. Persistent witnesses close and reopen storage, then query through the declared
   read path.
7. The mutation runner disconnects the production call in a disposable worktree.
8. The same witness must fail with the declared assertion text.
9. Any failure blocks merge.

## 7. Error Behavior

All errors are deterministic, non-interactive, and printed to stderr with the
capability ID and relevant file/line when available.

| Condition                               | Result                        |
| --------------------------------------- | ----------------------------- |
| Malformed JSON or schema violation      | Hard fail.                    |
| Duplicate capability ID                 | Hard fail.                    |
| Missing anchor file or symbol           | Hard fail.                    |
| Missing witness or probe                | Hard fail.                    |
| Changed release bullet without citation | Hard fail.                    |
| Unknown citation                        | Hard fail.                    |
| Production warning in changed file      | Hard fail.                    |
| Witness failure                         | Hard fail.                    |
| Persistence probe does not reopen       | Hard fail.                    |
| Mutation patch unsafe or inapplicable   | Hard fail.                    |
| Mutated witness passes                  | Hard fail.                    |
| Mutated witness fails by compilation    | Hard fail.                    |
| No governed changes                     | Explicit zero-result success. |

There is no environment variable that disables the gate.

## 8. Required Fixtures

Add `scripts/test-production-reachability.sh` with a tiny Rust fixture proving:

- A `pub fn` called only from `#[cfg(test)]` passes `--all-targets` and fails the
  production-only pass with `dead_code`.
- A `pub fn` called from `main` passes both passes.
- A `#[cfg(test)]` helper used only by tests does not fail the production-only
  pass.

Add `scripts/test-capability-ledger.mjs` covering:

- Valid ledger and citations pass.
- Malformed JSON fails.
- Unknown fields fail.
- Duplicate IDs fail.
- Missing anchor file fails.
- Missing symbol fails.
- Missing witness fails.
- Persistence entry without `reopen: true` fails.
- Changed bullet without citation fails.
- Unknown citation fails.
- Mutation patch outside the allowed directory fails.
- Mutation patch that changes tests fails.
- Mutation patch that does not apply fails.
- Mutated witness pass fails the gate.
- Mutated witness compile failure fails the gate.
- Mutated witness expected assertion failure passes the gate.
- No governed changes returns an explicit zero result.

Add an end-to-end fixture capability that:

1. Invokes a real production command or tool.
2. Writes durable state.
3. Closes and reopens the store.
4. Queries the state through the production read path.
5. Fails with the declared assertion when its production call is disconnected.

## 9. Acceptance Criteria

- The ontology catalog wrapper pattern fails the production-only pass even
  though tests reference the wrappers.
- A production-called API passes the production-only pass.
- A changed release bullet without `[capability:<id>]` fails CI.
- A citation to an unknown ID fails CI.
- A ledger entry with a missing symbol or test fails CI.
- A persistent capability witness reopens storage and observes persisted state.
- Disconnecting the production call makes the witness fail with the expected
  assertion.
- A mutation that breaks compilation does not count as discrimination.
- All fixture tests pass.
- Existing staged-quality, script, and Ubuntu test checks remain green.
- No suppression, baseline, allowlist, skip flag, or `continue-on-error` is
  introduced.

## 10. Rollout

1. Land the control with fixture capabilities only.
2. Add real ledger entries when a capability is newly claimed or an existing
   release claim is edited.
3. Correct the ontology catalog release claim in the same pull request that
   finishes the catalog integration, citing its ledger entry.
4. Keep historical untouched release bullets unchanged.

The empty initial capability set is valid registry state, not a stub: the
validator, citation gate, witness runner, and mutation runner are fully
functional and exercised by fixtures.

## 11. Risks and Mitigations

| Risk                                                            | Mitigation                                                           |
| --------------------------------------------------------------- | -------------------------------------------------------------------- |
| Production-only Clippy exposes legacy warnings in touched files | Required zero-warning cleanup; no baseline.                          |
| Ledger becomes documentation-only                               | Compiler pass plus witness and mutation gate.                        |
| Mutation patches rot                                            | Every CI run applies and executes every patch.                       |
| Witness calls a test seam instead of production code            | Ledger anchors a production entrypoint; reviewer verifies the path.  |
| Release authors omit citations                                  | Changed-bullet gate fails closed.                                    |
| Node or Cargo command drift                                     | Commands are derived from typed ledger fields, never stored strings. |
| Disposable worktree leaks                                       | Trap-based cleanup and fail-closed removal check.                    |
| Historical claims remain unaudited                              | Explicit non-goal; edited claims become governed.                    |

## 12. Documentation Changes

- Add this specification.
- Add the implementation plan after owner approval.
- Update `CONTRIBUTING.md` with the citation format and witness requirements.
- Add fixture documentation next to the new scripts.
- Do not rewrite historical release records.
