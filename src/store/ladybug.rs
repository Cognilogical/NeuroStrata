use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use lbug::{Connection, Database, SystemConfig};
#[cfg(test)]
use oxrdf::GraphNameRef;
use oxrdf::{GraphName, NamedNode};

use crate::parser::ingest::{is_unpinned_own_target, split_scoped_id};
use crate::store::ontology_catalog::{
    check_ontology_source_bounds, managed_batch_row_transition, managed_projection_transition,
    parse_ontology_source, source_bytes, validate_managed_payload, ManagedBatchAccumulator,
    ManagedOntologyGraphId, NamespaceProjectionScope, OntologyMetadata, OntologySchemaRole,
    ONTOLOGY_MEMORY_TYPE,
};
use crate::traits::{
    DomainMatchMode, DomainSearchOutcome, DomainSearchRequest, GraphMatchKind, GraphRead,
    LexicalSearchRequest, MemoriesForFileRequest, MemoryHit, MemoryPayload, OntologyStore,
    RelatedRequest, RelocateOutcome, SearchResult, TaskStore, TaskSummaryRow, VectorStore,
};

mod hygiene;
#[cfg(test)]
use self::hygiene::hygiene_meta;

#[cfg(test)]
tokio::task_local! {
    /// Tests only: a search run in this scope reports when its keyword part is
    /// done, then waits before it takes its first turn for the vector part.
    static SEARCH_PAUSE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    /// Tests only: how long reads and writes in this scope wait for their turn, so that a
    /// slow machine cannot turn a wait the test made into a refusal.
    static TURN_WAIT: std::time::Duration;
}

/// How this process opened the database (`#84`): the open
/// provenance decides whether the engine's width/emptiness view can be
/// trusted for reconciliation and provenance upgrades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenProvenance {
    /// Opened through the normal verified path — the engine's view
    /// of the store is authenticated.
    Verified,
    /// Reopened after a checksum-config mismatch (checksums
    /// disabled): the view is not replay-verified.
    ChecksumConfigMismatch,
    /// Reopened with verification disabled to replay an unverified
    /// WAL: rows that lived only in the WAL are not authenticated.
    UnverifiedWalReplay,
    /// The unreadable WAL was set aside (`.corrupted.<ts>`) and the
    /// database reopened verified: some writes were discarded.
    DiscardedUnreadableWal,
}

impl OpenProvenance {
    /// Whether the open went through the normal verified path. Width
    /// reconciliation and the `LockedUnknown` empty-store upgrade
    /// gate on this: a recovery open's engine view is
    /// unauthenticated.
    pub fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }

    /// Stable machine-readable slug for recovery telemetry (`#194`).
    pub fn recovery_kind_slug(self) -> Option<&'static str> {
        match self {
            Self::Verified => None,
            Self::ChecksumConfigMismatch => Some("checksum_config_mismatch"),
            Self::UnverifiedWalReplay => Some("unverified_wal_replay"),
            Self::DiscardedUnreadableWal => Some("discarded_unreadable_wal"),
        }
    }
}

