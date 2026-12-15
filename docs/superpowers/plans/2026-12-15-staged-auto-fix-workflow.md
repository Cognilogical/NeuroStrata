# Staged Auto-Fix Quality Workflow Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add an opt-in staged auto-fix command while preserving the existing read-only quality gate.

**Architecture:** Materialize the full Git index in a temporary checkout, run safe fixers there, copy back only user-staged paths, then rerun the existing gate. Refuse partially staged paths rather than risk overwriting unstaged work.

**Tech Stack:** Bash, Git, Node/npm, rustfmt, Clippy, Prettier, ESLint, ShellCheck.

**Spec:** `docs/superpowers/specs/2026-12-15-staged-auto-fix-workflow-design.md`

## Global Constraints

- No hook bypass, force push, dependency installation, or full-workspace test suite.
- Preserve Bash 3.2 compatibility; no associative arrays.
- Use NUL-safe staged path enumeration and quoted array expansion.
- Keep `scripts/check-staged-quality.sh` behavior unchanged.
- Run focused verification under `flock /var/tmp/ns-test.lock`; one cargo invocation per acquisition.
- Separate PR only; do not mix unrelated remediation.

## Review Focus

- Partially staged files: refuse before any mutation and preserve both index and worktree hashes.
- Clippy edits outside staged paths: never copy them back or restage them.
- Filenames containing whitespace: pass as single arguments throughout.
- Missing local tools: fail with setup guidance before copy-back.
- Non-auto-fixable diagnostics (`neurostrata-f5bz`): applied fixes stay staged and the final gate exits nonzero.

---

### Task 1: RED fixtures for staged auto-fix safety

**Files:**

- Create: `scripts/test-fix-staged-quality.sh`
- Modify: `.github/workflows/ci.yml:466-472`

**Interfaces:**

- Consumes: `scripts/fix-staged-quality.sh` (created in Task 2).
- Produces: fixture suite callable as `bash scripts/test-fix-staged-quality.sh`.

- [ ] Step 1: Add fake rustfmt/Prettier/ESLint/Cargo wrappers that distinguish check mode from fix mode and log invocations.
- [ ] Step 2: Add a test where staged Rust, JSON, and web-ui TS files contain fixable markers; assert fix mode runs, staged bytes change, and the final check mode runs.
- [ ] Step 3: Add a test where fake Clippy edits one staged and one unstaged Rust file in the temporary checkout; assert only the staged file changes in the real worktree/index.
- [ ] Step 4: Add a partially staged fixture; assert nonzero exit, diagnostic, and unchanged index/worktree hashes.
- [ ] Step 5: Add empty-stage, missing-tool, and fixer-failure fixtures.
- [ ] Step 6: Run `bash scripts/test-fix-staged-quality.sh`; verify RED because the fixer script is absent.
- [ ] Step 7: Wire the fixture suite into the existing `staged-quality` CI job.
- [ ] Step 8: Commit the RED fixtures and CI wiring.

### Task 2: Implement isolated staged fixer

**Files:**

- Create: `scripts/fix-staged-quality.sh`
- Modify: `package.json:6-9`

**Interfaces:**

- Consumes: staged Git index and existing `scripts/check-staged-quality.sh`.
- Produces: `scripts/fix-staged-quality.sh`; npm script `fix:staged`.

- [ ] Step 1: Enumerate staged paths with `git diff --cached --name-only --diff-filter=ACMRT -z`; exclude `.NeuroStrata/`.
- [ ] Step 2: Refuse any staged path for which `git diff --quiet -- "$file"` is false; emit partial-stage guidance and exit before temp checkout.
- [ ] Step 3: Materialize the full index with `git checkout-index --all --prefix="$CHECK_ROOT/"`.
- [ ] Step 4: Classify staged paths using the same categories as the gate and resolve only local tools.
- [ ] Step 5: Run rustfmt without `--check`, Prettier `--write`, ESLint `--fix`, and Clippy `--fix` in `$CHECK_ROOT`.
- [ ] Step 6: Copy each staged path from `$CHECK_ROOT` back with `cp -p`, then `git add --` exactly those staged paths.
- [ ] Step 7: Run `scripts/check-staged-quality.sh`; propagate failure and print manual-repair guidance.
- [ ] Step 8: Add `"fix:staged": "bash scripts/fix-staged-quality.sh"` to `package.json`.
- [ ] Step 9: Run `bash scripts/test-fix-staged-quality.sh`; verify GREEN.
- [ ] Step 10: Commit implementation.

### Task 3: Document and verify workflow

**Files:**

- Modify: `CONTRIBUTING.md:69-88`
- Modify: `AGENTS.md:25`
- Modify: `scripts/test-staged-quality.sh` only if a quality-suite wiring assertion requires the new suite.

**Interfaces:**

- Consumes: shipped `npm run fix:staged` command.
- Produces: agent-facing repair procedure and verification commands.

- [ ] Step 1: Replace the manual-only repair section with the auto-fix-first procedure, partial-stage refusal, and final-gate requirement.
- [ ] Step 2: Add `npm run fix:staged` to the mandatory quality-gate instructions in `AGENTS.md`.
- [ ] Step 3: Run `bash scripts/test-fix-staged-quality.sh` and `bash scripts/test-staged-quality.sh`.
- [ ] Step 4: Run `bash -n scripts/fix-staged-quality.sh scripts/test-fix-staged-quality.sh` and ShellCheck on both scripts.
- [ ] Step 5: Run `npx prettier --check` on changed Markdown/JSON files using the local binary.
- [ ] Step 6: Commit documentation and verification updates.
