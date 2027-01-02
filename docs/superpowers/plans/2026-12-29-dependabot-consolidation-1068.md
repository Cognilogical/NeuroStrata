# Issue #1068 Dependency Consolidation — Milestone Execution Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to execute this plan milestone by milestone. Every milestone has an independent implementer, a task review, and a RED → GREEN evidence gate. Do not skip review or move ahead with an open Critical/Important finding.

**Goal:** Resolve Cognilogical/NeuroStrata issue #1068 by landing the compatible Dependabot currency updates in conventional, lockfile-only commits and recording the guarded/deferred dispositions in a spec-backed offline eval gate.

**Architecture:** Spec-first and eval-first. Task 1 writes the decision spec, adds an offline Rust eval contract to the existing `dependency_tracked_upgrades` test target (no new Cargo manifest target), registers a `dependency-issue-1068` suite in `eval/registry.json`, and proves the dependency assertions are RED on main. Tasks 2–4 land one separable group per commit: Group A minus `zstd`, Group B `rudof`, Group D `@types/node`. Task 5 finalizes the disposition record, runs full eval/suite evidence, and sends the diff through an independent reviewer panel using Iceman and SubQ Savant. Task 6 is controller-owned: push the branch and open a draft PR.

**Tech Stack:** Rust 2021, Cargo lockfile (TOML), existing `tests/dependency_tracked_upgrades.rs`, Python 3 `tomllib`/`json` for independent lock assertions, Node/npm plugin lockfiles, `scripts/remediation-eval.sh`, GitHub CLI, GitHub Actions.

