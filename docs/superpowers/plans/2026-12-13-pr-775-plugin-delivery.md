# PR #775 Plan: plugin delivery truthfulness and patch-path hardening

**Status:** implemented
**Date:** 2026-12-13
**Spec:** `docs/superpowers/specs/2026-12-13-pr-775-plugin-delivery.md`
**Branch / base:** `issue-746-cluster2-wpa` off `66ad15f6` (= official `origin/main`)
**Worktree:** `<feature-worktree>`

## Constraints (binding)

- TDD RED/GREEN per finding; no stubs, no weakened assertions, no deferrals.
- Preserve all existing tests and prior fixes; adapt only fixtures that encoded
  the corrected behavior.
- No daemon/Rust change. Rust checks limited to `cargo fmt --check`.
- Plugin verification uses the repo commands:
  - `npm --prefix plugins/core run build`
  - `npm --prefix plugins/core test`
  - `npm --prefix plugins/<adapter> test` for `claude`, `codex`,
    `github-cli`, `hermes`, `openclaw`, `opencode`
  - `bash scripts/check-plugin-dist-drift.sh`
- Dist bundles are rebuilt from source and committed; never hand-edited.
- Normal hooks and gates must pass for every commit and push; do not bypass
  them. Commit messages contain `Refs #746`. No merge, no thread resolution,
  no panel-closure claim.

## Files (exact)

- `plugins/core/index.ts` — source fixes:
  - `sessionContextHandler` (V2 and non-V2 delivery binding, reloaded parent)
  - `renderWorkingSetTier0Prefix` (`goldenFingerprint`, `rulesLeftOut`)
  - `persistInjectionMarks` (tri-state outcome wording; exported)
  - `extractPatchPaths`, `isUnifiedHunkHeader`, `isDiffIndexLine`,
    `isDiffGitHeader`
- `plugins/core/test.mjs` — RED/GREEN tests (names below).
- `plugins/core/dist/*`, `plugins/claude/dist/*`, `plugins/codex/dist/*`,
  `plugins/github-cli/dist/*`, `plugins/hermes/dist/*`,
  `plugins/openclaw/dist/*`, `plugins/opencode/dist/*` — regenerated.
- No Rust source file. No daemon/API doc change.

## Tests (exact names)

- `V2 reload-divergence: delivers reloaded B tier0, persists B golden, remembers B frame`
- `non-V2 reload-divergence: delivers cycle A frame, persists A golden, next call delivers B`
- `rejects pathological diff --git anchor in linear time (CodeQL #136)`
- `V2 tier-0 that names some rules instead of showing them does not persist golden mark`
- `V2 no-op tier-0 insertion does not persist the golden mark`
- `rejects decoy ---/+++ pair followed by non-hunk @@ line`
- `rejects decoy ---/+++ pair preceded by prose starting with index`
- `rejects *** marker lines in plain text without Begin Patch envelope`
- `rejects decoy pair anchored by invalid index line shapes`
- `rejects decoy pair anchored by bare diff metadata prefixes`
- `rejects decoy pair with invalid hunk headers`
- `requires real Begin/End envelope pair (no suffix, no unpaired begin)`
- `accepts raw multi-file Codex fragment without envelope (N2 recall)`
- `rejects single marker line with no patch structure (N2 prose mint)`
- `positive controls: valid hunk/index/envelope anchor real paths`

## Steps

### 1. Delivered-text fingerprint binding (V2 + non-V2)

- [x] Spec recorded.
- [x] V2: reload state and active parent after the cycle; render tier-0/delta
      from the reloaded parent; persist `tier0.goldenFingerprint`; remember the
      reloaded render fingerprint.
- [x] V2 over-cap: use renderer `rulesLeftOut` flag; do not persist full golden
      mark for a tier-0 that only names rules.
- [x] V2 no-op: persist and remember nothing when tier-0 insertion is unchanged.
- [x] Non-V2: deliver `cycle.frame`; persist `cycle.goldenFingerprint`.
- [x] RED/GREEN V2 fixture: RED on `90aabdbf`
      (`AssertionError: V2 must render tier0 from the reloaded parent B, not the stale capture`),
      GREEN on `40b4ed42`.
- [x] RED/GREEN non-V2 fixture: RED on `3d783f18` (reloaded-render persistence),
      GREEN on `90aabdbf`.

### 2. Subagent tool-cycle isolation

- [x] Subagent cycles do not set the parent's golden delivery mark
      (`subagent: isSubagentEvent(event)` path); prior regression test retained.

### 3. Fail-closed fingerprint shape and loud persistence failures

- [x] HEX64 shape gate retained on caller-supplied cycle fingerprints.
- [x] `persistInjectionMarks` tri-state (`ran`/`validated`/`persisted`): distinct
      wording for cannot-run (lock/state), validation rejection, and write
      failure; exported for test.
- [x] Coverage: lock/state-failure wording test retained.

### 4. Patch path extraction

- [x] Paired `---`/`+++` headers accepted only with real anchors.
- [x] Real hunk syntax `@@ -l,s +l,s @@` (rejects `@@@`, malformed, trailing junk
      without separator); real index syntax `index <hex4+>..<hex4+> [mode]`
      (rejects trailing prose, 1-char hashes, modeless `1..2`); strict
      `diff --git a/... b/...`, mode/similarity/rename-copy shapes.
- [x] `***` markers require real Begin/End envelope pair or a genuine raw
      fragment (first non-empty line is a marker and the fragment has patch
      structure/body); lone marker prose rejected.
- [x] Paired-prefix law (`a/` old, `b/` new); `/dev/null` not a file; header
      timestamps stripped.
- [x] CodeQL #136: `isDiffGitHeader` is a linear token parser (no ambiguous
      nested quantifiers); adversarial regression test added and passing.

### 5. Verification

- [x] `npm --prefix plugins/core run build` → tsc OK.
- [x] `npm --prefix plugins/core test` → 414 tests, 411 pass, 0 fail, 3 skipped.
- [x] Adapter suites `claude`, `codex`, `github-cli`, `hermes`, `openclaw`,
      `opencode` → fail 0 each.
- [x] `bash scripts/check-plugin-dist-drift.sh` → `Plugin dist bundles are up to date.`
- [x] `cargo fmt --check` (flock `/var/tmp/ns-cargo.lock.13`,
      `CARGO_TARGET_DIR=<target-dir>`, `ulimit -v 20000000`) → OK.

### 6. Out of scope

- [ ] Panel closure verification (parent/reviewer).
- [ ] Tracked P3 residuals listed in the spec.
