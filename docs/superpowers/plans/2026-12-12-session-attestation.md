# Session Attestation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make End/Compact folder evidence unforgeable with a daemon-issued HMAC attestation bound to namespace, session, and canonical root.

**Architecture:** Derive a purpose-bound 32-byte HMAC-SHA256 subkey
(`b"ns.session_attestation.key.v1"`) from the existing daemon-only 0600
`operator.token` (`daemon.token` is never the attestation key; owner ruling
2026-12-14, amending the earlier daemon-token ruling); compute a
domain-separated SHA-256 HMAC with the already-present `sha2` crate; write it
from the single existing session-file persistence function; verify it
read-only and fail-closed in `session_evidenced_in_root` and in the End
identity gate. No new secret file, route, handler, header, or HTTP surface.

**Tech Stack:** Rust, `sha2 = "0.11"` (already in `Cargo.toml`), `hex`, std fs.

**Spec:** `docs/superpowers/specs/2026-12-12-session-attestation.md`

## Global Constraints

- Substitute `<feature-worktree>` with the dispatcher-supplied absolute worktree path; never commit a maintainer machine path into tracked docs (doc_gate).
- Build: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp <filter>`. One cargo at a time. No `--all-targets`, no `scripts/check-staged-quality.sh`.
- No `#[ignore]`, skipped tests, weakened assertions, stubs, TODO/deferrals.
- Commits pass the task gate. The pre-commit clippy check is skipped only when it flags pre-existing, unrelated warnings in `src/task/mod.rs` (lines 12332, 13529); the task gate itself is never bypassed. Owner merges only. Body `Refs #746`.
- No Beam write access; implementation lane is the assigned builder.

## Review Focus

- Planted unattested file naming a victim with live claims → End must refuse (Task 2 test 1).
- Valid attestation copied to another session/namespace/root → verify must fail (Task 1 test 3).
- Legacy file with no attestation + held claim + anonymous → refuse (Task 2 test 3).
- Anonymous legitimate plugin end with daemon-written file → succeed (Task 2 test 2).
- Any `src/daemon.rs`/`src/server.rs`/`src/main.rs` touch → doc co-change in same commit (Task 3).

---

### Task 1: HMAC helper and session-file attestation write

**Files:**

- Modify `<feature-worktree>/src/task/mod.rs` — new helper module/function near `persist_session_file_dropping_stale`; add `session_attestation` field to the object it writes.
- Test: `<feature-worktree>/src/task/mod.rs` (`mod tests`).

**Interfaces:**

- Consumes: `crate::daemon::operator_token_path()`,
  `crate::daemon::load_or_create_operator_token()` (write path),
  `crate::daemon::read_operator_token()` (verify path), `sha2::Sha256`, `hex`,
  resolved namespace, canonical root string, session id.
- Produces: `fn session_attestation(namespace: &str, session: &str, canonical_root: &str) -> Option<String>` (None when the subkey cannot be derived or persisted); `fn verify_session_attestation(namespace: &str, session: &str, canonical_root: &str, presented: &str) -> bool` (constant-time-style compare via full recompute; false on any error, never creates a token).

- [x] **Step 1: Write failing tests** (landed in `3094b252`, hardened by `87e2a103`)

```rust
#[test]
fn session_attestation_is_stable_and_hex_encoded() { /* same inputs twice => identical 64-char lowercase hex */ }

#[test]
fn verify_session_attestation_accepts_only_exact_match() { /* valid true; one-byte edit false */ }

#[test]
fn verify_session_attestation_rejects_other_session_namespace_or_root() { /* three mutations, all false */ }
```

- [x] **Step 2: Run them; confirm RED** before implementation.

- [x] **Step 3: Implement the helper** (HMAC-SHA256 keyed by the operator-derived subkey; RFC 4231 vectors pinned in `87e2a103`)

HMAC-SHA256 by hand with `Sha256`: block size 64, key = the 32-byte subkey
`HMAC-SHA256(trimmed operator.token bytes, b"ns.session_attestation.key.v1")`
(SHA-256 first if longer than 64), `ipad = 0x36`, `opad = 0x5c`. Message =
`b"ns.session_attestation.v2\0" || namespace || "\0" || session || "\0" ||
canonical_root || "\0" || issued_at`. Return `hex::encode`. The write path may
load/create `operator.token`; the verify path only reads it. `verify_*`
recomputes and compares equal-length strings in full (no early exit on first
differing byte). Make token-read failures return `None`/`false`, never panic.

- [x] **Step 4: Wire the write**

