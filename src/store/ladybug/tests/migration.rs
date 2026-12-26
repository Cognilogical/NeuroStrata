//! Store-open migration contract (`#408`, Wave 3 Step 3).
//!
//! These tests pin the legacy-store behaviour at open: a NULL namespace is
//! recovered (or quarantined), a table whose `id` is not the primary key fails
//! loudly instead of half-migrating, a bare-id row is found by identity rather
//! than duplicated, unverified recovery opens skip migration entirely, and a
//! second open changes nothing.

use super::*;

mod alias_delete;
mod alias_publication;
mod bare_prefixed;
mod forged_claims;
mod ledger_collisions;
mod legacy_alias_cache;
mod legacy_alias_ledger;
mod legacy_alias_reads;
mod namespace_recovery;
mod pre_init_writes;
mod primary_key_rebuild;
mod quarantine_leaks;
mod quarantine_mutators;
mod quarantine_rows;
mod rebuild_ledger;
mod rebuild_values;
mod recovery_chunks;
mod recovery_ledger;
mod support;
