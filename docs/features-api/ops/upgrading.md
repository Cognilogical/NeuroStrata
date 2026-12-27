# Upgrading NeuroStrata — Lifecycle & Schema Migration

Schema and config defaults are upgraded automatically. **Upgrading from ≤1.17.x is not zero-touch for the index:** parser logic version 3 forces one full reparse/re-embed so pre-fix rows pass through the secret scanner and the type-change logic.

## Verify a release before installing (ns-750)

Release and nightly archives carry GitHub build-provenance attestations and
`SHA256SUMS` (ns-750). Verify both before replacing a binary:

```sh
# Verify release archive provenance
gh attestation verify neurostrata-mcp-linux-amd64.tar.gz \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/release.yml

# Verify SHA256SUMS provenance
gh attestation verify SHA256SUMS \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/release.yml

# Verify archive checksums (Linux)
sha256sum -c SHA256SUMS
# Verify archive checksums (macOS; stock macOS ships shasum, not sha256sum)
shasum -a 256 -c SHA256SUMS
```

For nightly assets, use the nightly signer workflow for both the archive and
`SHA256SUMS` (ns-750):

```sh
gh attestation verify neurostrata-mcp-nightly-linux-amd64.tar.gz \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/nightly.yml

gh attestation verify SHA256SUMS \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/nightly.yml
```

Expected signing identity: GitHub Actions build provenance for
`Cognilogical/NeuroStrata`, signed by
`Cognilogical/NeuroStrata/.github/workflows/release.yml` (versioned `v*` releases) or
`Cognilogical/NeuroStrata/.github/workflows/nightly.yml` (the rolling `nightly` prerelease) (ns-750).

## Upgrade from ≤1.17.x (one-time reparse)

- **Disk:** the old generation stays active while the new one stages, so plan for about **2× the store size** in free space. The ingest preflight refuses to start when the filesystem cannot hold the projection.
- **Time:** one full walk of every ingested directory, plus embedding and relink. Large stores take proportionally longer.
- **Pool:** the buffer-pool cap is configured in bytes only (`store.buffer_pool_bytes` or `NEUROSTRATA_BUFFER_POOL_BYTES`, default 384 MiB); a reparse stages roughly twice the rows. Raise it or set `NEUROSTRATA_BUFFER_POOL_BYTES=0` to let the engine size it if a large store hits a pool-full error. If `store.max_db_bytes` / `NEUROSTRATA_MAX_DB_BYTES` is set, leave room for the staged generation or the write is refused with `ERROR [STORE_FULL]`.
- **Rollback:** keep a store backup before the upgrade. The previous generation remains readable until the new one publishes; a failed reparse aborts staging and leaves the old generation active.
- **Secrets:** rows indexed before the fix are re-scanned. A file that trips the scanner is skipped and reported; check `files_skipped` after the first post-upgrade ingest.

After this one-time reparse, later upgrades return to the automatic path below.

## Set the project root once per clone

After upgrading to a build with the project marker, run `neurostrata-mcp hooks install` once in each git clone (non-git projects: `neurostrata_task_setup`). It writes `.NeuroStrata/config.json`, or asks which root or namespace you mean. See [Project root](project-root.md).

## Persisted embedding identity and the open-time audit

Since the persisted-marker upgrade, the store records which embedder produced its
vectors inside the database itself, in the single-row `StoreIdentity` table
(`id = 'embedding-identity'`, `marker_version = 1`). The marker carries the same
seven descriptor fields the store-state sidecar records, plus when it was
recorded and — when it was inferred rather than observed — the identity that was
adopted and when.

- **First vector writes the marker.** The marker is written inside the first
  upsert's writer turn, before the vector MERGE. If the marker write fails, the
  upsert is refused and no vector lands.
- **Mismatches refuse vector work, never the open.** Searching or writing under
  an embedder that disagrees with the persisted marker is refused with an
  embedding-identity error. The same refusal applies when the marker and the
  store-state sidecar both name an identity and disagree. Opening the store is
  never blocked: an operator can still inspect it, repair the record, or start a
  new store.