pub struct LadybugStore {
    local_path: PathBuf,
    /// Resolved byte-admission limit for the store (#414): a growing write
    /// is admitted against the current size plus a conservative estimate of
    /// what it will add; 0 means no limit.
    max_db_bytes: u64,
    dimensions: usize,
    db: Arc<Database>,
    dirty: Arc<Dirty>,
    /// Set by `stop_checkpoints_after_failure`; no checkpoint runs after
    /// it except one standalone probe (#198, #211).
    checkpoints: CheckpointLatch,
    /// LadybugDB allows exactly one write transaction and REFUSES a second
    /// rather than queueing it, so two writers that overlap produce "Cannot
    /// start a new write transaction in the system" for whichever arrives
    /// second. Every search spawns access-count writes, which makes that
    /// collision ordinary rather than exotic (bead neurostrata-3fi.6.6).
    ///
    /// Taking a turn here converts a random failure into a short wait. Writes
    /// are milliseconds now that checkpointing has left the request path, and
    /// the caller's deadline covers the wait as well as the write. The
    /// checkpoint deliberately does NOT take this lock: it waits for
    /// transactions to drain, so holding writers out for its duration would
    /// recreate the stall it was moved out of the request path to avoid.
    write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Monotonic count of writes dispatched on this database, shared by every
    /// handle opened on the same file (it lives beside `write_lock`). The
    /// row-identity audit samples it around its keyset walk: a balanced
    /// insert+delete leaves COUNT(*) unchanged, but it cannot hide a moved
    /// write generation (#579).
    write_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Who holds `write_lock` now, shared like the lock.
    turn_holder: HolderSlot,
    /// Set once the tables exist. init() is called on the way into add, move
    /// and -- because it is cheap to write and expensive to mean -- every
    /// search, and each call issued CREATE NODE TABLE only to be told it
    /// already exists. That is a write transaction per read, colliding with
    /// real writes for nothing.
    schema_ready: std::sync::atomic::AtomicBool,
    /// Compiled ontology index per namespace (domain DAG, aliases, sub-properties).
    /// Swapped on `refresh_ontology`; read lock-free via ArcSwap.
    ontology: Arc<arc_swap::ArcSwap<std::collections::BTreeMap<String, crate::rdf::OntologyIndex>>>,
    /// Per-namespace counterfactual scenario overlays (`neurostrata_scenario`).
    scenarios: Arc<crate::rdf::scenario::ScenarioRegistry>,
    /// Cached active-generation symbol ids for mention detection, per
    /// namespace. A generation counter is per namespace, so two namespaces can
    /// share a generation set; the namespace is part of the key.
    mention_symbol_ids: MentionSymbolIdCache,
    /// Lazily built in-house lexical index, partitioned by namespace.
    lexical: Arc<std::sync::RwLock<crate::fts::LexicalIndex>>,
    /// Namespaces whose lexical partition is loaded. A namespace absent here is
    /// rebuilt from the database on the next query; mutations are no-ops until
    /// then because the database is the source of truth.
    lexical_loaded: Arc<std::sync::RwLock<std::collections::BTreeSet<String>>>,
    /// Bumped whenever the lexical view is invalidated by a pointer flip or
    /// abort. A load that fetched documents before the bump must not install
    /// them after it, or it would resurrect the superseded generation and
    /// mark the namespace loaded.
    lexical_epoch: std::sync::atomic::AtomicU64,
    /// Serialises Tantivy snapshot installation with pointer-change refresh,
    /// so a rebuild that fetched the pre-publish rows cannot replace the
    /// post-publish namespace after the refresh has installed it.
    lexical_refresh_lock: tokio::sync::Mutex<()>,
    /// In-memory ring-buffer & rolling aggregate time-series metrics store.
    pub metrics: Arc<crate::time_series::TimeSeriesStore>,
    /// Optional disk-backed Tantivy full-text index, opened lazily.
    pub tantivy_lexical: Arc<std::sync::RwLock<Option<crate::lexical::TantivyLexicalIndex>>>,
    /// Embedding-space identity registry (Composite Recommendation #11):
    /// the first `EmbeddingDescriptor` recorded per namespace in `init` is
    /// authoritative for the store's lifetime; a later descriptor that fails
    /// `compatible` is rejected so incompatible embedding spaces cannot be
    /// mixed through this store.
    embedding_registry: Arc<
        std::sync::Mutex<std::collections::HashMap<String, crate::traits::EmbeddingDescriptor>>,
    >,
    /// Directory the configured embedding model is resolved from
    /// (`embedders.json`). Production uses `crate::embed::config_dir()`;
    /// tests override it via `with_embed_config_dir`.
    embed_config_dir: PathBuf,
    /// The embedding-space descriptor of the embedder this process
    /// actually built (`Embedder::embedding_descriptor()`), bound at
    /// construction by the paths that build one. The store-state
    /// sidecar's adoption and first-write guard key on this *serving*
    /// descriptor, never on a config re-read: a process
    /// that started before a setup pick landed keeps serving its
    /// original model, and only a process whose serving descriptor also
    /// matches the current configuration may record or adopt store
    /// identity. `None` for processes that build no embedder (backup,
    /// restore-verify, reports): they never create or move the recorded
    /// descriptor. Interior-mutable so the
    /// fallback CLI arms — which construct the store before they build
    /// their embedder — can bind the descriptor after construction via
    /// [`LadybugStore::set_serving_descriptor`].
    serving_descriptor: std::sync::Mutex<Option<crate::traits::EmbeddingDescriptor>>,
    /// Whether the database file already existed when this process opened
    /// it. A sidecar-less store this process created is a fresh install;
    /// a sidecar-less store that predates it is a pre-fix store whose
    /// data state is unknowable from outside (fail-closed).
    db_preexisting: bool,
    /// How this process opened the database — the normal verified open,
    /// or one of the three recovery paths in `with_system_config` (the
    /// checksum-mismatch reopen, the unverified-WAL replay, or the
    /// WAL-discard reopen). A non-verified open's view of the store is
    /// unauthenticated: rows that lived only in the WAL can present as
    /// absent, so an apparently empty table on such an open is not
    /// evidence the store is pristine, and `init` must not run the
    /// LockedUnknown provenance upgrade from it.
    open_provenance: OpenProvenance,
    /// This process's view of the store-state sidecar, loaded on first
    /// use. The sidecar is the setup-time model choice's lock record:
    /// see `crate::model_choice::store_has_data`.
    store_state: Arc<std::sync::Mutex<Option<CachedStoreState>>>,
    /// In-memory `LegacyIdAlias` map (`#408`): a generation-agnostic canonical
    /// identity (`<namespace>::<logical path>`) to the stored row id an older
    /// binary wrote. Loaded lazily before the first `upsert`, so re-ingesting a
    /// qualified id merges onto the legacy row instead of duplicating it.
    legacy_aliases: std::sync::RwLock<HashMap<String, String>>,
    /// Whether `legacy_aliases` has been read from the store this process.
    legacy_aliases_loaded: std::sync::atomic::AtomicBool,
    /// The publication epoch this handle last loaded its alias map at. A
    /// different epoch for this database means another handle repointed
    /// aliases.
    legacy_alias_epoch_loaded: std::sync::atomic::AtomicU64,
    /// Publication epoch shared by every handle of this database. Keyed per
    /// database path, never process-wide: a publication on one store must not
    /// invalidate another store's cached alias map.
    legacy_alias_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Test-only: bump the publication epoch once after the alias read so the
    /// stale-load rejection path can be exercised deterministically.
    #[cfg(test)]
    legacy_alias_load_race: std::sync::atomic::AtomicUsize,
    /// Test-only: number of `load_legacy_aliases` calls that must pretend to
    /// fail transiently. Proves the failed load leaves `legacy_aliases_loaded`
    /// false so the next upsert retries instead of caching an empty map.
    #[cfg(test)]
    legacy_alias_load_failures: std::sync::atomic::AtomicUsize,
    /// Test-only: number of `write_with_deadline_migration` calls observed.
    #[cfg(test)]
    migration_write_deadline_calls: std::sync::atomic::AtomicUsize,
    /// The report of this process's store-open migration (`#408`), retained
    /// after `init` so callers and tests can inspect what the open did.
    migration_report: Arc<std::sync::Mutex<Option<MigrationReport>>>,
    /// Set when the last store-open migration ended in a leg that must be
    /// retried (`#17`): the alias recording pass failed partway, so the
    /// durable alias table cannot be trusted until a later `init` reconciles it.
    migration_recovery_pending: std::sync::atomic::AtomicBool,
    /// The number of `linked_files` census queries this store has run.
    ///
    /// The census used to cost one query per 128 hit ids, so the total work
    /// grew with the pre-limit hit count. It is folded into the candidate
    /// queries now -- every hit comes back with its own fan-out -- and the
    /// metadata fallback reads its fan-out in one query, so this counter is
    /// the metric that shows it: it does not grow with the number of hits a
    /// file has.
    census_reads: Arc<std::sync::atomic::AtomicU64>,
    /// The most recent open-time row-identity audit (#409). `None` until the
    /// first successful `init` runs it.
    last_row_identity_audit: Arc<std::sync::Mutex<Option<RowIdentityAudit>>>,
    /// In-flight guard only; the completed audit is `last_row_identity_audit`.
    /// Cleared on cancellation, so a later init retries (#457 re-review).
    audit_running: Arc<std::sync::atomic::AtomicBool>,
    /// Test-only fault injection for the marker write (#409): set before the
    /// first upsert to prove a failed marker write refuses the vector.
    #[cfg(test)]
    store_identity_write_failure: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    form_scans: Arc<FormScanCounts>,
    /// Test-only: every bounded read that asked for the store turn.
    #[cfg(test)]
    read_attempts: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    test_cleanup_dir: Option<TestCleanupDir>,
}

#[cfg(test)]
mod store_limits_tests;

#[cfg(test)]
mod checkpoint_latch_tests;

