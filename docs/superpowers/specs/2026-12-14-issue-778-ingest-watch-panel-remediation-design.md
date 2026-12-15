# Ingest-watch panel remediation (#778)

## 1. Problem

Issue #778 groups the still-present findings from the fresh-eyes panels of
PR #771 and PR #772, which both touched `src/ingest_watch.rs`. The base for
this lane is `origin/main` at `311a0957`. Each finding was re-verified against
that tree before a line changed; the evidence column of the panel tables is
reproduced in the PR body disposition table.

The P2 set is the reason for the lane:

- rename pairing consumed a pending `From` through the exact `(root, cookie)`
  key without consulting the registered set, so an outside→outside rename
  paired across the `/` no-match sentinel (P2-1);
- the same exact-key path ignored the registered snapshot, so a `To` arriving
  after its root was unregistered still paired (P2-2);
- the NF1 and NF2 tests could not fail on the recency/lexicographic legs or on
  the outside→outside case (P2-3, P2-4);
- sentinel and unregistered keys were admitted to the bounded pending map
  (P2-5);
- the root attributed to a path and the set consulted by the pairing fallback
  came from two different `watched_roots` snapshots (P2-6);
- a legitimately registered `/` root was indistinguishable from the sentinel
  (P2-7);
- the helper doc promised a key tie-break the comparator never implemented
  (P2-8).

The #771 P2 residuals are R1 (tautological nested-rename assertion), R12
(conflated CHANGELOG line), R21 (divergent canonicalization below the service
layer), R22 (no register/unregister normalization test) and N1
(canonicalization under the `watched_roots` mutex).

## 2. Goals and non-goals

Goals:

- One internal root representation, `Option<PathBuf>`, with the wire field
  `/` produced only at the boundary.
- One `watched_roots` snapshot per native event, and no canonicalization while
  the root lock is held.
- Pending renames admitted only for registered roots; pairing between
  registered, overlapping roots; a deterministic total order.
- Normalization that resolves the longest existing prefix, matching the
  service layer's `check_caller_path` policy for non-existent tails.
- Watch/unwatch bookkeeping that survives alias spellings and deleted roots.
- Direct oracles for every comparator leg and for the sentinel/registration
  filters; no test that passes while the claim is false.

Non-goals:

- Findings that live outside this lane's file (`src/main.rs` doctor
  diagnostics R14/R16/R17/R18/N3, `src/paths.rs` P3-3, `src/rdf/shacl.rs`
  P3-4, `src/rdf/ontology.rs` P3-5). They are owned by sibling lanes under
  #778 and are listed in the PR body.
- Changing the notify dependency or the backend selection.

## 3. Design

### 3.1 Normalization (`normalize_watch_path`)

Resolve the longest existing prefix with `dunce::canonicalize` and append the
missing tail lexically. All callers share this: watched roots (which exist),
event paths, and rename sources that are already gone (R23). A plain
canonicalize refuses a missing path and silently falls back to the raw
spelling, which is exactly the divergence from `check_caller_path` that R21
records.

### 3.2 Root attribution (`containing_watched_root_in`)

Pure over a caller-provided `HashSet`: no lock, no canonicalization under a
lock (N1). Two match arms are kept as before (normalized path against a stored
canonical root; raw path against the stored spelling, R4). The order is
longest byte length, then a normalized-arm match over a raw-only one (R5),
then the lexicographic root (N2). The lock-taking wrapper is test-only now;
production snapshots once and calls the pure helper.

### 3.3 Rename pending map

- `From`: insert only when the path resolves to a registered root; the
  sentinel is never a key (P2-1, P2-5). At the cap, evict the least recently
  inserted entry, ties broken on the full key (P3-8), and never evict when the
  key is already present (P3-9).
- `To`: the snapshot taken at the top of the translation is authoritative for
  the exact key, so a root unregistered between `From` and `To` cannot pair
  (P2-2). The fallback requires the destination to be a registered root and
  the candidate root to be registered and overlapping (NF2). Its order is a
  named comparator with a direct test per leg (NF1).

### 3.4 Watch/unwatch bookkeeping

`watch_root` canonicalizes once, watches the canonical path and records both
the canonical identity and the submitted spelling in an alias map. `unwatch`
resolves alias spellings to the recorded identity, tolerates `PathNotFound`
and `WatchNotFound` from the backend (a deleted root has no watch left), and
only then removes the set entry and aliases (R6, R9).

### 3.5 Unregister ordering

Deactivate the watch before persisting the removal (R10). A failed unwatch
restores the runtime for a retry; a failed persist re-arms the watch and
restores the runtime in both the shared and exclusive cases.

Rollback also restores scheduling: the debounce burst and retry deadline
removed for the key are reinserted, so a restored registration still fires its
due work without waiting for an unrelated filesystem event. When the re-arm
itself fails after a failed persist, the restored runtime carries
`watch_active: false`: the watch is gone, so a `true` flag would make
`status()` lie and make `ensure_runtime` skip the activation retry. Both
behaviors are pinned by regressions that fail on the old code.

## 4. Verification

- Targeted `cargo test --bin neurostrata-mcp ingest_watch` (under
  `flock /var/tmp/ns-test.lock`).
- `cargo check` for the crate.
- New tests: comparator legs, outside→outside, unregistration race,
  registered `/` vs sentinel, missing-tail normalization, alias/deleted-root
  unwatch.