- **Legacy adoption is recorded, not assumed.** On a verified open of a
  data-bearing store that has no marker yet, the store adopts the identity from
  the parseable store-state sidecar and records `adopted_from_provider`,
  `adopted_from_model`, `adopted_from_dims`, and `adopted_at`. Adoption requires
  a parseable sidecar; without one no marker is recorded and vector work fails
  closed until the identity is repaired or another trustworthy record is
  available. An adoption failure is logged and retried on the next open.
- **The marker survives losing the sidecar.** A store copied without its
  `ladybug.db.store-state.json` sidecar still knows which embedding space built
  its vectors, so a copy opened under a different model refuses vector work
  instead of silently mixing embedding spaces.
- **Row-identity audit at open.** The first `init` of a store instance pages
  through `Memory` (500-row pages, two-second budget) and reports rows whose id
  contradicts the namespace they claim: a generation-scoped id under another
  namespace, an id qualified by another namespace, or an unqualified ingested
  id. The audit logs a capped sample and never blocks or repairs the open.

## How automatic upgrades work

## Store-open migration for legacy rows

Every open of an existing store runs one migration inside the schema turn.
Namespace recovery and identity auditing never block the open on their own
account. The deliberate exception is a primary-key rebuild that cannot copy or
validate every row and relationship: that fails loudly, because serving a
half-migrated store would risk data loss. No row or edge is deleted.

This port is **independent of #68**: it does not depend on, sequence with, or
block that work. It only normalizes already-present on-disk stores so the
current binary can open them; no #68 schema or lifecycle change is assumed.

- **Primary key.** When `CALL table_info('Memory')` does not report `id` as the
  sole primary key, the open rebuilds the table keyed by `id` into scratch
  tables, copies every row and relationship, validates the counts, and only
  then swaps the names. The migration reports `pk_rebuilt = true`; the original
  tables are renamed aside until the replacement passes validation, and an
  interrupted swap is resumed or rolled back on the next open before a fresh
  `Memory` table can be created. Relationship tables keep the endpoint kinds
  they were declared with: a table that does not touch `Memory` is left
  completely untouched, and a table mixing `Memory` with other endpoints is
  recreated with every connection, the `Memory` side rebound to the rebuilt
  row and the other side still bound by its own primary key. A rebuild that
  cannot copy every row or edge, or cannot represent an endpoint, fails loudly
  and leaves the source tables untouched.