thread_local! {
    /// The arm whose opener ran last on this thread (`#228` C2).
    ///
    /// The census probe reads it to prove that every arm has its *own* opener:
    /// two table rows sharing one function would report the first arm's id for
    /// the second arm's probe, which no comment can fake.
    static LAST_RECOVERY_ARM: std::cell::Cell<Option<RecoveryArmId>> =
        const { std::cell::Cell::new(None) };
}

impl Drop for LadybugStore {
    fn drop(&mut self) {
        let dirty = self.dirty.take();
        if dirty && self.checkpoints.is_stopped() {
            // Nothing retries the checkpoint: a retry is what grew
            // ladybug.db on the way into the latch (#198). Say what the
            // operator is left with, since this is a clean close.
            crate::util::stderr_line(format_args!("{}", self.checkpoints.close_warning()));
            return;
        }
        if dirty {
            if let Ok(conn) = Connection::new(&self.db) {
                // Through the latch, so a failure that latches also turns off
                // the engine's own checkpoint on close instead of retrying it.
                if let CheckpointRun::Attempted(Err(e)) =
                    guarded_checkpoint(&conn, &self.checkpoints)
                {
                    tracing::warn!("LadybugStore drop CHECKPOINT failed: {e}");
                }
            }
        }
    }
}
/// Whether row metadata marks the row archived.
fn hygiene_meta_archived(meta_str: &str) -> bool {
    self::hygiene::hygiene_meta_archived_inner(meta_str)
}

/// Exact ID lookup for qualified target resolution.
///
/// Quarantined rows are never ordinary edge targets: a row moved out of
/// tenant scope keeps its id, so an unqualified exact lookup could otherwise
/// bind a new tenant edge onto it (#7).
fn exact_target_exists(conn: &Connection, id: &str) -> Result<bool> {
    let safe_id = escape_ladybug_string(id);
    let query = format!(
        "MATCH (b:Memory) WHERE b.id = '{}' AND {} RETURN b.id LIMIT 1",
        safe_id,
        non_quarantine_predicate("b")
    );
    let mut rows = conn.query(&query)?;
    Ok(rows.next().map(|r| r.row_result()).transpose()?.is_some())
}

/// A staging marker older than this is treated as abandoned: the process died
/// between `begin_generation` and publish/abort. Long enough for a real
/// ingest, short enough that a crash does not make a generation unprunable
/// forever.
pub(crate) const STAGING_TTL_SECS: i64 = 24 * 60 * 60;

/// A namespace's active generations, read once, for deciding which rows a
/// reader may see. Wraps `active_generations_by_source_of` and
/// `is_active_scoped_row` so a reader does not carry their three loose values
/// and a seven-argument call (`list_rows`, `generation_summary`).
pub(crate) struct ActiveGenerations {
    by_source: HashMap<String, i64>,
    active_set: std::collections::HashSet<i64>,
    max_code_gen: Option<i64>,
}

const MAX_NORMATIVE_DISTANCE: f32 = 1.0 - NORMATIVE_RELEVANCE_FLOOR;

/// Test-only fault injection for failure paths that the public surface cannot
/// reach (a second engine error during a rollback, a catalog probe failure).
/// Entirely compiled out of production builds: [`fault_injected`] expands to
/// `false`, so the guarded blocks are dead code.
///
/// Plans are keyed by the store's database allocation, and bound to the
/// blocking thread that runs the engine, so a fault armed by one test never
/// affects a concurrently running test.
#[cfg(test)]
mod fault_injection;

/// Test-only pause between the pre-turn legacy-alias lookup and the writer
/// turn (`#6`).
///
/// The hook is keyed by namespace so arming it for a fixture's unique
/// namespace cannot stall an unrelated test that happens to run in the same
/// binary. An RAII [`Guard`] owns the arming: dropping it (including while a
/// panicking test unwinds) disarms the hook and releases any paused writer, so
/// a failed assertion can never leave a blocked task or an armed hook behind.
#[cfg(test)]
mod alias_race_hook;

/// The key that scopes a test fault plan to one store's database allocation.
#[cfg(test)]
fn store_fault_key(db: &Arc<Database>) -> usize {
    Arc::as_ptr(db) as usize
}

/// Whether the named test fault is armed. Production builds expand this to
/// `false`, so no fault hook has any cost or effect outside `cfg(test)`.
macro_rules! fault_injected {
    ($fault:ident) => {{
        #[cfg(test)]
        {
            fault_injection::armed(fault_injection::Fault::$fault)
        }
        #[cfg(not(test))]
        {
            false
        }
    }};
}

mod action_batch;
pub(crate) mod checkpoint;

/// When this store's next checkpoint will be skipped, the message that skip
/// would give: what stopped checkpoints and what the operator does about it.
/// A caller must then not promise a retry. `None` when a checkpoint can run,
/// and for a store that is not a `LadybugStore`.
pub(crate) fn checkpoint_skip_reason(store: &dyn crate::traits::VectorStore) -> Option<String> {
    crate::traits::VectorStore::as_any(store)
        .downcast_ref::<LadybugStore>()
        .filter(|s| s.checkpoints.next_skips())
        .map(|s| s.checkpoints.skip_message())
}

/// The note a checkpoint warning must carry while a forced commit of this
/// store is known to be outside the WAL (a restart may lose it); empty
/// otherwise, and for a store that is not a `LadybugStore`.
pub(crate) fn checkpoint_unflushed_note(store: &dyn crate::traits::VectorStore) -> &'static str {
    crate::traits::VectorStore::as_any(store)
        .downcast_ref::<LadybugStore>()
        .map_or("", |s| s.checkpoints.unflushed_note())
}
mod edges;
mod export;
mod files;
mod generations;
mod graph_read;
mod identity;
mod identity_marker;
mod intake;
mod known_ids;
mod lexical;
mod lifecycle;
mod limits;
mod meaning_ranks;
mod migration;
mod normative;
mod ontology;
mod records;
mod rows;
mod search;
#[cfg(test)]
mod test_support;
mod turn;
mod vector_store;
mod wal_probe;
mod wal_recovery;

pub(crate) use self::meaning_ranks::annotate_meaning_ranks;

pub fn reserve_normative_and_expansion_slots(
    candidates: Vec<SearchResult>,
    limit: usize,
) -> Vec<SearchResult> {
    self::meaning_ranks::reserve(candidates, limit)
}

