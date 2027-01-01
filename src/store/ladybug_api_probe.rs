//! Compile-only probe of the `crate::store::ladybug` surface.
//!
//! Every path below is named from outside the `ladybug` module, so module
//! privacy applies: this file compiles only while each name is still reachable
//! at `crate::store::ladybug::*`, and a `#[cfg(test)]` re-export is named as
//! the test build sees it.
//!
//! Two surfaces are pinned:
//!
//! * the paths M2 moved into `ladybug/` leaves and kept re-exported from the
//!   root — each was reachable from outside the module before the move
//!   (compared against `04aa4ccd`), so narrowing one is a compile error here;
//! * the paths M3 will re-export as `pub` from `identity.rs` and `migration/`.
//!
//! Nothing here runs. The references live in anonymous `const` items, which
//! are never reported as unused, and each function is pinned by
//! function-pointer coercion, so a changed parameter list, return type or
//! `async`-ness fails to compile. `async fn` and `impl Future` returns have no
//! writeable function-pointer type, so those paths are named with a concrete
//! future type instead of coerced. `revalidate_lexical_snapshot_page` and
//! `search_lexical_paged` are pinned for existence only.
//!
//! `current_store_caller` is pinned further down, next to its return type.

// M2 re-exports: the store-turn helpers and the recovery copy helper.
use crate::store::ladybug::{
    BUSY_READ_ATTEMPTS, BusyRetry, StoreBusy, as_current_caller, copy_regular_file_create_new_0600,
    current_store_caller, in_background, is_store_busy, is_store_busy_pre_dispatch,
    store_busy_error_for_test, store_busy_message, with_store_caller,
};

// Every other path that was `pub` or `pub(crate)` at the root before M2.
use crate::store::ladybug::{
    ArmRequest, BUSY_RETRY_WINDOW, DEFAULT_BUFFER_POOL_BYTES, MIN_BUFFER_POOL_BYTES, RECOVERY_ARMS,
    RecoveryArm, RecoveryArmId, StoreCaller, StoreLimits, WriteTimeoutEnvGuard, recovery_arm,
};

// The rest of the root paths that were `pub` or `pub(crate)` at 45b91cbd and
// still resolve at the root today.
use crate::store::ladybug::{
    ActiveGenerations, CallerScope, ENGINE_CALLS_FINISHED, ENGINE_CALLS_STARTED, EdgeSpec,
    HybridDomainSearchRequest, KnownIds, LadybugStore, MultiFormMemoryRetrieval,
    OntobugCatalogOnConn, OpenProvenance, QUARANTINE_NAMESPACE, READ_TURNS_BUSY,
    READ_TURNS_BUSY_TEST_LOCK, STAGING_TTL_SECS, SearchPage, SearchVisibility,
    TantivyLexicalRequest, VAULT_IMPORTER_AGENT, WRITE_COLLISIONS, WRITES_ABANDONED,
    active_generations_by_source_of, bridge_enrichment_counter_for_tests, edge_specs,
    effective_valid_to, engine_in_flight, engine_stats, escape_ladybug_string, exact_dot_scores,
    extract_row_updated_at_epoch, has_exact_edge_targets, has_foreign_mesh_origin,
    is_active_scoped_row, is_retired_at, managed_projection_probe, parse_valid_to_epoch,
    parse_valid_to_value, reserve_normative_and_expansion_slots,
    reset_bridge_enrichment_counter_for_tests, revalidate_lexical_snapshot_page, row_source_key,
    search_lexical_paged, set_bridge_enrichment_test_active,
};

// M3 re-exports: section 2 of the identity/migration plan, `pub` after the move.
use crate::store::ladybug::{
    ColumnInfo, EmbeddingIdentityRefusal, LegacyPrimaryKeyMigrationError, MigrationReport,
    ROW_IDENTITY_AUDIT_BUDGET, ROW_IDENTITY_AUDIT_LOG_SAMPLE, ROW_IDENTITY_AUDIT_PAGE_SIZE,
    RestartToApplyError, RowIdentityAudit, RowIdentityMismatch, RowIdentityMismatchKind,
    STORE_IDENTITY_ID, STORE_IDENTITY_MARKER_VERSION, StoreIdentityMarker,
    embedding_identity_refusal_message, needs_primary_key_rebuild, restart_to_apply_message,
};

