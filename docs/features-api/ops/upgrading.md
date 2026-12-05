# Upgrading NeuroStrata — Lifecycle & Schema Migration

Schema and config defaults are upgraded automatically. **Upgrading from ≤1.17.x is not zero-touch for the index:** parser logic version 3 forces one full reparse/re-embed so pre-fix rows pass through the secret scanner and the type-change logic.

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
- **NULL namespaces.** `metadata.namespace` is checked first, then the trusted
  structural owner: a generation-scoped id (`namespace::generation::path`) or
  the single qualified row that shares its logical path in exactly one
  namespace. When both exist and disagree, or when only an unverified metadata
  claim exists against contradicting structural evidence, the row moves to
  `_quarantine` instead of being exposed under a tenant that never owned it.
  Imported rows with foreign mesh provenance or private eligibility are never
  rewritten or quarantined. They participate in recovery only when trusted
  structural evidence corroborates the metadata-named owner; an unproven or
  conflicting claim leaves the protected row untouched. A row with no
  recoverable owner moves to `_quarantine` with `metadata.quarantine` recorded;
  it is still there, just out of ordinary reads, list, search and export.
- **Legacy ids.** Rows an older binary wrote as bare ids are recorded in
  `LegacyIdAlias (id, namespace, canonical_id)`. A later re-ingest of the
  qualified id resolves through that alias and updates the existing row in
  place, so edges stay attached and no duplicate row appears. Protected bare
  rows are aliased for reads too, but the writer turn refuses to overwrite or
  delete them **through that alias**; foreign-surface rows (for example vault
  imports) keep their own identity and are not aliased.
- **Recovery opens.** An unverified recovery open (checksum-config mismatch,
  unverified WAL replay, or a discarded unreadable WAL) skips the migration
  entirely and reports `skipped_reason = "unverified_open"`; a later verified
  open performs it.

The report is available from the store's last open (`MigrationReport`:
`run`, `pk_rebuilt`, `null_namespace_recovered`, `quarantined`,
`aliases_recorded`, `skipped_reason`). Re-running an open over an already
migrated store reports zero changes, so the migration is idempotent.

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