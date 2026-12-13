# Session Attestation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make End/Compact folder evidence unforgeable with a daemon-issued HMAC attestation bound to namespace, session, and canonical root.

**Architecture:** Reuse the existing stable 0600 daemon token as the HMAC key; compute a domain-separated SHA-256 HMAC with the already-present `sha2` crate; write it from the single existing session-file persistence function; verify it fail-closed in `session_evidenced_in_root` and in the End identity gate.

**Tech Stack:** Rust, `sha2 = "0.11"` (already in `Cargo.toml`), `hex`, std fs.

**Spec:** `docs/superpowers/specs/2026-12-12-session-attestation.md`

## Global Constraints

- Substitute `<feature-worktree>` with the dispatcher-supplied absolute worktree path; never commit a maintainer machine path into tracked docs (doc_gate).
- Build: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp <filter>`. One cargo at a time. No `--all-targets`, no `scripts/check-staged-quality.sh`.
- No `#[ignore]`, skipped tests, weakened assertions, stubs, TODO/deferrals.
- Commits must pass the normal hook/gate checks; do not bypass hooks/gates. Owner merges only. Body `Refs #746`.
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
- Modify `<feature-worktree>/src/task/mod.rs` — new helper module/function near `persist_session_file_dropping_stale` (~2519); add `session_attestation` field to the object it writes.
- Test: `<feature-worktree>/src/task/mod.rs` (`mod tests`).

**Interfaces:**
- Consumes: `crate::daemon::token_path()`, `sha2::Sha256`, `hex`, resolved namespace, canonical root string, session id.
- Produces: `fn session_attestation(namespace: &str, session: &str, canonical_root: &str) -> Option<String>` (None when the daemon token cannot be read); `fn verify_session_attestation(namespace: &str, session: &str, canonical_root: &str, presented: &str) -> bool` (constant-time-style compare via full recompute; false on any error).

- [ ] **Step 1: Write failing tests**

```rust
#[test]
fn session_attestation_is_stable_and_hex_encoded() { /* same inputs twice => identical 64-char lowercase hex */ }

#[test]
fn verify_session_attestation_accepts_only_exact_match() { /* valid true; one-byte edit false */ }

#[test]
fn verify_session_attestation_rejects_other_session_namespace_or_root() { /* three mutations, all false */ }
```

- [ ] **Step 2: Run them; confirm RED** — `... cargo test --bin neurostrata-mcp session_attestation -- --nocapture`.

- [ ] **Step 3: Implement the helper**

HMAC-SHA256 by hand with `Sha256`: block size 64, key = trimmed bytes of `crate::daemon::token_path()` file (SHA-256 first if longer than 64), `ipad = 0x36`, `opad = 0x5c`. Message = `b"ns.session_attestation.v1\0" || namespace || "\0" || session || "\0" || canonical_root`. Return `hex::encode`. `verify_*` recomputes and compares equal-length strings in full (no early exit on first differing byte). Make token-read failures return `None`/`false`, never panic.

- [ ] **Step 4: Wire the write**

In `persist_session_file_dropping_stale` (`src/task/mod.rs:2519`), compute the attestation for the file's namespace/session/root and insert top-level `session_attestation`; if a `sessions` map is written, also insert `sessions[session].attestation`. A failure to compute must leave the field absent (never a placeholder), and the persisted file must remain otherwise byte-compatible.

- [ ] **Step 5: Run Task 1 tests + session-file regressions**

`... cargo test --bin neurostrata-mcp session_attestation -- --nocapture` → PASS.
`... cargo test --bin neurostrata-mcp session_file -- --nocapture` → PASS (existing persist/stale tests unchanged).

- [ ] **Step 6: Commit** — `git add src/task/mod.rs && git commit -m "feat(session): daemon-attest active_session.json (#746)"`

---

### Task 2: Fail-closed verification in End/Compact gates

**Files:**
- Modify `<feature-worktree>/src/task/session_events.rs` — `session_evidenced_in_root` (~225), End identity gate (~350-358), `mod tests` (~2480-2575).
- Test: same file.

**Interfaces:**
- Consumes: `super::session_attestation::verify_session_attestation` (or the exact path chosen in Task 1), `resolve_session_root_dir`, resolved namespace, `session_evidenced_in_root(&root, &session)` signature unchanged.

- [ ] **Step 1: Write failing tests** (names and assertions from spec section "Discriminating tests" items 1-6). Seed a victim claim with `seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW)`; write a planted session file with no attestation; assert End reply refused and victim claim live. For the success case, write the file through the persistence path so it carries a real attestation.

- [ ] **Step 2: Run them; confirm RED.**

- [ ] **Step 3: Implement verification**

`session_evidenced_in_root` keeps its structural checks, then additionally requires `verify_session_attestation(&namespace, session, &canonical_root, presented)` where `namespace` is resolved from the file (falling back to the caller's resolved namespace only if the file omits it) and `canonical_root` is `root.to_string_lossy()` normalized the same way as the writer. In the End identity gate replace `!session_evidenced_in_root(&root, session)` with the now-attested call; no other bypass changes.

- [ ] **Step 4: Run Task 2 + session-event regressions**

`... cargo test --bin neurostrata-mcp session_events -- --nocapture` → PASS.
`... cargo test --bin neurostrata-mcp end_session -- --nocapture` → PASS.

- [ ] **Step 5: Commit** — `git add src/task/session_events.rs && git commit -m "fix(session): refuse unattested End/Compact evidence (#746)"`

---

### Task 3: Doc co-change, parent verification and PR

**Files:** `docs/features-api/mcp-and-http-api.md` (note daemon-attested session evidence and legacy fail-closed behavior).

- [ ] **Step 1: Add the doc note and commit** — `git add docs/features-api/mcp-and-http-api.md && git commit -m "docs(api): daemon-attested session evidence (#746)"`
- [ ] **Step 2: Parent runs focused tests for the touched areas, `cargo fmt --all -- --check`, and `git diff --check`; CI and gate-receipt verification cover the rest (no full bin suite).**
- [ ] **Step 3: Parent pushes branch, opens PR `Refs #746`, runs checker-free, CI, gate-receipt; owner merges.**

No self-approval; parent enforces the gates.
