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
//! future type instead of coerced.
//!
//! `current_store_caller` is pinned further down, next to its return type.

// M2 re-exports: the store-turn helpers and the recovery copy helper.
use crate::store::ladybug::{
    as_current_caller, copy_regular_file_create_new_0600, current_store_caller, in_background,
    is_store_busy, is_store_busy_pre_dispatch, store_busy_error_for_test, store_busy_message,
    with_store_caller, BusyRetry, StoreBusy, BUSY_READ_ATTEMPTS,
};

// Every other path that was `pub` or `pub(crate)` at the root before M2.
use crate::store::ladybug::{
    recovery_arm, ArmRequest, RecoveryArm, RecoveryArmId, StoreCaller, StoreLimits,
    WriteTimeoutEnvGuard, BUSY_RETRY_WINDOW, DEFAULT_BUFFER_POOL_BYTES, MIN_BUFFER_POOL_BYTES,
    RECOVERY_ARMS,
};

// M3 re-exports: section 2 of the identity/migration plan, `pub` after the move.
use crate::store::ladybug::{
    embedding_identity_refusal_message, needs_primary_key_rebuild, restart_to_apply_message,
    ColumnInfo, EmbeddingIdentityRefusal, LegacyPrimaryKeyMigrationError, MigrationReport,
    RestartToApplyError, RowIdentityAudit, RowIdentityMismatch, RowIdentityMismatchKind,
    StoreIdentityMarker, ROW_IDENTITY_AUDIT_BUDGET, ROW_IDENTITY_AUDIT_LOG_SAMPLE,
    ROW_IDENTITY_AUDIT_PAGE_SIZE, STORE_IDENTITY_ID, STORE_IDENTITY_MARKER_VERSION,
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