#[cfg(test)]
use self::alias_race_hook::pause_if_armed;
#[cfg(test)]
pub(crate) use self::turn::current_store_caller;
#[cfg(test)]
pub(crate) use self::turn::store_busy_error_for_test;
#[cfg(test)]
pub use self::turn::store_busy_message;
#[cfg(test)]
pub(crate) use self::turn::StoreCaller;
#[cfg(test)]
use self::turn::{
    annotate_store_busy, read_holder, TurnHolder, BUSY_WARN_INTERVAL, LONG_TURN_WARN, MAX_TAG_CHARS,
};
pub(crate) use self::turn::{as_current_caller, in_background, with_store_caller};
use self::turn::{bounded, HolderSlot, READ_TURN_BUDGET};
pub use self::turn::{is_store_busy, BusyRetry};
#[cfg(test)]
pub use self::turn::{
    is_store_busy_pre_dispatch, StoreBusy, BUSY_READ_ATTEMPTS, BUSY_RETRY_WINDOW,
};
#[cfg(test)]
use self::turn::{wait_for_turn, warn_if_still_held, HolderMark, StoreTurn};
use self::wal_probe::{try_wal_pair_sizes, wal_pair_sizes, WalSide};

use self::checkpoint::{
    guarded_checkpoint, stop_checkpoints_after_failure, CheckpointLatch, CheckpointRun,
    LATCHED_CLOSE_OPEN_HINT,
};

pub(crate) use self::limits::StoreLimits;
use self::limits::{
    acquire_cap_lock_exclusive, cap_lock_path_for, compute_cap_lock_deadline,
    current_store_bytes_at, edge_provenance_entry, estimate_action_write_bytes,
    estimate_bulk_delete_bytes, estimate_edge_pairs_bytes, estimate_edge_targets_bytes,
    estimate_field_row_bytes, estimate_maintenance_wal_bytes, estimate_memory_write_bytes,
    estimate_upsert_write_bytes, explain_engine_error, measure_store_bytes_at,
    migration_write_budget, resolved_store_limits, store_full_error, verifying_config,
    verifying_config_for, with_store_limits_at, would_exceed_cap, write_queue_wait_budget,
    write_timeout, write_turn_budget, Dirty, MarkDirtyOnDrop, ROW_OVERHEAD_BYTES,
};

#[cfg(test)]
use self::limits::{
    engine_config_for, estimate_stub_row_bytes, parse_write_queue_wait_ms, resolve_store_limits,
    size_cap_backstop, store_limits_from, with_limits_on, EDGE_ROW_OVERHEAD_BYTES,
    ENGINE_MIN_DB_BYTES, MAX_CAP_LOCK_WAIT, MAX_POWER_OF_TWO_U64, MAX_WRITE_BUDGET_SECS,
};
#[cfg(test)]
pub(crate) use self::limits::{
    WriteTimeoutEnvGuard, DEFAULT_BUFFER_POOL_BYTES, MIN_BUFFER_POOL_BYTES,
};

pub(crate) use self::wal_recovery::copy_regular_file_create_new_0600;
#[cfg(test)]
use self::wal_recovery::{
    clean_foreign_action, lenient_failure_action, pair_observation, quarantine_is_foreign,
    quarantine_message, quarantine_wal_side, release_handle, restore_regular_file_no_follow,
    run_recovery_checkpoint_with, strict_wal_verification_from, unverified_replay_checksums_for,
    wal_refusal, CleanForeignAction, LenientFailure, PreservedPair, LEAKED_RECOVERY_HANDLES,
    RECOVERY_HANDLE_FLAG_TEST_LOCK,
};
use self::wal_recovery::{
    observe_wal_side, preflight_wal_headers, preserve_wal_pair, recover_from_wal_failure,
    run_recovery_arm,
};
#[cfg(test)]
pub use self::wal_recovery::{recovery_arm, RecoveryArm, RECOVERY_ARMS};
pub use self::wal_recovery::{ArmRequest, RecoveryArmId};

use self::identity::audit_row_identity_page;
use self::identity::classify_row_identity;
use self::identity::configured_embedding_descriptor_in;
use self::identity::db_alias_key;
use self::identity::db_supplied_path;
pub use self::identity::embedding_identity_refusal_message;
use self::identity::log_row_identity_audit;
use self::identity::memory_row_count;
use self::identity::read_store_identity_marker;
use self::identity::read_store_state_for_path;
pub use self::identity::restart_to_apply_message;
#[cfg(test)]
use self::identity::write_store_identity_marker;
use self::identity::AuditInFlight;
use self::identity::CachedStoreState;
pub use self::identity::EmbeddingIdentityRefusal;
use self::identity::FirstWriteFlip;
use self::identity::FirstWriteMarker;
use self::identity::LockedUnknownMigration;
use self::identity::LockedUnknownStamp;
pub use self::identity::RestartToApplyError;
pub use self::identity::RowIdentityAudit;
pub use self::identity::RowIdentityMismatch;
pub use self::identity::RowIdentityMismatchKind;
use self::identity::StoreIdentityAdoption;
pub use self::identity::StoreIdentityMarker;
use self::identity::VectorIdentityGate;
pub use self::identity::ROW_IDENTITY_AUDIT_BUDGET;
pub use self::identity::ROW_IDENTITY_AUDIT_LOG_SAMPLE;
pub use self::identity::ROW_IDENTITY_AUDIT_PAGE_SIZE;
use self::identity::STORE_IDENTITY_DDL;
#[cfg(test)]
pub use self::identity::STORE_IDENTITY_ID;
#[cfg(test)]
pub use self::identity::STORE_IDENTITY_MARKER_VERSION;

use self::migration::inspect_memory_columns;
use self::migration::inspect_memory_embedding_and_count;
use self::migration::legacy_primary_key_error;
use self::migration::memory_table_ddl;
use self::migration::migration_report_needs_retry;
use self::migration::migration_value_string;
pub use self::migration::needs_primary_key_rebuild;
use self::migration::reconcile_empty_locked_unknown_width;
use self::migration::reconcile_pristine_embedding_width;
use self::migration::store_has_real_vector;
#[cfg(test)]
pub use self::migration::ColumnInfo;
pub use self::migration::LegacyPrimaryKeyMigrationError;
pub use self::migration::MigrationReport;