/// The M2 surface: the busy-turn helpers, their caller scope and the
/// recovery-only copy helper.
const _: () = {
    // A parameter or return change fails the coercion.
    let _: fn(&anyhow::Error) -> bool = is_store_busy;
    let _: fn(&anyhow::Error) -> bool = is_store_busy_pre_dispatch;
    let _: fn(&anyhow::Error) -> Option<String> = store_busy_message;
    let _: fn(&str, std::time::Duration, bool) -> anyhow::Error = store_busy_error_for_test;
    let _: fn(&std::path::Path, &std::path::Path) -> std::io::Result<u64> =
        copy_regular_file_create_new_0600;

    // No function-pointer type exists for an `async fn` or an `impl Future`
    // return, so the path is named with a concrete future type.
    let _ = with_store_caller::<std::future::Ready<()>>;
    let _ = as_current_caller::<std::future::Ready<()>>;
    let _ = in_background::<std::future::Ready<()>>;

    let _ = std::mem::size_of::<StoreBusy>();
    let _ = std::mem::size_of::<BusyRetry>();
    let _ = BUSY_READ_ATTEMPTS;
};

/// The moved types and constants that no code outside the store names today.
/// Their root paths stay part of the module's surface.
const _: () = {
    let _: fn(RecoveryArmId) -> &'static RecoveryArm = recovery_arm;
    let _: fn() -> Option<StoreCaller> = current_store_caller;
    let _: std::time::Duration = BUSY_RETRY_WINDOW;
    let _: u64 = DEFAULT_BUFFER_POOL_BYTES;
    let _: u64 = MIN_BUFFER_POOL_BYTES;
    let _ = std::mem::size_of::<ArmRequest<'static>>();
    let _ = std::mem::size_of::<StoreLimits>();
    let _ = std::mem::size_of::<WriteTimeoutEnvGuard>();
    let _ = RECOVERY_ARMS.len();
};

/// The M3 surface: the identity and migration items that become `pub`
/// re-exports, plus the two message functions and the refusal constructor
/// whose signatures callers outside the store depend on.
const _: () = {
    let _: fn(&anyhow::Error) -> Option<String> = restart_to_apply_message;
    let _: fn(&anyhow::Error) -> Option<String> = embedding_identity_refusal_message;
    let _: fn(
        &crate::traits::EmbeddingDescriptor,
        &crate::traits::EmbeddingDescriptor,
    ) -> EmbeddingIdentityRefusal = EmbeddingIdentityRefusal::between;
    let _: fn(&[ColumnInfo]) -> bool = needs_primary_key_rebuild;

    let _ = std::mem::size_of::<RestartToApplyError>();
    let _ = std::mem::size_of::<EmbeddingIdentityRefusal>();
    let _ = std::mem::size_of::<StoreIdentityMarker>();
    let _ = std::mem::size_of::<RowIdentityMismatchKind>();
    let _ = std::mem::size_of::<RowIdentityMismatch>();
    let _ = std::mem::size_of::<RowIdentityAudit>();
    let _ = std::mem::size_of::<ColumnInfo>();
    let _ = std::mem::size_of::<LegacyPrimaryKeyMigrationError>();
    let _ = std::mem::size_of::<MigrationReport>();

    let _ = STORE_IDENTITY_ID;
    let _ = STORE_IDENTITY_MARKER_VERSION;
    let _ = ROW_IDENTITY_AUDIT_BUDGET;
    let _ = ROW_IDENTITY_AUDIT_PAGE_SIZE;
    let _ = ROW_IDENTITY_AUDIT_LOG_SAMPLE;
};

