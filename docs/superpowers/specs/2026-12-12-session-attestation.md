# Session Attestation for End/Compact (issue #746, PR A2)

> Worktree placeholder: `<feature-worktree>` = the PR A2 feature worktree.
> Tracked docs must not contain maintainer machine paths (doc_gate).

## Goal

Close #723 D-P1-1 on current main. Today `session_evidenced_in_root`
(`src/task/session_events.rs:225`) trusts a project-worktree file
`.NeuroStrata/active_session.json` as proof that a session ran in a folder.
An anonymous caller who can write that file in any folder authorized for the
namespace can name another session and end its live claims: folder
authorization proves the folder, not the session identity. Requiring a held
claim as well does not help — the victim session has claims by definition.

Owner ruling 2026-12-12: make the evidence daemon-issued and unforgeable.

## Chosen mechanism: domain-separated, expiry-bound HMAC-SHA256

- Key: the existing stable daemon install secret at `crate::daemon::token_path()`
  (`src/daemon.rs:46`, mode 0600, in the daemon-controlled config dir, outside
  every project worktree). No new secret file, no new dependency: `sha2 = "0.11"`
  is already in `Cargo.toml:112`. Implement HMAC-SHA256 with `Sha256`
  (ipad/opad, standard construction) in a small testable helper.
- Message: `b"ns.session_attestation.v2\0" || folded_namespace || "\0" ||
  session_id || "\0" || canonical_root || "\0" || issued_at`, where
  `folded_namespace` is the resolved namespace, `canonical_root` is the
  canonicalized reporting-root string, and `issued_at` is the Unix second the
  value was minted. The presented value is `issued_at.tag`; the verifier parses
  the issue time, recomputes the MAC over it, and accepts it only within
  `SESSION_ATTESTATION_TTL_SECS` (one hour, small future-skew allowance).
  Binding all four blocks invalidates cross-session, cross-namespace,
  cross-root, and re-stamped copies: moving the issue time forward breaks the
  MAC, and old bytes expire.
- Storage: a top-level `session_attestation` string on the session file object,
  plus per-session `sessions[session].attestation` when that map is written.
  Written by `persist_session_file_dropping_stale`
  (`src/task/mod.rs:2519`), which already owns session-file writes; do not add
  a second writer.
- Verification: `session_evidenced_in_root` (`src/task/session_events.rs`) returns
  true only when the named session/file carries a well-formed, unexpired
  attestation recomputed with the same key and message. Missing, malformed,
  non-hex, wrong-length, expired, or mismatched value = not evidenced (fail
  closed). A present but unreadable/unparseable session file is treated as
  unusable (not as absent) so anonymous End/Compact cannot fall back to the
  held-claim DB path on a corrupted or planted-bad file (CF1 fail-closed).
- Replay and liveness: the MAC is expiry-bound, and authorization does not stop
  at it. `session_authorized_for_mutation` requires the claim the evidence
  names to still be held in progress in the store, so an attested file for a
  session whose claim ended or was taken over does not authorize, and an idle
  namespace's unrefreshed file expires instead of authorizing forever. A file
  persisted while a claim was guard-sheltered or unreadable keeps its
  attestation (it is not proven stale) but gains nothing if the claim is gone.
  Token rotation invalidates old session files; they become unattested until
  the session's next start refresh, which is the documented, fail-closed
  behavior.

## Authorization behavior (pin exactly)

- `session_authorized_for_mutation` (`src/task/session_events.rs:247`) keeps its
  real-held-claim DB path. The file-evidence early return is now valid only
  with a verified attestation.
- End identity gate (`src/task/session_events.rs:350-358`): keep the
  admin/owner and `principal == session` bypasses. Remove unauthenticated
  folder evidence from the anonymous bypass — replace it with verified
  attestation. An anonymous caller with a planted, unattested file cannot end
  a victim's claims even when the victim has live claims.
- Compact: no identity gate exists; it relies on the attestation-aware
  mutation gate only. Admin/owner can still act through the held-claim path.
- Legacy files without `session_attestation`: fail closed for anonymous
  End/Compact. Automatic migration on the next daemon session-file write.
  Document this in the PR body; do not weaken the gate for legacy rows.

## Formal verification reflex

Evaluated: this is a file-authenticity gate in the session-events I/O adapter,
not a TaskClaim/TaskMachine/lease/sovereignty state machine. No
`formal_kernel.rs` or `TaskClaim.lean` change required. If the decision is later
factored into a pure `evaluate_session_evidence` function, add a parity test
at that point; do not add it in this PR.

## Discriminating tests (all in `src/task/session_events.rs` tests unless noted)

1. `end_refuses_planted_session_file_without_attestation`: victim has a live
   claim; anonymous caller plants `active_session.json` naming the victim;
   End returns the authorization refusal and victim claim stays live.
2. `end_allows_attested_session_file_for_anonymous_principal`: write the file
   through `persist_session_file_dropping_stale`, End with `anonymous`, claim
   ends. This is the legitimate plugin path.
3. `end_refuses_legacy_unattested_file_even_with_held_claim`: legacy file shape
   (no attestation) + live victim claim + anonymous → refused.
4. `admin_and_owner_paths`: admin/owner with a valid attestation succeeds;
   admin/owner with a planted unattested file still follows the held-claim
   path (document exact expected result); non-admin non-session is refused.
5. `attestation_is_bound_to_session_namespace_and_root`: valid HMAC copied to
   a different session name, namespace, or root fails verification.
6. `compact_requires_attestation`: same planted-file refusal for Compact.
7. `persist_session_file_writes_verifiable_attestation` in `src/task/mod.rs`
   tests: after persist, `session_evidenced_in_root` accepts the file.

No `#[ignore]`, no skipped tests, no weakened assertions, no stubs.

## Doc co-change (doc_gate require_co_change_on_touch)

- Any touch to `src/server.rs` or `src/daemon.rs` requires co-changing
  `docs/features-api/mcp-and-http-api.md` in the same commit.
- Any touch to `src/main.rs` requires co-changing
  `docs/features-api/cli-reference.md` in the same commit.
- Add a short note to `docs/features-api/mcp-and-http-api.md` describing that
  session End/Compact file evidence is daemon-attested and legacy files fail
  closed, even if no watched source there changes.

## Exit

PR A2 is done only with IceMan/Savant implementation, discriminating RED/GREEN
tests, targeted doc gate PASS, independent checker-free PASS, CI green, zero
unresolved threads, `gate-receipt` at the same head, body `Refs #746`, and
owner merge. No forks; builders never merge.