use self::migration::legacy_alias_exists;
use self::migration::logical_path_in_namespace;
use self::migration::migrate_null_namespaces;
use self::migration::namespace_recovery_chunk_index;
#[cfg(test)]
use self::migration::namespace_recovery_chunk_payloads;
use self::migration::namespace_recovery_evidence;
use self::migration::quarantined_superseded_row_exists;
use self::migration::row_is_foreign_surface;
use self::migration::row_is_protected;
use self::migration::row_is_qualified_identity;
use self::migration::row_logical_path;
use self::migration::set_namespace_recovery_state;
use self::migration::superseded_metadata;
use self::migration::validate_rebuild_ledger_row;
use self::migration::NamespaceRecoveryEvidence;
use self::migration::NamespaceRecoveryHeader;
#[cfg(test)]
use self::migration::NAMESPACE_RECOVERY_CHUNK_MAX_BYTES;
use self::migration::NAMESPACE_RECOVERY_CHUNK_PREFIX;
#[cfg(test)]
use self::migration::NAMESPACE_RECOVERY_OWNER_TOKEN;
#[cfg(test)]
use self::migration::NAMESPACE_RECOVERY_SENTINEL_ID;
#[cfg(test)]
use self::migration::NAMESPACE_RECOVERY_STATE_TABLE;
use self::migration::REBUILD_COMMIT_SENTINEL;

use self::migration::alias_migration_complete;
#[cfg(test)]
use self::migration::derived_legacy_id;
use self::migration::exact_prefixed_bare_row;
use self::migration::generation_is_closed;
use self::migration::has_pending_rebuild_artifacts;
use self::migration::legacy_alias_in_conn;
use self::migration::legacy_alias_in_conn_for_upsert;
#[cfg(test)]
use self::migration::legacy_rel_table;
use self::migration::migrate_legacy_id_aliases;
use self::migration::read_legacy_alias_pairs;
use self::migration::rebuild_memory_table_with_id_key;
use self::migration::recover_interrupted_rebuild;
use self::migration::retire_legacy_alias;
use self::migration::staging_marker_state;
use self::migration::StagingMarkerState;
#[cfg(test)]
use self::migration::ALIAS_MIGRATION_OWNER_TOKEN;
#[cfg(test)]
use self::migration::ALIAS_MIGRATION_SENTINEL_ID;
use self::migration::ALIAS_MIGRATION_STATE_TABLE;
#[cfg(test)]
use self::migration::LEGACY_NODE_TABLE;
#[cfg(test)]
use self::migration::REBUILD_STATE_TABLE;

use self::migration::clear_publication_marker;
#[cfg(test)]
use self::migration::ensure_publication_state;
use self::migration::mark_publication;
use self::migration::migrate_legacy_store;
use self::migration::publication_marker_exists;
use self::migration::publication_marker_id;
use self::migration::reconcile_publication_journaled;
use self::migration::recover_interrupted_publications;
use self::migration::PublicationJournal;
use self::migration::PUBLICATION_STATE_TABLE;

#[cfg(test)]
pub use self::files::bridge_enrichment_counter_for_tests;
#[cfg(test)]
use self::files::census_target_key;
#[cfg(test)]
use self::files::governs_a_file_inside;
#[cfg(test)]
pub use self::files::reset_bridge_enrichment_counter_for_tests;
#[cfg(test)]
pub use self::files::set_bridge_enrichment_test_active;
#[cfg(test)]
use self::files::set_linked_files;
#[cfg(test)]
use self::files::set_linked_files_batched;
#[cfg(test)]
use self::files::CensusTarget;
pub use self::files::MultiFormMemoryRetrieval;
#[cfg(test)]
use self::files::LINKED_FILES_ID_BATCH;
#[cfg(test)]
use self::graph_read::fetch_related_subgraph;
use self::graph_read::is_active_id;
#[cfg(test)]
use self::graph_read::related_links_query;
#[cfg(test)]
use self::graph_read::RELATED_FETCH_LIMIT;
#[cfg(test)]
use self::lexical::hydrate_lexical_hits;
#[cfg(test)]
use self::lexical::lexical_rows;
#[cfg(test)]
use self::lexical::revalidate_lexical_results;
pub(crate) use self::lexical::revalidate_lexical_snapshot_page;
pub(crate) use self::lexical::search_lexical_paged;
#[cfg(test)]
use self::lexical::take_lexical_row;
#[cfg(test)]
use self::lexical::LexicalHydrationOptions;
#[cfg(test)]
use self::lexical::RevalidateRequest;
#[cfg(test)]
use self::lexical::LEXICAL_ROWS_PER_TURN;
#[cfg(test)]
use self::lexical::MAX_LEXICAL_SCAN_ROWS;
#[cfg(test)]
use self::search::dot_product;
#[cfg(test)]
pub use self::search::exact_dot_scores;
#[cfg(test)]
use self::search::finalize_prefilter;
use self::search::is_archived;
use self::search::is_mesh_conflicting;
use self::search::is_registry_row;
#[cfg(test)]
use self::search::prefilter_query;
#[cfg(test)]
use self::search::push_bounded_score;
use self::search::raw_distance_row_passes;
#[cfg(test)]
use self::search::recheck_rows;
use self::search::rows_by_id;
use self::search::search_inner;
#[cfg(test)]
use self::search::search_inner_with_prefilter;
pub use self::search::CallerScope;
pub use self::search::HybridDomainSearchRequest;
use self::search::SearchInnerRequest;
pub use self::search::SearchPage;
pub use self::search::SearchVisibility;
pub use self::search::TantivyLexicalRequest;
#[cfg(test)]
use self::search::PREFILTER_SCAN_CAP;
use self::search::STRUCTURAL_MEMORY_TYPES;

use self::normative::normative_slot_limit;
use self::normative::reserve_normative_slots;
use self::normative::NORMATIVE_MEMORY_TYPES;
use self::rows::bare_id_of;
use self::rows::cypher_float_array;
pub(crate) use self::rows::escape_ladybug_string;
pub(crate) use self::rows::extract_row_updated_at_epoch;
use self::rows::is_valid_relation_name;
use self::rows::known_id_namespace;
use self::rows::known_path_candidate;
use self::rows::norm_path;
use self::rows::parse_metadata_or_warn;
use self::rows::publication_version_of;
use self::rows::reject_embedded_namespace;
use self::rows::reject_quarantine_namespace;
use self::rows::row_flag_true;
pub(crate) use self::rows::RowResult;
pub use self::rows::QUARANTINE_NAMESPACE;