- **NULL namespaces.** Recovery runs in two passes. Pass 1 recovers rows whose
  own id carries a generation-scoped owner (`namespace::generation::path`), but
  a well-formed scoped id is not ownership evidence by itself: it is recovered
  only when independent structural evidence corroborates that owner — an
  incident edge already pinned to the same tenant, or exactly one qualified
  sibling that owns the same logical path. An uncorroborated forged scoped id
  is **quarantined**, never assigned to the tenant it names.
  Pass 2 then resolves the other bare rows from structural evidence: the
  unique qualified row that shares the logical path in exactly one namespace, a
  known two-segment namespace prefix, and the tenant namespaces already
  incident on the row's edges. A `metadata.namespace` claim is honoured only
  when that evidence corroborates it. Two different tenants sharing the path is
  ambiguity, never "no owner", and an edge already pinned to another tenant is
  a contradiction. Imported rows with foreign mesh provenance or private
  eligibility are never rewritten or quarantined: they participate in recovery
  only when structural evidence corroborates the metadata-named owner, and an
  unproven or conflicting claim leaves the protected row untouched.
  The one exception is a genuine pre-namespace-column legacy store, where an
  uncorroborated `metadata.namespace` is still restored (this is the issue
  #408 upgrade and the `eval/registry.json` fixture). That exception is decided
  from durable evidence, never from the mere absence of rows: it applies only
  when the store holds **no** pre-existing non-NULL namespace (the reserved
  quarantine namespace counts as evidence of a modern write, not as absence),
  and **no** `IngestGeneration` or `LegacyIdAlias` entry exists. Pass 2 also
  treats a generation-scoped (`namespace::generation::path`) row that was
  pending when the pass began — whether the pass went on to recover or
  quarantine it — as the same disqualifying signal. Any of those
  requires structural corroboration; otherwise the uncorroborated claim is
  **quarantined** instead of trusted, so a forged `metadata.namespace` can
  never surface a row under another tenant. Pass 1 grants the same bounded
  exception only on such a pristine store, and only when the `namespace` column
  did not exist yet or the row's own metadata names exactly the scoped tenant,
  so a forged scoped id gains nothing from it.
  That eligibility is itself durable. Before it adds a column or mutates a row,
  the pass records the evidence it decided from in a
  `LegacyNamespaceRecoveryState` ledger: the original `namespace`-column
  presence, the pristine verdict, whether a generation-scoped row was pending,
  and the ids pending at that moment. Recovery would otherwise destroy its own
  evidence — the first recovered row gives the store a non-NULL namespace — so
  an interrupted pass
  used to read "not pristine" on retry and quarantine metadata-only rows that
  an uninterrupted pass recovers. The open still stays non-blocking and reports
  the leg as retryable (`namespace_recovery_failed:`); the retry restores the
  recorded evidence and finishes the original rows with zero quarantine.
  Restored evidence applies **only** to the ids that were pending when it was
  recorded: a `NULL` row inserted between attempts gets the ordinary structural
  rules and is quarantined rather than exposed. A completed pass marks the
  ledger `complete` and later passes recompute from the store. The ledger is
  created under a scratch name, given its ownership sentinel there, and
  published with one atomic rename, exactly like the alias ledger; a table that
  collides on the name without the exact four-column schema, that sentinel and
  an owner token on every row is refused untouched and the recovery leg fails
  closed.
  The persisted evidence is bounded per statement, so a large store cannot fail
  recovery on a string or statement limit. The sentinel row carries only the
  three verdicts; the pending ids are split across ordered
  `…::chunk::<index>` rows under the same ledger, each a JSON array whose
  escaped literal stays at or below 4 KiB (an id longer than that gets a row to
  itself). A gap, a non-contiguous index sequence or an unreadable chunk refuses
  the leg rather than retrying on a narrowed id set, and a `complete` ledger
  carries no ids at all — its chunk rows are dropped once the pass settles.
  The ledger also settles a stranded retry: if a crash lands after the last row
  mutation but before the ledger is marked `complete`, the next open sees no
  pending row and still marks that `in_progress` ledger `complete` (reporting
  zero recovered and zero quarantined), so the store does not stay permanently
  "retryable" over work that is already done.
  A row with no recoverable owner moves to the reserved
  `__neurostrata_migration_quarantine_408_b76e9591` namespace with
  `metadata.quarantine` recorded; it is still there, just out of ordinary
  reads, list, search, graph, export and lexical paths. That name is
  syntactically valid under current namespace validation, but
  `reject_quarantine_namespace` and the store's ordinary read and mutator guards
  refuse it, so a quarantined row and its edges cannot be rewritten or deleted
  as tenant data. A store that already held a genuine tenant literally
  named `_quarantine` is unaffected: those rows are ordinary tenant rows and
  stay readable and writable.
- **Legacy ids.** Rows an older binary wrote as bare ids are recorded in
  `LegacyIdAlias (id, namespace, canonical_id)`. A later re-ingest of the
  qualified id resolves through that alias and updates the existing row in
  place, so edges stay attached and no duplicate row appears. A legacy bare
  path may itself begin with `namespace::`; its stored `location` (the bare
  path, as ingestion writes it) distinguishes it from a genuinely qualified
  id, and it is aliased to its doubled qualified identity
  (`alpha::alpha::foo` → `alpha::foo`). Bare ids are never aliased onto a
  canonical identity that a live qualified row already owns. Protected bare
  rows are aliased for reads too, but the writer turn refuses to overwrite or
  delete them **through that alias**; foreign-surface rows (for example vault
  imports) keep their own identity and are not aliased. Recovery is decided by
  the rows on disk, not by whether the alias table exists: if namespace
  recovery fails, that open records no aliases and the next verified open or
  write retries both steps, so an existing alias table can never suppress
  recovery of a still-NULL row.
  Alias recording also keeps a durable completion record in
  `LegacyAliasMigrationState`. The alias table is written one statement at a
  time, so a failure partway through would otherwise leave a real but
  incomplete `LegacyIdAlias` behind for later opens to trust. The ledger is
  marked `in_progress` before the first alias write and `complete` only after
  the last one; any other state, or a missing ledger, makes the next load
  rebuild the map instead of serving it. The ledger also records durable
  ownership metadata — its exact three-column schema plus a sentinel row
  carrying a migration owner token — and refuses to read or overwrite any table
  that collides on the name without that proof. A user table is therefore left
  untouched even when its columns and sentinel id happen to match. The table's
  first creation is staged as well: it is created under a scratch name, its
  ownership sentinel row is committed there first, and the table is then
  renamed to `LegacyAliasMigrationState` in one atomic step — so an interrupted
  first open never leaves an empty unowned ledger blocking retries, while any
  pre-existing empty or foreign table under that name is still rejected
  untouched. A `skipped_reason` of
  `alias_recording_failed:` or `namespace_recovery_failed:` therefore fails
  closed: the open still succeeds and keeps serving unrelated work, but a later
  qualified write first retries the pass, and a retry that fails again refuses
  the write rather than let it duplicate a row. The next `init` retries on its
  own, before any qualified write can read the partial table.
- **Recovery opens.** An unverified recovery open (checksum-config mismatch,
  unverified WAL replay, or a discarded unreadable WAL) skips the migration
  entirely and reports `skipped_reason = "unverified_open"`; a later verified
  open performs it.

The report is available from the store's last open (`MigrationReport`:
`run`, `pk_rebuilt`, `null_namespace_recovered`, `quarantined`,
`aliases_recorded`, `skipped_reason`). Re-running an open over an already
migrated store reports zero changes, so the migration is idempotent. A
`skipped_reason` naming a failed recovery leg is not a permanent state: the
next `init` retries that leg and replaces the report, so an open that could not
finish recovery repairs itself without operator action.