In `persist_session_file_dropping_stale` (`src/task/mod.rs`), compute the attestation for the file's namespace/session/root and insert top-level `session_attestation`; if a `sessions` map is written, also insert `sessions[session].attestation`. A failure to compute must leave the field absent (never a placeholder), and the persisted file must remain otherwise byte-compatible.

- [x] **Step 5: Run Task 1 tests + session-file regressions**

Focused evidence at the final code head: 8 targeted `#746` tests passed and the `task::tests::persist_` group reported `11 passed; 0 failed`; `--no-run` compiled clean.

- [x] **Step 6: Commit** — landed consolidated as `3094b252` (`feat(session): daemon-attest session End/Compact evidence (#746)`) with hardening commits `12dd2d7a`..`697b8c99`.

---

### Task 2: Fail-closed verification in End/Compact gates

**Files:**

- Modify `<feature-worktree>/src/task/session_events.rs` — `session_file_evidence`, `session_evidenced_in_root`, the End identity gate, and `mod tests`.
- Test: same file.

**Interfaces:**

- Consumes: `super::verify_session_attestation`, `resolve_session_root_dir`, the mutation's resolved namespace (`expected_namespace`), and `session_evidenced_in_root(root, expected_namespace, session)`.

- [x] **Step 1: Write failing tests** (names and assertions from spec section "Discriminating tests" items 1-6). Seed a victim claim with `seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW)`; write a planted session file with no attestation; assert End reply refused and victim claim live. For the success case, write the file through the persistence path so it carries a real attestation.

- [x] **Step 2: Run them; confirm RED.**

- [x] **Step 3: Implement verification** (single-parse `SessionFileEvidence`; unreadable/unparseable file fails closed, CF1)

`session_file_evidence` keeps its structural checks (the file names the session), then requires a non-empty `expected_namespace` and an exact match between the file's `namespace` and it; any mismatch fails closed as `NamedButUnattested` (a file-supplied namespace is never trusted, preventing cross-namespace replay). It then requires `verify_session_attestation(expected_namespace, session, &canonical_root, presented)`, with `canonical_root` normalized the same way as the writer. The End identity gate keeps the attested `session_evidenced_in_root(root, expected_namespace, session)` call; no other bypass changes.

- [x] **Step 4: Run Task 2 + session-event regressions**

Focused evidence: 3 `session_events` CF1 tests passed together with the 8 targeted `#746` tests; `task::tests::persist_` reported `11 passed; 0 failed` at the final code head.

- [x] **Step 5: Commit** — landed consolidated as `3094b252` with hardening commits `12dd2d7a`..`697b8c99`.

---

### Task 3: Doc co-change, parent verification and PR

**Files:** `docs/features-api/mcp-and-http-api.md` (note daemon-attested session evidence and legacy fail-closed behavior).

- [x] **Step 1: Add the doc note and commit** — landed in `3094b252` as doc co-change with the code.
- [x] **Step 2: Focused verification at `697b8c99`** — 8 targeted `#746` tests; `task::tests::persist_` `11 passed; 0 failed`; `cargo fmt --all -- --check` exit 0; `--no-run` compile exit 0; `git diff --check` exit 0; push doc-gate PASS. CI and gate-receipt cover the rest; no full bin suite.
- [x] **Step 3: Branch pushed and PR opened** `Refs #746` (PR #766); gate-receipt cleared at `697b8c99`. The final checker-free PASS at the docs-only head and the owner merge remain with the owner.

No self-approval; parent enforces the gates.

Panel remediation (review `6322385582`): the attestation is now expiry-bound
(`issued_at` inside the MAC, one-hour TTL) and authorization re-checks the named
claim against the store, closing the standing P1/P2 rather than only narrowing
them. `neurostrata-knqk` recorded the earlier owner decision request; the spec
documents the implemented mechanism.

Argon amendment (owner ruling 2026-12-14, PR #766): the key source is now a
domain-separated subkey of `operator.token`
(`b"ns.session_attestation.key.v1"`), not `daemon.token`. The write path
(`load_or_create_operator_token`) may provision the secret; the verify path
(`read_operator_token`) is read-only and fail-closed; no daemon-token fallback
exists. New discriminating tests:
`daemon_token_forged_session_file_cannot_authorize_end_or_compact`,
`in_process_session_persist_creates_operator_token_when_absent`, and
`verify_fails_closed_without_creating_operator_token`; attested-session helpers
provision both credentials. The forge test signs one leg with the raw
`daemon.token` bytes (the pre-delta key, so it fails on the vulnerable code) and
one with a daemon-derived subkey, plus a positive control with the
operator-derived key; the fail-closed test keeps a readable `daemon.token`
present while `operator.token` is missing, empty, or unreadable. The v2 message
domain, TTL, future-skew bound, and held-claim liveness are unchanged.