use self::edges::bind_unpinned_own_target;
use self::edges::bump_access_count;
use self::edges::create_missing_edges;
use self::edges::declared_target_candidates;
pub use self::edges::edge_specs;
use self::edges::emit_write_shape_warning;
use self::edges::exact_target_in_namespace_exists;
pub use self::edges::has_exact_edge_targets;
#[cfg(test)]
pub use self::edges::is_legacy_exact_only_vault_row;
use self::edges::is_trusted_vault_import;
use self::edges::metadata_claims_vault_provenance;
#[cfg(test)]
use self::edges::parse_edge_specs;
use self::edges::pick_declared_target;
use self::edges::reconcile_contains_parents_on;
use self::edges::reconcile_declared_edges_on;
use self::edges::strip_vault_provenance;
use self::edges::write_shape_warnings;
use self::edges::EdgeCitations;
use self::edges::EdgeProvenanceSource;
use self::edges::EdgeReplay;
pub use self::edges::EdgeSpec;
use self::edges::ProvenancedEdge;
use self::edges::WriteShapeWarning;
#[cfg(test)]
use self::edges::TOPOLOGY_KEYS;
pub(crate) use self::edges::TRUSTED_VAULT_IMPORT_MARKER;
#[cfg(test)]
pub(crate) use self::edges::VAULT_IMPORTER_AGENT;
#[cfg(test)]
use self::export::append_suffix;
#[cfg(test)]
use self::export::copy_file_bracketed_with;
use self::generations::active_generation_of;
use self::generations::active_generation_of_source;
#[cfg(test)]
use self::generations::active_generation_pointer_of;
use self::generations::active_generation_snapshot_of;
#[cfg(test)]
pub(crate) use self::generations::active_generations_by_source_of;
use self::generations::active_generations_checked;
use self::generations::active_generations_of;
use self::generations::all_active_generations;
pub(crate) use self::generations::checked_generations_by_source_of;
pub(crate) use self::generations::is_active_scoped_row;
#[cfg(test)]
use self::generations::publication_phase_barrier;
pub(crate) use self::generations::row_source_key;
#[cfg(test)]
use self::generations::snapshot_generation_of;
pub use self::generations::GenerationScope;
use self::generations::NORMATIVE_RELEVANCE_FLOOR;
#[cfg(test)]
use self::graph_read::links_by_key;
use self::hygiene::hygiene_partial_error;
use self::hygiene::hygiene_repair_chunk;
use self::hygiene::hygiene_target_resolves;
use self::hygiene::non_quarantine_predicate;
use self::hygiene::plan_hygiene_row;
use self::hygiene::HygieneRow;
use self::hygiene::HygieneTarget;
use self::hygiene::HygieneWrite;
use self::hygiene::PrefetchedView;
use self::hygiene::HYGIENE_EDGE_KEYS;
use self::identity_marker::MentionSymbolIdCache;
pub use self::known_ids::KnownIds;
#[cfg(test)]
pub use self::limits::engine_in_flight;
pub use self::limits::engine_stats;
pub use self::limits::ENGINE_CALLS_FINISHED;
pub use self::limits::ENGINE_CALLS_STARTED;
pub use self::limits::READ_TURNS_BUSY;
#[cfg(test)]
pub(crate) use self::limits::READ_TURNS_BUSY_TEST_LOCK;
pub use self::limits::WRITES_ABANDONED;
pub use self::limits::WRITE_COLLISIONS;
use self::limits::WRITE_COLLISION_RETRIES;
use self::migration::db_alias_state;
use self::ontology::active_index_row;
use self::ontology::add_managed_ontology_graph_on_conn;
#[cfg(test)]
use self::ontology::catalog_column_value;
use self::ontology::catalog_tables;
use self::ontology::drop_managed_ontology_graph_on_conn;
use self::ontology::ensure_no_dependent_managed_imports_on_conn;
use self::ontology::graph_name_in_scope;
use self::ontology::load_ontology_row_into_index;
use self::ontology::ontology_projection_options;
use self::ontology::ontology_projection_role;
use self::ontology::prevalidate_registry_shacl;
#[cfg(test)]
pub(crate) use self::ontology::OntobugCatalogOnConn;
use self::ontology::OntologyLoad;
use self::records::active_registry_row_in_conn;
pub(crate) use self::records::effective_valid_to;
pub(crate) use self::records::has_foreign_mesh_origin;
use self::records::is_retired;
pub(crate) use self::records::is_retired_at;
use self::records::is_write_collision;
use self::records::memory_payload_from_row;
use self::records::memory_payload_in_conn;
#[cfg(test)]
pub(crate) use self::records::parse_valid_to_epoch;
pub(crate) use self::records::parse_valid_to_value;
use self::records::stored_registry_row_in_conn;
use self::records::table_exists_checked;
use self::records::vector_from_value;
#[cfg(test)]
use self::test_support::FormScanClock;
#[cfg(test)]
use self::test_support::FormScanCounts;
#[cfg(test)]
use self::test_support::TestCleanupDir;
use self::turn::finish_write_tx;
use self::turn::rollback_or_report;
use self::turn::rollback_or_report_action;
use self::turn::strip_iri_token;
use self::vector_store::legacy_row_still_present;
use self::vector_store::materialize_stub_file_node;
use self::vector_store::retire_replaced_stubs;
use self::vector_store::zero_vector_str;

/// Test-only instrumentation at the real managed-projection helper: how many
/// graphs a namespace projected, and in what order. Keyed by the projection
/// scope's namespace key so concurrently running tests never share a counter.
/// Production builds compile this out entirely.
#[cfg(test)]
pub(crate) mod managed_projection_probe;

