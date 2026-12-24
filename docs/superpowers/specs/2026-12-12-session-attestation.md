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

Owner ruling 2026-12-14 (amends the 2026-12-12 key-source ruling; Argon design,
PR #766): keep "no new secret file and no new dependency", and derive the
attestation key from the existing daemon-only `operator.token` as a
domain-separated HMAC-SHA256 subkey (`b"ns.session_attestation.key.v1"`) instead
of using `daemon.token` directly. Ordinary plugins and harness clients hold
only `daemon.token`; the attestation must not be forgeable by that bearer plus
folder write access. No new route, handler, header, HTTP surface, secret file,
config path, or dependency is added.

## Chosen mechanism: domain-separated, expiry-bound HMAC-SHA256

- Key: a purpose-derived 32-byte subkey of the existing daemon-only operator
  secret at `crate::daemon::operator_token_path()`
  (`~/.config/neurostrata/operator.token`, mode 0600, in the daemon-controlled
  config dir, outside every project worktree):
  `SESSION_ATTESTATION_KEY_DOMAIN = b"ns.session_attestation.key.v1"` and
  `subkey = HMAC-SHA256(operator_secret, SESSION_ATTESTATION_KEY_DOMAIN)`.
  The operator bearer is never used directly as an HMAC key. No new secret
  file, no new dependency: `sha2 = "0.11"` is already in `Cargo.toml:112`.
  Implement HMAC-SHA256 with `Sha256` (ipad/opad, standard construction) in a
  small testable helper.
- Key source by path (Argon, #766): the WRITE path
  (`persist_session_file_classified`) may call
  `load_or_create_operator_token()` so an in-process CLI write before the
  daemon ever started still mints an attestation. The VERIFY path
  (`verify_session_attestation_at`) only calls `read_operator_token()`: a
  missing, empty, or unreadable operator token fails closed and never creates a
  replacement. There is no fallback to `daemon.token`; v2 files keyed with it
  fail verification until the next claim or Start re-writes them. Rotating
  `operator.token` invalidates prior attestations by design; the next claim or
  Start refreshes them.
- Coupling note (panel #766 P3): `operator.token` now single-sources both
  destructive-route authorization and the attestation subkey. That is the
  owner-approved design (reuse the one existing daemon-only secret, add no new
  file); domain separation keeps the attestation key from being the bearer
  itself, and rotating the secret invalidates both by design.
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
8. `daemon_token_forged_session_file_cannot_authorize_end_or_compact` (Argon,
   #766): with distinct `daemon.token` and `operator.token`, a victim session
   file is forged two ways and both must fail: (a) the v2 message signed
   directly with the raw `daemon.token` bytes (the pre-delta verifier's key,
   so this leg is the one that fails on the vulnerable code), and (b) the
   message signed with a subkey mistakenly derived from `daemon.token`. Both
   verify false, read as `NamedButUnattested`, and anonymous End and Compact
   refuse while the victim claim stays `in_progress`. A positive control shows
   the operator-derived attestation verifies and authorizes End.
9. `in_process_session_persist_creates_operator_token_when_absent`: persisting a
   session file with no `operator.token` creates it at mode 0600 and the
   written attestation verifies.
10. `verify_fails_closed_without_creating_operator_token`: missing, empty, and
    unreadable `operator.token` verify nothing and none is replaced, while a
    readable `daemon.token` is present throughout and the presented values
    include the tags a daemon-token fallback would compute (the raw bearer and
    the daemon-derived subkey), so a silent fallback of either shape would be
    accepted and fail the assertions.
11. `anonymous_end_and_compact_skip_with_no_claim_even_when_attested`: a fresh,
    valid attestation with an anonymous principal and no claim at all: End and
    Compact are skipped as "session not evidenced in reporting folder", the
    reply's `did` is empty, and the session file is re-read byte-identical.
    The attestation proves the file, never the claim.
12. `privileged_caller_cannot_mutate_a_dead_claim`: after a takeover,
    `admin`, `owner`, and the old session itself are still refused for End and
    Compact (privilege bypasses only the file-evidence gate); the reply's
    `did` is empty, the session file is re-read byte-identical, and the
    successor's claim stays live in the store.
13. `request_authenticated_principal_header_rules` and
    `auth_middleware_scopes_admin_transport_after_bearer_auth`
    (`src/daemon.rs`): the session principal is a transport claim; a bare
    `admin` principal string outside `auth_middleware`'s authenticated
    admin-transport scope cannot delegate, only an admin base inside that
    bearer-authenticated scope may delegate via `x-neurostrata-principal`,
    and non-admin bases (`anonymous`, `alice`, `owner`) sending a session id
    stay themselves.
14. `event_path_never_falls_back_when_operator_token_unusable`
    (`src/task/session_events.rs`): with `operator.token` missing, empty, or
    unreadable (isolated token dir) and a readable `daemon.token`, anonymous
    End and Compact present four fallback tags over the v2 message: the raw
    daemon bearer, the daemon-derived subkey, the empty-key HMAC, and its
    subkey variant. All are refused, no token is created or replaced, and the
    victim's claim stays live. A fallback that engages only when the operator
    token is unusable accepts one and fails this test.
15. `session_report_ignores_body_session_id_for_the_principal`
    (`src/daemon.rs`): through `/mcp` (`neurostrata_session_report`, which
    replaced the `/session/event` route in #1000) over a store
    holding one live claim, an anonymous caller whose body names that claim's
    session is refused at the End identity gate and the claim is left live.
    Deriving the principal from the parsed body instead of the headers passes
    the identity gate and ends the claim, failing this test.

Attested-session test helpers provision BOTH `daemon.token` and
`operator.token` under the shared credential-file test lock.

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