/// The remaining root paths from 45b91cbd that still exist.
// The spelled-out signatures are the point of this probe: an alias would
// hide what it asserts.
#[allow(clippy::type_complexity)]
const _: () = {
    let _: fn(&serde_json::Value) -> Option<i64> = extract_row_updated_at_epoch;
    let _: fn(&[f32], &[(String, Vec<f32>)]) -> Vec<(String, f32)> = exact_dot_scores;
    let _: fn(
        &lbug::Connection,
        &str,
    ) -> (
        std::collections::HashMap<String, i64>,
        std::collections::HashSet<i64>,
        Option<i64>,
    ) = active_generations_by_source_of;
    let _: fn(
        &str,
        &str,
        &str,
        &serde_json::Value,
        &std::collections::HashMap<String, i64>,
        &std::collections::HashSet<i64>,
        Option<i64>,
    ) -> Option<String> = is_active_scoped_row;
    let _: for<'a> fn(&'a serde_json::Value) -> Option<&'a str> = row_source_key;
    let _: fn(Vec<crate::traits::SearchResult>, usize) -> Vec<crate::traits::SearchResult> =
        reserve_normative_and_expansion_slots;
    let _: fn(&serde_json::Value) -> Vec<EdgeSpec> = edge_specs;
    let _: fn(&serde_json::Value) -> bool = has_exact_edge_targets;
    let _: fn(&str) -> String = escape_ladybug_string;
    let _: fn(&serde_json::Value) -> bool = has_foreign_mesh_origin;
    let _: fn(&str, &str) = managed_projection_probe::record;
    let _ = revalidate_lexical_snapshot_page;
    let _ = search_lexical_paged;
    let _: fn(bool) = set_bridge_enrichment_test_active;
    let _: fn() = reset_bridge_enrichment_counter_for_tests;
    let _: fn() -> usize = bridge_enrichment_counter_for_tests;
    let _: fn() -> u64 = engine_in_flight;
    let _: fn() -> String = engine_stats;
    let _: fn(&serde_json::Value, i64) -> bool = is_retired_at;
    let _: fn(&serde_json::Value) -> Option<i64> = parse_valid_to_value;
    let _: fn(&serde_json::Value) -> Option<i64> = parse_valid_to_epoch;
    let _: fn(&serde_json::Value, i64) -> Option<i64> = effective_valid_to;

    let _: i64 = STAGING_TTL_SECS;
    let _: &str = VAULT_IMPORTER_AGENT;
    let _: &str = QUARANTINE_NAMESPACE;
    let _: &'static std::sync::atomic::AtomicU64 = &ENGINE_CALLS_STARTED;
    let _: &'static std::sync::atomic::AtomicU64 = &ENGINE_CALLS_FINISHED;
    let _: &'static std::sync::atomic::AtomicU64 = &WRITES_ABANDONED;
    let _: &'static std::sync::atomic::AtomicU64 = &WRITE_COLLISIONS;
    let _: &'static std::sync::atomic::AtomicU64 = &READ_TURNS_BUSY;
    let _: &'static tokio::sync::Mutex<()> = &READ_TURNS_BUSY_TEST_LOCK;

    let _ = std::mem::size_of::<SearchVisibility>();
    let _ = std::mem::size_of::<CallerScope<'static>>();
    let _ = std::mem::size_of::<SearchPage>();
    let _ = std::mem::size_of::<OpenProvenance>();
    let _ = std::mem::size_of::<TantivyLexicalRequest<'static>>();
    let _ = std::mem::size_of::<HybridDomainSearchRequest<'static>>();
    let _ = std::mem::size_of::<LadybugStore>();
    let _ = std::mem::size_of::<ActiveGenerations>();
    let _ = std::mem::size_of::<KnownIds<'static>>();
    let _ = std::mem::size_of::<EdgeSpec>();
    let _ = std::mem::size_of::<MultiFormMemoryRetrieval>();
    let _ = std::mem::size_of::<OntobugCatalogOnConn>();
};
