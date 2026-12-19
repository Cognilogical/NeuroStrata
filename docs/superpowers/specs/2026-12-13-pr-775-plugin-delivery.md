# PR #775 (#746): plugin delivery truthfulness and patch-path hardening

**Status:** implemented
**Date:** 2026-12-13
**Task:** PR #775 remediation lane (namespace `NeuroStrata`)
**Branch / base:** `issue-746-cluster2-wpa` off `66ad15f6` (= official `origin/main`)
**Worktree:** `<feature-worktree>`

## Purpose

Make the plugin's delivery records name the text it actually delivered, keep
subagent tool cycles from consuming the parent's delivery, fail closed on
untrusted fingerprint shapes, surface persistence failures loudly, and extract
touched files from patches only when the patch structure is real.

## Requirements / acceptance criteria

- R1 (fingerprint truthfulness, V2 and non-V2): the persisted Golden Rule
  fingerprint and the in-memory resend mark must describe the text actually
  rendered/delivered after any reload divergence, not a pre-reload cycle value.
  - V2: reload state, reload the active parent, render tier-0/delta from the
    reloaded parent, persist `tier0.goldenFingerprint`, remember
    `renderWorkingSetFrame(reloadedState, reloadedParent).fingerprint`.
  - V2 over-cap: a tier-0 that only names some rules (renderer-supplied
    `rulesLeftOut`) must not persist a full golden mark.
  - V2 no-op: an unchanged tier-0 insertion must not persist a mark or set
    in-memory delivery marks.
  - Non-V2: deliver `cycle.frame` and persist its `cycle.goldenFingerprint`;
    do not persist a re-render of the reloaded state.
  - Related: #670 P2-6, #670 P2-1.
- R2 (subagent isolation): a subagent tool cycle must not record the parent's
  golden delivery mark; the parent's still-owed rule is delivered on its own
  cycle. Related: #670 P2-2.
- R3 (fail-closed fingerprint shape): caller-supplied cycle fingerprints are
  accepted only in the HEX64 shape used by persisted marks. Related: #670 P2-5.
- R4 (loud persistence failures): a lock/state failure, a validation rejection,
  and a validated-but-failed write are reported with distinct wording; a
  failure is never silently labelled a validation rejection. Related: #670 P3-1.
- R5 (patch path extraction): unified-diff `---`/`+++` pairs count only when
  anchored by real patch structure (a real `@@ -l,s +l,s @@` hunk header or real
  diff metadata); `*** Update/Add/Delete File:` and `*** Move to:` markers count
  only inside a real `*** Begin Patch`/`*** End Patch` envelope or a genuine
  raw patch fragment; paired-prefix law (`a/` old, `b/` new) is enforced;
  `/dev/null` is not a file; header timestamps are stripped; parsing is linear
  in input size (no polynomial regex). Related: #666 V18, CodeQL #136.
- R6: no weakened assertions, no stubs, no deferrals; adapter dist bundles
  regenerated from source and committed with the source.

## Non-goals

- No daemon/Rust behavior change; no new delivery features.
- No claim that the adversarial panel's standing P2s/P3s are closed; panel
  closure is verified by the parent/reviewer, not by this PR.
- No fix of the tracked P3 residuals listed below.
- No change to unrelated plugins' source.

## Tracked P3 residuals (not fixed by this PR)

The following open tasks carry the remaining panel P3 findings. They are
recorded here as tracked work only; this PR does not claim them fixed.

- `neurostrata-ydgk` — handler persist lacks the HEX64 parity gate the inner path has.
- `neurostrata-7jfo` — `cleanPatchPath` quoted/tab/escaped-path decoding defects.
- `neurostrata-wevx` — ReDoS test relies on a 2-second wall-clock bound.
- `neurostrata-l00u` — handler catch-all swallows post-delivery persist exceptions.
- `neurostrata-uy8g` — fake-core test stubs hardcode `isSubagentEvent()` to false.
- `neurostrata-cvxp` — HEX64 shape does not bind a fingerprint to its frame.
- `neurostrata-ayeg` — no test asserts `golden_injected_fingerprint` after a subagent tool cycle.
- `neurostrata-3wru` — persist warning/silence coverage gaps.
- `neurostrata-kv91` — V2 over-cap manifest-only delivery may be marked as full delivery.
- `neurostrata-v868` — handler golden persist lacks a subagent guard (or reachability proof).
- `neurostrata-p87l` — subagent predicate host-shape gaps.

## Design summary

### Delivered-text fingerprint binding

`sessionContextHandler` (`plugins/core/index.ts`) no longer trusts the
pre-reload cycle values for delivery records. On V2 it reloads state and the
active parent, renders tier-0/delta from the reloaded parent, and binds both the
persisted golden mark and the in-memory frame mark to that render. On non-V2 it
delivers `cycle.frame` and persists that cycle's golden fingerprint. Whether
rules were left out is a renderer-supplied `rulesLeftOut` flag returned by
`renderWorkingSetTier0Prefix`, not a substring sniff.

### Patch path extraction

`extractPatchPaths` accepts a `---`/`+++` pair only when the next line is a real
hunk header (`isUnifiedHunkHeader`) or the previous line is real diff metadata
(`isDiffGitHeader`, `isDiffIndexLine`, mode/similarity/rename-copy shapes).
`isDiffGitHeader` is a linear token parser rather than a regex with ambiguous
nested quantifiers. Marker lines require a real envelope pair or a raw fragment
whose first non-empty line is a marker and which carries patch structure.
