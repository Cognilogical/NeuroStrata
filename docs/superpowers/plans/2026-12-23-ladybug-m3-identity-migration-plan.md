# Ladybug module split, M3 plan: identity and migration modules

Parent #858. Slices: **M3a #880** `identity.rs`, **M3b #881** `migration/`. Nothing in this plan is built yet unless marked done.

## 0. Basis and confidence

- Current tree: `main` `a9ce81be` (M2 merged). `src/store/ladybug.rs` is 29,050 lines.
- **Already done:** the move-gate hardening (rules G-1, G-2, G-3, G-8; #968) and the compile probe for the moved `ladybug` paths (#969).
- The inventory in section 2 was measured at `d092499f`. All 178 of its items exist on `a9ce81be` with the same scanner hash, and no root item was removed (five `use` items were added). Line numbers have shifted by about 10 and are re-read in Task 0.
- Consumers come from a word search, so **visibility and imports are unverified until CI compiles them**.
- Reviewed by a three-part adversarial panel on 2026-12-23 (feasibility and verification, risk, devil's advocate); section 9 records what changed.

## 1. Scope decisions this plan assumes (see section 8)

1. **Only whole top-level items move, and M3 moves no `impl LadybugStore` block.** This is an M3 scope choice, not a gate limit: a whole impl block can move; splitting one cannot. The gate keys an impl block by its method list (`verify-store-split.py`, `_extract_impl_methods`) and only `mod`/`use` may be added (`ADDED_KINDS`, `verify-store-move.py:77`), so splitting a block reads as one missing item plus one unlisted item.
2. `migration` is `src/store/ladybug/migration.rs` plus `migration/*.rs` (no `mod.rs`, matching the root). Inside `migration.rs` every child is declared with a **plain `mod <file>;`** (no visibility) and re-exported with `use self::<file>::…`. A visibility on the declaration (`pub(super) mod`) is hashed into every item of the child file (`verify-store-split.py:1284-1323`, `declared_contexts`), so the gate would report every moved item as changed. A scanner fixture confirmed this: the same function hashes equal to base under `mod a;` and differently under `pub(super) mod a;`.
3. **Every file that moved code imports another moved item through the ladybug root** (`use super::X` in `identity.rs`, `use crate::store::ladybug::X` in `migration/*.rs`), never through a sibling path. A later slice then moves `X` without editing an earlier file, which the gate would reject.

Re-check on `main` `a9ce81be` (M2 merged): all 178 rows of section 2 exist in `src/store/ladybug.rs` with the same scanner hash as in the tree read above, and every table header count matches its rows. No root item was removed; five `use` items were added. The file is 29,050 lines, so line numbers have shifted and are re-read in Task 0.

### What stays in the root on purpose

| Stays                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | Lines                                                     | Why                                                                                                                      |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `impl LadybugStore` 3839-5933, including `resolve_legacy_alias` 4160, `load_legacy_aliases` 4306, `read_store_identity_marker` 4594, `check_embedding_marker_identity` 4617, `adopt_store_identity_marker` 4630, `audit_row_identity_at_init` 4649, `first_write_flip` 4810, `locked_unknown_stamp` 4826, `cached_store_state` 4839, `maintain_store_state` 4913, `migrate_locked_unknown_data_bearing_store_state` 5088, `guard_first_write` 5159, `check_data_bearing_identity` 5247 | 3839-5933                                                 | one impl item mixing identity/adoption methods with write-turn methods; stays until M5b moves it whole to `lifecycle.rs` |
| `LadybugStore` struct, `DbAliasState`, `db_alias_state`                                                                                                                                                                                                                                                                                                                                                                                                                                | 2063-2235, 2407-2450                                      | shared state (spec: root owns it)                                                                                        |
| `STAGING_TTL_SECS`, `table_exists_checked`, `catalog_tables`, `escape_ladybug_string`, `split_scoped_id`, `fault_injected!`, fault modules                                                                                                                                                                                                                                                                                                                                             | 7097, 13620, 13991, 8330, 11156-11197                     | shared by write, catalog and search paths                                                                                |
| `publication_version_of`                                                                                                                                                                                                                                                                                                                                                                                                                                                               | 112-121                                                   | `VectorStore` read path (21124, 21149)                                                                                   |
| `legacy_alias_for_read`                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 295-317                                                   | read path helper (`recheck_rows`, :380); calls moved names through root imports                                          |
| `legacy_row_still_present`                                                                                                                                                                                                                                                                                                                                                                                                                                                             | 16722-16735                                               | `VectorStore` upsert (:18296)                                                                                            |
| `impl LadybugStore` with `get_quarantined` (`cfg(test)`), `put_legacy_row_in_place`, `get_row`                                                                                                                                                                                                                                                                                                                                                                                         | 16535-16700                                               | mixed row read/write methods, including quarantine helpers; outside M3, moves whole in M5b (`rows.rs`)                   |
| other root items whose names match migration terms: `non_quarantine_predicate`, `exact_target_in_namespace_exists`, `staging_generations_of`, `staging_generations_at`, `clear_abandoned_staging`, `known_id_namespace`, `is_legacy_exact_only_vault_row`, `TRUSTED_VAULT_IMPORT_MARKER`, `RELINK_BATCH`, `alias_race_hook`, `explicit_retirement_marker`, the other `impl LadybugStore` / `VectorStore` blocks                                                                        | 6764-7140, 7660, 8089-8111, 8351, 11167, 25735, and impls | query, write, generation-lifecycle and import paths; not in #880/#881 scope                                              |
| registry/ontology projection/transaction helpers                                                                                                                                                                                                                                                                                                                                                                                                                                       | 13637-13980                                               | not migration                                                                                                            |
| `QUARANTINE_NAMESPACE`, `reject_quarantine_namespace`, `reject_embedded_namespace`                                                                                                                                                                                                                                                                                                                                                                                                     | 11034-11085                                               | write-path guards used across the store and by other crates modules (decision D5)                                        |
| export/WAL-copy helpers, `WalRole`                                                                                                                                                                                                                                                                                                                                                                                                                                                     | 15644-15784                                               | backup/export, not migration                                                                                             |
| `has_foreign_mesh_origin`                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 11392-11403                                               | shared mesh-provenance predicate                                                                                         |
| `publication_phase_barrier` (`#[cfg(test)]`)                                                                                                                                                                                                                                                                                                                                                                                                                                           | 16050-16077                                               | only `VectorStore` uses it                                                                                               |

`has_foreign_mesh_origin` (11392-11403) sits inside the namespace range but its external users (`task/mod.rs:305`, `events/subscribers/post_ingest_normalize.rs:86`, `rdf/taxonomy.rs:4277`) are not migration code, so it stays in the root (D5). `namespace.rs` imports it from there.

## 2. Inventory

Production items only. Existing test files `store_identity.rs` and `store_migration.rs` do not move; their test paths are unchanged.

Names interpolated as `{NAME}` inside a string literal are invisible to an identifier search. All string literals in root items were scanned for every moved name: the only production cross-file hit is `PUBLICATION_STATE_TABLE` at 20977. The other hits are in test files already counted as consumers.

Root import column. There are two layers for `migration/*`: `migration.rs` re-exports from the child file, and the root imports from `self::migration`. For `identity.rs` there is only the root `use self::identity::…`.

| Column value           | `migration.rs`                                       | `ladybug.rs`                               |
| ---------------------- | ---------------------------------------------------- | ------------------------------------------ |
| `use`                  | `pub(super) use self::<file>::X;`                    | `use self::migration::X;`                  |
| `#[cfg(test)] use`     | `#[cfg(test)] pub(super) use self::<file>::X;`       | `#[cfg(test)] use self::migration::X;`     |
| `pub use`              | `pub use self::<file>::X;` (a narrower one is E0365) | `pub use self::migration::X;`              |
| `#[cfg(test)] pub use` | `#[cfg(test)] pub use self::<file>::X;`              | `#[cfg(test)] pub use self::migration::X;` |

The `cfg(test)` forms are used where only tests consume the item (the crate is a binary, so an unused production re-export warns). For existing `pub` items this narrows where the path `crate::store::ladybug::X` resolves to test builds only: an exception to spec C1 (M2a precedent) that must be recorded (D13). Member visibility is in section 2.3.

### 2.1 M3a `identity.rs` (51 items, 1390 item lines)

| Item                                                                                                                                          | Kind   | Lines     | cfg                        | Now     | After            | Forcing consumer                             | Root import            |
| --------------------------------------------------------------------------------------------------------------------------------------------- | ------ | --------- | -------------------------- | ------- | ---------------- | -------------------------------------------- | ---------------------- |
| `CachedStoreState`                                                                                                                            | enum   | 2313-2333 | —                          | private | `pub(super)`     | ladybug.rs:2174, ladybug.rs:4560 (+1)        | `use`                  |
| `db_alias_key`                                                                                                                                | fn     | 2335-2374 | —                          | private | `pub(super)`     | ladybug.rs:2436, ladybug.rs:4853 (+1)        | `use`                  |
| `db_supplied_path`                                                                                                                            | fn     | 2376-2388 | —                          | private | `pub(super)`     | ladybug.rs:4855                              | `use`                  |
| `read_store_state_for_path`                                                                                                                   | fn     | 2390-2405 | —                          | private | `pub(super)`     | ladybug.rs:4844                              | `use`                  |
| `RestartToApplyError`                                                                                                                         | struct | 2452-2467 | —                          | pub     | unchanged        | ladybug.rs:5166                              | `pub use`              |
| `impl RestartToApplyError` (new, message)                                                                                                     | impl   | 2469-2478 | —                          | n/a     | see member table | —                                            | none                   |
| `impl std::fmt::Display for RestartToApplyError` (fmt)                                                                                        | impl   | 2480-2484 | —                          | n/a     | see member table | —                                            | none                   |
| `impl std::error::Error for RestartToApplyError` (no methods)                                                                                 | impl   | 2486-2486 | —                          | n/a     | see member table | —                                            | none                   |
| `restart_to_apply_message`                                                                                                                    | fn     | 2488-2494 | —                          | pub     | unchanged        | src/server.rs:6494                           | `pub use`              |
| `EmbeddingIdentityRefusal`                                                                                                                    | struct | 2496-2511 | —                          | pub     | unchanged        | ladybug.rs:5261, src/model_choice.rs:599     | `pub use`              |
| `impl EmbeddingIdentityRefusal` (new, between, message)                                                                                       | impl   | 2513-2539 | —                          | n/a     | see member table | —                                            | none                   |
| `impl std::fmt::Display for EmbeddingIdentityRefusal` (fmt)                                                                                   | impl   | 2541-2545 | —                          | n/a     | see member table | —                                            | none                   |
| `impl std::error::Error for EmbeddingIdentityRefusal` (no methods)                                                                            | impl   | 2547-2547 | —                          | n/a     | see member table | —                                            | none                   |
| `embedding_identity_refusal_message`                                                                                                          | fn     | 2549-2555 | —                          | pub     | unchanged        | src/model_choice.rs:1802, src/server.rs:6216 | `pub use`              |
| `configured_embedding_descriptor_in`                                                                                                          | fn     | 2598-2647 | —                          | private | `pub(super)`     | ladybug.rs:4541                              | `use`                  |
| `STORE_IDENTITY_ID`                                                                                                                           | const  | 2649-2651 | —                          | pub     | unchanged        | tests: ladybug/store_identity.rs:581         | `#[cfg(test)] pub use` |
| `STORE_IDENTITY_MARKER_VERSION`                                                                                                               | const  | 2653-2656 | —                          | pub     | unchanged        | tests: ladybug/store_identity.rs:656         | `#[cfg(test)] pub use` |
| `STORE_IDENTITY_DDL`                                                                                                                          | const  | 2658-2663 | —                          | private | `pub(super)`     | ladybug.rs:17373                             | `use`                  |
| `StoreIdentityMarker`                                                                                                                         | struct | 2665-2684 | —                          | pub     | unchanged        | ladybug.rs:4594                              | `pub use`              |
| `impl StoreIdentityMarker` (written_with_first_vector, adopted_from_sidecar, from_descriptor, descriptor)                                     | impl   | 2686-2739 | —                          | n/a     | see member table | —                                            | none                   |
| `ROW_IDENTITY_AUDIT_BUDGET`                                                                                                                   | const  | 2741-2743 | —                          | pub     | unchanged        | ladybug.rs:4673                              | `pub use`              |
| `ROW_IDENTITY_AUDIT_PAGE_SIZE`                                                                                                                | const  | 2745-2746 | —                          | pub     | unchanged        | ladybug.rs:4763                              | `pub use`              |
| `ROW_IDENTITY_AUDIT_LOG_SAMPLE`                                                                                                               | const  | 2748-2752 | —                          | pub     | unchanged        | ladybug.rs:4748                              | `pub use`              |
| `RowIdentityMismatchKind`                                                                                                                     | enum   | 2754-2767 | —                          | pub     | unchanged        | ladybug.rs:4705                              | `pub use`              |
| `impl RowIdentityMismatchKind` (label)                                                                                                        | impl   | 2769-2777 | —                          | n/a     | see member table | —                                            | none                   |
| `RowIdentityMismatch`                                                                                                                         | struct | 2779-2785 | —                          | pub     | unchanged        | ladybug.rs:4750                              | `pub use`              |
| `RowIdentityAudit`                                                                                                                            | struct | 2787-2806 | —                          | pub     | unchanged        | ladybug.rs:2220, ladybug.rs:4585             | `pub use`              |
| `AuditInFlight`                                                                                                                               | struct | 2808-2811 | —                          | private | `pub(super)`     | ladybug.rs:4668                              | `use`                  |
| `impl Drop for AuditInFlight < ' _ >` (drop)                                                                                                  | impl   | 2813-2817 | —                          | n/a     | see member table | —                                            | none                   |
| `read_store_identity_marker`                                                                                                                  | fn     | 2819-2885 | —                          | private | `pub(super)`     | ladybug.rs:4594                              | `use`                  |
| `write_store_identity_marker`                                                                                                                 | fn     | 2887-2924 | —                          | private | private          | only its own file                            | none                   |
| `store_identity_table_is_absent`                                                                                                              | fn     | 2926-2930 | —                          | private | private          | only its own file                            | none                   |
| `classify_row_identity`                                                                                                                       | fn     | 2932-2954 | —                          | private | `pub(super)`     | ladybug.rs:4745                              | `use`                  |
| `audit_row_identity_page`                                                                                                                     | fn     | 2956-2988 | —                          | private | `pub(super)`     | ladybug.rs:4722                              | `use`                  |
| `memory_row_count`                                                                                                                            | fn     | 2990-3002 | —                          | private | `pub(super)`     | ladybug.rs:4698                              | `use`                  |
| `row_text`                                                                                                                                    | fn     | 3004-3011 | —                          | private | private          | only its own file                            | none                   |
| `persisted_marker_refusal`                                                                                                                    | fn     | 3013-3029 | —                          | private | private          | only its own file                            | none                   |
| `marker_sidecar_disagreement_refusal`                                                                                                         | fn     | 3031-3050 | —                          | private | private          | only its own file                            | none                   |
| `VectorIdentityGate`                                                                                                                          | struct | 3052-3063 | —                          | private | `pub(super)`     | ladybug.rs:4545                              | `use`                  |
| `impl VectorIdentityGate` (check)                                                                                                             | impl   | 3065-3176 | —                          | n/a     | see member table | —                                            | none                   |
| `FirstWriteMarker`                                                                                                                            | struct | 3178-3192 | inner `#[cfg(test)]` :3190 | private | `pub(super)`     | ladybug.rs:4558                              | `use`                  |
| `impl FirstWriteMarker` (descriptor, ensure_written_before_first_vector)                                                                      | impl   | 3194-3296 | inner `#[cfg(test)]` :3290 | n/a     | see member table | —                                            | none                   |
| `StoreIdentityAdoption`                                                                                                                       | struct | 3298-3307 | inner `#[cfg(test)]` :3305 | private | `pub(super)`     | ladybug.rs:4634                              | `use`                  |
| `impl StoreIdentityAdoption` (cached_store_state, adopt)                                                                                      | impl   | 3309-3412 | inner `#[cfg(test)]` :3398 | n/a     | see member table | —                                            | none                   |
| `log_row_identity_audit`                                                                                                                      | fn     | 3414-3479 | —                          | private | `pub(super)`     | ladybug.rs:4799                              | `use`                  |
| `FirstWriteFlip`                                                                                                                              | struct | 3480-3499 | —                          | private | `pub(super)`     | ladybug.rs:4810                              | `use`                  |
| `impl FirstWriteFlip` (cached_store_state, set_cached_store_state, flip_store_state_to_data)                                                  | impl   | 3501-3595 | —                          | n/a     | see member table | —                                            | none                   |
| `LockedUnknownStamp`                                                                                                                          | struct | 3597-3614 | —                          | private | `pub(super)`     | ladybug.rs:4826                              | `use`                  |
| `impl LockedUnknownStamp` (cached_store_state, set_cached_store_state, serving_matches_configured, attest_and_stamp, stamp_pristine_identity) | impl   | 3616-3738 | —                          | n/a     | see member table | —                                            | none                   |
| `LockedUnknownMigration`                                                                                                                      | struct | 3740-3755 | —                          | private | `pub(super)`     | ladybug.rs:5108                              | `use`                  |
| `impl LockedUnknownMigration` (migrate_data_bearing)                                                                                          | impl   | 3757-3837 | —                          | n/a     | see member table | —                                            | none                   |

### 2.2 M3b `migration/`

#### `migration/catalog.rs` (7 items, 254 lines)

| Item                                                  | Kind   | Lines       | cfg | Now     | After                           | Forcing consumer                                                                                                   | Root import        |
| ----------------------------------------------------- | ------ | ----------- | --- | ------- | ------------------------------- | ------------------------------------------------------------------------------------------------------------------ | ------------------ |
| `MemoryCatalogFacts`                                  | struct | 15383-15395 | —   | private | `pub(in crate::store::ladybug)` | return type of `inspect_memory_embedding_and_count` (`private_interfaces` lint); methods called from `identity.rs` | none (never named) |
| `impl MemoryCatalogFacts` (physical_width, row_count) | impl   | 15397-15418 | —   | n/a     | see member table                | —                                                                                                                  | none               |
| `inspect_memory_embedding_and_count`                  | fn     | 15420-15445 | —   | private | `pub(in crate::store::ladybug)` | identity.rs:3268, identity.rs:3338 (+2)                                                                            | `use`              |
| `store_has_real_vector`                               | fn     | 15447-15476 | —   | private | `pub(in crate::store::ladybug)` | identity.rs:3157, identity.rs:3273 (+2)                                                                            | `use`              |
| `drop_and_recreate_memory_schema`                     | fn     | 15478-15505 | —   | private | private                         | only its own file                                                                                                  | none               |
| `reconcile_empty_locked_unknown_width`                | fn     | 15507-15561 | —   | private | `pub(in crate::store::ladybug)` | identity.rs:3684, ladybug.rs:17323                                                                                 | `use`              |
| `reconcile_pristine_embedding_width`                  | fn     | 15563-15642 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:17308                                                                                                   | `use`              |

#### `migration/schema.rs` (12 items, 140 lines)

| Item                                                                     | Kind   | Lines       | cfg | Now     | After                           | Forcing consumer                                                         | Root import            |
| ------------------------------------------------------------------------ | ------ | ----------- | --- | ------- | ------------------------------- | ------------------------------------------------------------------------ | ---------------------- |
| `memory_table_ddl`                                                       | fn     | 11003-11032 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:5056, ladybug.rs:17243                                        | `use`                  |
| `ColumnInfo`                                                             | struct | 11087-11096 | —   | pub     | unchanged                       | tests: ladybug/store_migration.rs:405                                    | `#[cfg(test)] pub use` |
| `needs_primary_key_rebuild`                                              | fn     | 11098-11107 | —   | pub     | unchanged                       | ladybug.rs:4374, migration/legacy_store.rs:15331                         | `pub use`              |
| `LegacyPrimaryKeyMigrationError`                                         | struct | 11109-11118 | —   | pub     | unchanged                       | ladybug.rs:4365, ladybug.rs:17179                                        | `pub use`              |
| `impl LegacyPrimaryKeyMigrationError` (new)                              | impl   | 11120-11126 | —   | n/a     | see member table                | —                                                                        | none                   |
| `impl std::fmt::Display for LegacyPrimaryKeyMigrationError` (fmt)        | impl   | 11128-11136 | —   | n/a     | see member table                | —                                                                        | none                   |
| `impl std::error::Error for LegacyPrimaryKeyMigrationError` (no methods) | impl   | 11138-11138 | —   | n/a     | see member table                | —                                                                        | none                   |
| `legacy_primary_key_error`                                               | fn     | 11140-11154 | —   | private | `pub(in crate::store::ladybug)` | migration/legacy_store.rs:15332, ladybug.rs:17177                        | `use`                  |
| `MigrationReport`                                                        | struct | 11260-11274 | —   | pub     | unchanged                       | ladybug.rs:2204, ladybug.rs:4132 (+2)                                    | `pub use`              |
| `inspect_memory_columns`                                                 | fn     | 11276-11290 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:4373, migration/namespace.rs:11862 (+5)                       | `use`                  |
| `migration_value_string`                                                 | fn     | 11292-11297 | —   | private | `pub(in crate::store::ladybug)` | migration/namespace.rs:11902, migration/namespace_recovery.rs:12412 (+8) | `use`                  |
| `migration_report_needs_retry`                                           | fn     | 12910-12921 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:17028                                                         | `use`                  |

#### `migration/namespace.rs` (24 items, 880 lines)

| Item                                | Kind  | Lines       | cfg                                                      | Now     | After                           | Forcing consumer                                                      | Root import |
| ----------------------------------- | ----- | ----------- | -------------------------------------------------------- | ------- | ------------------------------- | --------------------------------------------------------------------- | ----------- |
| `is_recoverable_namespace`          | fn    | 11318-11335 | —                                                        | private | private                         | only its own file                                                     | none        |
| `namespace_from_metadata`           | fn    | 11337-11351 | —                                                        | private | private                         | only its own file                                                     | none        |
| `logical_path_in_namespace`         | fn    | 11353-11367 | —                                                        | private | `pub(in crate::store::ladybug)` | ladybug.rs:306, ladybug.rs:4183 (+5)                                  | `use`       |
| `row_is_protected`                  | fn    | 11369-11390 | —                                                        | private | `pub(in crate::store::ladybug)` | migration/legacy_alias.rs:13342, migration/publication.rs:15123       | `use`       |
| `row_is_foreign_surface`            | fn    | 11405-11423 | —                                                        | private | `pub(in crate::store::ladybug)` | migration/legacy_alias.rs:13070, migration/legacy_alias.rs:13545 (+1) | `use`       |
| `legacy_alias_exists`               | fn    | 11425-11444 | —                                                        | private | `pub(in crate::store::ladybug)` | ladybug.rs:307, migration/publication.rs:15140                        | `use`       |
| `quarantined_superseded_row_exists` | fn    | 11446-11498 | —                                                        | private | `pub(in crate::store::ladybug)` | migration/publication.rs:15141                                        | `use`       |
| `row_is_bare_with_namespace_prefix` | fn    | 11500-11517 | —                                                        | private | private                         | only its own file                                                     | none        |
| `pending_scoped_namespace`          | fn    | 11519-11532 | —                                                        | private | private                         | only its own file                                                     | none        |
| `row_is_qualified_identity`         | fn    | 11534-11542 | —                                                        | private | `pub(in crate::store::ladybug)` | migration/legacy_alias.rs:13037, migration/legacy_alias.rs:13522 (+1) | `use`       |
| `row_logical_path`                  | fn    | 11544-11555 | —                                                        | private | `pub(in crate::store::ladybug)` | migration/legacy_alias.rs:13044, migration/legacy_alias.rs:13520 (+1) | `use`       |
| `StructuralOwner`                   | enum  | 11557-11568 | —                                                        | private | private                         | only its own file                                                     | none        |
| `structural_owner_for_bare_id`      | fn    | 11570-11622 | —                                                        | private | private                         | only its own file                                                     | none        |
| `EDGE_TABLES`                       | const | 11624-11632 | —                                                        | private | private                         | only its own file                                                     | none        |
| `edge_tables_with_source`           | fn    | 11634-11666 | —                                                        | private | private                         | only its own file                                                     | none        |
| `incident_edge_namespaces`          | fn    | 11668-11698 | —                                                        | private | private                         | only its own file                                                     | none        |
| `collect_edge_namespaces`           | fn    | 11700-11730 | —                                                        | private | private                         | only its own file                                                     | none        |
| `edge_conflicts_with`               | fn    | 11732-11736 | —                                                        | private | private                         | only its own file                                                     | none        |
| `set_memory_namespace`              | fn    | 11738-11745 | —                                                        | private | private                         | only its own file                                                     | none        |
| `quarantine_row`                    | fn    | 11747-11758 | —                                                        | private | private                         | only its own file                                                     | none        |
| `quarantined_metadata`              | fn    | 11760-11783 | —                                                        | private | private                         | only its own file                                                     | none        |
| `superseded_metadata`               | fn    | 11785-11811 | —                                                        | private | `pub(in crate::store::ladybug)` | migration/publication.rs:15200                                        | `use`       |
| `migrate_null_namespaces`           | fn    | 11813-12221 | inner `#[cfg(test)]` :11858; inner `#[cfg(test)]` :12213 | private | `pub(in crate::store::ladybug)` | ladybug.rs:4450, migration/legacy_store.rs:15341                      | `use`       |
| `note_namespace_mutation`           | fn    | 12223-12233 | inner `#[cfg(test)]` :12227                              | private | private                         | only its own file                                                     | none        |

#### `migration/namespace_recovery.rs` (17 items, 432 lines)

| Item                                          | Kind   | Lines       | cfg | Now     | After                           | Forcing consumer                       | Root import        |
| --------------------------------------------- | ------ | ----------- | --- | ------- | ------------------------------- | -------------------------------------- | ------------------ |
| `NAMESPACE_RECOVERY_STATE_TABLE`              | const  | 12235-12259 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:301  | `#[cfg(test)] use` |
| `NAMESPACE_RECOVERY_SENTINEL_ID`              | const  | 12260-12261 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:302  | `#[cfg(test)] use` |
| `NAMESPACE_RECOVERY_OWNER_TOKEN`              | const  | 12262-12263 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:7965 | `#[cfg(test)] use` |
| `NAMESPACE_RECOVERY_CHUNK_MAX_BYTES`          | const  | 12268-12273 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:8202 | `#[cfg(test)] use` |
| `NamespaceRecoveryEvidence`                   | struct | 12275-12294 | —   | private | `pub(in crate::store::ladybug)` | migration/namespace.rs:11964           | `use`              |
| `impl NamespaceRecoveryEvidence` (to_payload) | impl   | 12296-12308 | —   | n/a     | see member table                | —                                      | none               |
| `namespace_recovery_chunk_id`                 | fn     | 12334-12338 | —   | private | private                         | only its own file                      | none               |
| `namespace_recovery_chunk_payloads`           | fn     | 12348-12385 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:8169 | `#[cfg(test)] use` |
| `namespace_recovery_evidence`                 | fn     | 12387-12431 | —   | private | `pub(in crate::store::ladybug)` | migration/namespace.rs:11918           | `use`              |
| `read_namespace_recovery_chunk_ids`           | fn     | 12433-12472 | —   | private | private                         | only its own file                      | none               |
| `unreadable_namespace_recovery_chunks`        | fn     | 12474-12478 | —   | private | private                         | only its own file                      | none               |
| `validate_namespace_recovery_state_table`     | fn     | 12480-12572 | —   | private | private                         | only its own file                      | none               |
| `namespace_recovery_state_is_legal`           | fn     | 12574-12578 | —   | private | private                         | only its own file                      | none               |
| `NAMESPACE_LEDGER_INIT_SEQ`                   | static | 12580-12583 | —   | private | private                         | only its own file                      | none               |
| `insert_namespace_recovery_chunks`            | fn     | 12585-12607 | —   | private | private                         | only its own file                      | none               |
| `clear_namespace_recovery_chunks`             | fn     | 12609-12618 | —   | private | private                         | only its own file                      | none               |
| `set_namespace_recovery_state`                | fn     | 12620-12715 | —   | private | `pub(in crate::store::ladybug)` | migration/namespace.rs:11930           | `use`              |

#### `migration/legacy_alias.rs` (18 items, 797 lines)

| Item                                   | Kind   | Lines       | cfg | Now     | After                           | Forcing consumer                                     | Root import        |
| -------------------------------------- | ------ | ----------- | --- | ------- | ------------------------------- | ---------------------------------------------------- | ------------------ |
| `ALIAS_MIGRATION_STATE_TABLE`          | const  | 12717-12725 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:4347, ladybug.rs:18123                    | `use`              |
| `ALIAS_MIGRATION_SENTINEL_ID`          | const  | 12726-12727 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:278                | `#[cfg(test)] use` |
| `ALIAS_MIGRATION_OWNER_TOKEN`          | const  | 12728-12734 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:9228               | `#[cfg(test)] use` |
| `alias_migration_complete`             | fn     | 12736-12760 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:4348, ladybug.rs:18124                    | `use`              |
| `validate_alias_migration_state_table` | fn     | 12762-12831 | —   | private | private                         | only its own file                                    | none               |
| `ALIAS_LEDGER_INIT_SEQ`                | static | 12833-12836 | —   | private | private                         | only its own file                                    | none               |
| `set_alias_migration_state`            | fn     | 12838-12908 | —   | private | private                         | only its own file                                    | none               |
| `read_legacy_alias_pairs`              | fn     | 12923-12937 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:4355                                      | `use`              |
| `migrate_legacy_id_aliases`            | fn     | 12939-13126 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:4455, migration/publication.rs:15077 (+1) | `use`              |
| `StagingMarkerState`                   | enum   | 13171-13177 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:18221                                     | `use`              |
| `staging_marker_state`                 | fn     | 13179-13211 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:18220                                     | `use`              |
| `generation_is_closed`                 | fn     | 13213-13257 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:301, ladybug.rs:4174                      | `use`              |
| `legacy_alias_in_conn`                 | fn     | 13259-13274 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:19438                                     | `use`              |
| `legacy_alias_in_conn_for_upsert`      | fn     | 13276-13290 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:18239                                     | `use`              |
| `legacy_alias_in_conn_inner`           | fn     | 13292-13392 | —   | private | private                         | only its own file                                    | none               |
| `record_prefixed_bare_alias`           | fn     | 13394-13433 | —   | private | private                         | only its own file                                    | none               |
| `exact_prefixed_bare_row`              | fn     | 13435-13569 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:316, ladybug.rs:4223                      | `use`              |
| `retire_legacy_alias`                  | fn     | 13571-13584 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:18272                                     | `use`              |

#### `migration/rebuild.rs` (28 items, 902 lines)

| Item                                    | Kind   | Lines       | cfg | Now     | After                           | Forcing consumer                       | Root import        |
| --------------------------------------- | ------ | ----------- | --- | ------- | ------------------------------- | -------------------------------------- | ------------------ |
| `migration_column_specs`                | fn     | 13128-13145 | —   | private | private                         | only its own file                      | none               |
| `migration_literal`                     | fn     | 13147-13169 | —   | private | private                         | only its own file                      | none               |
| `migration_row_key`                     | fn     | 13586-13598 | —   | private | private                         | only its own file                      | none               |
| `REBUILD_NODE_TABLE`                    | const  | 13600-13602 | —   | private | private                         | only its own file                      | none               |
| `LEGACY_NODE_TABLE`                     | const  | 13603-13603 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:5085 | `#[cfg(test)] use` |
| `REBUILD_STATE_TABLE`                   | const  | 13609-13611 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:2319 | `#[cfg(test)] use` |
| `rebuild_rel_table`                     | fn     | 13613-13615 | —   | private | private                         | only its own file                      | none               |
| `legacy_rel_table`                      | fn     | 13616-13618 | —   | private | private                         | only its own file                      | none               |
| `rebuild_state_table_exists`            | fn     | 13982-13989 | —   | private | private                         | only its own file                      | none               |
| `retire_artifact`                       | fn     | 14007-14024 | —   | private | private                         | only its own file                      | none               |
| `ensure_artifact_names_free`            | fn     | 14026-14044 | —   | private | private                         | only its own file                      | none               |
| `has_pending_rebuild_artifacts`         | fn     | 14086-14099 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:4364, ladybug.rs:17203      | `use`              |
| `ensure_rebuild_state_table`            | fn     | 14101-14108 | —   | private | private                         | only its own file                      | none               |
| `record_rebuild_artifact`               | fn     | 14110-14128 | —   | private | private                         | only its own file                      | none               |
| `recover_interrupted_rebuild`           | fn     | 14130-14138 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:17176                       | `use`              |
| `clear_rebuild_artifacts`               | fn     | 14140-14276 | —   | private | private                         | only its own file                      | none               |
| `derived_legacy_id`                     | fn     | 14278-14295 | —   | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:786  | `#[cfg(test)] use` |
| `migration_node_count`                  | fn     | 14297-14308 | —   | private | private                         | only its own file                      | none               |
| `migration_rel_count`                   | fn     | 14310-14321 | —   | private | private                         | only its own file                      | none               |
| `RenameLog`                             | struct | 14323-14326 | —   | private | private                         | only its own file                      | none               |
| `impl RenameLog` (new, apply, rollback) | impl   | 14328-14346 | —   | n/a     | see member table                | —                                      | none               |
| `RebuildEndpoint`                       | enum   | 14348-14361 | —   | private | private                         | only its own file                      | none               |
| `impl RebuildEndpoint` (pattern)        | impl   | 14363-14382 | —   | n/a     | see member table                | —                                      | none               |
| `RebuildEdges`                          | type   | 14384-14390 | —   | private | private                         | only its own file                      | none               |
| `RelTableConnections`                   | type   | 14392-14394 | —   | private | private                         | only its own file                      | none               |
| `RebuildRelTable`                       | struct | 14396-14404 | —   | private | private                         | only its own file                      | none               |
| `rel_table_connections`                 | fn     | 14406-14434 | —   | private | private                         | only its own file                      | none               |
| `rebuild_memory_table_with_id_key`      | fn     | 14436-14891 | —   | private | `pub(in crate::store::ladybug)` | migration/legacy_store.rs:15332        | `use`              |

#### `migration/publication.rs` (13 items, 436 lines)

| Item                                 | Kind   | Lines       | cfg                                                           | Now     | After                           | Forcing consumer                                                                                                             | Root import        |
| ------------------------------------ | ------ | ----------- | ------------------------------------------------------------- | ------- | ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- | ------------------ |
| `journal_property`                   | fn     | 11299-11308 | —                                                             | private | private                         | only its own file                                                                                                            | none               |
| `journal_literal`                    | fn     | 11310-11316 | —                                                             | private | private                         | only its own file                                                                                                            | none               |
| `PUBLICATION_STATE_TABLE`            | const  | 14893-14896 | —                                                             | private | `pub(in crate::store::ladybug)` | ladybug.rs:20977 (`{PUBLICATION_STATE_TABLE}` inside a `format!` string, production); tests: ladybug/store_migration.rs:2821 | `use`              |
| `publication_marker_id`              | fn     | 14898-14904 | —                                                             | private | `pub(in crate::store::ladybug)` | ladybug.rs:20971                                                                                                             | `use`              |
| `ensure_publication_state`           | fn     | 14906-14913 | —                                                             | private | `pub(in crate::store::ladybug)` | tests: ladybug/store_migration.rs:4892                                                                                       | `#[cfg(test)] use` |
| `mark_publication`                   | fn     | 14915-14929 | —                                                             | private | `pub(in crate::store::ladybug)` | ladybug.rs:20893                                                                                                             | `use`              |
| `clear_publication_marker`           | fn     | 14931-14945 | —                                                             | private | `pub(in crate::store::ladybug)` | ladybug.rs:20937                                                                                                             | `use`              |
| `publication_marker_exists`          | fn     | 14947-14965 | —                                                             | private | `pub(in crate::store::ladybug)` | ladybug.rs:21313                                                                                                             | `use`              |
| `PublicationJournal`                 | struct | 14967-14978 | —                                                             | private | `pub(in crate::store::ladybug)` | ladybug.rs:20886                                                                                                             | `use`              |
| `impl PublicationJournal` (rollback) | impl   | 14980-15035 | —                                                             | n/a     | see member table                | —                                                                                                                            | none               |
| `reconcile_publication`              | fn     | 15037-15050 | —                                                             | private | private                         | only its own file                                                                                                            | none               |
| `reconcile_publication_journaled`    | fn     | 15052-15226 | inner `#[cfg(test)]` :15150; inner `#[cfg(not(test))]` :15153 | private | `pub(in crate::store::ladybug)` | ladybug.rs:20930                                                                                                             | `use`              |
| `recover_interrupted_publications`   | fn     | 15228-15321 | —                                                             | private | `pub(in crate::store::ladybug)` | ladybug.rs:17195                                                                                                             | `use`              |

#### `migration/legacy_store.rs` (1 item, 59 lines)

| Item                   | Kind | Lines       | cfg | Now     | After                           | Forcing consumer | Root import |
| ---------------------- | ---- | ----------- | --- | ------- | ------------------------------- | ---------------- | ----------- |
| `migrate_legacy_store` | fn   | 15323-15381 | —   | private | `pub(in crate::store::ladybug)` | ladybug.rs:17024 | `use`       |

`migrate_legacy_store` gets its own file: in `schema.rs` it would make `schema` and `namespace` import each other.

#### `migration/codec.rs` (7 items, 76 lines)

Pure parsers with no engine or crate dependency, grouped so a fuzz target can compile the file by path (D17). Lands in M3b-2. The file imports only `anyhow` and `serde_json`.

| Item                                          | Kind   | Lines       | cfg | Now     | After            | Forcing consumer             | Root import |
| --------------------------------------------- | ------ | ----------- | --- | ------- | ---------------- | ---------------------------- | ----------- |
| `NAMESPACE_RECOVERY_CHUNK_PREFIX`             | const  | 12264-12267 | —   | private | `pub`            | namespace_recovery.rs        | `use`       |
| `NamespaceRecoveryHeader`                     | struct | 12310-12317 | —   | private | `pub`            | namespace_recovery.rs        | `use`       |
| `impl NamespaceRecoveryHeader` (from_payload) | impl   | 12319-12332 | —   | n/a     | see member table | —                            | none        |
| `namespace_recovery_chunk_index`              | fn     | 12340-12346 | —   | private | `pub`            | namespace_recovery.rs, tests | `use`       |
| `REBUILD_COMMIT_SENTINEL`                     | const  | 13604-13608 | —   | private | `pub`            | rebuild.rs                   | `use`       |
| `is_safe_unquoted_identifier`                 | fn     | 14046-14056 | —   | private | private          | only its own file            | none        |
| `validate_rebuild_ledger_row`                 | fn     | 14058-14084 | —   | private | `pub`            | rebuild.rs                   | `use`       |

### 2.3 Members (fields and methods)

A struct built with a literal outside its file needs every listed field widened. `pub(super)` in `identity.rs`; `pub(in crate::store::ladybug)` in `migration/*`.

| Type                                   | Members to widen                                                                                                                          | Forced by (`ladybug.rs` unless stated)                                                               |
| -------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| `VectorIdentityGate`                   | fields `store_state`, `local_path`, `serving`, `embed_config_dir`, `dimensions`; `check`                                                  | literal :4546; `check` :669, :4623, :18374, :19115                                                   |
| `FirstWriteMarker`                     | `serving`, `embed_config_dir`, `dimensions`, `provenance`, `skip_identity`, `fail_write` (cfg test); `ensure_written_before_first_vector` | literal :4563; :18377, :28648                                                                        |
| `StoreIdentityAdoption`                | `store_state`, `local_path`, `fail_write` (cfg test); `adopt`                                                                             | literal :4634; :4641                                                                                 |
| `FirstWriteFlip`                       | `store_state`, `local_path`, `serving`, `embed_config_dir`, `dimensions`, `skip_identity`; `flip_store_state_to_data`                     | literal :4811; :16976, :18494, :28907                                                                |
| `LockedUnknownStamp`                   | `store_state`, `local_path`, `serving`, `embed_config_dir`, `dimensions`; `attest_and_stamp`                                              | literal :4827; :5062; `ladybug/tests.rs:18979`, `:19018`                                             |
| `LockedUnknownMigration`               | `store_state`, `local_path`, `serving`, `dimensions`; `migrate_data_bearing`                                                              | literal :5108; :5118                                                                                 |
| `AuditInFlight`                        | tuple field                                                                                                                               | `AuditInFlight(&self.audit_running)` in `audit_row_identity_at_init`                                 |
| `RestartToApplyError`                  | `new`                                                                                                                                     | `guard_first_write` :5159-5224; `ladybug/tests.rs:17252`                                             |
| `MemoryCatalogFacts`                   | `physical_width`, `row_count`                                                                                                             | `identity.rs` bodies; `maintain_store_state` :4937                                                   |
| `LegacyPrimaryKeyMigrationError`       | `new` (private today, :11121)                                                                                                             | :4365, :4375                                                                                         |
| `PublicationJournal`                   | `rollback` (`default()` is derived)                                                                                                       | `ladybug.rs:20946`                                                                                   |
| `NamespaceRecoveryEvidence`            | four fields; `to_payload`                                                                                                                 | literal in `migrate_null_namespaces` :11964; literal and call `ladybug/store_migration.rs:8150-8156` |
| `NamespaceRecoveryHeader` (`pub`, D17) | three fields; `from_payload`                                                                                                              | `migration/namespace_recovery.rs` and `ladybug/store_migration.rs:8158-8180`                         |

Private associated functions and struct literals of moved types were rescanned for root callers; `LegacyPrimaryKeyMigrationError::new` was the one missing. The table is still search-derived: the compiler decides.

## 3. Dependencies and PR shape

```text
identity            -> migration::catalog   (inspect_memory_embedding_and_count, store_has_real_vector,
                                             reconcile_empty_locked_unknown_width)
migration::catalog  -> (root only)
migration::schema   -> (root only)
codec               -> (no root item)
namespace_recovery  -> schema, codec
namespace           -> schema, namespace_recovery
legacy_alias        -> schema, namespace
rebuild             -> schema, codec
publication         -> schema, namespace, legacy_alias
legacy_store        -> schema, namespace, legacy_alias, rebuild
```

- The graph is acyclic and **no migration item references an identity item**. Identity references nothing from the M2 modules (`turn`, `limits`, `checkpoint`, `wal_*`) in its free items; neither does migration. The M2 links are all in root impl methods, which stay.
- Root items the moved code keeps reaching through the root: `escape_ladybug_string`, the `RowResult` trait, `split_scoped_id` (identity and migration), `fault_injected!` (migration only, 12 sites), `STAGING_TTL_SECS` (`legacy_alias`), `table_exists_checked`, `catalog_tables`, `QUARANTINE_NAMESPACE`, `has_foreign_mesh_origin`.
- **#880 need not precede #881 technically.** Recommendation: #880 first. It is one PR, matches the issue order, and while the three catalog items are still private root items `identity.rs` can reach them with no widening.
- `migration/` should be **four PRs**. Each file must land whole, because the gate forbids moving items into a module that held items at base.

| PR    | Issue | Files                                               | Item lines moved | Depends on     |
| ----- | ----- | --------------------------------------------------- | ---------------- | -------------- |
| M3a   | #880  | `identity.rs`                                       | 1390             | V2, T-identity |
| M3b-1 | #881  | `migration.rs`, `catalog.rs`, `schema.rs`           | 394              | M3a            |
| M3b-2 | #881  | `namespace.rs`, `namespace_recovery.rs`, `codec.rs` | 1388             | M3b-1          |
| M3b-3 | #881  | `legacy_alias.rs`, `rebuild.rs`                     | 1699             | M3b-2          |
| M3b-4 | #881  | `publication.rs`, `legacy_store.rs`                 | 495              | M3b-3          |

Raw diffs are about twice the moved lines. Every file is under the 2,000-line module budget. The root shrinks by about 5,370 item lines (less the new `use` lines).

Module declarations: `mod identity;` and `mod migration;` carry no attributes and go after `fault_injected!` (ends 11197), beside the M2 `mod` lines (11199-11203), because the macro is textually scoped. Inside `migration.rs` use plain `mod <file>;` plus the re-exports of section 2, each later PR appending new statements in a new group. No `#[cfg(test)] mod` goes into `migration.rs` (section 4). `fault_injection` must be nameable where the macro expands (`#[cfg(test)] use crate::store::ladybug::fault_injection;`, unverified).

Declaration and file rules: emit a bare `mod <name>;` with no visibility, attribute or `///` comment (each is hashed into the child file's items). Put no `//!` comment in a new file (it is an item the gate rejects; use `//`). In `migration.rs` keep every `mod` above the `use` groups and append each slice's imports as a new blank-line-separated group at the end.

## 4. Source-coupled hazards

| Hazard                                                                                                                                                                                                                                                          | M3a                                                                                                                                                                                         | M3b                                                                                                     | Action                                                                                                  |
| --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| `#[track_caller]`, `Location::caller()`                                                                                                                                                                                                                         | none in moved ranges                                                                                                                                                                        | none                                                                                                    | the `write_with_deadline*` family stays in root                                                         |
| `include_str!`, `file!`, `line!`, `module_path!` literal                                                                                                                                                                                                        | none                                                                                                                                                                                        | none                                                                                                    | —                                                                                                       |
| `thread_local!`, `task_local!`                                                                                                                                                                                                                                  | none                                                                                                                                                                                        | none                                                                                                    | —                                                                                                       |
| statics                                                                                                                                                                                                                                                         | none                                                                                                                                                                                        | `NAMESPACE_LEDGER_INIT_SEQ` 12580, `ALIAS_LEDGER_INIT_SEQ` 12836                                        | keep one definition each                                                                                |
| `macro_rules!` order                                                                                                                                                                                                                                            | none                                                                                                                                                                                        | `fault_injected!` at 11649, 11859, 12214, 12228, 12879, 12885, 13112, 13983, 14988, 15003, 15152, 15221 | `mod migration;` after the macro                                                                        |
| implicit `tracing` target                                                                                                                                                                                                                                       | 19 sites (3341-3832) become `…::ladybug::identity`                                                                                                                                          | 7 sites (14342, 14582, 14883, 14887, 15356, 15371, 15537) become `…::migration::<file>`                 | list as accepted change; prefix filters keep working; no test asserting a target was found (unverified) |
| `#[cfg]`                                                                                                                                                                                                                                                        | `fail_write` fields and branches: 3190, 3290, 3305, 3398                                                                                                                                    | 11858, 12213, 12227, 15150/15153 (`cfg(test)`/`cfg(not(test))`)                                         | token hash covers them                                                                                  |
| platform `cfg(unix/windows)`                                                                                                                                                                                                                                    | none                                                                                                                                                                                        | none                                                                                                    | —                                                                                                       |
| spawn guard (`turn_holder_tests.rs:1085-1135`)                                                                                                                                                                                                                  | no `spawn` in the moved ranges                                                                                                                                                              | same                                                                                                    | nested files are scanned as production                                                                  |
| source-guard walkers: `tests.rs:31082`, `tests/raw_distance_contract.rs:3319`, `tests/recall_exact_identifier.rs:3150` (resolve `mod` declarations, reject orphans); `tests/vocabulary/v8_decision_test.rs:84` (recursive reader, deep-nesting fixture at :378) | flat file, low risk                                                                                                                                                                         | first nested production directory                                                                       | all four already recurse into nested directories (read, not run)                                        |
| spawn-guard exemption (`turn_holder_tests.rs:1028-1115` exempts `cfg(test)` children declared in `ladybug.rs` only)                                                                                                                                             | —                                                                                                                                                                                           | a `cfg(test)` child of `migration.rs` would be scanned as production                                    | place no `#[cfg(test)] mod` in `migration.rs`                                                           |
| eval registry                                                                                                                                                                                                                                                   | `store_identity` tests appear in **no** suite                                                                                                                                               | `store-open-migration` lists 21 `store_migration::*` paths; unchanged                                   | M3a runs `store::ladybug::store_identity` once as one process (section 6)                               |
| capability ledger                                                                                                                                                                                                                                               | anchor is the directory `src/store/ladybug` for `ontology_catalog_project` (`docs/capabilities.json:66`), not moved                                                                         | same                                                                                                    | run ledger check anyway                                                                                 |
| crate paths (spec C1)                                                                                                                                                                                                                                           | `restart_to_apply_message` (`server.rs:6494`), `embedding_identity_refusal_message` (`server.rs:6216`, `model_choice.rs:1802`), `EmbeddingIdentityRefusal::between` (`model_choice.rs:599`) | none outside the store (`has_foreign_mesh_origin` stays)                                                | `pub use` / `pub(crate) use`                                                                            |

**Compile traps a macOS developer would miss.** No platform gates move, but: (a) an import used only under `cfg(test)` breaks the non-test build (`staged-production` job); (b) a missing `#[cfg(test)]` root import breaks only the test build; `test (windows-latest, report-only)` and `test (macos-15, report-only)` do not gate, so only `test (ubuntu, shard 1..4)` catches it; (c) the jobs `build (ubuntu-latest)`, `build (windows-latest)`, `build (macos-15)` compiles release, non-test code.

**Open-PR collision.** #938 (head `d8999ade`, base `02f53ca5`) conflicts with `main` in `src/store/ladybug.rs` and `scripts/test_verify_store_split.py`, and edits functions that now live in `limits.rs` and `wal_recovery.rs`. Whichever of #938 and an M3 slice merges second is re-measured. Re-read open PRs at each slice admission.

**Source locations change.** Moved `tracing` events get the new module target, file and line. Lines below a moved block shift, so `Location::caller()` values in busy and long-turn messages and panic locations name different lines. The existing turn-holder test computes its expected location, so this is accepted and listed in each PR.

## 5. Gates and tooling to build before M3a

Each item is tests first: a fixture that fails, then the change.

### V1: CI and gate changes (one PR)

1. **Registry names (D11).** Add a mode to `scripts/remediation-eval.sh` that, for every suite, runs each of the suite's own commands with `--list` and with `--list --ignored` added after `--`. It fails on an expected name that is absent or ignored in the union of the suite's commands, on a command whose runnable set (`--list` minus `--list --ignored`) is empty, and on a suite with no expected names. Run it in `remediation-evals`, which already feeds `test (ubuntu)`. Fixtures in `scripts/test-remediation-eval.sh` cover a mistyped filter, `--exact`, `--skip`, an ignored-only command and a two-target suite; if libtest `--list` rejects a registry flag, stop and add `cargo-nextest` with translated arguments to the job. Added time is unmeasured.
2. **Delete the `store-growth` suite (D16).** Its only expected test, `parser::ingest::tests::store_growth_bounded_over_unchanged_ingests`, has never existed, and its byte-growth threshold is not enforced by the runner.
3. **Missing marker (D14).** An item key includes its module, so a moved item always gets a new key. In `ci` mode, fail when no marker is armed, a base item in `src/store/ladybug.rs` or `src/store/ladybug/**` is gone from its base file, and a different file there that is not `cfg(test)` (by item or module gate) gains an item, absent from that file at base, with the same kind and module-stripped key or the same visibility-stripped tokens. "Armed" means `new_markers`, so editing an old marker does not satisfy it. Red fixtures: an unmarked move to a new file, to an existing file, and with a cosmetic edit to an old marker. Green fixtures: a test-file split, a plain edit, a deletion. `mod` and `use` items are exempt: ordinary edits add and remove them.
4. **Added imports.** In a slice, fail on an added glob `use` or `as` rename: the gate accepts added `use` items, and these can change name resolution without changing any item hash. The one exception is a private `use super::*;` in a module that held no items at base. This exception serves test modules; the layout rule refuses the glob in a production module.
5. **Blocking (D14).** Add `scripts` to the `needs`, environment and result loop of `test (ubuntu)`. Every `scripts (ubuntu)` self-test becomes merge-blocking. The job takes about 2 minutes; `test (ubuntu)` still reports only after the shards.
6. **Module cycles.** A `module_cycle` rule in `verify-store-split.py layout`, over non-`cfg(test)` child modules, direct and through a root re-export, enforced by `--enforce` and by a new `--enforce-cycles`. CI runs `layout --root . --enforce-cycles` in `scripts (ubuntu)` (`--enforce` alone cannot be used: the size budgets still fail). A cycle found in the current tree is reported to the owner, not allowlisted. Only `use` through the root or `use self::child::` is accepted; other routes written in `store/ladybug` are refused. Methods, root wrappers and code outside that directory are not checked.

### V2: move tooling and contracts (one PR)

1. **Move tool.** `scripts/move-store-items.py` exists on the unpushed branch `m3/v-move-tool` and failed review. Fix, with a red test for each: tuple-struct field `.0` cannot be listed and a refused run leaves the tree changed; whole-line slicing moves trailing comments and items that share a line; multi-line visibility rewrite is wrong; a hash change from context alone is certified as a visibility change; writes can escape through symlinks; root `mod` placement and nested `use` order.
2. **Test list.** In `test (ubuntu, shard 1)` run `cargo nextest list --locked -p neurostrata-mcp`, and again with `--run-ignored ignored-only`, and upload both with `actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2`. Each slice diffs its lists against its parent's.
3. **API probe.** Extend `ladybug_api_probe.rs` from the moved paths to every top-level `pub` path `ladybug` had at `45b91cbd` that still exists.
4. **Documents.** Amend the split spec (D2, D13) and its source-guard list; replace the stale `ladybug.rs:NNNN` references in `docs/vision/cognitive-architecture.md` with symbol names.

## 6. Execution plan

No local Rust builds: format, compile, lint and test evidence come from CI. Python checks run locally. Every PR is draft until reviewed, and **none is merged without the owner's instruction**.

| Order | Work                                         | Needs                                       | Exit evidence                                                               |
| ----- | -------------------------------------------- | ------------------------------------------- | --------------------------------------------------------------------------- |
| 1     | V1                                           | nothing                                     | red fixtures recorded; CI green; `test (ubuntu)` fails when `scripts` fails |
| 2     | V2                                           | V1                                          | tool fixtures green; independent review                                     |
| 3     | T-identity (section 7)                       | V1                                          | both M3a faults caught by named tests; properties green                     |
| 4     | M3a (#880)                                   | 2, 3                                        | gate, probe, test lists, suite run, receipt                                 |
| 5     | M3b-1 to M3b-4 (#881), one PR each, in order | M3a, T-migration before the slice it covers | same as M3a                                                                 |

**Task 0, per slice:** export the parent tree, take an inventory with `verify-store-split.py inventory`, re-read the spans and consumers of the slice's tables, and list open PRs that touch `src/store/`.

### Per-slice steps

1. **Red first.** Run the target map, delta and visibility file against the unmoved base: it must fail with missing and unlisted items.
2. Move with the tool on a branch from the parent.
3. Commit `docs/superpowers/plans/<date>-ladybug-m3…-move-map.json` with its `-move-delta.json` and `-move-visibility.json`, and pin all three by SHA-256.
4. Local, no Rust: `test_verify_store_move.py`; `verify-store-move.py` with `--move-map`, `--delta`, `--visibility`; `verify-store-move.py ci --base-ref <parent>`; `verify-store-split.py layout --root . --enforce-cycles`; `git diff --check`.
5. **Gate faults,** chosen by someone other than the author, each must fail the gate: change one SQL literal; remove one `fault_injected!` branch.
6. CI: every job green, and the `scripts (ubuntu)` log shows the verification line, not `no store slice in this change`. The report-only Windows and macOS jobs are read, not gating.
7. **Single-process runs** on the slice head: `store::ladybug::store_identity` and `store::ladybug::tests::row_identity_audit` with `--test-threads=1` (M3a), or the `store-open-migration` suite (M3b). The shards run one process per test, so they cannot show a fault in shared process state.
8. One independent review of the diff, the delta and every added `use`.

**Receipt on the issue:** base and head SHA; the three file hashes; gate output; test-list diff (empty, nothing newly ignored); single-process run; fault results; CI run URL; open-PR list; rollback note.

**Rollback:** revert slices in reverse order. Revert source only and keep the marker files: deleting them fails CI. A re-land uses new filenames. The gate does not check a revert, so show that `git diff <pre-slice> -- src/store` is empty apart from unrelated later changes.

## 7. Testing: faults, properties, mutation, fuzzing

Tools, versions and controls follow `2026-12-23-store-test-strength-design.md` and its plan. None of this goes into a move PR, and no production code changes.

### T-identity and T-migration: required faults, before the move

#880 and #881 require these. Each runs on a throwaway draft PR against the unmoved code (D12). **A surviving fault blocks the slice:** write the missing test in its own PR first. There is no waiver.

| Before | Fault                                                                                  | Note                                                                                                                   |
| ------ | -------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| M3a    | a second `StoreIdentity` marker can be written (alter the `MERGE` statement or its id) | the reader takes the first row only; expect to need a test that counts markers, and a concurrent audit and upsert case |
| M3a    | the `audit_row_identity_at_init` call is removed                                       | `log_row_identity_audit` is not used: no test reads its output                                                         |
| M3b-1  | a `memory_table_ddl` column changes                                                    |                                                                                                                        |
| M3b-3  | a rebuild SQL statement changes, and a `RenameLog::rollback` call is dropped           |                                                                                                                        |
| M3b-4  | the `PublicationJournal::rollback` call is dropped                                     |                                                                                                                        |

### Properties (`proptest`)

`src/store/ladybug/identity_properties.rs`, declared `#[cfg(test)] mod identity_properties;` in the root, using names through `super::` so it compiles before and after M3a. Lands with T-identity. If the test-strength plan's Task 4 has not yet added it, add `proptest = { version = "1.12", default-features = false, features = ["std"] }` to `[dev-dependencies]` (one edge, no new `[[package]]`), and register the tests in `eval/registry.json`.

- `classify_row_identity(id, namespace, user_id)`: if `split_scoped_id(id)` yields a namespace, `ScopedNamespace` when it differs from `namespace`, else nothing; otherwise, if the id splits at the namespace separator, `ForeignQualified` when the prefix differs, else nothing; otherwise `UnqualifiedIngested` when `user_id == "auto-ingestor"`, else nothing.
- `EmbeddingIdentityRefusal::between`: the message survives `anyhow::Error` and names both models, providers and dimensions.

`needs_primary_key_rebuild` is covered by the test-strength plan, Task 7.

### Mutation (`cargo-mutants`), after each slice merges

Baseline and classify each new file (test-strength plan, Tasks 3 and 7), then add tests for the `gap` rows in their own PR. Mutation runs are **not** a move gate: running them before each move on a 29,050-line file is projected at tens of runner-hours, over the 12-hour weekly budget, and the move itself is already proved by conservation. The ratchet and its controls (test-strength Tasks 1 and 2) land before the first baseline.

### Fuzzing (`cargo-fuzz`)

- Now, independent of M3: test-strength Task 6 (`scan_wal_with_cap`, `evaluate_shell_exemption`).
- After M3b-2: targets for `migration/codec.rs` (`NamespaceRecoveryHeader::from_payload`, `namespace_recovery_chunk_index`, `validate_rebuild_ledger_row`). The last one guards names that are interpolated into `DROP TABLE` and `ALTER TABLE`, so its invariant is that an accepted row holds only `[A-Za-z_][A-Za-z0-9_]*` names. The exports of `codec.rs` are therefore `pub` inside the private `mod migration; mod codec;`, so `fuzz/src/lib.rs` includes the file by `#[path]` and its targets can call it; `fuzz/Cargo.toml` adds `anyhow` and `serde_json` (unverified until CI).

## 8. Decisions

The owner's go-ahead on this plan accepts the recommendations. Merging stays a separate instruction.

| #      | Question                                                               | Recommendation                                                                                   |
| ------ | ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| D1     | The identity methods in the core `impl LadybugStore`                   | Stay in the root until M5b moves the block whole                                                 |
| D2     | `migration.rs` + `migration/*.rs` against the spec's "direct children" | Yes; amend the spec                                                                              |
| D3, D4 | Four migration PRs, #880 first                                         | Yes                                                                                              |
| D5     | Namespace rejects, `QUARANTINE_NAMESPACE`, `has_foreign_mesh_origin`   | Stay in the root                                                                                 |
| D6     | Catalog probes                                                         | `migration/catalog.rs`                                                                           |
| D7     | Test-identity evidence                                                 | The test-list artifact                                                                           |
| D8     | Revert deletes markers                                                 | Keep them; re-land under new names                                                               |
| D9     | #938 ordering                                                          | Do not block M3 on it; re-measure whichever merges second                                        |
| D10    | Local `rustfmt`                                                        | No; take CI round trips                                                                          |
| D11    | Registry names                                                         | Check names, do not re-run suites                                                                |
| D12    | Required faults                                                        | Throwaway CI PRs; no waiver                                                                      |
| D13    | `#[cfg(test)] pub use` for three existing `pub` items                  | Accept and record in the spec                                                                    |
| D14    | Move gate not required, marker optional                                | Both changes of V1 items 3 and 5                                                                 |
| D15    | Can #880 close after M3a while its methods stay in the root (D1)?      | **Approved 2026-12-23.** #880's "Done when" now names M5b for those methods, so M3a can close it |
| D16    | `store-growth`                                                         | **Approved 2026-12-23:** delete the suite                                                        |
| D17    | A separate `migration/codec.rs` for fuzzable parsers                   | Yes                                                                                              |

## 9. Risks and what the review changed

Risks: visibility and import tables are search-derived, so expect CI round trips; a move proves conservation of item text, not of name resolution; the fault tests may be missing, which delays M3a; M3 does not reach the root size target.

Changed after the panel:

- Removed merged work from the plan; rebased its facts on `a9ce81be`.
- Dropped pre-move mutation baselines as a gate (cost, ambiguous name selection, and it contradicted the test-strength spec).
- Replaced the added-file marker rule with an item-movement rule; added the import and cycle rules.
- Required faults moved ahead of the move, without waiver.
- Corrected the `classify_row_identity` property, the test-list command and the registry check.
- Added `migration/codec.rs`, which makes M3 parsers fuzzable.
- Not adopted: a hash-bound receipt file checked by the gate (it would pin self-reported text; the gate already verifies the three files), and a production-build leg of the API probe (the crate is binary-only, so an unused production re-export has no consumer).

## 10. M0 and M1 gaps found by the completeness audit

| Gap                                                                                    | Decision                                                            |
| -------------------------------------------------------------------------------------- | ------------------------------------------------------------------- |
| No dependency graph, no module-cycle check (#873, #874)                                | V1 item 6                                                           |
| Compile probe covers 40 of 84 baseline `pub` names (#874)                              | V2 item 3                                                           |
| Stale line references; source-guard list not updated (#875)                            | V2 item 4                                                           |
| No check that production builds exclude test code (#874)                               | Before M5 splits `tests.rs`                                         |
| Per-item manifest fields, traceability matrix (#873)                                   | Waive: visibility is pinned per slice, and move maps record targets |
| Guard mutation outputs never recorded (#875)                                           | Waive for M0; M3 receipts record faults                             |
| No approving review on #899                                                            | Cannot be recreated; noted here                                     |
| M1 eval output only in #930; one logic change in `turn_holder_tests` beside the reflow | Post the output and CI links on #876 and name the change there      |