#[cfg(test)]
thread_local! {
    static LEXICAL_PUBLISH_AFTER_HYDRATION: std::cell::RefCell<
        std::collections::VecDeque<(String, u64)>,
    > = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

#[cfg(test)]
std::thread_local! {
    static BRIDGE_ENRICHMENT_TEST_ACTIVE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// When a row stops being live, as every retirement reader sees it at `now`
/// (this module's check, the task gate, and the lexical document and WASM
/// export built from it at write time).
///
/// A row that names its replacement in `superseded_by`, or carries an
/// explicit retirement marker, is retired no later than `now`, whatever its
/// `valid_to` says: supersede writes both fields, but a hand-edited or
/// imported row may carry only the pointer (retired at an unknown time,
/// read as 0) or a later expiry. A real supersede time already in the past
/// is kept.
#[cfg(test)]
mod valid_to_tests;

/// Resolves a declared edge target while a memory is being written, in one read.
///
/// The exact id stays unscoped, as edges always have been; everything inferred
/// from it is confined to the memory's own namespace in the *active* generation,
/// so a bare `src/lib.rs` lands on this project's published tree and never on
/// another project's file or a superseded generation.
fn resolve_target_on_write(
    conn: &Connection,
    namespace: &str,
    declared: &str,
) -> crate::traits::TargetResolution {
    // `#7`: the recovery namespace is not writable tenant scope, so nothing a
    // write declares may resolve into it.
    if namespace == QUARANTINE_NAMESPACE {
        return crate::traits::TargetResolution::Missing;
    }
    let active_gen = active_generation_of(conn, namespace);
    let candidates = declared_target_candidates(namespace, active_gen, declared)
        .iter()
        .map(|c| format!("'{}'", escape_ladybug_string(c)))
        .collect::<Vec<_>>()
        .join(", ");
    // Parentheses around the `OR` keep the non-quarantine predicate applied to
    // *both* branches: an exact global id and an inferred same-namespace id.
    let query = format!(
        "MATCH (b:Memory) WHERE (b.id = '{}' OR (b.namespace = '{}' AND b.id IN [{}])) AND {} RETURN DISTINCT b.id",
        escape_ladybug_string(declared),
        escape_ladybug_string(namespace),
        candidates,
        non_quarantine_predicate("b")
    );
    let rows = match conn.query(&query) {
        Ok(rows) => rows,
        Err(e) => return crate::traits::TargetResolution::Failed(e.to_string()),
    };
    let mut found = Vec::new();
    for row in rows {
        let row = match row.row_result() {
            Ok(row) => row,
            // Disposition: mirror this query's failure handling (resolution fails).
            Err(e) => return crate::traits::TargetResolution::Failed(e.to_string()),
        };
        found.push(format!("{}", row[0]));
    }
    pick_declared_target(namespace, active_gen, declared, &found)
}

/// The most ids one keyed lookup names.
const TARGET_LOOKUP_BATCH: usize = 500;

/// A row as far as the shape check judges a link to it.
struct LinkedNode {
    namespace: Option<String>,
    memory_type: String,
}

/// A row's namespace. `None` for a row with no namespace: it matches no
/// namespace, not even the empty one, as `b.namespace = ''` would not.
fn namespace_cell(value: &lbug::Value) -> Option<String> {
    match value {
        lbug::Value::String(namespace) => Some(namespace.clone()),
        _ => None,
    }
}

/// The query that reads `returns` for each of `ids` that exists outside
/// quarantine. UNWIND names the ids, and each is matched on `b.id`, the
/// primary key.
fn keyed_lookup_query(ids: &[&str], returns: &str) -> String {
    let quoted: Vec<String> = ids
        .iter()
        .map(|id| format!("'{}'", escape_ladybug_string(id)))
        .collect();
    format!(
        "UNWIND [{}] AS wanted MATCH (b:Memory) WHERE b.id = wanted AND {} RETURN b.id, {returns}",
        quoted.join(", "),
        non_quarantine_predicate("b")
    )
}

fn keyed_lookup(conn: &Connection, ids: &[&str], returns: &str) -> Result<Vec<Vec<lbug::Value>>> {
    let mut rows = Vec::new();
    for row in conn.query(&keyed_lookup_query(ids, returns))? {
        rows.push(row.row_result()?);
    }
    Ok(rows)
}

/// Which of `ids` exist, with their namespace. A link check reads no other
/// column.
fn existing_ids_batch(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, Option<String>>> {
    Ok(keyed_lookup(conn, ids, "b.namespace")?
        .into_iter()
        .map(|row| (format!("{}", row[0]), namespace_cell(&row[1])))
        .collect())
}

/// Which of `ids` exist, with their namespace and memory type.
fn linked_nodes_batch(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, LinkedNode>> {
    Ok(keyed_lookup(conn, ids, "b.namespace, b.memory_type")?
        .into_iter()
        .map(|row| {
            let node = LinkedNode {
                namespace: namespace_cell(&row[1]),
                memory_type: format!("{}", row[2]),
            };
            (format!("{}", row[0]), node)
        })
        .collect())
}

/// Reads `ids` in batches of `TARGET_LOOKUP_BATCH`. A failed batch of more
/// than one id is read again one id at a time; a failed read of one id is
/// final. Returns the rows found, and the error for each id not read. With
/// `keep_going` false it stops at the first id not read.
fn read_in_batches<T>(
    conn: &Connection,
    ids: &[&str],
    read_batch: &impl Fn(&Connection, &[&str]) -> Result<HashMap<String, T>>,
    keep_going: bool,
) -> (HashMap<String, T>, HashMap<String, anyhow::Error>) {
    let mut found = HashMap::new();
    let mut unread = HashMap::new();
    for batch in ids.chunks(TARGET_LOOKUP_BATCH) {
        let error = match read_batch(conn, batch) {
            Ok(rows) => {
                found.extend(rows);
                continue;
            }
            Err(error) => error,
        };
        if batch.len() == 1 {
            unread.insert(batch[0].to_string(), error);
        } else {
            for id in batch {
                match read_batch(conn, std::slice::from_ref(id)) {
                    Ok(rows) => found.extend(rows),
                    Err(error) => {
                        unread.insert(id.to_string(), error);
                        if !keep_going {
                            break;
                        }
                    }
                }
            }
        }
        if !keep_going && !unread.is_empty() {
            break;
        }
    }
    (found, unread)
}

/// The namespace and memory type of each of `ids` that exists outside
/// quarantine. An id that cannot be read is an error, so reading stops there.
fn linked_nodes(conn: &Connection, ids: &BTreeSet<String>) -> Result<HashMap<String, LinkedNode>> {
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (nodes, unread) = read_in_batches(conn, &ids, &linked_nodes_batch, false);
    match unread.into_iter().next() {
        Some((id, error)) => Err(error.context(format!("could not read link target {id}"))),
        None => Ok(nodes),
    }
}

/// What each declared target of a namespace resolves to, for a check that reads
/// every declaration at once. The rules are those of the single lookups: a
/// qualified target counts as written, else as its path in this namespace; any
/// other follows `resolve_target_on_write`. Those scan the table once per
/// target; this looks every id up by key, the qualified targets first, so only
/// the ones not found have their paths expanded. The paths are expanded and
/// read about one batch at a time, so only that many candidates are held.
///
/// A target fails when one of its ids cannot be read, or when it needs the
/// active generation and that cannot be read. Without the generation, a target
/// that exists as written still resolves. A single lookup would have read
/// generation 0 instead and could report a wrong answer.
fn resolve_declared_targets<'a>(
    conn: &Connection,
    namespace: &str,
    targets: impl Iterator<Item = &'a str>,
) -> HashMap<&'a str, crate::traits::TargetResolution> {
    let active_gen = active_generations_checked(conn, namespace)
        .map(|gens| gens.into_iter().max().unwrap_or(0))
        .map_err(|e| e.to_string());
    resolve_declared_targets_with(conn, namespace, active_gen, targets, existing_ids_batch)
}

/// `resolve_declared_targets` with the active generation and the batch read
/// as seams, so a test can make either fail.
fn resolve_declared_targets_with<'a>(
    conn: &Connection,
    namespace: &str,
    active_gen: std::result::Result<u64, String>,
    targets: impl Iterator<Item = &'a str>,
    read_batch: impl Fn(&Connection, &[&str]) -> Result<HashMap<String, Option<String>>>,
) -> HashMap<&'a str, crate::traits::TargetResolution> {
    use crate::traits::TargetResolution;
    let separator = crate::parser::ingest::NAMESPACE_SEPARATOR;
    let own_prefix = format!("{namespace}{separator}");
    let targets: BTreeSet<&str> = targets.collect();
    let mut out = HashMap::new();

    // Qualified targets, looked up as written. Their answers, found or not,
    // serve the paths below too.
    let qualified: HashSet<&str> = targets
        .iter()
        .copied()
        .filter(|target| target.contains(separator))
        .collect();
    let (mut found, mut unread) = read_in_batches(
        conn,
        &qualified.iter().copied().collect::<Vec<_>>(),
        &read_batch,
        true,
    );
    // The rest, with the path each resolves as.
    let mut inferred: Vec<(&str, &str)> = Vec::new();
    for target in targets {
        if !target.contains(separator) {
            inferred.push((target, target));
        } else if let Some(error) = unread.get(target) {
            out.insert(target, TargetResolution::Failed(error.to_string()));
        } else if found.contains_key(target) {
            out.insert(target, TargetResolution::Resolved(target.to_string()));
        } else if let Some(path) = target.strip_prefix(&own_prefix) {
            inferred.push((target, path));
        } else {
            out.insert(target, TargetResolution::Missing);
        }
    }
    if let (Err(error), false) = (&active_gen, inferred.is_empty()) {
        tracing::warn!("link check could not read the active generation of {namespace}: {error}");
    }

    let mut chunk: Vec<(&str, &str, Vec<String>)> = Vec::new();
    let mut chunk_ids = 0;
    let mut inferred = inferred.into_iter().peekable();
    while let Some((target, path)) = inferred.next() {
        let candidates = match active_gen {
            Ok(active_gen) => declared_target_candidates(namespace, active_gen, path),
            Err(_) => Vec::new(),
        };
        chunk_ids += 1 + candidates.len();
        chunk.push((target, path, candidates));
        if chunk_ids < TARGET_LOOKUP_BATCH && inferred.peek().is_some() {
            continue;
        }
        let wanted: BTreeSet<&str> = chunk
            .iter()
            .flat_map(|(_, path, candidates)| {
                std::iter::once(*path).chain(candidates.iter().map(String::as_str))
            })
            .filter(|id| !qualified.contains(id))
            .collect();
        let (more_found, more_unread) = read_in_batches(
            conn,
            &wanted.into_iter().collect::<Vec<_>>(),
            &read_batch,
            true,
        );
        found.extend(more_found);
        unread.extend(more_unread);
        for (target, path, candidates) in chunk.drain(..) {
            let resolution =
                resolve_inferred(namespace, &active_gen, path, candidates, &found, &unread);
            out.insert(target, resolution);
        }
        chunk_ids = 0;
    }
    if !unread.is_empty() {
        tracing::warn!(
            "link check of {namespace} could not read {} link target ids",
            unread.len()
        );
    }
    out
}