**Spec source:** [Cognilogical/NeuroStrata issue #1068](https://github.com/Cognilogical/NeuroStrata/issues/1068) plus its [2026-12-29 addendum](https://github.com/Cognilogical/NeuroStrata/issues/1068#issuecomment-8203261162). Task 1 creates the repository decision spec at `docs/superpowers/specs/2026-12-29-issue-1068-dependabot-consolidation-spec.md`.

**Baseline:** `cognilogical/main` at `59da7ae5aa9693311d25f3b19df312537b44a1c8`.

**Post-main-sync note (2026-12-31):** upstream renamed `plugins/hermes` to `plugins/kiro` and split out `plugins/nous-hermes`; `plugins/kiro/package-lock.json` already locks `@types/node` `26.6.12`. Group D's branch delta is therefore `plugins/claude` and `plugins/openclaw`; references to `plugins/hermes` below are historical plan text.

**Worktree and branch:** `/Users/neo/Build/ns-1068-dependabot-plan` on `chore/deps-1068-dependabot-consolidation` (already created from baseline; local branch follows `<type>/<scope>-<issue>-<slug>`).

## Branch, commit, and PR conventions

- Branch: `chore/deps-1068-dependabot-consolidation`.
- Commit format: Conventional Commits `<type>(<scope>): <lowercase imperative summary>`; include `(#1068)` in the subject or body where relevant. Planned commits:
  - `docs(plan): define issue #1068 milestone execution plan`
  - `docs(spec): define issue #1068 dependency consolidation and eval contract`
  - `test(deps): add issue #1068 offline eval gate`
  - `chore(deps): bump compatible cargo patch group (#1068)`
  - `chore(deps): bump rudof family lockfile (#1068)`
  - `chore(deps): bump plugin @types/node lockfiles (#1068)`
  - `docs(deps): finalize issue #1068 dispositions and eval record (#1068)`
  - Any fix commits after review: `fix(deps): ...`, `fix(test): ...`, or `docs(deps): ...` as appropriate.
- Draft PR: `chore(deps): consolidate issue #1068 Dependabot updates` from `pratik-saptarshi:chore/deps-1068-dependabot-consolidation` into `Cognilogical/NeuroStrata:main`, opened as draft. No merge.
- One group per commit; no group is mixed into another group's diff.

## Global Constraints

- Owner ruling R-1 is confirmed by the owner's execution instruction: take Group A except `zstd`, take Group B, take Group D; defer `zstd` and Group C; accept the TypeScript 7 divergence for this tracker.
- Work only in `/Users/neo/Build/ns-1068-dependabot-plan`. Do not modify `/Users/neo/Git-SCM/NeuroStrata`.
- Do not change dependencies outside the named groups. Do not change `tokio`; it stays tracked in #1031.
- Group A changes only `Cargo.lock`: `fastembed 7.8.2`, `tracing 0.1.45`, `tracing-subscriber 0.3.24`, `chrono 0.4.46`, `tree-sitter 0.27.3`, `libc 0.2.192`, `tar 0.4.47`, `notify 9.0.1`, `rand 0.10.5`, `thiserror 2.0.24` (plus resolver-required `thiserror-impl 2.0.24`).
- Group B changes only `Cargo.lock`: `rudof_rdf`, `rudof_iri`, `shacl`, `shex_ast`, `shex_validation` to `0.3.53` (all five). Allowed transitive family names: `mie`, `prefixmap`, `rbe`, `rudof_config`, `rudof_typing`, `rudof_viz`, `shape_path`, `rudof_rdf_sink`, `sparql_service`. If 0.3.53 cannot resolve for any direct crate, stop and report the resolver error; do not manufacture a mixed family.
- Group D changes only `plugins/claude/package-lock.json`, `plugins/hermes/package-lock.json`, `plugins/openclaw/package-lock.json`: `@types/node` `26.6.6 → 26.6.12`, while each manifest stays `^26.6.6`, TypeScript stays `6.0.3`, and plugin `dist/` stays byte-identical.
- Guard invariants stay locked: `zstd 0.14.4`, `zstd-safe 8.3.0`, `zstd-sys 2.1.3+zstd.1.5.7`, `openssl 0.10.82`, `openssl-sys 0.9.118`, `openssl-src 300.6.1+3.6.3`, `lbug 0.24.1`. `zstd 0.14.6` requires `zstd-safe ^8.5.0 → zstd-sys ^2.2.1` (zstd 1.6.0) while lbug 0.24.1 bundles zstd 1.5.7; `scripts/check-zstd-match.py` fails on a mismatch. OpenSSL 0.10.83 moves vendored `openssl-src` to 4.1.0 and is deferred.
- `Cargo.lock` updates use only `cargo update -p <package> --precise <version>` (or the exact npm update command for Group D). Never hand-edit versions or checksums. Restore unrelated spanning-range churn (`windows-sys`, `thiserror` 1.x, `sha2`, `getrandom`, etc.) from `HEAD` if Cargo introduces it.
- Cargo checks/tests use `--locked` and offline mode in the governed workspace. The worktree is now in a governed context (`command -v cargo` resolved to the dispatcher at admission); do not invoke `agent-safe` inside a governed session. Dependency-resolution updates may need registry network access; if a target crate is missing from cache, report the blocker instead of disabling offline mode for checks.
- Eval tests read committed `HEAD` (`git show HEAD:...`); therefore **commit a lockfile change before running the eval test that judges it**, and run `remediation-eval.sh` only on a clean tracked tree. Untracked plan/ledger files are git-ignored.
- Use `opencode` provider models through `delegate_task` as the owner directed: implementers use OpenDesign/Vercel-Token-Pass cheap/free models; task reviewers use `opencode-go/iceman-contributor-free` or `opencode-go/subq-savant-1.5`. Reviewer seats are read-only and independent. Do not change the global provider configuration.
- Do not push, open a PR, or post to GitHub until Task 6. Task 6 may only create the draft PR requested by the owner; it must not merge, approve, or close #1068.

## Review Focus

- **zstd guard:** `zstd` must stay at 0.14.4 and `check-zstd-match.py` must print zstd 1.5.7 on both sides; `zstd 0.14.6` must never appear in these commits.
- **Duplicate crate lines:** only `rand@0.10.4` moves (0.8.8 and 0.9.5 remain), only `thiserror` 2.x moves (1.0.69 remains), and `thiserror-impl` 2.0.24 accompanies `thiserror` 2.0.24.
- **rudof family:** all five direct crates must be exactly 0.3.53; no unrelated lock package may change; SHACL/ShEx/RDFS behavior tests must pass.
- **npm lockfile-only:** `package.json` must remain `^26.6.6`, TypeScript 6.0.3 must remain, and `scripts/check-plugin-dist-drift.sh` must report all bundles up to date with no tracked dist diff.
- **Eval honesty:** each new test must fail for the missing update on the RED commit and pass only after the corresponding lock change; the guard test must fail if any guarded version moves. The test target must be registered in `eval/registry.json` under a suite whose `--check-names` passes.

---

### Task 1 — Milestone M0: Spec, offline eval gate, and RED evidence

**Files:**
- Modify: `docs/superpowers/plans/2026-12-29-dependabot-consolidation-1068.md` (commit this milestone plan as written)
- Create: `docs/superpowers/specs/2026-12-29-issue-1068-dependabot-consolidation-spec.md`
- Modify: `tests/dependency_tracked_upgrades.rs`
- Modify: `eval/registry.json`

**Acceptance criteria:**
- The spec records all groups A/B/C/D, the 17 pending Cargo items (10 taken in A, zstd deferred, 5 taken in B, 1 deferred C), the 1 pending npm item, the TypeScript divergence, the 9 already-current items, #1031 `tokio` exclusion, exact target versions, guard invariants, disposition failure witnesses, follow-up owners (OpenSSL 4.1 and zstd/lbug), and the eval/test evidence requirements. Main task neurostrata-frg7; follow-ups neurostrata-xvm5 (zstd) and neurostrata-avze (OpenSSL).
- Add exactly these five `#[test]` functions to `tests/dependency_tracked_upgrades.rs` (names are exact and must be discoverable by filter `issue_1068_`):
  - `issue_1068_group_a_compatible_cargo_updates_are_locked`
  - `issue_1068_group_b_rudof_family_is_at_0_3_53`
  - `issue_1068_group_d_plugin_node_types_are_at_26_6_12`
  - `issue_1068_guarded_upgrades_stay_deferred`
  - `issue_1068_disposition_record_names_all_groups`
- The tests are offline (read `HEAD` via existing helpers; no network/package-manager subprocess) and assert exact locked versions and allowed duplicate sets. Group A, B, and D tests must fail on the RED commit; guard and disposition tests must pass once the spec is committed.
- `eval/registry.json` contains a new suite `dependency-issue-1068` with command `cargo test --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1`, the five exact test names, and `thresholds: {"ignored": 0}`; `bash scripts/remediation-eval.sh --check-names` exits 0.
- Commits are conventional: plan, spec, and test/registry may be committed as separate commits or one `docs(spec)`/`test(deps)` pair; all files are committed before running the RED eval. Final Task 1 commit is `test(deps): add issue #1068 offline eval gate`.
- RED evidence captured on the committed Task 1 head: `cargo test --offline --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1` reports 2 passed, 3 failed; `bash scripts/remediation-eval.sh dependency-issue-1068` fails because those three assertions are red. Do not weaken the tests to make RED green.

### Task 2 — Milestone M1: Group A compatible Cargo patch updates (GREEN)

**Files:**
- Modify: `Cargo.lock` only

**Acceptance criteria:**
- Commit message: `chore(deps): bump compatible cargo patch group (#1068)`. No manifest/source/eval/plan changes in this commit.
- Run precise updates in the authorized dependency-preparation context: `cargo update -p fastembed --precise 7.8.2`, `-p tracing --precise 0.1.45`, `-p tracing-subscriber --precise 0.3.24`, `-p chrono --precise 0.4.46`, `-p tree-sitter --precise 0.27.3`, `-p libc --precise 0.2.192`, `-p tar --precise 0.4.47`, `-p notify --precise 9.0.1`, `-p rand@0.10.4 --precise 0.10.5`, `-p thiserror@2.0.21 --precise 2.0.24`; if needed `-p thiserror-impl@2.0.21 --precise 2.0.24`.
- `git diff` envelope touches only the ten direct package blocks plus `thiserror-impl` (and `tracing-attributes` only if resolver-required); no `zstd*`, `openssl*`, `lbug`, `tokio`, or unrelated spanning-range changes. Restore unrelated blocks from `HEAD` if Cargo rewrites them; never hand-edit version numbers.
- After committing, `cargo test --offline --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1` has `issue_1068_group_a_compatible_cargo_updates_are_locked` and `issue_1068_guarded_upgrades_stay_deferred` green, with Group B and Group D still red (expected until their tasks).
- `python3 -I scripts/test_check_zstd_match.py` exits 0; `python3 scripts/check-zstd-match.py --root .` prints `zstd-match: OK` with zstd 1.5.7; `cargo check --offline --locked --workspace --all-targets` exits 0; `cargo test --offline --locked --bin neurostrata-mcp zstd -- --test-threads=1` exits 0; `git status --short` is clean after commit.

### Task 3 — Milestone M2: Group B `rudof` family to 0.3.53 (GREEN)

**Files:**
- Modify: `Cargo.lock` only

**Acceptance criteria:**
- Commit message: `chore(deps): bump rudof family lockfile (#1068)`. No manifest/source/eval/plan changes in this commit.
- After precise updates, all five direct crates (`rudof_rdf`, `rudof_iri`, `shacl`, `shex_ast`, `shex_validation`) are exactly `0.3.53`; changed package names are confined to the family allowlist in Global Constraints; no unrelated lock churn remains. If 0.3.53 cannot resolve for any member, report the exact error and stop.
- After committing, `issue_1068_group_b_rudof_family_is_at_0_3_53` is green in `cargo test --offline --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1`; guard test remains green; Group D may remain red until Task 4.
- Focused behavior checks pass: `cargo test --offline --locked -p ontobug -- --test-threads=1`; `cargo test --offline --locked --test shacl_validation_test -- --test-threads=1`; `cargo test --offline --locked --test shex_fixtures_test -- --test-threads=1`; `cargo test --offline --locked --bin neurostrata-mcp i4_rdfs5_subproperty_transitivity_is_certified -- --test-threads=1`.
- `git status --short` is clean after commit; zstd/OpenSSL/lbug/tokio guards unchanged.

### Task 4 — Milestone M3: Group D plugin `@types/node` lockfiles (GREEN)

**Files:**
- Modify: `plugins/claude/package-lock.json`, `plugins/hermes/package-lock.json`, `plugins/openclaw/package-lock.json`

**Acceptance criteria:**
- Commit message: `chore(deps): bump plugin @types/node lockfiles (#1068)`. No manifest/root-lock/dist/source changes in this commit.
- Run `(cd plugins/<name> && npm update @types/node --package-lock-only --ignore-scripts --no-audit --no-fund)` in each of the three plugin directories; each lock updates to `@types/node` 26.6.12; each manifest stays `^26.6.6`; TypeScript stays 6.0.3; only the three lockfiles differ.
- After committing, `issue_1068_group_d_plugin_node_types_are_at_26_6_12` is green in `cargo test --offline --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1`; guard and A/B tests remain green.
- With Node dependency installation authorized, `bash scripts/check-plugin-dist-drift.sh` exits 0 with `Plugin dist bundles are up to date.`; `node --test plugins/core/test.mjs` exits 0; typecheck and test pass for claude, hermes, and openclaw; `git diff --name-only` for `plugins/*/package.json` and plugin `dist/` is empty after commit; working tree clean.

### Task 5 — Milestone M4: Finalize dispositions, full eval evidence, and independent reviewer panel

**Files:**
- Modify: `docs/superpowers/specs/2026-12-29-issue-1068-dependabot-consolidation-spec.md` (record final actual versions/test evidence if anything differs from the planned values; update checkboxes/result notes only where truthful)
- Possibly fix files only if verified review findings require a conventional fix commit

**Acceptance criteria:**
- Commit any final disposition record update as `docs(deps): finalize issue #1068 dispositions and eval record (#1068)`; tree clean before eval.
- `bash scripts/remediation-eval.sh dependency-issue-1068 --json /private/var/folders/6l/9y5yzjs54zq2sb15l8bhws7c0000gn/T/opencode/ns-1068-eval.json` exits 0 with PASS/zero failed/zero ignored and the five expected tests; `bash scripts/remediation-eval.sh --check-names` exits 0.
- Full local gates pass on the final commit: `cargo test --offline --locked --test dependency_tracked_upgrades -- --test-threads=1`; `cargo check --offline --locked --workspace --all-targets`; `python3 -I scripts/test_check_zstd_match.py`; `python3 scripts/check-zstd-match.py --root .`; plugin drift/core/typecheck/tests from Task 4; `git diff --check`; no unexpected files in `git diff --name-only 59da7ae..HEAD` (expect docs/spec/plan, test/eval registry, four lockfiles only).
- Independent reviewer panel runs on the pinned final commit using Iceman and SubQ Savant models (`opencode-go/iceman-contributor-free`, `opencode-go/subq-savant-1.5`), read-only, with at least these lenses: spec compliance and claim verification (Iceman), lockfile/guard correctness and family coherence (SubQ Savant), test honesty and pass-when-should-fail gaps (Iceman). Findings name reproductions or are marked unconfirmed; the controller adjudicates, and verified Critical/Important findings are fixed in one conventional commit and re-reviewed before Task 6.
- The final disposition record states: landed versions for A (10), B (5), D (1); deferred zstd 0.14.6 with lbug zstd 1.5.7 guard; deferred OpenSSL 0.10.83/vendored 4.1.0; accepted TypeScript 7.x divergence; untouched #1031 tokio and 9 already-current crates; follow-up tracking for zstd re-evaluation with next lbug upgrade and OpenSSL 4.1 evaluation. Main task neurostrata-frg7; follow-ups neurostrata-xvm5 and neurostrata-avze.

### Task 6 — Milestone M5: Push branch and open draft PR (controller-owned)

**Acceptance criteria:**
- Using explicit owner authorization for a draft PR: push `chore/deps-1068-dependabot-consolidation` to origin (`pratik-saptarshi/NeuroStrata`) and open draft PR against `Cognilogical/NeuroStrata:main` titled `chore(deps): consolidate issue #1068 Dependabot updates`.
- PR body is conventional, concise, links #1068, lists milestones/commits, eval RED→GREEN evidence, exact landings/dispositions, local test results, and `No merge; draft pending CI/review`. It must not claim CI green before checks report.
- Link the PR in T3, then watch its checks/reviews if work still waits on them; do not merge, approve, close #1068, or modify any other PR.
- Report final branch, commit SHAs, PR URL, task/eval evidence, review panel verdicts, deferred items, and residual CI status.