## How Zero-Touch Upgrades Work

1. **Replace or rebuild the binary:**
   ```bash
   scripts/build.sh
   systemctl --user restart neurostrata.service
   ```
2. **Start your agent session as usual:**
   On the very first `neurostrata_get_snapshot` call after an upgrade, NeuroStrata automatically:
   - **Backfills Database Schema & Metadata Defaults:** Any new tables, columns, or task/procedure metadata fields are backfilled in-place on startup (`src/store/ladybug.rs`).
   - **Self-Heals Git Hooks:** `hook_hygiene` checks `.git/hooks/pre-commit` and `.git/hooks/pre-push` against the new binary version, backs up stale NeuroStrata hooks to `.bak`, and writes the current scripts automatically.
   - **Refreshes Embedded Harness Plugins:** Extracts the updated zero-dependency plugin bundles into `.NeuroStrata/plugins/<harness>/dist/index.js` and verifies your harness configuration (`opencode.json`, `.claude/settings.local.json`, `.hermes/`, `.codex/`, `.openclaw/`, Copilot CLI).
   - **Applies Lifecycle Wire Deltas:** `compute_lifecycle_delta` compares the project's registered `doctor_state` against the new version's `AUTOMATIC_WIRES`, `REMINDER_WIRES`, and `VALID_FIRES_ON` triggers. If new wires exist, the snapshot instructs the agent to run `neurostrata_task_setup` to register the delta automatically.

## Storage v53 to v55 on first open (#1030 Phase D)

The lbug 0.24.1 upgrade converts an existing storage-v53 store to v55 on its
first open. The conversion is one-way and runs before any operation is served;
there is no in-place downgrade path. Take a snapshot before upgrading:

1. Stop the daemon so no write is in flight (`systemctl --user stop neurostrata.service`).
2. Copy the whole store directory, including `ladybug.db`, any `ladybug.db.wal`
   and `ladybug.db.wal.checkpoint` files, and `ladybug.db.store-state.json`.
3. Start the new binary and let the first open finish the conversion.

If an older build opens the converted store it refuses with:

```text
Database file version: 55, Current build storage version: 53
```

**Rollback:** restore the pre-upgrade snapshot and run the `0.23.1` binary
against it. Do not point an older binary at the converted store.