/// What one unqualified path resolves to, from the ids already read.
fn resolve_inferred(
    namespace: &str,
    active_gen: &std::result::Result<u64, String>,
    path: &str,
    candidates: Vec<String>,
    found: &HashMap<String, Option<String>>,
    unread: &HashMap<String, anyhow::Error>,
) -> crate::traits::TargetResolution {
    use crate::traits::TargetResolution;
    let mut asked = std::iter::once(path).chain(candidates.iter().map(String::as_str));
    if let Some(error) = asked.find_map(|id| unread.get(id)) {
        return TargetResolution::Failed(error.to_string());
    }
    let active_gen = match active_gen {
        Ok(active_gen) => *active_gen,
        // Without the generation, only the id as written settles it.
        Err(_) if found.contains_key(path) => return TargetResolution::Resolved(path.to_string()),
        Err(error) => return TargetResolution::Failed(error.clone()),
    };
    // The exact id counts in any namespace, an inferred one only in this one.
    let mut found_ids: Vec<String> = candidates
        .into_iter()
        .filter(|id| {
            found
                .get(id.as_str())
                .is_some_and(|node_namespace| node_namespace.as_deref() == Some(namespace))
        })
        .collect();
    if found.contains_key(path) {
        found_ids.push(path.to_string());
    }
    found_ids.sort();
    found_ids.dedup();
    pick_declared_target(namespace, active_gen, path, &found_ids)
}

/// Whether a short id names exactly one of `known_ids`: it must be at least 7
/// bytes long, and exactly one id may start with it. The ids that start with
/// it sort together right after it, so two looks are enough.
fn short_id_names_one(known_ids: &BTreeSet<String>, short_id: &str) -> bool {
    short_id.len() >= 7
        && known_ids
            .range(short_id.to_string()..)
            .take(2)
            .filter(|id| id.starts_with(short_id))
            .count()
            == 1
}

#[cfg(test)]
mod tests;

/// The store turn holder slot: who a busy error and a long-turn warning name.
#[cfg(test)]
mod turn_holder_tests;

/// `#207` integration tests: one zero-record accounting across every recovery
/// arm. They live in their own module, not in [`tests`], because the
/// `lexical-generation` eval suite runs `store::ladybug::tests` with an
/// `ignored: 0` threshold; keeping them here lets the `wal-zero-record` suite
/// run them as their own filter. All of them are live since Phase B wired the
/// classifier into `with_system_config`.
#[cfg(test)]
mod wal_zero_record;

/// `#228` C1: the frozen-WAL semantic early failure must be *detected*.
///
/// A frozen WAL whose first record cannot be deserialized is deleted by the
/// engine even though the open succeeds (`wal_replayer.cpp:674-679`: "Nothing
/// was committed, so the frozen WAL holds nothing to keep"). The committed
/// records are gone and nothing was applied, so the verdict must be
/// `CommittedLost` — never `Replayed` — and the open must refuse with the
/// bytes preserved. Sibling of `mod tests` for the same eval-filter reason
/// as `wal_zero_record`.
#[cfg(test)]
mod wal_semantic_loss;

/// `#207` B8/P4: mandatory pair preservation for a refusing arm. Sibling of
/// `mod tests` for the same eval-filter reason as `wal_zero_record`.
#[cfg(test)]
mod wal_preservation;

#[cfg(test)]
mod identity_properties;

#[cfg(test)]
mod store_identity;
