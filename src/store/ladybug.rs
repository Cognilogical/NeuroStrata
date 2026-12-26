use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use lbug::{Connection, Database, SystemConfig};
use oxrdf::{GraphName, GraphNameRef, NamedNode};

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

/// Seam over lbug's `QueryResult` item type: 0.22.3 yields `Vec<Value>`
/// directly, 0.23.1 yields a `Result` over the row, whose error type
/// 0.22.3 does not export, so it is never named here. Normalizing both
/// shapes through this trait lets every row-consumption site compile
/// unchanged against either version; an already-materialized row (from a
/// collected `Vec`) passes through untouched.
pub(crate) trait RowResult {
    fn row_result(self) -> Result<Vec<lbug::Value>>;
}

impl RowResult for Vec<lbug::Value> {
    fn row_result(self) -> Result<Vec<lbug::Value>> {
        Ok(self)
    }
}

impl<E> RowResult for std::result::Result<Vec<lbug::Value>, E>
where
    E: std::error::Error + Send + Sync + 'static,
{
    fn row_result(self) -> Result<Vec<lbug::Value>> {
        self.map_err(anyhow::Error::from)
    }
}

/// Parse metadata JSON string with error handling and logging.
///
/// Damaged non-empty metadata fails closed for visibility: it becomes a
/// synthetic restricted sentinel so callers never treat it as public.
/// Non-empty JSON that parses to a non-null non-object is also fail-closed;
/// JSON `null` is valid empty metadata and stays `Value::Null` (public).
fn parse_metadata_or_warn(raw: &str, context: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Null;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v) if v.is_object() || v.is_null() => v,
        Ok(_) => {
            tracing::warn!("{} JSON is not an object; failing closed", context);
            crate::rebac::damaged_metadata_sentinel()
        }
        Err(e) => {
            tracing::warn!("failed to parse {} JSON: {}", context, e);
            crate::rebac::damaged_metadata_sentinel()
        }
    }
}

/// The epoch-seconds `updated_at` a row carries, under the one extraction
/// rule every CAS site shares: the task clock first (`metadata.task.updated_at`,
/// integer or RFC3339 string), then the root stamp (`metadata.updated_at`,
/// integer or RFC3339 string). A malformed stamp yields `None` -- callers fall
/// back to a row fingerprint rather than forging a check on garbage. Keeping
/// this in one place is what stops the comparator and the completion call
/// sites from drifting apart: a parsed expectation must always be one the
/// comparator can reproduce.
pub(crate) fn extract_row_updated_at_epoch(meta: &Value) -> Option<i64> {
    fn epoch(value: &Value) -> Option<i64> {
        match value {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|dt| dt.timestamp()),
            _ => None,
        }
    }
    meta.get("task")
        .and_then(|t| t.get("updated_at"))
        .and_then(epoch)
        .or_else(|| meta.get("updated_at").and_then(epoch))
}

/// Read a boolean column out of a query row.
///
/// The value has to be read as a typed boolean, never as its rendered form:
/// lbug renders `Value::Bool(true)` as "True", so comparing the rendering
/// against "true" is never true and the flag silently reads false.
///
/// The debug assert turns a future column-type drift into a loud failure in
/// test builds instead of another silent inversion.
fn row_flag_true(value: &lbug::Value) -> bool {
    debug_assert!(
        matches!(value, lbug::Value::Bool(_)),
        "the direction flag must be a typed boolean"
    );
    matches!(value, lbug::Value::Bool(true))
}

/// A publication stamp is a monotonic counter on the pointer row. `0` is only
/// an absent or unreadable legacy value: the schema migration explicitly
/// backfills pre-column rows to `1`, and the row-pinned snapshot reader fails
/// closed on a nonpositive version rather than accepting it as a stamp.
fn publication_version_of(value: &lbug::Value) -> u64 {
    match value {
        lbug::Value::Null(_) => 0,
        other => format!("{other}").parse::<i64>().unwrap_or(0).max(0) as u64,
    }
}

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

/// Active-generation symbol ids for mention detection, keyed by namespace.
type MentionSymbolIdCache = std::sync::Arc<
    tokio::sync::RwLock<
        std::collections::HashMap<
            String,
            (std::collections::HashSet<u64>, std::sync::Arc<Vec<String>>),
        >,
    >,
>;

pub struct LadybugStore {
    local_path: PathBuf,
    /// Resolved byte-admission limit for the store (#414): a growing write
    /// is admitted against the current size plus a conservative estimate of
    /// what it will add; 0 means no limit.
    max_db_bytes: u64,
    dimensions: usize,
    db: Arc<Database>,
    dirty: Arc<Dirty>,
    /// Set by `stop_checkpoints_after_pool_failure`; no checkpoint runs after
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
#[derive(Default)]
struct FormScanCounts {
    exact: std::sync::atomic::AtomicUsize,
    directory: std::sync::atomic::AtomicUsize,
    metadata: std::sync::atomic::AtomicUsize,
    exact_failures: std::sync::Mutex<HashSet<String>>,
    fail_shared_metadata: std::sync::atomic::AtomicBool,
    clock: std::sync::Mutex<Option<FormScanClock>>,
}

#[cfg(test)]
struct FormScanClock {
    now: i64,
    advance_after_edges_for: &'static str,
}

#[cfg(test)]
impl FormScanCounts {
    fn check_exact<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let failures = self.exact_failures.lock().unwrap();
        if let Some(path) = paths.into_iter().find(|path| failures.contains(*path)) {
            anyhow::bail!("injected exact-file query failure for {path:?}");
        }
        Ok(())
    }

    fn finish_edges(&self, path: &str) {
        if let Some(clock) = self.clock.lock().unwrap().as_mut() {
            if path == clock.advance_after_edges_for {
                clock.now += 1;
            }
        }
    }

    fn metadata_now(&self) -> i64 {
        self.clock
            .lock()
            .unwrap()
            .as_ref()
            .map_or_else(|| chrono::Utc::now().timestamp(), |clock| clock.now)
    }

    fn take(&self) -> (usize, usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.exact.swap(0, Relaxed),
            self.directory.swap(0, Relaxed),
            self.metadata.swap(0, Relaxed),
        )
    }
}

#[cfg(test)]
struct TestCleanupDir(PathBuf);

#[cfg(test)]
impl Drop for TestCleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// State shared by every handle to one database file opened in this process.
/// LadybugDB permits one write transaction at a time, so handles opened
/// through different aliases must not own separate writer locks. The sidecar
/// classification is read from disk per handle: sharing it across independent
/// opens would let a stale classification survive a changed embedder
/// configuration.
struct DbAliasState {
    write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Bumped by every write turn on this database, so an observer (the
    /// row-identity audit) can witness writes that leave row counts
    /// unchanged. Shared across this process's handles exactly like
    /// `write_lock` (#579). It is an in-process witness, not a cross-process
    /// one: a writer in another process is serialized by the engine's own
    /// file lock, which this counter cannot observe.
    write_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Who holds `write_lock` right now. Shared exactly like the lock, so
    /// every alias of one file reports the same holder.
    turn_holder: HolderSlot,
    /// Bumped by every alias rewrite on this database, so each handle can
    /// detect that its cached alias map predates a publication on a sibling
    /// handle. Shared exactly like `write_lock`; a different database has its
    /// own epoch.
    legacy_alias_epoch: Arc<std::sync::atomic::AtomicU64>,
}

fn db_alias_state(path: &std::path::Path) -> Arc<DbAliasState> {
    static STATES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<DbAliasState>>>,
    > = std::sync::OnceLock::new();
    let key = db_alias_key(path);
    let states = STATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut states = states.lock().unwrap_or_else(|e| e.into_inner());
    states
        .entry(key)
        .or_insert_with(|| {
            Arc::new(DbAliasState {
                write_lock: Arc::new(tokio::sync::Mutex::new(())),
                write_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                turn_holder: HolderSlot::default(),
                legacy_alias_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            })
        })
        .clone()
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
            eprintln!(
                "WARNING: closing with checkpoints stopped after a buffer-pool failure. The writes \
                 stay in the write-ahead log, so the next open replays them and reports an unclean \
                 shutdown. That report is expected here: restart with a larger pool \
                 (NEUROSTRATA_BUFFER_POOL_BYTES or store.buffer_pool_bytes; 0 lets the \
                 engine size it) and the log is checkpointed. See docs/ops/checkpoint-latch.md."
            );
            return;
        }
        if dirty {
            if let Ok(conn) = Connection::new(&self.db) {
                if let Err(e) = conn.query("CHECKPOINT;") {
                    tracing::warn!("LadybugStore drop CHECKPOINT failed: {e}");
                }
            }
        }
    }
}
impl LadybugStore {
    /// The configured embedding dimension for this store.
    pub fn configured_dimensions(&self) -> usize {
        self.dimensions
    }

    /// Construct a `LadybugStore` for tests with a small system footprint so
    /// `cargo test` (parallel by default) does not mmap-reserve 8 TiB per
    /// open. The defaults are 512 MiB max database size + 64 MiB buffer
    /// pool; override with `NEUROSTRATA_TEST_MAX_DB_SIZE` /
    /// `NEUROSTRATA_TEST_BUFFER_POOL_SIZE` env vars when a test fixture
    /// needs more (or less) room.
    ///
    /// 15-ish test sites use temp directories; this keeps every concurrent
    /// open well under container memory ceilings and ends the open-time
    /// `Mmap for size 8796093022208 failed` flake (task neurostrata-c8te).
    pub fn for_testing(local_path: impl Into<PathBuf>, dimensions: usize) -> Result<Self> {
        let max_db_size: u64 = std::env::var("NEUROSTRATA_TEST_MAX_DB_SIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512 * 1024 * 1024);
        let buffer_pool_size: u64 = std::env::var("NEUROSTRATA_TEST_BUFFER_POOL_SIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(64 * 1024 * 1024);
        let cfg = SystemConfig::default()
            .max_db_size(max_db_size)
            .buffer_pool_size(buffer_pool_size)
            .throw_on_wal_replay_failure(true);
        // Keep the test harness's explicit, small footprint: the production
        // store limits (including the 384 MiB default pool) deliberately do
        // not apply here.
        Self::with_system_config_and_limits(
            local_path,
            dimensions,
            cfg,
            StoreLimits {
                buffer_pool_bytes: 0,
                max_db_bytes: 0,
            },
        )
    }

    /// Test-only: replace a row's metadata exactly as given, bypassing the
    /// write-path topology canonicalization. Reconstructs pre-#251 legacy
    /// rows so revert comparisons can be exercised against raw state.
    #[cfg(test)]
    pub(crate) async fn overwrite_row_metadata_for_test(
        &self,
        namespace: &str,
        id: &str,
        metadata: serde_json::Value,
    ) -> Result<()> {
        let namespace = namespace.to_string();
        let id = id.to_string();
        let metadata = serde_json::to_string(&metadata)?;
        self.write_with_deadline_unmetered("test raw metadata overwrite", move |conn| {
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' SET m.metadata = '{}'",
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&id),
                escape_ladybug_string(&metadata)
            );
            conn.query(&query)?;
            Ok(())
        })
        .await
    }

    pub fn new(local_path: impl Into<PathBuf>, dimensions: usize) -> Result<Self> {
        // Test harnesses opt into the bounded test configuration by env so the
        // same constructor path serves both production and test binaries.
        if std::env::var("NEUROSTRATA_TEST_DB_CONFIG").is_ok() {
            return Self::for_testing(local_path, dimensions);
        }
        let local_path = local_path.into();
        let initial_config = verifying_config_for(&local_path);
        Self::with_system_config(local_path, dimensions, initial_config)
    }

    /// Open the database with a custom `SystemConfig`. Production paths go
    /// through `new`; tests go through `for_testing`. Only the *initial* open is
    /// parameterized: after a WAL failure, the recovery funnel selects the
    /// checksum flag from the WAL header and classifies the replay before any
    /// checkpoint (#207).
    pub fn with_system_config(
        local_path: impl Into<PathBuf>,
        dimensions: usize,
        initial_config: SystemConfig,
    ) -> Result<Self> {
        Self::with_system_config_and_limits(
            local_path,
            dimensions,
            initial_config,
            resolved_store_limits(),
        )
    }

    fn with_system_config_and_limits(
        local_path: impl Into<PathBuf>,
        dimensions: usize,
        initial_config: SystemConfig,
        limits: StoreLimits,
    ) -> Result<Self> {
        let local_path = local_path.into();

        // Captured before the engine creates the file: whether this store
        // predates this process decides how a missing store-state sidecar
        // is read (fresh install vs pre-fix store).
        let db_preexisting = local_path.exists();

        // `#207`: pre-open accounting. The header rule and the preserved copies
        // are taken before the first engine call, so a refusal can restore bytes
        // the engine would otherwise delete.
        preflight_wal_headers(&local_path)?;
        // A preservation failure stops the open *before* the first engine call:
        // replaying a WAL whose backup only partially exists could destroy the
        // bytes a refusal would restore (#207 P2).
        let preserved = match preserve_wal_pair(&local_path) {
            Ok(preserved) => preserved,
            Err(failure) => {
                return Err(anyhow::anyhow!("refusing to open: {failure}"));
            }
        };
        if let Some(active) = &preserved.active {
            eprintln!(
                "WARNING: the last shutdown was not clean -- a {} byte write-ahead log was left behind. Recovering what it still holds.",
                std::fs::metadata(active).map(|m| m.len()).unwrap_or(0)
            );
            eprintln!(
                "A copy was kept at {:?} in case recovery is incomplete.",
                active
            );
            // A checkpoint that ran out of buffer pool latches checkpointing
            // off for the rest of that process (#198, #211), so a clean close
            // then leaves exactly this WAL behind. The shutdown was not
            // unclean, so name the likelier cause with its recovery step.
            eprintln!(
                "If that process logged `checkpoints_stopped` or a checkpoint running out of \
                 buffer pool, it stopped checkpointing on purpose and this log is what it left. \
                 Restart with a larger pool (NEUROSTRATA_BUFFER_POOL_BYTES or \
                 store.buffer_pool_bytes; 0 lets the engine size it) so the replay is \
                 checkpointed; see docs/features-api/ops/checkpoint-latch.md."
            );
        }
        let pre = (
            observe_wal_side(&local_path, WalSide::Active),
            observe_wal_side(&local_path, WalSide::Frozen),
        );

        // Open with verification first. A successful verified open is a healthy
        // replay and is never classified (`#207` B6).
        let mut open_provenance = OpenProvenance::Verified;
        let db = match run_recovery_arm(
            RecoveryArmId::VerifiedOpen,
            &ArmRequest {
                local_path: &local_path,
                initial_config: Some(initial_config.clone()),
            },
        ) {
            Ok(db) => db,
            Err(e) => {
                let (db, provenance) = recover_from_wal_failure(&local_path, e, &pre, &preserved)?;
                open_provenance = provenance;
                db
            }
        };

        crate::storage::snapshot::record_recovery_open(
            &local_path,
            open_provenance.recovery_kind_slug(),
            pre.0.pre.saturating_add(pre.1.pre),
        );

        let checkpoints = CheckpointLatch::new(local_path.clone());
        // Aliases of one database share the writer turn; otherwise two
        // open handles would queue on independent locks and race each
        // other's stage lease inside the engine. The sidecar cache stays
        // per-handle: a later open with a different embedder config must
        // classify the store from the sidecar on disk, not inherit the
        // earlier handle's classification.
        let alias_state = db_alias_state(&local_path);
        Ok(Self {
            local_path,
            max_db_bytes: limits.max_db_bytes,
            dimensions,
            db: Arc::new(db),
            dirty: Arc::new(Dirty::default()),
            checkpoints,
            write_lock: Arc::clone(&alias_state.write_lock),
            write_generation: Arc::clone(&alias_state.write_generation),
            turn_holder: Arc::clone(&alias_state.turn_holder),
            schema_ready: std::sync::atomic::AtomicBool::new(false),
            ontology: Arc::new(arc_swap::ArcSwap::from_pointee(
                std::collections::BTreeMap::new(),
            )),
            scenarios: Arc::new(crate::rdf::scenario::ScenarioRegistry::new()),
            mention_symbol_ids: Arc::new(tokio::sync::RwLock::new(Default::default())),
            lexical: Arc::new(std::sync::RwLock::new(crate::fts::LexicalIndex::new())),
            lexical_loaded: Arc::new(std::sync::RwLock::new(std::collections::BTreeSet::new())),
            lexical_epoch: std::sync::atomic::AtomicU64::new(0),
            lexical_refresh_lock: tokio::sync::Mutex::new(()),
            metrics: Arc::new(
                crate::time_series::TimeSeriesStore::new(
                    crate::time_series::SeriesConfig::default(),
                )
                .with_anomaly_callback(std::sync::Arc::new(|_key, _sample| {})),
            ),
            tantivy_lexical: Arc::new(std::sync::RwLock::new(None)),
            embedding_registry: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            embed_config_dir: crate::embed::config_dir(),
            serving_descriptor: std::sync::Mutex::new(None),
            db_preexisting,
            open_provenance,
            store_state: Arc::new(std::sync::Mutex::new(None)),
            legacy_aliases: std::sync::RwLock::new(HashMap::new()),
            legacy_aliases_loaded: std::sync::atomic::AtomicBool::new(false),
            legacy_alias_epoch_loaded: std::sync::atomic::AtomicU64::new(0),
            legacy_alias_epoch: Arc::clone(&alias_state.legacy_alias_epoch),
            #[cfg(test)]
            legacy_alias_load_race: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            legacy_alias_load_failures: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            migration_write_deadline_calls: std::sync::atomic::AtomicUsize::new(0),
            migration_report: Arc::new(std::sync::Mutex::new(None)),
            migration_recovery_pending: std::sync::atomic::AtomicBool::new(false),
            census_reads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_row_identity_audit: Arc::new(std::sync::Mutex::new(None)),
            audit_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            store_identity_write_failure: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            form_scans: Arc::default(),
            #[cfg(test)]
            read_attempts: Arc::default(),
            #[cfg(test)]
            test_cleanup_dir: None,
        })
    }

    /// Whether this store opened through a recovery fallback in
    /// `with_system_config` — the checksum-mismatch reopen, the
    /// unverified-WAL replay, or the WAL-discard reopen — rather than
    /// the normal verified open. A recovery open's view of the store is
    /// unauthenticated; callers and operators should treat recovered
    /// opens as degraded provenance.
    pub fn opened_via_recovery(&self) -> bool {
        !self.open_provenance.is_verified()
    }

    /// Override the directory the configured embedding model is resolved
    /// from. Production processes use `crate::embed::config_dir()`; tests
    /// point the store at a fixture config dir to control which model
    /// `embedders.json` selects.
    #[cfg(test)]
    pub fn with_embed_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.embed_config_dir = dir.into();
        self
    }

    /// Bind the serving embedder's descriptor (see the field). The
    /// daemon and task-import construction sites — the paths that build
    /// an embedder immediately before the store — pass
    /// `Some(embedder.embedding_descriptor())`; every other path keeps
    /// the `None` default.
    pub fn with_serving_descriptor(
        mut self,
        descriptor: Option<crate::traits::EmbeddingDescriptor>,
    ) -> Self {
        self.serving_descriptor = std::sync::Mutex::new(descriptor);
        self
    }

    /// The serving descriptor currently bound to this store, if any
    /// (see the field). Cloned out of the lock so callers never hold it
    /// across store-state filesystem work.
    fn serving_descriptor(&self) -> Option<crate::traits::EmbeddingDescriptor> {
        self.serving_descriptor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// How this process opened the database (see the field). Width
    /// reconciliation and the LockedUnknown provenance upgrade gate
    /// on [`OpenProvenance::is_verified`].
    pub fn open_provenance(&self) -> OpenProvenance {
        self.open_provenance
    }

    /// What this process's store-open migration did, if `init` has run
    /// (`#408`). `None` before the first successful or refused open.
    pub fn last_migration_report(&self) -> Option<MigrationReport> {
        self.migration_report
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Test-only: force the open provenance so the unverified-recovery skip
    /// can be exercised without manufacturing a damaged WAL.
    #[cfg(test)]
    pub(crate) fn with_open_provenance_for_test(mut self, open_provenance: OpenProvenance) -> Self {
        self.open_provenance = open_provenance;
        self
    }

    /// Test-only: the key that scopes a fault plan to this store's database.
    #[cfg(test)]
    pub(crate) fn test_fault_key(&self) -> usize {
        store_fault_key(&self.db)
    }

    /// Resolve `requested_id` to the legacy row that already owns its logical
    /// path in `namespace` (`#408`), if any.
    ///
    /// A generation-scoped id belonging to an in-flight staging generation is
    /// never resolved: that row must keep its scoped id so `abort_generation`
    /// can delete it without having mutated the live legacy bare row. Only a
    /// non-staged qualified re-ingest collapses onto the legacy identity.
    async fn resolve_legacy_alias(
        &self,
        namespace: &str,
        requested_id: &str,
    ) -> Result<Option<String>> {
        if let Some((scoped_namespace, generation, _)) =
            crate::parser::generation::split_scoped_id(requested_id)
        {
            if scoped_namespace == namespace {
                if self.is_staging_generation(namespace, generation).await {
                    return Ok(None);
                }
                let namespace = namespace.to_string();
                if self
                    .with_conn(move |conn| generation_is_closed(conn, &namespace, generation))
                    .await?
                {
                    return Ok(None);
                }
            }
        }
        let canonical_id = crate::parser::ingest::qualified_id(
            namespace,
            logical_path_in_namespace(requested_id, namespace),
        );
        let epoch = self
            .legacy_alias_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        if !self
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire)
            || self
                .legacy_alias_epoch_loaded
                .load(std::sync::atomic::Ordering::Acquire)
                != epoch
        {
            self.load_legacy_aliases().await?;
        }
        let aliased = {
            let aliases = self
                .legacy_aliases
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            aliases
                .get(&canonical_id)
                .cloned()
                .filter(|stored_id| stored_id != requested_id)
        };
        if aliased.is_some() {
            return Ok(aliased);
        }
        // `#11`: the alias table cannot name a legacy bare row whose own id
        // begins with `"ns::"` (it is indistinguishable from a qualified id).
        // Reads must resolve such a request exactly like the writer turn does,
        // or `get` would miss the row `upsert` just updated. Only a request
        // whose stripped path still carries the prefix can match, so the
        // engine turn is skipped for every ordinary id.
        let prefixed_path = format!("{namespace}{}", crate::parser::ingest::NAMESPACE_SEPARATOR);
        if !logical_path_in_namespace(requested_id, namespace).starts_with(&prefixed_path) {
            return Ok(None);
        }
        let namespace = namespace.to_string();
        let requested_id = requested_id.to_string();
        self.with_conn(move |conn| exact_prefixed_bare_row(conn, &namespace, &requested_id))
            .await
    }

    /// Forget the cached alias map after a generation publication rewrote it.
    /// The next lookup re-derives the map from the store — the cache is a
    /// denormalization, never the source of truth.
    fn invalidate_legacy_aliases(&self) {
        let epoch = self
            .legacy_alias_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        self.legacy_alias_epoch_loaded
            .store(epoch, std::sync::atomic::Ordering::Release);
        self.legacy_aliases_loaded
            .store(false, std::sync::atomic::Ordering::Release);
        self.legacy_aliases
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// Whether `generation` of `namespace` is an in-flight staging generation
    /// allocated by `begin_generation` and not yet published or aborted.
    ///
    /// An abandoned marker (older than [`STAGING_TTL_SECS`]) is ignored, as it
    /// is elsewhere. If the check itself cannot answer, the id is treated as
    /// staged: leaving a row isolated is recoverable by `abort_generation`,
    /// while mutating the live bare row is not.
    async fn is_staging_generation(&self, namespace: &str, generation: u64) -> bool {
        let namespace = namespace.to_string();
        let checked = self
            .with_conn(move |conn| {
                let query = format!(
                    "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.generation = {} RETURN s.created_at",
                    escape_ladybug_string(&namespace),
                    generation
                );
                match conn.query(&query) {
                    Ok(rows) => {
                        let now = chrono::Utc::now().timestamp();
                        Ok({
                            let mut fresh = false;
                            for row in rows {
                                let row = row.row_result()?;
                                let created_at = format!("{}", row[0]).parse::<i64>().unwrap_or(0);
                                if now.saturating_sub(created_at) <= STAGING_TTL_SECS {
                                    fresh = true;
                                    break;
                                }
                            }
                            fresh
                        })
                    }
                    Err(error) => {
                        let message = error.to_string().to_lowercase();
                        if message.contains("does not exist") || message.contains("not found") {
                            // No staging table: this store cannot have an
                            // in-flight staging generation.
                            Ok(false)
                        } else {
                            Err(error.into())
                        }
                    }
                }
            })
            .await;
        match checked {
            Ok(staged) => staged,
            Err(error) => {
                tracing::warn!("staging generation check failed, treating id as staged: {error}");
                true
            }
        }
    }

    /// Load the `LegacyIdAlias` table into memory once per process.
    ///
    /// A missing table is not an empty answer: a direct upsert can reach a
    /// legacy store before `init` ran, so the alias table is created and
    /// populated here before it is read. A query failure is a hard error —
    /// caching an empty map would make the next write create a duplicate row
    /// beside the legacy one it should have updated.
    async fn load_legacy_aliases(&self) -> Result<()> {
        #[cfg(test)]
        if self
            .legacy_alias_load_failures
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
        {
            self.legacy_alias_load_failures
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            anyhow::bail!("legacy id alias load failed (injected transient failure)");
        }
        // `with_conn` runs on a 'static thread, so capture the provenance as a
        // plain bool rather than borrowing `self` into the closure.
        let open_verified = self.open_provenance.is_verified();
        // Snapshot the epoch before reading. If a publication repoints aliases
        // while this read is in flight, the map describes a state that no
        // longer exists and must not be installed as current.
        let epoch_at_start = self
            .legacy_alias_epoch
            .load(std::sync::atomic::Ordering::Acquire);

        enum AliasLoadPlan {
            Ready(HashMap<String, String>),
            NeedsMigration,
        }

        let plan: AliasLoadPlan = self
            .with_conn(move |conn| {
                if !open_verified {
                    // An unverified recovery open must never mutate persistent
                    // state from its unauthenticated view. Reading an existing
                    // alias table is safe; an absent one simply answers empty
                    // and the next verified open migrates (`#17`).
                    if !table_exists_checked(conn, "LegacyIdAlias")? {
                        return Ok(AliasLoadPlan::Ready(HashMap::new()));
                    }
                    // `#8`/`#15`: an existing ledger that is not `complete`
                    // proves an interrupted alias migration left a partial
                    // `LegacyIdAlias` table. Publishing it on an unverified open
                    // would let a later write trust an incomplete map, so fail
                    // closed instead.
                    if table_exists_checked(conn, ALIAS_MIGRATION_STATE_TABLE)?
                        && !alias_migration_complete(conn)?
                    {
                        anyhow::bail!(
                            "legacy alias migration is incomplete; refusing to publish partial aliases on an unverified open"
                        );
                    }
                    return Ok(AliasLoadPlan::Ready(
                        read_legacy_alias_pairs(conn)?.into_iter().collect(),
                    ));
                }

                // A legacy store whose primary-key rebuild never finished cannot
                // be read safely: building aliases (or recovering NULL
                // namespaces) from a half-swapped catalog would write against
                // the wrong table. Refuse the lazy load and require a full
                // `init`.
                if has_pending_rebuild_artifacts(conn)? {
                    return Err(LegacyPrimaryKeyMigrationError::new(
                        "pending primary-key rebuild requires store init before writes or alias loads",
                    )
                    .into());
                }
                if !table_exists_checked(conn, "Memory")? {
                    return Ok(AliasLoadPlan::Ready(HashMap::new()));
                }
                let columns = inspect_memory_columns(conn)?;
                if needs_primary_key_rebuild(&columns) {
                    return Err(LegacyPrimaryKeyMigrationError::new(
                        "legacy Memory primary key requires store init before writes or alias loads",
                    )
                    .into());
                }

                // `#17`: NULL-namespace recovery is decided by the rows on
                // disk, never by whether the alias table happens to exist. A
                // store whose namespace recovery failed once (the open is
                // deliberately non-blocking) can present an existing alias
                // table beside recoverable NULL rows; treating the table as
                // authoritative would duplicate those rows on the next write.
                //
                // `#17` (partial alias tables): a table that exists has not
                // necessarily finished. `LegacyAliasMigrationState` records
                // that the last alias pass ran to completion, so an open whose
                // alias recording failed after its first insert can never
                // publish the incomplete map it left behind.
                let alias_table_exists = table_exists_checked(conn, "LegacyIdAlias")?;
                let alias_complete = alias_table_exists && alias_migration_complete(conn)?;
                let has_null_namespace = !columns.iter().any(|column| column.name == "namespace")
                    || conn
                        .query("MATCH (m:Memory) WHERE m.namespace IS NULL RETURN m.id LIMIT 1")?
                        .next()
                        .is_some();
                if !has_null_namespace && alias_complete {
                    // No migration work needed; read aliases in this short
                    // read turn.
                    return Ok(AliasLoadPlan::Ready(
                        read_legacy_alias_pairs(conn)?.into_iter().collect(),
                    ));
                }
                Ok(AliasLoadPlan::NeedsMigration)
            })
            .await?;

        let loaded: HashMap<String, String> = match plan {
            AliasLoadPlan::Ready(pairs) => pairs,
            AliasLoadPlan::NeedsMigration => {
                // Run needed migration work under the migration budget (600s)
                // in ONE writer turn. Combining recovery + alias refresh avoids
                // a race where a concurrent upsert sees recovered namespaces but
                // a stale complete alias ledger and caches a missing alias.
                //
                // Owner decision F0583 keeps this one-turn shape as an
                // accepted trade: the longest continuous writer-turn hold
                // covers both legs when both are heavy. Splitting the legs
                // would require ledger invalidation to preserve the same
                // no-stale-observation guarantee, so both legs stay in one
                // turn; the held-turn watcher warns on long holds, and
                // `one_turn_migration_holds_writer_turn_for_both_heavy_legs`
                // measures the combined hold.
                //
                // No explicit BEGIN/COMMIT spans this work: both legs may run
                // DDL (ALTER TABLE / CREATE NODE TABLE), which the engine does
                // not roll back as one transaction, and a 600 s transaction
                // would pin the WAL. Atomicity is instead the ledger's: the
                // alias pass marks `in_progress` before its first insert and
                // `complete` only at the end, and namespace recovery records
                // its own resumable state, so a failure leaves a store that
                // refuses to publish partial aliases and finishes on retry
                // (F0567).
                self.write_with_deadline_migration(
                    "migrate_legacy_aliases_and_namespaces",
                    move |conn| {
                        // Revalidate inside the writer turn: the read-turn decision
                        // is a hint, and another process may have finished the
                        // migration while this one queued (F0570). Alias
                        // completeness is re-read rather than trusted, and namespace
                        // recovery reports what it actually did.
                        let mut alias_refresh_needed =
                            !(table_exists_checked(conn, "LegacyIdAlias")?
                                && alias_migration_complete(conn)?);
                        // Repairs schema and settles an interrupted ledger even
                        // with nothing pending, so it runs unconditionally.
                        let (recovered, quarantined) = migrate_null_namespaces(conn)?;
                        if recovered > 0 || quarantined > 0 {
                            alias_refresh_needed = true;
                        }
                        if alias_refresh_needed {
                            migrate_legacy_id_aliases(conn)?;
                        }
                        Ok(())
                    },
                )
                .await?;

                // Re-read aliases in a short read turn after migration.
                // A failed migration above propagates with `?`, so a partial
                // cache is never published.
                self.with_conn(move |conn| Ok(read_legacy_alias_pairs(conn)?.into_iter().collect()))
                    .await?
            }
        };
        #[cfg(test)]
        if self
            .legacy_alias_load_race
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
        {
            self.legacy_alias_load_race
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            self.legacy_alias_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        // Publish (or discard) under the map lock so a racing load or
        // invalidation cannot interleave between the epoch re-check and the
        // flag stores: a reader must never see `loaded == true` beside a map
        // from another epoch.
        let mut aliases = self
            .legacy_aliases
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if epoch_at_start
            != self
                .legacy_alias_epoch
                .load(std::sync::atomic::Ordering::Acquire)
        {
            // A publication won the race. Drop whatever map this handle had
            // cached and leave the cache unloaded so the next lookup re-reads
            // the store instead of serving the stale map. Poisoning
            // `epoch_loaded` closes the window where a reader that saw the old
            // `loaded == true` could attribute the cleared map to the current
            // epoch.
            aliases.clear();
            self.legacy_alias_epoch_loaded
                .store(0, std::sync::atomic::Ordering::Release);
            self.legacy_aliases_loaded
                .store(false, std::sync::atomic::Ordering::Release);
            return Ok(());
        }
        *aliases = loaded;
        self.legacy_alias_epoch_loaded
            .store(epoch_at_start, std::sync::atomic::Ordering::Release);
        self.legacy_aliases_loaded
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

impl LadybugStore {
    /// Bind (or replace) the serving descriptor after construction,
    /// for processes that build their embedder only after the store
    /// exists — the fallback CLI arms — and must
    /// call it before the first vector operation, so the store-state
    /// guard family and the data-bearing identity check key on the
    /// model that will actually produce this process's vectors.
    pub fn set_serving_descriptor(&self, descriptor: Option<crate::traits::EmbeddingDescriptor>) {
        *self
            .serving_descriptor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = descriptor;
    }

    /// The embedding-space descriptor of the *configured* model: resolved
    /// from `embedders.json` through the same effective resolution the
    /// loader uses (`embed::configured_model_in` — the env-named entry
    /// when acceptable, otherwise the first entry), never the
    /// env-or-placeholder shortcut `store_embedding_descriptor` falls back
    /// to. The shape mirrors the descriptor of the embedder
    /// `build_embedder` would construct from the entry —
    /// `FastEmbedder::embedding_descriptor` for a local entry, the
    /// remote shape for an entry with both `base_url` and
    /// `api_key_env`; the
    /// width is this store's, because every production path opens the
    /// store with the configured model's width and the store's
    /// FLOAT[width] column is the width its vectors actually have.
    fn configured_embedding_descriptor(&self) -> Result<crate::traits::EmbeddingDescriptor> {
        configured_embedding_descriptor_in(&self.embed_config_dir, self.dimensions)
    }

    /// The conn-local identity gate handle for this store.
    fn identity_gate(&self) -> VectorIdentityGate {
        VectorIdentityGate {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
        }
    }

    /// The first-write marker handle for this store (see
    /// [`FirstWriteMarker`]): the serving descriptor this process writes
    /// under plus the configured-descriptor inputs.
    fn first_write_marker(&self, skip_identity: bool) -> FirstWriteMarker {
        let provenance = match self.cached_store_state() {
            CachedStoreState::Recorded(recorded) => Some(recorded.descriptor),
            _ => None,
        };
        FirstWriteMarker {
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
            provenance,
            skip_identity,
            #[cfg(test)]
            fail_write: Arc::clone(&self.store_identity_write_failure),
        }
    }

    /// Test-only: make the next marker write fail, proving a failed marker
    /// refuses the upsert before any vector lands (#409).
    #[cfg(test)]
    pub fn fail_store_identity_write_for_test(&self) {
        self.store_identity_write_failure
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The most recent row-identity audit this process ran on its first
    /// `init`, or `None` before that audit (or if it could not run).
    #[cfg(test)]
    pub fn last_row_identity_audit(&self) -> Option<RowIdentityAudit> {
        self.last_row_identity_audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The store's own persisted embedding marker (#409), read fresh from the
    /// database (never cached: another process may have written it).
    pub(crate) async fn read_store_identity_marker(&self) -> Result<Option<StoreIdentityMarker>> {
        self.with_conn(read_store_identity_marker).await
    }

    /// The marker read used on write paths. The turn-lock wait and the query
    /// are bounded by the write deadline, so a stuck engine releases the
    /// caller with the normal busy/deadline error instead of leaving every
    /// later write waiting on an unbounded read (#409 re-review).
    async fn read_store_identity_marker_bounded(&self) -> Result<Option<StoreIdentityMarker>> {
        bounded(
            "reading the persisted embedding marker",
            write_timeout(),
            false,
            self.read_store_identity_marker(),
        )
        .await
    }

    /// Refuse vector work when the store's persisted marker disagrees with
    /// this process's serving descriptor, or when the marker and the
    /// store-state sidecar both name an identity and disagree. Unlike
    /// [`LadybugStore::check_data_bearing_identity`] this check needs no
    /// sidecar: the DB copy alone carries the identity.
    async fn check_embedding_marker_identity(&self) -> Result<()> {
        let gate = self.identity_gate();
        bounded(
            "checking the persisted embedding marker",
            write_timeout(),
            true,
            self.with_conn(move |conn| gate.check(conn, false)),
        )
        .await
    }

    /// Record an adoption marker for a data-bearing legacy store on a verified
    /// open (#409). Best effort: the caller logs and the next open retries.
    async fn adopt_store_identity_marker(&self) -> Result<bool> {
        if !self.open_provenance.is_verified() {
            return Ok(false);
        }
        let adoption = StoreIdentityAdoption {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            #[cfg(test)]
            fail_write: Arc::clone(&self.store_identity_write_failure),
        };
        self.write_with_deadline("adopting the store's embedding marker", move |conn| {
            adoption.adopt(conn)
        })
        .await
    }

    /// Run the bounded, report-only row-identity audit once per process, on
    /// the first successful `init` (#409). Failures are logged; the open has
    /// already succeeded and is never undone by the audit.
    async fn audit_row_identity_at_init(&self) {
        // A completed audit is the only permanent reason to skip. An
        // in-flight audit suppresses a concurrent duplicate, but the guard
        // releases it on cancellation so a later init can retry (#457
        // re-review).
        if self
            .last_row_identity_audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return;
        }
        if self
            .audit_running
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let _in_flight = AuditInFlight(&self.audit_running);
        let started = std::time::Instant::now();
        let mut audit = RowIdentityAudit {
            started_at: chrono::Utc::now().to_rfc3339(),
            elapsed_ms: 0,
            budget_ms: ROW_IDENTITY_AUDIT_BUDGET.as_millis() as u64,
            scanned: 0,
            truncated: false,
            mismatches: Vec::new(),
            mismatch_counts: std::collections::BTreeMap::new(),
            mismatches_truncated: false,
            concurrent_writes: false,
        };
        // Keyset pagination has no snapshot. A row count before and after the
        // walk is a cheap witness: if it changed, an insert or delete landed
        // mid-survey and the result cannot be an all-clear (#457 re-review).
        // A balanced insert+delete cancels the count delta, so the write
        // generation is sampled too: it moves on every write turn (even one
        // that leaves COUNT(*) equal) and cannot be fooled that way (#579).
        let start_write_gen = self
            .write_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let start_remaining = ROW_IDENTITY_AUDIT_BUDGET.saturating_sub(started.elapsed());
        let start_count = if start_remaining.is_zero() {
            None
        } else {
            bounded(
                "a row identity audit start count",
                start_remaining,
                true,
                self.with_conn(memory_row_count),
            )
            .await
            .ok()
            .flatten()
        };
        let mut after_id: Option<String> = None;
        let mut retained: std::collections::BTreeMap<RowIdentityMismatchKind, usize> =
            std::collections::BTreeMap::new();
        loop {
            let remaining = ROW_IDENTITY_AUDIT_BUDGET.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                audit.truncated = true;
                break;
            }
            let cursor = after_id.clone();
            // Each page is its own store turn. A page that outlives the
            // deadline releases that turn when its blocking task finishes;
            // no further page is issued after the budget expires, so the
            // audit cannot keep later work queued behind it.
            let page = match bounded(
                "a row identity audit page",
                remaining,
                true,
                self.with_conn(move |conn| audit_row_identity_page(conn, cursor.as_deref())),
            )
            .await
            {
                Ok(page) => page,
                Err(e) => {
                    tracing::warn!(
                        "row identity audit stopped early; the store opened unchanged: {e}"
                    );
                    audit.truncated = true;
                    break;
                }
            };
            let page_len = page.len();
            let mut last_id: Option<String> = None;
            let mut classified = 0usize;
            for (id, namespace, user_id) in page {
                if started.elapsed() >= ROW_IDENTITY_AUDIT_BUDGET {
                    audit.truncated = true;
                    break;
                }
                classified += 1;
                last_id = Some(id.clone());
                if let Some(kind) = classify_row_identity(&id, &namespace, &user_id) {
                    *audit.mismatch_counts.entry(kind).or_insert(0) += 1;
                    let kept = retained.entry(kind).or_insert(0);
                    if *kept < ROW_IDENTITY_AUDIT_LOG_SAMPLE {
                        *kept += 1;
                        audit.mismatches.push(RowIdentityMismatch {
                            id,
                            namespace,
                            kind,
                        });
                    }
                }
            }
            // Only rows actually classified count as surveyed, not every row
            // fetched in a page the budget cut short (#457 re-review).
            audit.scanned += classified;
            audit.mismatches_truncated =
                audit.mismatch_counts.values().sum::<usize>() > audit.mismatches.len();
            if audit.truncated || page_len < ROW_IDENTITY_AUDIT_PAGE_SIZE {
                break;
            }
            match last_id {
                Some(id) => after_id = Some(id),
                None => break,
            }
        }
        let end_remaining = ROW_IDENTITY_AUDIT_BUDGET.saturating_sub(started.elapsed());
        let end_count = if end_remaining.is_zero() {
            None
        } else {
            bounded(
                "a row identity audit end count",
                end_remaining,
                true,
                self.with_conn(memory_row_count),
            )
            .await
            .ok()
            .flatten()
        };
        let end_write_gen = self
            .write_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        audit.concurrent_writes = match (start_count, end_count) {
            // The count witness catches unbalanced writes; the generation
            // witness catches balanced ones (a replacement or delete+insert
            // that leaves COUNT(*) equal) and any write that started after
            // the start count but committed before the end count.
            (Some(before), Some(after)) => before != after || start_write_gen != end_write_gen,
            // Without a witness, conservatively report the walk as
            // potentially incomplete rather than claim an all-clear.
            _ => true,
        };
        audit.elapsed_ms = started.elapsed().as_millis() as u64;
        log_row_identity_audit(&audit);
        *self
            .last_row_identity_audit
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(audit);
    }

    /// The first-write flip handle for this store (see [`FirstWriteFlip`]):
    /// a snapshot of the flip's inputs taken at upsert entry — the shared
    /// store-state cache, the sidecar path, the serving descriptor this
    /// process writes under, and the configured-descriptor inputs.
    fn first_write_flip(&self, skip_identity: bool) -> FirstWriteFlip {
        FirstWriteFlip {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
            skip_identity,
        }
    }

    /// The LockedUnknown stamp handle for this store (see
    /// [`LockedUnknownStamp`]): a snapshot of the stamp's inputs
    /// taken at stamp-step entry — the shared store-state cache, the
    /// sidecar path, the serving descriptor this process is bound
    /// with, and the configured-descriptor inputs.
    fn locked_unknown_stamp(&self) -> LockedUnknownStamp {
        LockedUnknownStamp {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
        }
    }

    /// Load (once per process) this store's view of the store-state
    /// sidecar. Pure filesystem reads against a store this process
    /// already holds open; never opens another store.
    fn cached_store_state(&self) -> CachedStoreState {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = &*cache {
            return state.clone();
        }
        let state = match read_store_state_for_path(&self.local_path) {
            crate::model_choice::StoreStateRead::Recorded(recorded) => {
                CachedStoreState::Recorded(recorded)
            }
            crate::model_choice::StoreStateRead::Unparseable(reason) => {
                CachedStoreState::Unparseable(reason)
            }
            crate::model_choice::StoreStateRead::Absent
                if !self.db_preexisting
                    && !crate::model_choice::store_state_path(&db_alias_key(&self.local_path))
                        .exists()
                    && !crate::model_choice::store_state_path(&db_supplied_path(
                        &self.local_path,
                    ))
                    .exists() =>
            {
                CachedStoreState::FreshUnrecorded
            }
            crate::model_choice::StoreStateRead::Absent => {
                // A pre-sidecar store opens
                // exactly as it always has — no refusal can key on a
                // descriptor that was never recorded — but the Phase B
                // population should be visible in the logs. Warn only;
                // no behavior change. (This resolution is cached, so
                // the warning fires once per store per process.)
                if self.db_preexisting {
                    tracing::warn!(
                        "store at {} has no readable store-state sidecar: it predates the recorded-identity feature, so its embedding identity is unknown and it opens without an identity check; establishing its identity is Phase B migration work",
                        self.local_path.display()
                    );
                }
                CachedStoreState::LockedUnknown
            }
        };
        *cache = Some(state.clone());
        state
    }

    fn set_cached_store_state(&self, state: CachedStoreState) {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        *cache = Some(state);
    }

    /// Maintain the sidecar at a successful `init`, keyed on the
    /// *serving* descriptor: the
    /// recorded descriptor is created or rewritten only from the
    /// serving embedder's own descriptor, only while the store is
    /// pristine, and only when serving and configured agree at this
    /// init — the signature of a freshly (re)started process. A config
    /// re-read never creates, adopts, or rewrites the record: a
    /// long-lived process that started before a setup pick landed
    /// adopts nothing, on any number of repeated inits, and a process
    /// with no serving embedder never moves the record in either
    /// direction. Data-bearing and pre-fix stores are never written
    /// here. Best effort: a sidecar failure must not fail init for
    /// stores the feature never touches, so errors are logged, not
    /// propagated.
    ///
    /// The recorded-pristine adoption never runs on a non-verified
    /// open (`open_provenance`): the recorded descriptor is only
    /// rewritten from evidence a verified open produced, and on a
    /// recovery open the sidecar's `has_data=false` claim is the
    /// sole basis for adoption while the engine's view of the store
    /// is unauthenticated — WAL-only rows can present as absent —
    /// so the record stays exactly as found and a later verified
    /// open adopts as today (overseer panel condition 1, findings
    /// AC-F1/SA-F2). The gate lives here, inside the function, so
    /// both `init` call sites (the schema-ready fast path and the
    /// post-closure call) are covered.
    async fn maintain_store_state(&self) {
        let marker = match self.read_store_identity_marker_bounded().await {
            Ok(marker) => marker,
            Err(error) => {
                // Without the marker we cannot tell whether rewriting the
                // sidecar would create a marker/sidecar disagreement. Leave
                // both records exactly as found; a later verified open retries.
                tracing::warn!(
                    "store-state sidecar maintenance skipped: the identity marker is unreadable: {error}"
                );
                return;
            }
        };
        // A stale pristine sidecar over data-bearing rows is exactly the
        // state a failed adoption leaves behind. Rewriting it to this
        // process's serving model would overwrite the rows' real identity
        // before the next open can retry adoption (#409 re-review).
        let data_bearing_without_marker = if marker.is_none() {
            match bounded(
                "checking whether the store is data-bearing",
                write_timeout(),
                true,
                self.with_conn(|conn| {
                    let facts = inspect_memory_embedding_and_count(conn)?;
                    Ok(facts.row_count().unwrap_or(0) > 0 && store_has_real_vector(conn)?)
                }),
            )
            .await
            {
                Ok(has_rows) => has_rows,
                Err(error) => {
                    tracing::warn!(
                        "store-state sidecar maintenance skipped: cannot attest whether the store holds rows: {error}"
                    );
                    return;
                }
            }
        } else {
            false
        };
        match self.cached_store_state() {
            CachedStoreState::Recorded(recorded)
                if !recorded.has_data
                    && self.open_provenance.is_verified()
                    && !data_bearing_without_marker =>
            {
                if let Some(serving) = self.serving_descriptor() {
                    // A persisted marker already names the vectors' producer.
                    // Rewriting a pristine sidecar to a different serving
                    // model here would poison the store: the write gate then
                    // sees marker != sidecar and refuses every later write,
                    // including a reopen under the marker's own model.
                    let marker_disagrees = marker
                        .as_ref()
                        .is_some_and(|marker| !marker.descriptor().compatible(&serving));
                    if serving != recorded.descriptor
                        && self.serving_matches_configured(&serving)
                        && !marker_disagrees
                    {
                        let state = crate::model_choice::StoreState::new(false, serving.clone());
                        match crate::model_choice::write_store_state_identity(
                            &db_alias_key(&self.local_path),
                            &state,
                        ) {
                            Ok(()) => self.set_cached_store_state(CachedStoreState::Recorded(
                                Box::new(state),
                            )),
                            Err(e) => {
                                tracing::warn!("store-state sidecar update failed: {e}")
                            }
                        }
                    }
                }
            }
            CachedStoreState::FreshUnrecorded if !data_bearing_without_marker => {
                if let Some(serving) = self.serving_descriptor() {
                    if self.serving_matches_configured(&serving) {
                        let state = crate::model_choice::StoreState::new(false, serving.clone());
                        match crate::model_choice::write_store_state_identity(
                            &db_alias_key(&self.local_path),
                            &state,
                        ) {
                            Ok(()) => self.set_cached_store_state(CachedStoreState::Recorded(
                                Box::new(state),
                            )),
                            Err(e) => {
                                tracing::warn!("store-state sidecar write failed: {e}")
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The stamp step of the #74 LockedUnknown provenance upgrade:
    /// emptiness is attested and the pristine sidecar is stamped as
    /// one unit inside a single writer's turn (overseer panel
    /// condition 3, findings SA-F1 + N1, and the split-turn follow-up
    /// finding).
    ///
    /// The first attestation happens inside `init`'s schema closure,
    /// under that instance's writer's turn; a write landing after it
    /// — from a primed non-canonical writer in this instance, or,
    /// needing no priming at all, from a second `LadybugStore`
    /// instance on the same database, whose `write_lock` is a
    /// different per-Self lock — must never be stamped over as if
    /// the store were pristine. An earlier shape of this step
    /// re-attested inside a fresh writer's turn but executed the
    /// stamp itself after `.await` returned, with the turn already
    /// released: a queued write could commit after the empty check
    /// but before the stamp, its first-write flip no-ops on
    /// `LockedUnknown`, and the stamp then recorded `has_data: false`
    /// over the populated store. The step now hands the whole
    /// decision-and-transition to
    /// [`LockedUnknownStamp::attest_and_stamp`], which the
    /// `write_with_deadline` closure executes inside the turn, so no
    /// writer turn of this instance ends between the attestation and
    /// the stamp, and the stamp is never consumed from a result
    /// parked across the turn boundary. That guarantee is scoped to
    /// writers sharing this instance's turn: `write_lock` is
    /// per-`Self`, so a second `LadybugStore` instance co-open on
    /// the same database is outside it. Whether co-open is possible
    /// at all is unproven in-tree; the cross-instance residual is
    /// tracked in #92 (probe-first).
    ///
    /// The helper's width leg is safe both ways: for a still-empty
    /// store the width was already reconciled by the first
    /// attestation, so the physical width already matches and
    /// nothing is dropped; if rows landed in the window, the
    /// helper's row-count check returns `false` before any
    /// drop/recreate is considered.
    ///
    /// Fail-closed and best-effort, matching the stamp's contract: a
    /// false attestation or a failed turn stamps nothing, a sidecar
    /// failure is logged inside the stamp and never propagated, and
    /// `init` still succeeds — the store stays LockedUnknown. That
    /// is not a retry promise for this instance: `schema_ready`
    /// latched before this step ran and the fast path never
    /// re-enters it, so only a fresh process or instance, with no
    /// intervening write, can retry the upgrade (#91).
    async fn reattest_and_upgrade_empty_locked_unknown_store_state(&self, dimensions: usize) {
        let (create_node_table, create_rel_tables) = memory_table_ddl(dimensions);
        let stamp = self.locked_unknown_stamp();
        let _ = self
            .write_with_deadline_unmetered(
                "re-attesting an empty LockedUnknown store",
                move |conn| {
                    stamp.attest_and_stamp(conn, dimensions, &create_node_table, &create_rel_tables)
                },
            )
            .await;
    }

    /// Phase B explicit migration for a data-bearing `LockedUnknown`
    /// store (#77): a legacy store whose sidecar was never recorded,
    /// whose table holds rows, whose physical embedding width equals
    /// the width this process serves, and whose serving descriptor
    /// matches the configured one, records a `has_data: true`
    /// identity so the store enters `Recorded` data-bearing
    /// protection instead of opening unverified forever.
    ///
    /// Gated on a `Verified` open (`open_provenance.is_verified()`):
    /// a recovery open's engine view is unauthenticated, so it
    /// attests nothing (panel condition 1). The gate and the whole
    /// decision-and-transition run inside one writer's turn — the
    /// attestation (`rows > 0` AND physical `FLOAT[width] ==
    /// self.dimensions`) and the sidecar write are a single unit, so
    /// no writer of this instance can land between them. A
    /// `LockedUnknown` store with an empty table, a width mismatch,
    /// an unbound or configuration-mismatched serving descriptor, or
    /// a non-`Verified` open is left exactly as found with
    /// `Ok(false)`; only the writer's turn itself fails outward. A
    /// sidecar write failure is logged and reads as `Ok(false)`.
    pub async fn migrate_locked_unknown_data_bearing_store_state(&self) -> Result<bool> {
        if !self.open_provenance.is_verified() {
            return Ok(false);
        }
        if !matches!(self.cached_store_state(), CachedStoreState::LockedUnknown) {
            return Ok(false);
        }
        let Some(serving) = self.serving_descriptor() else {
            return Ok(false);
        };
        if !self.serving_matches_configured(&serving) {
            return Ok(false);
        }
        // The migration writes an identity sidecar and can grow the WAL;
        // an under-cap store must refuse it rather than cross the cap.
        let incoming = estimate_field_row_bytes(&[
            &self.local_path.to_string_lossy(),
            &format!("{serving:?}"),
            &self.dimensions.to_string(),
        ]);
        let migration = LockedUnknownMigration {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving,
            dimensions: self.dimensions,
        };
        let outcome = self
            .write_with_deadline_within_cap(
                "migrating a data-bearing LockedUnknown store",
                Some(incoming),
                move |conn| migration.migrate_data_bearing(conn),
            )
            .await?;
        Ok(outcome)
    }

    /// Whether the serving descriptor equals the currently configured
    /// descriptor (a fresh `embedders.json` re-read). A resolution
    /// failure is logged and reads as "no match": adoption is opt-in on
    /// a positive equality, never on an unknown.
    fn serving_matches_configured(&self, serving: &crate::traits::EmbeddingDescriptor) -> bool {
        match self.configured_embedding_descriptor() {
            Ok(configured) => configured == *serving,
            Err(e) => {
                tracing::warn!("configured model did not resolve for the store-state sidecar: {e}");
                false
            }
        }
    }

    /// The upsert race guard, keyed on the serving descriptor:
    /// while the store is pristine with a
    /// recorded descriptor, a write may only land under the model this
    /// process serves. With a serving descriptor bound, the write
    /// proceeds iff serving == configured and serving == recorded: a
    /// setup pick persisted while this process was running moves the
    /// configured model away from the serving one and is refused with
    /// the restart-to-apply error, and a recorded descriptor that
    /// disagrees with the serving one is refused, never healed at write
    /// time. Without a serving descriptor, the guard falls back
    /// to the configured-vs-recorded comparison. A fresh store with no
    /// record yet (`FreshUnrecorded`) is in the same window: no
    /// recorded descriptor exists to compare against, but a serving
    /// descriptor that disagrees with the configured one is the same
    /// stale-serving hazard — the first write would commit vectors
    /// under the stale model and the flip would record that model as
    /// the data-bearing identity — so the serving-vs-configured check
    /// applies there too. Stores with data, and
    /// stores whose state is unknown, are outside the window this
    /// guard protects. Every refusal is a [`RestartToApplyError`], so
    /// callers can surface it verbatim.
    fn guard_first_write(&self) -> Result<()> {
        if let CachedStoreState::Recorded(recorded) = self.cached_store_state() {
            if !recorded.has_data {
                match self.serving_descriptor() {
                    Some(serving) => {
                        let current = self.configured_embedding_descriptor()?;
                        if current != serving {
                            return Err(RestartToApplyError::new(format!(
                                "refusing to store data: this process serves embedding model '{}', but the configured model is now '{}' (a setup-time model choice was persisted while this process was running). Restart the daemon (or this process) so the store is opened under the new model before the first write; data is never stored under a model different from the one producing it.",
                                serving.model,
                                current.model
                            ))
                            .into());
                        }
                        if serving != recorded.descriptor {
                            return Err(RestartToApplyError::new(format!(
                                "refusing to store data: this store's recorded embedding model is '{}', but this process serves '{}'. Restart the daemon (or this process) so the store's record and the serving model agree before the first write.",
                                recorded.descriptor.model,
                                serving.model
                            ))
                            .into());
                        }
                    }
                    None => {
                        let current = self.configured_embedding_descriptor()?;
                        if current != recorded.descriptor {
                            return Err(RestartToApplyError::new(format!(
                                "refusing to store data: this store was opened under embedding model '{}', but the configured model is now '{}' (a setup-time model choice was persisted while this process was running). Restart the daemon (or this process) so the store is opened under the new model before the first write; data is never stored under a model different from the one the store will next be opened with.",
                                recorded.descriptor.model,
                                current.model
                            ))
                            .into());
                        }
                    }
                }
            }
        }
        if let CachedStoreState::FreshUnrecorded = self.cached_store_state() {
            // No sidecar exists yet — `maintain_store_state` could not
            // write the pristine record at init because serving and
            // configured disagreed (the first-start window: the daemon
            // is still loading the default model while a setup pick
            // persists a different one). There is no recorded
            // descriptor to protect, but the stale-serving hazard is
            // identical: a write now would commit vectors under the
            // serving model and the first-write flip would record that
            // model as the store's data-bearing identity, so the
            // restart the setup flow demands would then refuse to open
            // the store. Refuse with the same restart-to-apply
            // guidance as the recorded-pristine case above. Without a
            // serving descriptor there is no serving identity to be
            // stale, and the write proceeds as before.
            if let Some(serving) = self.serving_descriptor() {
                let current = self.configured_embedding_descriptor()?;
                if current != serving {
                    return Err(RestartToApplyError::new(format!(
                        "refusing to store data: this process serves embedding model '{}', but the configured model is now '{}' (a setup-time model choice was persisted while this process was running). Restart the daemon (or this process) so the store is opened under the new model before the first write; data is never stored under a model different from the one producing it.",
                        serving.model,
                        current.model
                    ))
                    .into());
                }
            }
        }
        Ok(())
    }

    /// The data-bearing identity check: a store
    /// whose sidecar records data under descriptor R refuses any
    /// vector operation this process would perform under a different
    /// serving descriptor S — full-struct inequality, same-width model
    /// changes included. The refusal keys on S only, never on the
    /// configured descriptor C: C is a config re-read, not the identity
    /// of the embedder that produced this process's vectors, and can
    /// legitimately differ from the model actually loaded when the
    /// configured name falls back. When
    /// no serving descriptor is bound there is no serving identity to
    /// compare, and the check passes: the unbound production paths
    /// (backup, restore-verify, reports, export, metadata recycling)
    /// embed nothing. Pristine and pre-sidecar stores are likewise
    /// outside this check: pristine identity is the first-write
    /// guard's window, and a pre-sidecar store has no R to key on.
    /// A present-but-unparseable sidecar is the one state that
    /// refuses even unbound here: no R can be read from it, yet one
    /// was recorded, so this check — the funnel every
    /// identity-consulting entry point passes through — fails closed
    /// instead of treating the store as unrecorded. Paths that never
    /// call this check consult no recorded identity and are unaffected.
    fn check_data_bearing_identity(&self) -> Result<()> {
        // A present-but-unparseable sidecar refuses regardless of the
        // bound serving descriptor and regardless of has_data — both
        // are unknowable — before any other identity reasoning.
        if let CachedStoreState::Unparseable(reason) = self.cached_store_state() {
            return Err(crate::model_choice::store_state_unparseable_error(
                &self.local_path,
                &reason,
            ));
        }
        if let CachedStoreState::Recorded(recorded) = self.cached_store_state() {
            if recorded.has_data {
                if let Some(serving) = self.serving_descriptor() {
                    if serving != recorded.descriptor {
                        return Err(EmbeddingIdentityRefusal::between(
                            &recorded.descriptor,
                            &serving,
                        )
                        .into());
                    }
                }
            }
        }
        Ok(())
    }

    /// The descriptor `init` records in the embedding registry, by
    /// precedence: the serving descriptor S when
    /// bound (the embedder's own descriptor is the provenance-correct
    /// record); else the sidecar's recorded descriptor R (an unbound
    /// open of a recorded store seeds the registry from the store's
    /// authoritative identity, not from this process's configuration);
    /// else the configured descriptor C when it resolves (fresh and
    /// pre-sidecar stores opened unbound); else the legacy placeholder.
    /// In the canonical local flow adoption already required S == C
    /// before R was written, so the three coincide; where they
    /// diverge, S is the truthful record.
    fn effective_embedding_descriptor(&self) -> crate::traits::EmbeddingDescriptor {
        if let Some(serving) = self.serving_descriptor() {
            return serving;
        }
        if let CachedStoreState::Recorded(recorded) = self.cached_store_state() {
            return recorded.descriptor;
        }
        if let Ok(configured) = self.configured_embedding_descriptor() {
            return configured;
        }
        self.store_embedding_descriptor()
    }

    /// The legacy placeholder identity: the last
    /// resort of `effective_embedding_descriptor`, reached only when
    /// neither a serving descriptor, a recorded descriptor, nor a
    /// resolvable configured descriptor exists. It describes no real
    /// model — provider "store-registered", model from the
    /// `NEUROSTRATA_MODEL` env var or "local-fastembed" — and must
    /// never again be the identity recorded for a store this feature
    /// created: those always have a serving or recorded descriptor.
    fn store_embedding_descriptor(&self) -> crate::traits::EmbeddingDescriptor {
        crate::traits::EmbeddingDescriptor {
            provider: "store-registered".into(),
            model: std::env::var("NEUROSTRATA_MODEL").unwrap_or_else(|_| "local-fastembed".into()),
            revision: "store-lifetime".into(),
            dims: self.dimensions,
            normalization: "unknown".into(),
            preprocessing: "unknown".into(),
            distance_metric: "cosine".into(),
        }
    }

    /// Composite Recommendation #11: verify or record the embedding-space
    /// identity for a namespace. The first descriptor recorded in this
    /// process is authoritative for the store's lifetime; a later descriptor
    /// that is not `compatible` (different dimensions, model, or metric) is
    /// rejected so incompatible embedding spaces are never mixed through
    /// this store.
    pub fn verify_or_record_embedding_descriptor(
        &self,
        namespace: &str,
        desc: &crate::traits::EmbeddingDescriptor,
    ) -> Result<()> {
        let mut registry = self.embedding_registry.lock().unwrap_or_else(|e| {
            tracing::warn!("embedding registry lock poisoned: {e}");
            e.into_inner()
        });
        if let Some(existing) = registry.get(namespace) {
            if !existing.compatible(desc) {
                anyhow::bail!(
                    "embedding descriptor mismatch for namespace '{}': recorded provider='{}' model='{}' dims={} vs active provider='{}' model='{}' dims={}",
                    namespace,
                    existing.provider,
                    existing.model,
                    existing.dims,
                    desc.provider,
                    desc.model,
                    desc.dims
                );
            }
            return Ok(());
        }
        registry.insert(namespace.to_string(), desc.clone());
        Ok(())
    }
}

impl LadybugStore {
    /// Compatibility entry point for the store-busy contract from main: same
    /// bounded turn and dirty-on-dispatch semantics, with no byte-cap estimate.
    /// New growing writes must use [`Self::write_with_deadline_within_cap`].
    #[track_caller]
    fn write_with_deadline<T, F>(
        &self,
        what: &'static str,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        self.write_with_deadline_unmetered(what, f)
    }

    /// Runs a write with a deadline, so a caller is told the database is busy
    /// rather than left holding a connection that never answers. Engine-level
    /// lock waits of two and a half minutes were measured while a burst of
    /// writes was in flight (bead neurostrata-3fi.6).
    ///
    /// The deadline releases the CALLER, not the query: spawn_blocking cannot be
    /// cancelled, so the statement may still land afterwards. The message says
    /// so, because retrying blind could otherwise duplicate work.
    ///
    /// Which is why the writer's turn belongs to the blocking task and not to
    /// the caller. It used to be a guard inside the timed future, so a caller
    /// that gave up released the turn while its statement was still running,
    /// and the next writer promptly opened a second one against an engine that
    /// already had one. That is how a single stalled write became five in a row
    ///: each waited its 30s, gave up, and handed the
    /// turn to the next. Held by the task, the turn is released when the work
    /// actually finishes, so a caller giving up costs a wait instead.
    ///
    /// This variant is EXPLICITLY unmetered: it is only for deletion,
    /// maintenance and open-time writes that must work on an over-cap store.
    /// Every growing write uses [`Self::write_with_deadline_within_cap`] with
    /// a conservative incoming estimate (#453 follow-up).
    #[track_caller]
    fn write_with_deadline_unmetered<T, F>(
        &self,
        what: &'static str,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(what, None, false, write_turn_budget(), site, f)
    }

    /// Strict cap admission. A write that would push an under-cap store past
    /// `max_db_bytes` is refused before it reaches the engine.
    #[track_caller]
    fn write_with_deadline_within_cap<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: Option<u64>,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(what, incoming_bytes, false, write_turn_budget(), site, f)
    }

    /// Cap admission for writes that must remain possible on an already
    /// over-cap store (single-id deletion, schema init, hygiene repair).
    /// Their WAL growth is still accounted for while the store is under the
    /// cap; once it is over, refusing them would prevent recovery (#453 review).
    #[track_caller]
    fn write_with_deadline_recovery<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: u64,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(
            what,
            Some(incoming_bytes),
            true,
            write_turn_budget(),
            site,
            f,
        )
    }

    /// A full-store migration runs under [`migration_write_budget`], not the
    /// per-write budget: it rewrites every row in one turn and is bounded by the
    /// store's size, not by a single statement. Unmetered (the migration must
    /// run on an over-cap store to recover it).
    #[track_caller]
    fn write_with_deadline_migration<T, F>(
        &self,
        what: &'static str,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        // Counted at call time: the fn returns the future unpolled so
        // #[track_caller] can see the migration's call site.
        #[cfg(test)]
        self.migration_write_deadline_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.write_with_deadline_admitted(what, None, false, migration_write_budget(), site, f)
    }

    /// Cap-admitted migration: schema init and the first-open migration leg.
    /// Same [`migration_write_budget`] as [`Self::write_with_deadline_migration`],
    /// but with the `max_db_bytes` admission check taken inside the writer turn.
    #[track_caller]
    fn write_with_deadline_migration_recovery<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: u64,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(
            what,
            Some(incoming_bytes),
            true,
            migration_write_budget(),
            site,
            f,
        )
    }

    /// [`Self::write_with_deadline_unmetered`] with the `max_db_bytes` admission check
    /// taken inside the *same* exclusive writer turn as the write itself.
    ///
    /// Checking before the turn (as a plain pre-flight does) lets two
    /// concurrent writers each observe the same headroom and both proceed,
    /// overshooting the cap (#414 Fix 2B). Here the second writer cannot read
    /// the store's size until the first writer's turn is released, so the
    /// serialized check sees the bytes the first write left behind.
    async fn write_with_deadline_admitted<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: Option<u64>,
        recovery: bool,
        budget: std::time::Duration,
        site: &'static std::panic::Location<'static>,
        f: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let write_lock = Arc::clone(&self.write_lock);
        let caller = current_store_caller();
        let write_generation = Arc::clone(&self.write_generation);
        let db = self.db.clone();
        let latch = self.checkpoints.clone();
        let local_path = self.local_path.clone();
        let max_db_bytes = self.max_db_bytes;
        let cap_refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let refused_flag = Arc::clone(&cap_refused);
        // A zero cap is "no bound": admission, its measurement, and the
        // cross-process cap sidecar must not gate (or fail) an uncapped
        // write, e.g. in a directory where the sidecar cannot be created.
        let incoming_bytes = if max_db_bytes == 0 {
            None
        } else {
            incoming_bytes
        };
        let cap_lock_path = incoming_bytes.map(|_| cap_lock_path_for(&local_path));
        let dirty = Arc::clone(&self.dirty);

        // Split queue wait from execution. The queue wait uses a short,
        // independent bound for EVERY admitted write (owner decision F0568):
        // a writer queued behind a stuck holder reports store-busy promptly
        // instead of consuming its full execution budget (30s default, 600s
        // migration). The execution phase gets a FRESH deadline after turn
        // acquisition so queue wait does not consume execution budget.
        // The turn guard stays alive across both phases; no statement is
        // started before the turn is acquired.
        let queue_wait_budget = write_queue_wait_budget();
        let guard = wait_for_turn(
            write_lock,
            &self.turn_holder,
            what,
            queue_wait_budget,
            caller.as_ref(),
        )
        .await?;
        let mut turn = StoreTurn::new(
            HolderMark::claim(&self.turn_holder, what, site, caller.clone()),
            guard,
        );
        // #579: exactly one bump per admitted write turn, after acquisition.
        // A queued write that times out performs no mutation, so it must not
        // move the generation witness the row-identity audit samples; bumping
        // before the wait left an unpaired increment on timeout.
        write_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // MEDIUM 4822961524: pass the *remaining* time from the execution
        // deadline into the spawn_blocking cap-lock acquisition instead of
        // starting a fresh budget, so the worker can't outlive the outer
        // deadline. This deadline starts AFTER queue wait so queue time does
        // not shrink the execution budget.
        let exec_deadline = compute_cap_lock_deadline(budget);

        let outcome = bounded(
            what,
            exec_deadline.saturating_duration_since(std::time::Instant::now()),
            true,
            async move {

            // Serialize the measurement against every handle and process that
            // honours this cap. The in-process turn alone cannot order a second
            // `LadybugStore` opened on the same path (#453 review). An Arc clone
            // travels into the blocking task, so a caller that gives up at the
            // deadline cannot release the OS lock while the detached engine
            // write is still running.
            //
            // Acquisition is deadline-aware: a blocking lock_exclusive() inside
            // spawn_blocking cannot be cancelled by bounded(), so a contended
            // cap-lock would leak a stuck blocking thread past the write budget.
            // Try-lock + short sleeps keeps the guard lifetime semantics while
            // guaranteeing the blocking task exits by the deadline (#515).
            // MEDIUM 4822961524: use remaining time from execution deadline for
            // cap-lock acquisition so the worker can't outlive the write budget.
            let cap_guard = if let Some(lock_path) = cap_lock_path {
                // Execution deadline starts after queue wait; queue time must
                // not shrink cap-lock/statement budget.
                let cap_deadline = exec_deadline;
                // Capture the display path before the closure moves lock_path.
                let lock_path_display = lock_path.display().to_string();
                match tokio::task::spawn_blocking(move || {
                    acquire_cap_lock_exclusive(&lock_path, cap_deadline)
                })
                .await
                {
                    Ok(Ok(file)) => Some(std::sync::Arc::new(file)),
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
                        // MEDIUM 4822961546: lock timeout is a busy/timeout condition,
                        // not store full. Use a distinct error so callers can distinguish.
                        return Err(anyhow::anyhow!(
                            "ERROR [CAP_LOCK_BUSY]: cannot hold cross-process cap lock for {} ({e})",
                            lock_path_display
                        ));
                    }
                    Ok(Err(e)) => {
                        // A permission error, a vanished directory or a full
                        // disk is not contention: mislabelling it busy would
                        // make the caller retry what can never succeed.
                        return Err(anyhow::anyhow!(
                            "ERROR [CAP_LOCK_IO]: cannot open cross-process cap lock for {} ({e})",
                            lock_path_display
                        ));
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!(
                            "ERROR [CAP_LOCK_TASK_FAILED]: cap-lock spawn_blocking failed ({e})"
                        ))
                    }
                }
            } else {
                None
            };

            // The authoritative cap check: both the turn and the file lock are
            // exclusive, so the current bytes cannot change between the check
            // and the write below.
            if let Some(incoming) = incoming_bytes {
                // Fail closed: an unreadable database or WAL must never be
                // treated as empty at the admission point (#453 review).
                let current = measure_store_bytes_at(&local_path).map_err(|e| {
                    anyhow::anyhow!(
                        "ERROR [STORE_FULL]: cannot measure the store before a capped \
                         write ({e}); refusing rather than assuming it is empty"
                    )
                })?;
                // Recovery writes still pay for WAL growth while the store is
                // under the cap. A store already at (or over) the cap must
                // accept schema init and repair writes or it can never be
                // opened or repaired again (#453 re-review).
                let at_or_over_cap = max_db_bytes != 0 && current >= max_db_bytes;
                if (!recovery || !at_or_over_cap)
                    && would_exceed_cap(current, incoming, max_db_bytes)
                {
                    refused_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Err(store_full_error(current, incoming, max_db_bytes));
                }
            }

            // The turn orders our own writers and the file lock orders every
            // other handle that honours the cap. A background checkpoint can
            // still collide at the engine, so wait and retry rather than
            // handing the caller a failure it can do nothing about.
            let mut attempt = 0;
            loop {
                let (returned, result) = Self::write_owning_turn(
                    db.clone(),
                    latch.clone(),
                    Some(Arc::clone(&dirty)),
                    turn,
                    cap_guard.clone(),
                    f.clone(),
                )
                .await?;
                turn = returned;

                match result {
                    Err(e) if is_write_collision(&e) && attempt < WRITE_COLLISION_RETRIES => {
                        WRITE_COLLISIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        attempt += 1;
                        // The turn is held across this pause on purpose: it is
                        // ours until we stop retrying, and nothing is running
                        // inside the engine while we wait.
                        tokio::time::sleep(std::time::Duration::from_millis(25 * attempt as u64))
                            .await;
                    }
                    result => return result,
                }
            }
        })
        .await;
        // Not annotated: this caller held the turn, and its own mark is still
        // in the blocking task, so a holder named here would be itself (or
        // whoever took the turn next). Only the queue wait above names one.

        let refused = cap_refused.load(std::sync::atomic::Ordering::Relaxed);
        if outcome.is_err() && !refused {
            WRITES_ABANDONED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(message) = outcome.as_ref().err().and_then(store_busy_message) {
                tracing::debug!("write turn ended busy: {message}");
            }
            eprintln!(
                "DIAGNOSTIC: gave up waiting on {} -- engine: {}",
                what,
                engine_stats()
            );
        }

        // Dirty marking moved into the blocking task: a caller that gave up
        // while queued started no statement, so it marks nothing; a cap
        // refusal likewise never reaches the engine.
        outcome
    }

    /// Runs one attempt on a blocking thread, and gives that thread the
    /// writer's turn for as long as it lasts.
    ///
    /// The turn travels back out with the result so a retry can keep it. A
    /// caller that has stopped waiting never reads that result, so the turn is
    /// dropped when the task completes -- which is exactly when the next writer
    /// should be allowed to start.
    async fn write_owning_turn<T, F>(
        db: Arc<Database>,
        latch: CheckpointLatch,
        dirty: Option<Arc<Dirty>>,
        turn: StoreTurn,
        cap_guard: Option<Arc<std::fs::File>>,
        f: F,
    ) -> Result<(StoreTurn, Result<T>)>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        ENGINE_CALLS_STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            // The cap guard is owned by THIS task, not by the awaited future.
            // A timed-out caller drops its Arc, but the writer keeps the OS
            // lock until the engine call returns (#453 re-review).
            let _cap_guard = cap_guard;

            // Bind this engine turn to the store's test-only fault plan, if one
            // is armed. Compiled out of production builds.
            #[cfg(test)]
            let _fault_scope = fault_injection::bind(store_fault_key(&db));
            // The engine runs here, on a blocking-pool thread, and a fault
            // in it is the crash this daemon is known for. The crash handler
            // needs an alternate signal stack bigger than the one the
            // standard library gives a thread, so this thread is given one
            // before it touches the engine. The call is idempotent, so the
            // pool reusing this thread does not leak another stack.
            if let Err(e) = crate::crash::install_alt_stack() {
                tracing::warn!("install_alt_stack failed: {e}");
            }
            let outcome = (|| -> Result<T> {
                let conn = Connection::new(&db)?;
                // Owned by the statement from here on: normal return, error,
                // panic, and a caller that gave up after dispatch all mark
                // dirty; a caller that gave up while queued never got here.
                let _dirty = dirty.map(|dirty| MarkDirtyOnDrop { dirty });
                let result = f(&conn);
                if let Err(e) = &result {
                    stop_checkpoints_after_pool_failure(&conn, &latch, e, false);
                }
                result
            })()
            .map_err(explain_engine_error);
            ENGINE_CALLS_FINISHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (turn, outcome)
        })
        .await
        .map_err(|e| anyhow::anyhow!("the database thread did not finish: {}", e))
    }

    /// Waits for the one store turn with a bounded budget.
    ///
    /// A caller that cannot get the turn hears that the store is busy with a
    /// typed [`StoreBusy`] instead of waiting behind a stalled statement
    /// forever. Nothing is dispatched here, so giving up leaks nothing.
    async fn acquire_write_turn_within(
        &self,
        what: &'static str,
        budget: std::time::Duration,
        site: &'static std::panic::Location<'static>,
    ) -> Result<StoreTurn> {
        let caller = current_store_caller();
        let guard = wait_for_turn(
            Arc::clone(&self.write_lock),
            &self.turn_holder,
            what,
            budget,
            caller.as_ref(),
        )
        .await?;
        Ok(StoreTurn::new(
            HolderMark::claim(&self.turn_holder, what, site, caller),
            guard,
        ))
    }

    /// Logs a turn while it is still held too long, so a stuck one shows up
    /// even when no other call waits for it. Runs until it is dropped.
    pub(crate) fn watch_held_turn(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let slot = Arc::clone(&self.turn_holder);
        async move {
            let mut logged = None;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                warn_if_still_held(&slot, &mut logged);
            }
        }
    }

    /// Runs one read with a bounded wait for the turn.
    ///
    /// Only the wait is bounded. Once the turn is acquired the engine call
    /// runs with the same rules as [`Self::with_conn`], which is this method
    /// with [`READ_TURN_BUDGET`]: a slow query is allowed to finish, but a
    /// reader is never left waiting indefinitely behind a held turn.
    #[track_caller]
    fn read_with_turn_within<T, F>(
        &self,
        what: &'static str,
        budget: std::time::Duration,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.read_with_turn_within_at(what, budget, site, f)
    }

    async fn read_with_turn_within_at<T, F>(
        &self,
        what: &'static str,
        budget: std::time::Duration,
        site: &'static std::panic::Location<'static>,
        f: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let db = self.db.clone();
        let latch = self.checkpoints.clone();
        // Held across the engine call on purpose: lbug's C++
        // DictionaryColumn::scan / BufferManager::optimisticRead segfaults
        // when a read Connection races a concurrent write Connection on the
        // same Database, so a reader must not enter the engine while a
        // writer holds the turn. As in `write_owning_turn`, the guard lives
        // inside the blocking task, so a dropped await cannot release it
        // while a statement is still running.
        #[cfg(test)]
        self.read_attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let turn = match self.acquire_write_turn_within(what, budget, site).await {
            Ok(turn) => turn,
            Err(err) => {
                if is_store_busy(&err) {
                    READ_TURNS_BUSY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                return Err(err);
            }
        };
        ENGINE_CALLS_STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            // Bind this engine turn to the store's test-only fault plan, if one
            // is armed. Compiled out of production builds.
            #[cfg(test)]
            let _fault_scope = fault_injection::bind(store_fault_key(&db));
            // As in `with_locked_conn`: the engine runs on this thread, so
            // the crash handler's alternate signal stack is installed here.
            if let Err(e) = crate::crash::install_alt_stack() {
                tracing::warn!("install_alt_stack failed: {e}");
            }
            let outcome = (|| -> Result<T> {
                let conn = Connection::new(&db)?;
                let result = f(&conn);
                if let Err(e) = &result {
                    stop_checkpoints_after_pool_failure(&conn, &latch, e, false);
                }
                result
            })()
            .map_err(explain_engine_error);
            // Counted here rather than after the await: the await is what a
            // deadline drops, and the whole question is whether the work
            // outlives the caller that stopped waiting for it.
            ENGINE_CALLS_FINISHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            outcome
        })
        .await
        .map_err(|e| anyhow::anyhow!("the database thread did not finish: {}", e))?
    }

    /// Runs one piece of database work on a blocking thread.
    ///
    /// Every lbug call is synchronous FFI. Called straight from an async handler
    /// it occupies a tokio worker for as long as the engine takes, and a handful
    /// of concurrent queries can therefore starve the runtime outright: during a
    /// write burst even /health -- an async closure returning a constant -- had
    /// no thread to run on, which is what made the daemon look dead while it was
    /// still listening (bead neurostrata-3fi.6).
    ///
    /// The connection is opened inside the closure on purpose. It borrows the
    /// Database and is not Send, so it must never be created here and moved, nor
    /// held across an await.
    #[track_caller]
    pub(crate) fn with_conn<T, F>(&self, f: F) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        #[cfg(not(test))]
        let budget = READ_TURN_BUDGET;
        #[cfg(test)]
        let budget = TURN_WAIT.try_with(|wait| *wait).unwrap_or(READ_TURN_BUDGET);
        self.read_with_turn_within("reading the database", budget, f)
    }

    /// The namespace's stored registry row for plain readers and in-place
    /// writers: the canonical derived id counts regardless of shape/activity,
    /// and a single metadata-marked relocated row is found even when inactive.
    /// Ambiguity/read errors propagate.
    async fn stored_registry_row(
        &self,
        namespace: &str,
    ) -> Result<Option<(String, MemoryPayload)>> {
        let namespace = namespace.to_string();
        self.with_conn(move |conn| stored_registry_row_in_conn(conn, &namespace))
            .await
    }

    /// Tests only: take the store turn, as a long read elsewhere would.
    #[cfg(test)]
    pub(crate) async fn hold_turn_for_tests(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.write_lock).lock_owned().await
    }
}

/// One shape warning produced during vocabulary validation of a write.
#[derive(Debug, Clone)]
struct WriteShapeWarning {
    field: String,
    why: String,
    skipped: String,
}

/// The five keys `fact.fields.topology` declares (vocabulary v5). Extra keys
/// are ignored; a missing key or a present key that is not a string is a
/// defect.
const TOPOLOGY_KEYS: [&str; 5] = [
    "component",
    "target_system",
    "channel",
    "credential_boundary",
    "reason",
];

/// Validates a memory payload's metadata shape and extracts edge specs.
/// Returns the valid edge specs and any shape warnings (never rejects the write).
fn parse_edge_specs(
    payload: &crate::traits::MemoryPayload,
) -> (Vec<EdgeSpec>, Vec<WriteShapeWarning>) {
    let mut specs = Vec::new();
    let mut warnings = Vec::new();

    // (A) memory_type check
    if payload.memory_type.trim().is_empty() {
        warnings.push(WriteShapeWarning {
            field: "memory_type".to_string(),
            why: "memory_type must contain a non-whitespace character".to_string(),
            skipped: "nothing; payload retained unchanged".to_string(),
        });
    }
    // Any other string accepted silently, never normalized.

    // (B) metadata root
    match &payload.metadata {
        Value::Null => { /* ok */ }
        Value::Object(_) => { /* ok, inspect below */ }
        _ => {
            warnings.push(WriteShapeWarning {
                field: "metadata".to_string(),
                why: "metadata must be an object or null".to_string(),
                skipped: "all relationship declarations".to_string(),
            });
            return (specs, warnings);
        }
    }

    // (C) relation keys in existing order
    for (key, rel_type, points_at_target) in [
        ("related_to", "RELATES_TO", true),
        ("contained_by", "CONTAINS", false),
        ("governs", "GOVERNS", true),
        // Vocabulary v10: a memory extracted from a completed task declares it,
        // and the edge points memory -> task (self_to_target).
        ("extracted_from", "EXTRACTED_FROM", true),
        ("depends_on", "DEPENDS_ON", true),
    ] {
        match payload.metadata.get(key) {
            None => { /* absent: ok */ }
            Some(Value::Array(arr)) if arr.is_empty() => { /* empty: ok */ }
            Some(Value::Array(arr)) => {
                for (i, item) in arr.iter().enumerate() {
                    match item {
                        Value::String(s) if s.trim().is_empty() => {
                            warnings.push(WriteShapeWarning {
                                field: format!("{}.{}", key, i),
                                why: "relation target must contain a non-whitespace character"
                                    .to_string(),
                                skipped: "this edge declaration".to_string(),
                            });
                        }
                        Value::String(s) => {
                            // (D) qualified syntax check
                            if let Some(pos) = s.find(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                                let ns_part = &s[..pos];
                                let id_part =
                                    &s[pos + crate::parser::ingest::NAMESPACE_SEPARATOR.len()..];
                                if ns_part.trim().is_empty() || id_part.trim().is_empty() {
                                    warnings.push(WriteShapeWarning {
                                        field: format!("{}.{}", key, i),
                                        why: "qualified target needs a namespace and local ID"
                                            .to_string(),
                                        skipped: "this edge declaration".to_string(),
                                    });
                                    continue;
                                }
                            }
                            specs.push(EdgeSpec {
                                rel_type,
                                target_id: s.clone(),
                                points_at_target,
                                declaration_index: i,
                            });
                        }
                        _ => {
                            warnings.push(WriteShapeWarning {
                                field: format!("{}.{}", key, i),
                                why: "relation target must be a string".to_string(),
                                skipped: "this edge declaration".to_string(),
                            });
                        }
                    }
                }
            }
            _ => {
                warnings.push(WriteShapeWarning {
                    field: key.to_string(),
                    why: "relation declaration must be an array".to_string(),
                    skipped: "declarations in this field".to_string(),
                });
            }
        }
    }

    // (E) access topology shape. The field is declared on a `fact`, so the
    // check keys off the memory type: on any other type `topology` is an
    // undeclared metadata key and is accepted unchanged.
    //
    // The check is soft. A malformed claim warns and is still written, because
    // a rejected write would lose the claim entirely.
    if payload.memory_type.trim() == "fact" {
        if let Some(topology) = payload.metadata.get("topology") {
            let mut defects: Vec<String> = Vec::new();
            match topology {
                Value::Object(fields) => {
                    for key in TOPOLOGY_KEYS {
                        match fields.get(key) {
                            None => defects.push(format!("is missing the required key {:?}", key)),
                            Some(Value::String(_)) => { /* a string: as declared */ }
                            Some(_) => defects.push(format!("key {:?} must be a string", key)),
                        }
                    }
                }
                _ => defects.push("must be an object".to_string()),
            }
            if !defects.is_empty() {
                warnings.push(WriteShapeWarning {
                    field: "metadata.topology".to_string(),
                    why: format!("metadata.topology {}", defects.join("; ")),
                    skipped: "the topology shape check; the fact is still written".to_string(),
                });
            }
        }
    }

    // (F) attempt shape. Declared on a `fact` (a failed episode recorded on a
    // fact). Soft check: a malformed attempt warns and the fact is still
    // written.
    if payload.memory_type.trim() == "fact" {
        let defects = crate::attempt::attempt_defects(&payload.metadata);
        if payload.metadata.get("attempt").is_some() && !defects.is_empty() {
            warnings.push(WriteShapeWarning {
                field: "metadata.attempt".to_string(),
                why: format!("metadata.attempt {}", defects.join("; ")),
                skipped: "the attempt shape check; the fact is still written".to_string(),
            });
        }
    }

    (specs, warnings)
}

/// Collects shape warnings from a payload for emit_write_shape_warning calls.
fn write_shape_warnings(payload: &crate::traits::MemoryPayload) -> Vec<WriteShapeWarning> {
    parse_edge_specs(payload).1
}

/// Emits one shape warning to stderr in the required JSON format.
fn emit_write_shape_warning(namespace: &str, id: &str, warning: &WriteShapeWarning) {
    eprintln!(
        "[neurostrata:write-shape] {}",
        serde_json::json!({
            "namespace": namespace,
            "id": id,
            "field": warning.field,
            "why": warning.why,
            "skipped": warning.skipped,
        })
    );
}

/// Edge-array metadata keys the namespace hygiene repair checks.
const HYGIENE_EDGE_KEYS: [&str; 6] = [
    "governs",
    "related_to",
    "relates_to",
    "contained_by",
    "extracted_from",
    "depends_on",
];

/// The error a partially-completed repair returns. It carries the committed
/// counts so the caller can report what landed while still refusing to mark
/// the run complete.
fn hygiene_partial_error(
    namespace: &str,
    shape: usize,
    dangling: usize,
    failed_chunks: usize,
) -> anyhow::Error {
    anyhow::anyhow!(
        "hygiene repair for '{namespace}' completed partially: {shape} shape and {dangling} dangling updates committed, {failed_chunks} chunk(s) failed; the run is not complete"
    )
}

/// What `repair_namespace_hygiene` needs to know about one row. Content is
/// reduced to "is it blank", the only thing the repair asks of it.
struct HygieneRow {
    id: String,
    mtype: String,
    loc: String,
    /// The content as read, so a backfill can be conditional on it.
    content: String,
    content_empty: bool,
    meta_str: String,
}

/// What the database said about an edge target that is not a known row id.
#[derive(Clone, Copy, Default)]
struct HygieneTarget {
    /// A row with exactly this id exists (any namespace).
    exact: bool,
    /// The target resolves to a row in this namespace's active generation.
    resolved: bool,
}

/// One statement the hygiene repair will run.
#[derive(Clone)]
enum HygieneWrite {
    Edge(String),
    Row {
        id: String,
        /// Sets the metadata only while it is still what the plan was made
        /// from. The repair plans inside the write turn from rows it has just
        /// read, so this always holds there; it stays as a guard on the
        /// statement itself.
        meta_q: String,
        content_q: Option<String>,
        shape: bool,
        dangling: bool,
    },
}

/// What the planner needs to know about the rest of the namespace. The
/// candidate pass answers from data it prefetched; the write turn answers from
/// keyed lookups made in that turn, so the answer is never older than the turn.
trait HygieneView {
    /// A live (not archived) row of this namespace has exactly this id.
    fn is_known(&self, id: &str) -> bool;
    /// What the database says about a target that is not a live row here.
    fn target(&self, t: &str) -> HygieneTarget;
    /// A long target that exactly one live row id of this namespace starts with.
    fn unique_prefix(&self, t: &str) -> bool;
    /// The relationship `from -[rel]-> to` is already stored.
    fn edge_exists(&self, from: &str, to: &str, rel: &'static str) -> bool;
}

/// Answers from data read ahead of time, for the candidate pass.
#[derive(Default)]
struct PrefetchedView {
    known_ids: std::collections::BTreeSet<String>,
    targets: HashMap<String, HygieneTarget>,
    existing: HashSet<(String, String, &'static str)>,
}

impl HygieneView for PrefetchedView {
    fn is_known(&self, id: &str) -> bool {
        self.known_ids.contains(id)
    }
    fn target(&self, t: &str) -> HygieneTarget {
        self.targets.get(t).copied().unwrap_or_default()
    }
    fn unique_prefix(&self, t: &str) -> bool {
        t.len() >= 7
            && self
                .known_ids
                .range(t.to_string()..)
                .take_while(|x| x.starts_with(t))
                .take(2)
                .count()
                == 1
    }
    fn edge_exists(&self, from: &str, to: &str, rel: &'static str) -> bool {
        self.existing
            .contains(&(from.to_string(), to.to_string(), rel))
    }
}

/// Answers from keyed lookups made now, on the connection of the write turn.
/// A read that fails is remembered in `failed`: the view can no longer vouch
/// for what it says, so the caller must not write from the plan.
struct LiveView<'a, 'db> {
    conn: &'a Connection<'db>,
    namespace: &'a str,
    known: std::cell::RefCell<HashMap<String, bool>>,
    targets: std::cell::RefCell<HashMap<String, HygieneTarget>>,
    failed: std::cell::RefCell<Option<String>>,
}

impl<'a, 'db> LiveView<'a, 'db> {
    fn new(conn: &'a Connection<'db>, namespace: &'a str) -> Self {
        Self {
            conn,
            namespace,
            known: Default::default(),
            targets: Default::default(),
            failed: Default::default(),
        }
    }
    fn fail(&self, what: &str, e: impl std::fmt::Display) {
        let mut failed = self.failed.borrow_mut();
        if failed.is_none() {
            *failed = Some(format!("{what}: {e}"));
        }
    }
}

impl HygieneView for LiveView<'_, '_> {
    fn is_known(&self, id: &str) -> bool {
        if let Some(known) = self.known.borrow().get(id) {
            return *known;
        }
        let q = format!(
            "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.metadata",
            escape_ladybug_string(id),
            escape_ladybug_string(self.namespace)
        );
        let live = match self.conn.query(&q) {
            Ok(mut res) => match res.next() {
                Some(row) => match row.row_result() {
                    Ok(row) => !hygiene_meta_archived(&format!("{}", row[0])),
                    Err(e) => {
                        // Disposition: mirror this query's failure handling (record the failure).
                        self.fail("reading a target row", e);
                        false
                    }
                },
                None => false,
            },
            Err(e) => {
                self.fail("reading a target row", e);
                false
            }
        };
        self.known.borrow_mut().insert(id.to_string(), live);
        live
    }

    fn target(&self, t: &str) -> HygieneTarget {
        if self.is_known(t) {
            return HygieneTarget::default();
        }
        if let Some(info) = self.targets.borrow().get(t) {
            return *info;
        }
        let exact = match exact_target_exists(self.conn, t) {
            Ok(exact) => exact,
            Err(e) => {
                self.fail("looking up a target id", e);
                false
            }
        };
        let resolved = !exact
            && match hygiene_target_resolves(self.conn, self.namespace, t) {
                Ok(resolved) => resolved,
                Err(e) => {
                    self.fail("resolving a target", e);
                    false
                }
            };
        let info = HygieneTarget { exact, resolved };
        self.targets.borrow_mut().insert(t.to_string(), info);
        info
    }

    fn unique_prefix(&self, t: &str) -> bool {
        if t.len() < 7 {
            return false;
        }
        let q = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id STARTS WITH '{}' RETURN m.metadata",
            escape_ladybug_string(self.namespace),
            escape_ladybug_string(t)
        );
        match self.conn.query(&q) {
            Ok(res) => {
                let mut live = 0usize;
                for row in res {
                    let row = match row.row_result() {
                        Ok(row) => row,
                        Err(e) => {
                            // Disposition: mirror this query's failure handling (record the failure).
                            self.fail("looking up ids by prefix", e);
                            return false;
                        }
                    };
                    if !hygiene_meta_archived(&format!("{}", row[0])) {
                        live += 1;
                        if live > 1 {
                            break;
                        }
                    }
                }
                live == 1
            }
            Err(e) => {
                self.fail("looking up ids by prefix", e);
                false
            }
        }
    }

    fn edge_exists(&self, from: &str, to: &str, rel: &'static str) -> bool {
        let q = format!(
            "MATCH (a:Memory {{id: '{}'}})-[r:{rel}]->(b:Memory {{id: '{}'}}) RETURN a.id LIMIT 1",
            escape_ladybug_string(from),
            escape_ladybug_string(to)
        );
        match self.conn.query(&q) {
            Ok(mut res) => match res.next() {
                // A row that fails to materialize is not proof the edge exists:
                // fail closed the same way a failed query does.
                Some(row) => row.row_result().map(|_| true).unwrap_or_else(|e| {
                    self.fail("looking up an edge", e);
                    true
                }),
                None => false,
            },
            Err(e) => {
                self.fail("looking up an edge", e);
                true
            }
        }
    }
}

/// Whether row metadata marks the row archived.
fn hygiene_meta_archived(meta_str: &str) -> bool {
    serde_json::from_str::<Value>(meta_str)
        .ok()
        .and_then(|m| m.get("archived").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// Plans the repair of one row from data already in memory, and appends the
/// statements it needs to `out`. Nothing here touches the database.
fn plan_hygiene_row(
    row: &HygieneRow,
    namespace: &str,
    view: &dyn HygieneView,
    out: &mut Vec<HygieneWrite>,
) {
    let (id, mtype, loc) = (&row.id, &row.mtype, &row.loc);
    let safe = escape_ladybug_string(namespace);
    // Metadata that does not read as an object is left alone: rewriting it from `{}` would erase whatever it held.
    let Some(mut meta) = self::hygiene_meta::parse_hygiene_meta(&row.meta_str) else {
        return;
    };
    let mut shape_changed = false;
    let mut dangling_changed = false;
    // (a) rule source. A usable source is a non-empty string or object
    // (`crate::traits::has_source`); "N/A" is a placeholder. Reading it as a
    // string alone used to overwrite structured origins with the location.
    if mtype == "rule" {
        let src = meta.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let usable = crate::traits::has_source(&meta) && src != "N/A";
        if !usable {
            // `source` is published to mesh peers and exported, so an
            // absolute location (the author's machine) is not copied there.
            let val = if !loc.is_empty() && loc != "N/A" && !crate::paths::is_absolute_any(loc) {
                loc.clone()
            } else {
                "legacy-rule".to_string()
            };
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("source".to_string(), Value::String(val));
                shape_changed = true;
            }
        }
    }
    // (a2) procedure trigger repair
    if mtype == "procedure" {
        let trigger = meta.get("trigger").and_then(|v| v.as_str()).unwrap_or("");
        let is_valid = !trigger.is_empty()
            && (trigger == "session-start"
                || trigger == "before-edit"
                || trigger == "after-mutation"
                || trigger.starts_with("every-n-sessions:")
                || trigger.starts_with("every-n-days:"));
        if !is_valid {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert(
                    "trigger".to_string(),
                    Value::String("session-start".to_string()),
                );
                shape_changed = true;
            }
        }
        if meta
            .get("remaining_fires")
            .and_then(|v| v.as_u64())
            .is_none()
        {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert(
                    "remaining_fires".to_string(),
                    Value::Number(serde_json::Number::from(5)),
                );
                shape_changed = true;
            }
        }
    }
    // (a3) task memory repair: backfill metadata.task defaults
    if mtype == "task" {
        let task_meta = meta.get("task").cloned();
        let mut task_obj = if let Some(Value::Object(obj)) = task_meta {
            obj.clone()
        } else {
            serde_json::Map::new()
        };
        let mut task_changed = false;
        if !task_obj.contains_key("status")
            || task_obj
                .get("status")
                .and_then(|v| v.as_str())
                .is_none_or(|s| {
                    !(s == "open" || s == "in_progress" || s == "blocked" || s == "done")
                })
        {
            task_obj.insert("status".to_string(), Value::String("open".to_string()));
            task_changed = true;
        }
        if task_obj.get("priority").is_none()
            || !task_obj
                .get("priority")
                .is_some_and(|v| v.as_u64().is_some_and(|_| true))
        {
            task_obj.insert(
                "priority".to_string(),
                Value::Number(serde_json::Number::from(2)),
            );
            task_changed = true;
        }
        if !task_obj.contains_key("task_type") {
            task_obj.insert("task_type".to_string(), Value::String("task".to_string()));
            task_changed = true;
        }
        if task_changed
            || meta.get("task").is_none()
            || !meta.get("task").is_some_and(|v| v.is_object())
        {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("task".to_string(), Value::Object(task_obj));
                shape_changed = true;
            }
        }
    }
    // (a4) blank content: backfill from title, then location, then "legacy"
    let mut content_backfill: Option<String> = None;
    let structural = matches!(
        mtype.as_str(),
        "file"
            | "directory"
            | "markdown"
            | "symbol"
            | "code_ast"
            | "doc_section"
            | "freshness_flag"
            | "guard_event"
    );
    let backfill_text = |meta: &Value| {
        meta.get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                meta.get("location")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "N/A")
            })
            .unwrap_or_else(|| "legacy".to_string())
    };
    if row.content_empty && !structural {
        content_backfill = Some(backfill_text(&meta));
    }
    if (row.content_empty && mtype == "fact")
        || (row.content_empty
            && !mtype.is_empty()
            && mtype != "rule"
            && mtype != "procedure"
            && mtype != "task")
    {
        content_backfill = Some(backfill_text(&meta));
    }
    // (b) dangling refs in edge arrays, and edges that should exist
    let mut archived_refs: Vec<String> = meta
        .get("archived_refs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut unresolvable = Vec::new();
    let mut edges: Vec<String> = Vec::new();
    for k in &HYGIENE_EDGE_KEYS {
        let Some(arr) = meta.get(*k).and_then(|v| v.as_array()).cloned() else {
            continue;
        };
        let mut kept = Vec::new();
        for item in &arr {
            let Some(t) = item.as_str() else {
                kept.push(item.clone());
                continue;
            };
            if t == "samples" || t == "total" {
                unresolvable.push(t.to_string());
                continue;
            }
            let known = view.is_known(t);
            let info = view.target(t);
            let exists = known || info.exact || info.resolved || view.unique_prefix(t);
            if !exists {
                unresolvable.push(t.to_string());
                continue;
            }
            kept.push(item.clone());
            if known || info.exact {
                let rel_table = match *k {
                    "governs" => "GOVERNS",
                    "related_to" | "relates_to" => "RELATES_TO",
                    "contained_by" => "CONTAINS",
                    "extracted_from" => "EXTRACTED_FROM",
                    "depends_on" => "DEPENDS_ON",
                    _ => "RELATES_TO",
                };
                let (from_id, to_id) = if *k == "contained_by" {
                    (t, id.as_str())
                } else {
                    (id.as_str(), t)
                };
                if !view.edge_exists(from_id, to_id, rel_table) {
                    let safe_self = escape_ladybug_string(id);
                    edges.push(format!(
                        "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{}', r.valid_from = 0, r.valid_to = 0, r.generation = 0, r.extractor = 'upsert', r.confidence = 1.0, r.evidence_id = '{}', r.origin = 'local'",
                        escape_ladybug_string(from_id),
                        escape_ladybug_string(to_id),
                        non_quarantine_predicate("a"),
                        non_quarantine_predicate("b"),
                        rel_table,
                        safe,
                        safe_self
                    ));
                }
            }
        }
        if kept.len() != arr.len() {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert(k.to_string(), Value::Array(kept));
                dangling_changed = true;
            }
        }
    }
    if !unresolvable.is_empty() {
        archived_refs.extend(unresolvable);
        if let Some(obj) = meta.as_object_mut() {
            obj.insert(
                "archived_refs".to_string(),
                Value::Array(
                    archived_refs
                        .iter()
                        .map(|s| Value::String(s.clone()))
                        .collect(),
                ),
            );
        }
        dangling_changed = true;
    }
    out.extend(edges.into_iter().map(HygieneWrite::Edge));
    if shape_changed || dangling_changed || content_backfill.is_some() {
        let has_backfill = content_backfill.is_some();
        out.push(HygieneWrite::Row {
            id: id.clone(),
            meta_q: format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' AND m.metadata = '{}' SET m.metadata = '{}' RETURN m.id",
                safe, escape_ladybug_string(id), escape_ladybug_string(&row.meta_str), escape_ladybug_string(&meta.to_string())
            ),
            // Conditional on the blank content that was read: an edit made
            // since then must not be overwritten by the placeholder.
            content_q: content_backfill.map(|text| format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' AND m.content = '{}' SET m.content = '{}' RETURN m.id",
                safe, escape_ladybug_string(id), escape_ladybug_string(&row.content), escape_ladybug_string(&text)
            )),
            shape: shape_changed || has_backfill,
            dangling: dangling_changed,
        });
    }
}

/// Whether a declared target resolves to a row in `ns` the way a write would
/// resolve it (active generation, suffix forms), not only by its literal id.
/// The hygiene repair uses it in its candidate pass and again, from fresh data,
/// in the write turn.
fn hygiene_target_resolves(conn: &Connection, ns: &str, t: &str) -> Result<bool> {
    let ns_prefix = format!("{}{}", ns, crate::parser::ingest::NAMESPACE_SEPARATOR);
    let declared = if let Some(stripped) = t.strip_prefix(&ns_prefix) {
        stripped
    } else if !t.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
        t
    } else {
        return Ok(false);
    };
    match resolve_target_on_write(conn, ns, declared) {
        crate::traits::TargetResolution::Resolved(_) => Ok(true),
        crate::traits::TargetResolution::Failed(e) => Err(anyhow::anyhow!("resolving {t}: {e}")),
        _ => Ok(false),
    }
}

/// Repairs `ids` from what the database holds now, inside the caller's single
/// write turn.
///
/// The turn holds the store's one lock (`with_conn` and `write_with_deadline`
/// share it) and the database file lock keeps every other process out, so
/// nothing can change between the reads and the writes here. Every input to the
/// plan is read in the turn, from keyed lookups: the rows, which of their edge
/// targets exist, which resolve, and which edges are already stored. That makes
/// the repair correct without trusting any earlier read: a row that stopped
/// needing repair is skipped, one edited or archived since is judged as it is
/// now, and one that started needing repair is left for the next run. If any
/// read fails the plan is discarded and nothing is written.
fn hygiene_repair_chunk(
    conn: &Connection,
    namespace: &str,
    ids: &[String],
) -> Result<(usize, usize)> {
    let safe_ns = escape_ladybug_string(namespace);

    // 1. The rows as they are now, one keyed read each. Archived rows are not
    // repaired.
    let mut rows: Vec<HygieneRow> = Vec::new();
    for id in ids {
        let res = conn.query(&format!(
            "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{safe_ns}' RETURN m.id, m.memory_type, m.location, m.content, m.metadata",
            escape_ladybug_string(id)
        ))?;
        for row in res {
            let row = row.row_result()?;
            let meta_str = format!("{}", row[4]);
            if hygiene_meta_archived(&meta_str) {
                continue;
            }
            rows.push(HygieneRow {
                id: format!("{}", row[0]),
                mtype: format!("{}", row[1]),
                loc: format!("{}", row[2]),
                content: format!("{}", row[3]),
                content_empty: format!("{}", row[3]).trim().is_empty(),
                meta_str,
            });
        }
    }

    // 2. Plan from the live view.
    let view = LiveView::new(conn, namespace);
    let mut writes: Vec<HygieneWrite> = Vec::new();
    for row in &rows {
        plan_hygiene_row(row, namespace, &view, &mut writes);
    }
    if let Some(failure) = view.failed.borrow().clone() {
        return Err(anyhow::anyhow!(
            "hygiene repair could not read what it plans from; nothing was written: {failure}"
        ));
    }

    // 3. Write it.
    let (mut shape_n, mut dangling_n) = (0usize, 0usize);
    for w in &writes {
        match w {
            HygieneWrite::Edge(q) => {
                if let Err(e) = conn.query(q) {
                    tracing::debug!("hygiene edge merge note: {e}");
                }
            }
            HygieneWrite::Row {
                id,
                meta_q,
                content_q,
                shape,
                dangling,
            } => {
                if let Some(q) = content_q {
                    match conn.query(q) {
                        Err(e) => {
                            tracing::warn!("hygiene repair: content write failed for {id}: {e}");
                            continue;
                        }
                        Ok(mut res) => {
                            if res.next().map(|r| r.row_result()).transpose()?.is_none() {
                                continue;
                            }
                        }
                    }
                }
                match conn.query(meta_q) {
                    Err(e) => {
                        tracing::warn!("hygiene repair: metadata write failed for {id}: {e}");
                        continue;
                    }
                    Ok(mut res) => {
                        if res.next().map(|r| r.row_result()).transpose()?.is_none() {
                            continue;
                        }
                    }
                }
                shape_n += *shape as usize;
                dangling_n += *dangling as usize;
            }
        }
    }
    Ok((shape_n, dangling_n))
}

/// SQL predicate excluding the reserved recovery namespace for one row
/// variable. Every target-resolution and edge-creation site applies this same
/// boundary, so a quarantined row is never an ordinary graph endpoint (#7).
fn non_quarantine_predicate(var: &str) -> String {
    format!(
        "({var}.namespace IS NULL OR {var}.namespace <> '{}')",
        escape_ladybug_string(QUARANTINE_NAMESPACE)
    )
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

/// The node an own-namespace `ns::path` target (never a pinned `ns::G::path`)
/// binds on write: the node the write-time rewrite resolved it to, else the
/// active generation's node for that path. Only a generation node of that same
/// path is accepted; `None` leaves the caller's exact-id lookup, which a store
/// from before generations answers with its legacy row.
fn bind_unpinned_own_target(
    conn: &Connection,
    namespace: &str,
    declared: &str,
    rewritten: &std::collections::HashMap<String, String>,
) -> Option<String> {
    if !is_unpinned_own_target(namespace, declared) {
        return None;
    }
    // A suffix match or a bare id elsewhere is not this target: it must be
    // the same logical path in some generation.
    let same_path = |candidate: &str| {
        crate::parser::ingest::unpinned_target(candidate).as_deref() == Some(declared)
    };
    let path = crate::parser::ingest::own_namespace_path(namespace, declared)?;
    if let Some(resolved) = rewritten.get(declared) {
        if same_path(resolved) && matches!(exact_target_exists(conn, resolved), Ok(true)) {
            return Some(resolved.clone());
        }
    }
    match resolve_target_on_write(conn, namespace, path) {
        crate::traits::TargetResolution::Resolved(found) if same_path(&found) => Some(found),
        _ => None,
    }
}

/// A caller-guaranteed exact target is looked up verbatim in this namespace.
/// Path/suffix inference could bind a different node that shares the logical
/// path, which is exactly what `exact_edge_targets` asks to avoid.
fn exact_target_in_namespace_exists(conn: &Connection, namespace: &str, id: &str) -> Result<bool> {
    let query = format!(
        "MATCH (b:Memory) WHERE b.namespace = '{}' AND b.id = '{}' RETURN b.id LIMIT 1",
        escape_ladybug_string(namespace),
        escape_ladybug_string(id)
    );
    let mut rows = conn.query(&query)?;
    Ok(rows.next().map(|r| r.row_result()).transpose()?.is_some())
}

/// The generation currently active for one source (`0` = none published).
fn active_generation_of_source(conn: &Connection, namespace: &str, source_key: &str) -> u64 {
    let key = crate::parser::ingest::generation_key(namespace, source_key);
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.id = '{}' RETURN g.active_generation",
        escape_ladybug_string(&key)
    );
    match conn.query(&query) {
        Ok(mut rows) => match rows.next() {
            Some(row) => match row.row_result() {
                Ok(row) => format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as u64,
                Err(e) => {
                    // Disposition: mirror this query's failure handling (warn, report none).
                    tracing::warn!(
                        "active_generation_of_source query failed for ({namespace}, {source_key}): {e}"
                    );
                    0
                }
            },
            None => 0,
        },
        Err(e) => {
            tracing::warn!(
                "active_generation_of_source query failed for ({namespace}, {source_key}): {e}"
            );
            0
        }
    }
}

/// The most recently published generation for a namespace across all sources.
/// Used to resolve a declared edge target on write, where the source is not
/// carried: the latest tree is the best available answer. A query that cannot
/// run reports `0` rather than failing, so resolution degrades to "no
/// generation" instead of erroring out of a write it is only trying to guide.
fn active_generation_of(conn: &Connection, namespace: &str) -> u64 {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.active_generation",
        escape_ladybug_string(namespace)
    );
    match conn.query(&query) {
        Ok(rows) => {
            let mut latest: u64 = 0;
            for row in rows {
                let row = match row.row_result() {
                    Ok(row) => row,
                    Err(e) => {
                        // Disposition: mirror this query's failure handling (warn, report none).
                        tracing::warn!("active_generation_of query failed for {namespace}: {e}");
                        return 0;
                    }
                };
                if let Ok(g) = format!("{}", row[0]).parse::<i64>() {
                    if g > 0 {
                        latest = latest.max(g as u64);
                    }
                }
            }
            latest
        }
        Err(e) => {
            tracing::warn!("active_generation_of query failed for {namespace}: {e}");
            0
        }
    }
}

/// The set of active generations for a namespace, one per source that has
/// published. Read surfaces (`list`, `export_graph`) drop rows from a
/// superseded generation against this set.
fn active_generations_of(conn: &Connection, namespace: &str) -> std::collections::HashSet<u64> {
    match active_generations_checked(conn, namespace) {
        Ok(gens) => gens,
        Err(e) => {
            tracing::warn!("active_generations_of query failed: {e}");
            std::collections::HashSet::new()
        }
    }
}

/// Fallible active-generation read for destructive operations.
///
/// A read surface can degrade to "no generations" when the query fails; a
/// delete cannot: an empty set would make every generation look superseded.
/// `delete_generation`/`prune_generations` use this and propagate the error.
fn active_generations_checked(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.active_generation",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let generation = active_generation_pointer_of(&row[0], namespace)?;
        if generation > 0 {
            gens.insert(generation);
        }
    }
    Ok(gens)
}

/// One active-generation pointer. The query already filters `> 0`, so a
/// non-numeric value is corruption, not an absent pointer: skipping it would
/// hide a generation and make its rows look superseded. Zero means "no active
/// pointer" and is the only non-positive value accepted.
fn active_generation_pointer_of(value: &lbug::Value, namespace: &str) -> Result<u64> {
    let raw = format!("{value}");
    match raw.parse::<i64>() {
        Ok(generation) if generation > 0 => Ok(generation as u64),
        Ok(_) => Ok(0),
        Err(_) => anyhow::bail!(
            "active_generations_checked: unreadable active_generation in namespace '{namespace}': {value:?}"
        ),
    }
}

/// Parse one snapshot generation, failing closed on anything that is not a
/// plain integer: a non-numeric string, a typed NULL, or a value wider than
/// i64. Never defaults to zero, which would disable the ABA check.
fn snapshot_generation_of(value: &lbug::Value, namespace: &str) -> Result<i64> {
    format!("{value}").parse::<i64>().map_err(|_| {
        anyhow::anyhow!(
            "active-generation snapshot has an unreadable active_generation in namespace '{namespace}': {value:?}"
        )
    })
}

/// Row-pinned active-generation snapshot for ABA-safe bracketing.
///
/// Returns sorted `(source_key, active_generation, publication_version)` rows.
/// `publication_version` changes on every write that moves the IngestGeneration
/// active pointer (publish, advance CAS, rollback/abort restore, and a recovery
/// advance that actually moves it), so an A→B→A flip that restores the same
/// active generation number is still detected. A recovery pass that only
/// reconciles leftovers moves the legacy alias and quarantines bare rows, not
/// this pointer, so it leaves the stamp alone -- the claim is scoped to the
/// snapshot pointer, not to every write the publication path makes.
fn active_generation_snapshot_of(
    conn: &Connection,
    namespace: &str,
) -> Result<Vec<(String, u64, u64)>> {
    // Deliberately no `active_generation > 0` in the query: that filter would
    // silently hide a corrupt (NULL, negative, unreadable) generation before
    // the validator ever saw it. Exactly zero means "no active pointer" and is
    // skipped below; everything else is validated or fails closed.
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' \
         RETURN g.source_key, g.active_generation, g.publication_version",
        escape_ladybug_string(namespace)
    );
    let mut out = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        if row.len() < 3 {
            anyhow::bail!(
                "active-generation snapshot row for namespace '{namespace}' has {} column(s), expected 3",
                row.len()
            );
        }
        // A corrupt or missing value must fail the bracket, never be skipped
        // or read as zero: skipping hides a source, and zero disables the
        // publication-version ABA check.
        let generation = snapshot_generation_of(&row[1], namespace)?;
        if generation == 0 {
            // No active pointer for this row: an explicit "none", not a
            // corrupt value. The namespace counter row legitimately carries an
            // empty source key and no stamp, so nothing else is validated.
            continue;
        }
        // Typed first: a NULL column is NULL regardless of how it formats. The
        // empty key is the only other missing form; a source literally named
        // "null" in any case is a legitimate name, not a missing value.
        let source_is_null = matches!(&row[0], lbug::Value::Null(_));
        let source_key = format!("{}", row[0]);
        if source_is_null || source_key.is_empty() {
            anyhow::bail!(
                "active-generation snapshot has a missing source_key for generation {generation} in namespace '{namespace}': {:?}",
                row[0]
            );
        }
        if generation < 0 {
            anyhow::bail!(
                "active-generation snapshot has a nonpositive active_generation for source '{source_key}' in namespace '{namespace}': {generation}"
            );
        }
        let version = format!("{}", row[2])
            .parse::<i64>()
            .ok()
            .filter(|version| *version > 0)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "active-generation snapshot has an unreadable or nonpositive publication_version for source '{source_key}' generation {generation} in namespace '{namespace}': {:?} (the store-open migration repairs a nonpositive stamp at the next open)",
                    row[2]
                )
            })?;
        out.push((source_key, generation as u64, version as u64));
    }
    out.sort();
    Ok(out)
}

/// Each source's recorded previous generation (the rollback target).
#[cfg(test)]
fn previous_generations_of(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' RETURN g.previous_generation",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        if let Ok(g) = format!("{}", row[0]).parse::<i64>() {
            if g > 0 {
                gens.insert(g as u64);
            }
        }
    }
    Ok(gens)
}

/// Published source pointers: `(source_key, active_generation,
/// previous_generation)`. `previous_generation` is 0 for a store upgraded from
/// before the column existed, or for a source that has published once.
#[cfg(test)]
fn ingest_pointers_of(conn: &Connection, namespace: &str) -> Result<Vec<(String, u64, u64)>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.source_key, g.active_generation, g.previous_generation",
        escape_ladybug_string(namespace)
    );
    let mut out = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let source = format!("{}", row[0]);
        let active = format!("{}", row[1]).parse::<i64>().unwrap_or(0).max(0) as u64;
        let previous = format!("{}", row[2]).parse::<i64>().unwrap_or(0).max(0) as u64;
        if active > 0 {
            out.push((source, active, previous));
        }
    }
    Ok(out)
}

/// The generations an ingest has allocated but not published or aborted.
///
/// One `StagingGeneration` row per in-flight ingest, so overlapping ingests of
/// one source are both protected (a scalar on the pointer row would lose the
/// older one). Publish/abort delete only their own generation's row. A staged
/// generation is not superseded, so retention must never prune it: the ingest
/// would publish a pointer onto deleted rows.
#[cfg(test)]
fn staging_generations_of(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    staging_generations_at(conn, namespace, chrono::Utc::now().timestamp())
}

/// A staging marker older than this is treated as abandoned: the process died
/// between `begin_generation` and publish/abort. Long enough for a real
/// ingest, short enough that a crash does not make a generation unprunable
/// forever.
pub(crate) const STAGING_TTL_SECS: i64 = 24 * 60 * 60;

#[cfg(test)]
fn staging_generations_at(
    conn: &Connection,
    namespace: &str,
    now: i64,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' RETURN s.generation, s.base_generation, s.created_at",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let created_at = format!("{}", row[2]).parse::<i64>().unwrap_or(0);
        if now.saturating_sub(created_at) > STAGING_TTL_SECS {
            continue;
        }
        for index in [0usize, 1usize] {
            if let Ok(g) = format!("{}", row[index]).parse::<i64>() {
                if g > 0 {
                    gens.insert(g as u64);
                }
            }
        }
    }
    Ok(gens)
}

#[cfg(test)]
fn clear_abandoned_staging(conn: &Connection, namespace: &str, now: i64) -> Result<()> {
    let cutoff = now.saturating_sub(STAGING_TTL_SECS);
    let query = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.created_at < {cutoff} DELETE s",
        escape_ladybug_string(namespace)
    );
    conn.query(&query)?;
    Ok(())
}

/// The active generation per source plus the namespace-wide active set and the
/// max active generation among non-`"docs"` sources.
///
/// Unlike `active_generations_of` (a flat `HashSet` across all `source_key`
/// rows), this keeps the `source_key -> active_gen` mapping so a row can be
/// validated against the source that actually owns it. Two worktrees of one
/// namespace ingest at different times, so `IngestGeneration` holds multiple
/// rows per namespace (e.g. `source_key = "docs" -> 3`, `source_key = "dirA" ->
/// 5`); a `doc_section` row must match *its* source's active generation, not
/// just any active generation in the namespace.
///
/// A failed read warns and counts as no pointers: a partial set would let
/// generation filters hide current rows or expose superseded ones. Production
/// readers use [`checked_generations_by_source_of`] instead.
#[cfg(test)]
pub(crate) fn active_generations_by_source_of(
    conn: &Connection,
    namespace: &str,
) -> GenerationsBySource {
    checked_generations_by_source_of(conn, namespace).unwrap_or_else(|e| {
        tracing::warn!("active_generations_by_source_of query failed: {e}");
        GenerationsBySource::default()
    })
}

type GenerationsBySource = (
    HashMap<String, i64>,
    std::collections::HashSet<i64>,
    Option<i64>,
);

/// [`active_generations_by_source_of`], with a failed read reported as such.
pub(crate) fn checked_generations_by_source_of(
    conn: &Connection,
    namespace: &str,
) -> Result<GenerationsBySource> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.source_key, g.active_generation",
        escape_ladybug_string(namespace)
    );
    let mut by_source = HashMap::new();
    let mut active_set = std::collections::HashSet::new();
    let mut max_non_doc: Option<i64> = None;
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let source_key = format!("{}", row[0]);
        let gen = match format!("{}", row[1]).parse::<i64>() {
            Ok(g) if g > 0 => g,
            _ => continue,
        };
        by_source.insert(source_key.clone(), gen);
        active_set.insert(gen);
        if source_key != "docs" {
            max_non_doc = Some(max_non_doc.unwrap_or(0).max(gen));
        }
    }
    Ok((by_source, active_set, max_non_doc))
}

/// Row filter for generation-scoped reads (`search_inner`, `list`, SPARQL
/// projection). Returns `Some(full_id)` when the row is reachable and `None`
/// when it belongs to a superseded generation or another namespace.
///
/// - Unscoped rows (`split_scoped_id == None`) — normative `rule`/`fact`/
///   `decision`/`procedure` and legacy AST ids — are always kept.
/// - Scoped rows are kept only against their owning source's active
///   generation. The source is `metadata.source_key`, else the ingest
///   identity's `worktree_id`; a source with no pointer falls back to the
///   namespace set. `doc_section` rows fall back to the namespace's `docs`
///   pointer (or any active doc generation when no pointer exists).
/// - Deduplication of equal `bare_id` across active generations (keep highest
///   `gen`) is the caller's job; this predicate is stateless per row.
pub(crate) fn is_active_scoped_row(
    id: &str,
    namespace: &str,
    memory_type: &str,
    metadata: &Value,
    by_source: &HashMap<String, i64>,
    active_set: &std::collections::HashSet<i64>,
    max_non_doc_gen: Option<i64>,
) -> Option<String> {
    is_active_scoped_row_with_source(
        id,
        namespace,
        memory_type,
        row_source_key(metadata),
        by_source,
        active_set,
        max_non_doc_gen,
    )
}

fn is_active_scoped_row_with_source(
    id: &str,
    namespace: &str,
    memory_type: &str,
    source_key: Option<&str>,
    by_source: &HashMap<String, i64>,
    active_set: &std::collections::HashSet<i64>,
    _max_non_doc_gen: Option<i64>,
) -> Option<String> {
    let Some((scoped_ns, gen, _bare_id)) = split_scoped_id(id) else {
        // Unscoped (normative or legacy): always reachable.
        return Some(id.to_string());
    };
    if scoped_ns != namespace {
        return None;
    }
    let gen_i = gen as i64;
    if by_source.is_empty() && active_set.is_empty() {
        // No generation table entries yet: nothing is superseded.
        return Some(id.to_string());
    }
    let keep = if let Some(source_key) = source_key {
        // Explicit source pointer: the row must equal that source's active
        // generation. A source with no pointer (a pre-source-split store
        // whose single namespace pointer is keyed by the empty source) falls
        // back to the namespace set, exactly as a row without a stamp does.
        match by_source.get(source_key) {
            Some(&active) => active == gen_i,
            None => active_set.contains(&gen_i),
        }
    } else if memory_type == "doc_section" {
        // `doc_section` rows without an explicit `source_key`: match the docs
        // pointer when present, otherwise any active doc generation.
        if let Some(&docs_gen) = by_source.get("docs") {
            docs_gen == gen_i
        } else {
            active_set.contains(&gen_i)
        }
    } else if by_source.is_empty() {
        active_set.contains(&gen_i)
    } else {
        by_source.iter().any(|(k, &g)| k != "docs" && g == gen_i)
    };
    if keep {
        Some(id.to_string())
    } else {
        None
    }
}

/// A namespace's active generations, read once, for deciding which rows a
/// reader may see. Wraps `active_generations_by_source_of` and
/// `is_active_scoped_row` so a reader does not carry their three loose values
/// and a seven-argument call (`list_rows`, `generation_summary`).
pub(crate) struct ActiveGenerations {
    by_source: HashMap<String, i64>,
    active_set: std::collections::HashSet<i64>,
    max_code_gen: Option<i64>,
}

impl ActiveGenerations {
    #[cfg(test)]
    pub(crate) fn read(conn: &Connection, namespace: &str) -> Self {
        Self::of(active_generations_by_source_of(conn, namespace))
    }

    /// For a caller that keeps what it filters with the answer, as an index
    /// load does: a failed read is an error, not "no pointers".
    fn read_checked(conn: &Connection, namespace: &str) -> Result<Self> {
        checked_generations_by_source_of(conn, namespace).map(Self::of)
    }

    fn of((by_source, active_set, max_code_gen): GenerationsBySource) -> Self {
        Self {
            by_source,
            active_set,
            max_code_gen,
        }
    }

    /// Same rule as `is_active_scoped_row`: false for a row of a superseded
    /// generation or another namespace.
    pub(crate) fn reaches(
        &self,
        id: &str,
        namespace: &str,
        memory_type: &str,
        metadata: &Value,
    ) -> bool {
        self.reaches_source(id, namespace, memory_type, row_source_key(metadata))
    }

    /// The predicate with the row's source already resolved. Lexical documents
    /// carry the source (from the ingest identity) instead of full metadata.
    pub(crate) fn reaches_source(
        &self,
        id: &str,
        namespace: &str,
        memory_type: &str,
        source_key: Option<&str>,
    ) -> bool {
        is_active_scoped_row_with_source(
            id,
            namespace,
            memory_type,
            source_key,
            &self.by_source,
            &self.active_set,
            self.max_code_gen,
        )
        .is_some()
    }

    /// No pointer rows at all: `is_active_scoped_row` keeps every scoped row
    /// (nothing can be superseded yet), so no query-level filter may run.
    pub(crate) fn is_empty(&self) -> bool {
        self.by_source.is_empty() && self.active_set.is_empty()
    }

    /// The namespace's active generations as the `u64` values the Tantivy
    /// generation field stores. Used as the query-level superset filter.
    pub(crate) fn active_generations_u64(&self) -> HashSet<u64> {
        self.active_set
            .iter()
            .filter(|&&generation| generation > 0)
            .map(|&generation| generation as u64)
            .collect()
    }
}

/// The source a row belongs to, for the generation predicate: the explicit
/// `source_key` when a writer set one, else the ingest identity's worktree
/// (the same value `parser::ingest::source_key_for` stores in the pointer
/// table), else `None` (the namespace-set fallback).
pub(crate) fn row_source_key(metadata: &Value) -> Option<&str> {
    metadata
        .get("source_key")
        .and_then(|v| v.as_str())
        .or_else(|| {
            metadata
                .get("source_identity")
                .and_then(|v| v.get("worktree_id"))
                .and_then(|v| v.as_str())
        })
}

/// Normative memory types that the recall path reserves result slots for.
/// Stated once here so the search ranker and the task gate can agree on the
/// same predicate (see the FEATURE-4 provenance contract in `src/traits.rs`).
const NORMATIVE_MEMORY_TYPES: [&str; 6] =
    ["rule", "fact", "decision", "procedure", "thesis", "concept"];

/// Relevance floor (similarity) below which a normative candidate is eligible
/// for a reserved search slot. Scores are distances (lower = better, [0.0, 1.0]
/// normalized in hybrid / cosine-L2 in default mode), so the similarity floor
/// maps to a maximum distance of `MAX_NORMATIVE_DISTANCE`.
const NORMATIVE_RELEVANCE_FLOOR: f32 = 0.20;
const MAX_NORMATIVE_DISTANCE: f32 = 1.0 - NORMATIVE_RELEVANCE_FLOOR;

/// Maximum normative slots reserved in a search result, capped at half the
/// limit rounded up so structural evidence always keeps at least half the slots.
fn normative_slot_limit(limit: usize) -> usize {
    usize::min(3, limit.div_ceil(2))
}

/// Two-pool slot reservation (`neurostrata-5xjo` §4.3), backed by the formally
/// verified `crate::formal_kernel::allocate_hybrid_slots` allocator:
/// 1. Primary Normative Quota (`normative_slot_limit(limit)`) for `DirectMatch`
///    normative rows (`rule`, `fact`, `decision`, `procedure`) passing `MAX_NORMATIVE_DISTANCE`.
/// 2. Graph-Expansion Quota for graph-expanded rows
///    (`OneHop`, `EpisodeSibling`, `Governs2hop`), prioritizing `GOVERNS` edges.
/// 3. Remaining Slots filled in ascending hybrid distance order across all leftover
///    candidates, deduplicated by logical ID (`bare_id_of`).
pub fn reserve_normative_and_expansion_slots(
    candidates: Vec<SearchResult>,
    limit: usize,
) -> Vec<SearchResult> {
    if limit == 0 {
        return Vec::new();
    }
    let mut deduped: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    let mut seen_logical: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in candidates {
        let logical = bare_id_of(&r.id).unwrap_or_else(|| r.id.clone());
        if seen_logical.insert(logical) {
            deduped.push(r);
        }
    }

    let mut normative_primaries: Vec<SearchResult> = Vec::new();
    let mut expansions: Vec<SearchResult> = Vec::new();
    let mut other_primaries: Vec<SearchResult> = Vec::new();

    for r in deduped {
        let is_direct = crate::traits::is_direct_match(&r.evidence);
        let is_expansion = !is_direct
            && r.evidence.as_ref().is_some_and(|evs| {
                evs.iter().any(|e| {
                    matches!(
                        e.kind,
                        crate::traits::EvidenceKind::OneHop
                            | crate::traits::EvidenceKind::EpisodeSibling
                            | crate::traits::EvidenceKind::Governs2hop
                    )
                })
            });
        if is_expansion {
            expansions.push(r);
        } else if is_direct
            && NORMATIVE_MEMORY_TYPES.contains(&r.payload.memory_type.as_str())
            && r.score <= MAX_NORMATIVE_DISTANCE
        {
            normative_primaries.push(r);
        } else {
            other_primaries.push(r);
        }
    }

    // Prioritize GOVERNS rules and lower hybrid distance within the expansion pool.
    expansions.sort_by(|a, b| {
        let a_gov = a.evidence.as_ref().is_some_and(|evs| {
            evs.iter().any(|e| {
                e.kind == crate::traits::EvidenceKind::Governs2hop
                    || e.path.iter().any(|edge| edge.relation == "GOVERNS")
            })
        });
        let b_gov = b.evidence.as_ref().is_some_and(|evs| {
            evs.iter().any(|e| {
                e.kind == crate::traits::EvidenceKind::Governs2hop
                    || e.path.iter().any(|edge| edge.relation == "GOVERNS")
            })
        });
        b_gov
            .cmp(&a_gov)
            .then_with(|| a.score.total_cmp(&b.score))
            .then_with(|| a.id.cmp(&b.id))
    });

    let alloc = crate::formal_kernel::allocate_hybrid_slots(
        limit as u32,
        normative_primaries.len() as u32,
        expansions.len() as u32,
        other_primaries.len() as u32,
    );

    let mut norm_iter = normative_primaries.into_iter();
    let mut exp_iter = expansions.into_iter();
    let mut reserved: Vec<SearchResult> = Vec::with_capacity(limit);

    for r in norm_iter.by_ref().take(alloc.normative_taken as usize) {
        reserved.push(r);
    }
    for r in exp_iter.by_ref().take(alloc.expansion_taken as usize) {
        reserved.push(r);
    }

    let mut leftover: Vec<SearchResult> = Vec::new();
    leftover.extend(norm_iter);
    leftover.extend(other_primaries);
    leftover.extend(exp_iter);
    leftover.sort_by(|a, b| a.score.total_cmp(&b.score).then_with(|| a.id.cmp(&b.id)));

    reserved.extend(leftover.into_iter().take(alloc.remaining_taken as usize));
    reserved.sort_by(|a, b| a.score.total_cmp(&b.score).then_with(|| a.id.cmp(&b.id)));
    reserved
}

/// Reserve up to `normative_slot_limit(limit)` slots for normative memories
/// (`rule`/`fact`/`decision`/`procedure`) that pass `MAX_NORMATIVE_DISTANCE`,
/// filling remaining slots up to `limit` from `non_normative` (and any leftover
/// normative candidates when `non_normative` has fewer than `remaining` items).
fn reserve_normative_slots(candidates: Vec<SearchResult>, limit: usize) -> Vec<SearchResult> {
    if limit < 3 {
        return candidates.into_iter().take(limit).collect();
    }
    let normative_limit = normative_slot_limit(limit);
    let mut normative: Vec<SearchResult> = Vec::new();
    let mut non_normative: Vec<SearchResult> = Vec::new();
    for r in candidates {
        let is_normative = NORMATIVE_MEMORY_TYPES.contains(&r.payload.memory_type.as_str())
            && r.score <= MAX_NORMATIVE_DISTANCE;
        if is_normative {
            normative.push(r);
        } else {
            non_normative.push(r);
        }
    }
    let mut reserved: Vec<SearchResult> = Vec::new();
    let mut normative_iter = normative.into_iter();
    for r in normative_iter.by_ref().take(normative_limit) {
        reserved.push(r);
    }
    let remaining = limit.saturating_sub(reserved.len());
    reserved.extend(non_normative.into_iter().take(remaining));
    if reserved.len() < limit {
        let extra = limit - reserved.len();
        reserved.extend(normative_iter.take(extra));
    }
    reserved
}

/// The bare (logical) id inside a generation-scoped id, or `None` for unscoped
/// rows. Used to deduplicate the same logical target across generations.
fn bare_id_of(id: &str) -> Option<String> {
    split_scoped_id(id).map(|(_, _, bare)| bare)
}

/// The bare ids in `kept` (bare id -> (generation, index), as a filtered
/// `list_rows_where` scan kept them) that a newer reachable generation of the
/// namespace also holds. The unfiltered list keeps that newer row instead, so
/// the filtered list must not return the older one.
///
/// With generation pointers a reachable row's generation is one of the active
/// ones, so the twins are keyed lookups of `kept x newer active generations`,
/// not a second scan. Without pointers every scoped row is reachable, so the
/// scoped ids are read (ids only).
fn bare_ids_with_a_newer_active_twin(
    conn: &Connection,
    namespace: &str,
    kept: &HashMap<String, (u64, usize)>,
    by_source: &HashMap<String, i64>,
    active_set: &HashSet<i64>,
    max_code_gen: Option<i64>,
) -> Result<HashSet<String>> {
    let safe_ns = escape_ladybug_string(namespace);
    let mut shadowed = HashSet::new();
    if by_source.is_empty() && active_set.is_empty() {
        let prefix = escape_ladybug_string(&crate::parser::ingest::qualified_id(namespace, ""));
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{prefix}' RETURN m.id"
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            if let Some((ns, generation, bare)) = split_scoped_id(&id) {
                if ns == namespace && kept.get(&bare).is_some_and(|&(g, _)| generation > g) {
                    shadowed.insert(bare);
                }
            }
        }
        return Ok(shadowed);
    }
    let candidates: Vec<String> = kept
        .iter()
        .flat_map(|(bare, &(generation, _))| {
            active_set
                .iter()
                .filter(move |&&g| g > 0 && g as u64 > generation)
                .map(move |&g| {
                    crate::parser::ingest::generation_scoped_id(namespace, g as u64, bare)
                })
        })
        .collect();
    for chunk in candidates.chunks(500) {
        let ids = chunk
            .iter()
            .map(|id| format!("'{}'", escape_ladybug_string(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id IN [{ids}] RETURN m.id, m.memory_type, m.metadata"
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            let memory_type = format!("{}", row[1]);
            let metadata: Value = parse_metadata_or_warn(&format!("{}", row[2]), "metadata");
            if is_active_scoped_row(
                &id,
                namespace,
                &memory_type,
                &metadata,
                by_source,
                active_set,
                max_code_gen,
            )
            .is_some()
            {
                if let Some(bare) = bare_id_of(&id) {
                    shadowed.insert(bare);
                }
            }
        }
    }
    Ok(shadowed)
}

/// The active `(namespace, generation)` pairs across every namespace, for the
/// whole-graph read surface (`export_graph`). A generation-scoped node whose
/// pair is absent was superseded by a later publish and is dropped.
fn all_active_generations(conn: &Connection) -> std::collections::HashSet<(String, u64)> {
    let query = "MATCH (g:IngestGeneration) WHERE g.active_generation > 0 RETURN g.namespace, g.active_generation";
    let mut pairs = std::collections::HashSet::new();
    match conn.query(query) {
        Ok(rows) => {
            for row in rows {
                let row = match row.row_result() {
                    Ok(row) => row,
                    Err(e) => {
                        // A row that fails to materialize reports the same empty
                        // state as a failed query: a partial pair set would let
                        // generation filters hide current rows or expose
                        // superseded ones.
                        tracing::warn!("all_active_generations query failed: {e}");
                        return std::collections::HashSet::new();
                    }
                };
                let ns = if let lbug::Value::String(s) = &row[0] {
                    s.clone()
                } else {
                    continue;
                };
                if let Ok(g) = format!("{}", row[1]).parse::<i64>() {
                    if g > 0 {
                        pairs.insert((ns, g as u64));
                    }
                }
            }
        }
        Err(e) => {
            tracing::warn!("all_active_generations query failed: {e}");
        }
    }
    pairs
}

/// Namespace prefix of a qualified id (`ns::path` / `ns::G::path`).
fn known_id_namespace(id: &str) -> &str {
    id.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
        .map(|(namespace, _)| namespace)
        .unwrap_or(id)
}

/// Deterministic candidate for several ids sharing one (namespace, path):
/// prefer a generation-scoped id, then the lowest generation, then the
/// lexicographically smallest id. Row-return order never decides the target.
fn known_path_candidate<'a>(current: &'a str, candidate: &'a str) -> &'a str {
    fn rank(id: &str) -> (u8, u64, &str) {
        match crate::parser::ingest::split_scoped_id(id) {
            Some((_, generation, _)) => (0, generation, id),
            None => (1, u64::MAX, id),
        }
    }
    if rank(candidate) < rank(current) {
        candidate
    } else {
        current
    }
}

/// The ids a namespace actually holds, indexed so a declaration can be resolved
/// without scanning them.
///
/// Node ids became repository-relative, so a memory written when ingestion
/// produced absolute ids declares `C:/proj/src/foo.rs` and matches nothing now.
/// Its tail still identifies the file, so a declaration ending in `/<id>`
/// resolves to that id, and a suffix matching more than one node is left alone.
///
/// That rule is unchanged. Asking it of every known id in turn was the problem:
/// O(declarations x nodes) comparisons with a `format!` allocation per
/// comparison, on the path that runs at the end of every ingest. A declaration
/// has only as many path suffixes as it has separators, so looking each of
/// those up answers the same question in a handful of hashes however large the
/// namespace grows.
pub struct KnownIds<'a> {
    ids: std::collections::HashSet<&'a str>,
    /// Qualified ids indexed by the bare path inside them, so a rule naming
    /// `src/lib.rs` finds `NeuroStrata::src/lib.rs` without scanning. A path
    /// held by more than one namespace is recorded as ambiguous and resolves to
    /// neither: a GOVERNS edge into another project's file is worse than none.
    /// A path held by several generations of one namespace keeps the
    /// deterministic lowest-generation candidate (F0181) so a plain target is
    /// classified as Declared rather than Orphaned.
    by_path: std::collections::HashMap<&'a str, Option<&'a str>>,
    /// Qualified ids indexed by (namespace, logical path), so `ns::path` (a
    /// rule target stored without a generation) resolves only to a node of
    /// that namespace. Several generations of one namespace keep the
    /// deterministic lowest-generation candidate (F0181); a namespace never
    /// resolves to another namespace's path.
    by_ns_path: std::collections::HashMap<(&'a str, &'a str), Option<&'a str>>,
    /// The generation scope the caller asked for. One scope enum built through
    /// [`KnownIds::for_scope`], so consumers share construction while stating
    /// their policy explicitly instead of ad-hoc filtering.
    generation_scope: GenerationScope<'a>,
    /// The mention candidate map, derived once on first use. Rebuilding it
    /// per memory was O(memories x ids) on the edge-replay pass.
    candidates_cache: std::sync::OnceLock<std::collections::HashMap<String, String>>,
}

/// How [`KnownIds`] scopes generation numbers.
///
/// Generation numbers are per source (#746 F0160), so the two consumers
/// deliberately use different scopes:
///
/// - Relink uses [`GenerationScope::SourceActive`] over one source's rows: a
///   declaration relinked for a source must attach only to that source's
///   published generation, never to another source's row at another generation.
/// - Doctor/AC4 classification uses [`GenerationScope::NamespacePinned`] over
///   the namespace's live generation set: it classifies targets across every
///   source in the namespace, and pins still-live generations so a declaration
///   is not rebound onto another source's newer row.
///
/// Both scopes are built through [`KnownIds::for_scope`], the single shared
/// construction point; callers choose the scope that matches their ownership
/// boundary.
#[derive(Clone, Copy)]
pub enum GenerationScope<'a> {
    /// No filter: tests and callers that already narrowed their ids.
    Unpinned,
    /// Only one source's active published generation is reachable; unscoped
    /// ids and rows from other sources or generations are not. Callers pass
    /// the ids already filtered to that source (see relink).
    SourceActive(u64),
    /// Only generations in the namespace-wide live set are reachable.
    /// `settled` says the set is the complete truth: an empty settled set
    /// filters every generation-scoped id, while an empty unsettled set keeps
    /// the legacy no-filter behavior (the caller had no pin to give).
    NamespacePinned {
        active_generations: &'a std::collections::HashSet<u64>,
        settled: bool,
    },
}

impl crate::mention::SymbolIndex for KnownIds<'_> {
    /// The candidate map the detector needs is already memoized on the
    /// index, so it is handed back instead of re-derived per memory.
    fn cached_candidates(&self) -> Option<std::collections::HashMap<String, String>> {
        Some(self.mention_candidates())
    }
}

impl<'a> KnownIds<'a> {
    /// Index every id. A bare path is reachable exactly as-is; a qualified or
    /// generation-scoped id is reachable by its logical path. No generation
    /// filter: used by tests and by callers that have already narrowed the set.
    pub fn new(ids: impl IntoIterator<Item = &'a str>) -> Self {
        Self::for_scope(ids, GenerationScope::Unpinned)
    }

    /// Index only one source's active generation nodes. Callers must pass the
    /// rows scoped to that source; a generation-scoped id whose generation is
    /// not `active_gen` is left out, and so is any id that is not
    /// generation-scoped at all (a rule/task UUID, or a pre-generation
    /// qualified id) -- only that source's published generation is reachable.
    /// This is relink's `GenerationScope::SourceActive` policy (#746 F0160).
    pub fn active(ids: impl IntoIterator<Item = &'a str>, active_gen: u64) -> Self {
        Self::for_scope(ids, GenerationScope::SourceActive(active_gen))
    }

    /// Index every id except a generation-scoped id whose generation is not in
    /// `active_generations`, and never treat a declaration whose generation is
    /// still active as superseded.
    ///
    /// A superseded generation's rows remain in the store as history and are
    /// unreachable through edge resolution, so they must not count as live
    /// targets. Pinning also keeps `resolve` from rebinding a declaration that
    /// is *not* superseded onto another source's newer row: generation numbers
    /// are per source, so a higher number alone proves nothing (#632). This is
    /// classification's `GenerationScope::NamespacePinned` policy (#746 F0160).
    ///
    /// Non-scoped ids (rules, tasks, UUIDs, legacy qualified ids) are indexed
    /// exactly as [`KnownIds::new`] indexes them. This is the settled form, so
    /// an empty set really means "no active generations" and every
    /// generation-scoped id is history. Use it only after a bracketed
    /// snapshot: a caller with no pin must use [`KnownIds::new`], whose empty
    /// set keeps the legacy no-filter behavior.
    pub fn pinned_settled(
        ids: impl IntoIterator<Item = &'a str>,
        active_generations: &'a std::collections::HashSet<u64>,
    ) -> Self {
        Self::for_scope(
            ids,
            GenerationScope::NamespacePinned {
                active_generations,
                settled: true,
            },
        )
    }

    /// Shared construction point for every [`KnownIds`] scope. Relink passes
    /// [`GenerationScope::SourceActive`] and classification passes
    /// [`GenerationScope::NamespacePinned`]; see [`GenerationScope`] for why
    /// their policies deliberately differ.
    pub fn for_scope(ids: impl IntoIterator<Item = &'a str>, scope: GenerationScope<'a>) -> Self {
        Self::build(ids, scope)
    }

    fn build(ids: impl IntoIterator<Item = &'a str>, scope: GenerationScope<'a>) -> Self {
        let mut id_set: std::collections::HashSet<&'a str> = std::collections::HashSet::new();
        let mut by_path: std::collections::HashMap<&'a str, Option<&'a str>> =
            std::collections::HashMap::new();
        let mut by_ns_path: std::collections::HashMap<(&'a str, &'a str), Option<&'a str>> =
            std::collections::HashMap::new();

        for id in ids.into_iter().filter(|id| !id.is_empty()) {
            match scope {
                GenerationScope::SourceActive(active) => {
                    match crate::parser::ingest::split_scoped_id(id) {
                        Some((_, gen, _)) => {
                            if gen != active {
                                continue; // a stale generation is not reachable
                            }
                        }
                        // Not generation-scoped: not part of any active generation.
                        None => continue,
                    }
                }
                GenerationScope::NamespacePinned {
                    active_generations: generations,
                    settled,
                } => {
                    if settled || !generations.is_empty() {
                        if let Some((_, gen, _)) = crate::parser::ingest::split_scoped_id(id) {
                            if !generations.contains(&gen) {
                                continue; // history, not a live target
                            }
                        }
                    }
                }
                GenerationScope::Unpinned => {}
            }

            id_set.insert(id);
            // Only namespace- (or generation-) scoped ids are indexed by their
            // logical path; a bare id stays reachable exactly as-is.
            if id.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                let path = crate::parser::ingest::logical_path_of(id);
                if let Some((namespace, _)) =
                    id.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
                {
                    if !path.is_empty() {
                        match by_ns_path.entry((namespace, path)) {
                            std::collections::hash_map::Entry::Vacant(slot) => {
                                slot.insert(Some(id));
                            }
                            std::collections::hash_map::Entry::Occupied(mut slot) => {
                                // F0181: several generations of one namespace keep
                                // a deterministic candidate (lowest generation,
                                // then smallest id) instead of collapsing to None
                                // (which misclassifies as Orphaned) or depending on
                                // row-return order.
                                if let Some(existing) = *slot.get() {
                                    slot.insert(Some(known_path_candidate(existing, id)));
                                }
                            }
                        }
                    }
                }
                if !path.is_empty() {
                    match by_path.entry(path) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(Some(id));
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot) => {
                            if let Some(existing) = *slot.get() {
                                if known_id_namespace(existing) == known_id_namespace(id) {
                                    // F0181: same-namespace generations keep a
                                    // deterministic candidate; row order from the
                                    // store never decides the worktree.
                                    slot.insert(Some(known_path_candidate(existing, id)));
                                } else {
                                    // A path held by two namespaces stays
                                    // ambiguous: a GOVERNS edge into another
                                    // project's file is worse than none.
                                    slot.insert(None);
                                }
                            }
                        }
                    }
                }
            }
        }

        Self {
            ids: id_set,
            by_path,
            by_ns_path,
            generation_scope: scope,
            candidates_cache: std::sync::OnceLock::new(),
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Iterate the indexed ids (for mention candidate derivation).
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.ids.iter().copied()
    }

    /// Build the mention candidate map (candidate string -> symbol id),
    /// memoized: repeated calls share one derivation.
    pub fn mention_candidates(&self) -> std::collections::HashMap<String, String> {
        self.candidates_cache
            .get_or_init(|| crate::mention::build_candidates(self))
            .clone()
    }

    /// Finds the node a declaration means, when it does not name one exactly.
    pub fn resolve(&self, declared: &str) -> Option<String> {
        // Trailing slashes name a directory the same way the path without
        // one does; the ingested node id carries no trailing slash.
        let declared = declared.trim_end_matches('/');
        // Deliberately before normalisation: an id stored with backslashes is
        // still matched by naming it exactly, as it always was.
        if self.ids.contains(declared) {
            return Some(declared.to_string());
        }

        let declared = declared.replace('\\', "/");

        // An id qualified by its namespace is LONGER than the declaration that
        // names it: a rule says `src/lib.rs`, the id is `NeuroStrata::src/lib.rs`.
        // That is the common case now, so it is asked first. A path held by two
        // namespaces was indexed as ambiguous and resolves to neither.
        if let Some(found) = self.by_path.get(declared.as_str()) {
            return found.map(str::to_string);
        }

        // A rule target stored without a generation (`ns::path`) names the
        // same logical path in whichever generation is indexed. A generation-
        // scoped declaration (`ns::G::path`) keeps its generation: it is pinned
        // when it resolves exactly, and only a *superseded* one (the row it
        // names was pruned) is remapped onto the newer row for the same logical
        // path (#556). A declaration naming a newer or unknown generation is
        // not superseded and must not silently rebind onto an older row.
        if let Some((namespace, rest)) =
            declared.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
        {
            if !namespace.contains('/') {
                if let Some((scoped_ns, declared_gen, bare)) =
                    crate::parser::ingest::split_scoped_id(&declared)
                {
                    match self.by_ns_path.get(&(scoped_ns.as_str(), bare.as_str())) {
                        Some(Some(found)) => {
                            let found_gen = crate::parser::ingest::split_scoped_id(found)
                                .map(|(_, generation, _)| generation);
                            // A declaration whose own generation is still
                            // active is not superseded, whatever number the
                            // found row carries: generation numbers are per
                            // source, so a higher one may belong to another
                            // source entirely. Rebinding would point this
                            // source's edge at that source's row (#632).
                            let declaration_is_pinned = match self.generation_scope {
                                GenerationScope::NamespacePinned {
                                    active_generations: generations,
                                    ..
                                } => generations.contains(&declared_gen),
                                GenerationScope::SourceActive(_) | GenerationScope::Unpinned => {
                                    false
                                }
                            };
                            if declaration_is_pinned {
                                return None;
                            }
                            // `None` means the indexed row predates generation
                            // scoping: there is no generation to compare, so the
                            // historical remap stands.
                            if found_gen.is_none_or(|found_gen| declared_gen < found_gen) {
                                return Some((*found).to_string());
                            }
                            return None;
                        }
                        Some(None) => return None,
                        None => {}
                    }
                } else if let Some(found) = self.by_ns_path.get(&(namespace, rest)) {
                    return found.map(str::to_string);
                }
                // Ids became qualified in the same change that made them
                // repository-relative, so a qualified declaration is never a
                // legacy absolute path. A suffix of it names a different file.
                return None;
            }
        }

        // The other direction: a declaration longer than the id it means, which
        // is a legacy absolute path naming a file the graph already holds.
        //
        // Its suffix can name that file two ways. Before migrating it is an id
        // (`src/lib.rs`); after doctor's migration, a re-ingest, it is the path
        // inside a qualified id (`NeuroStrata::src/lib.rs`). Checking only ids
        // meant every absolute declaration lost its edge at exactly the step
        // the migration tells people to take.
        let mut only: Option<&str> = None;
        for (separator, _) in declared.match_indices('/') {
            let suffix = &declared[separator + 1..];
            let mut hits: Vec<&str> = Vec::new();
            if let Some(id) = self.ids.get(suffix) {
                hits.push(id);
            }
            match self.by_path.get(suffix) {
                Some(Some(qualified)) => hits.push(qualified),
                // Held by more than one namespace: ambiguous, as above.
                Some(None) => return None,
                None => {}
            }
            for id in hits {
                if only.is_some() {
                    // A suffix matching more than one node is ambiguous, and a
                    // wrong edge is worse than a missing one.
                    return None;
                }
                only = Some(id);
            }
        }
        only.map(|id| id.to_string())
    }
}

/// One edge a memory asks for, read off its metadata.
#[derive(Debug, PartialEq, Clone)]
pub struct EdgeSpec {
    pub rel_type: &'static str,
    pub target_id: String,
    pub declaration_index: usize,
    /// true for `self -> target`, false for `target -> self`. Containment reads
    /// the other way round: the parent contains the child, not the reverse.
    pub points_at_target: bool,
}

/// Maps metadata arrays onto the three edge tables. `related_to` is a semantic
/// link, `contained_by` is structure (directory to file to symbol), and
/// `governs` connects a rule to the code it constrains -- the edge that lets an
/// architectural memory be found from the file it applies to.
pub fn edge_specs(metadata: &serde_json::Value) -> Vec<EdgeSpec> {
    let payload = crate::traits::MemoryPayload {
        content: String::new(),
        user_id: String::new(),
        memory_type: String::new(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: metadata.clone(),
    };
    parse_edge_specs(&payload).0
}

/// Whether a row's edges bind only literal ids (`exact_edge_targets`) AND the
/// row carries verified vault/system provenance (`vault_source == true`).
/// Provenance is required so caller-supplied metadata cannot opt out of AC4
/// resolution; only trusted vault-sync rows get exact-target semantics.
pub fn has_exact_edge_targets(metadata: &serde_json::Value) -> bool {
    let exact = metadata
        .get("exact_edge_targets")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let vault = metadata
        .get("vault_source")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    exact && vault
}

/// F0549: legacy exact-only vault row shape (exact_edge_targets=true but no
/// verified vault_source provenance). Explicitly defined so sync/normalize legs
/// do not confuse it with trusted vault-provenance exact rows.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_legacy_exact_only_vault_row(metadata: &serde_json::Value) -> bool {
    metadata
        .get("exact_edge_targets")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        && metadata
            .get("vault_source")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
}

/// Agent name label used by the VaultLD importer path (informational, NOT trust).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const VAULT_IMPORTER_AGENT: &str = "NeuroStrata-VaultLD";
/// Internal-only capability marker proving a write came from the trusted vault
/// importer path. Public entry points strip it; only internal vault-sync code
/// may set it. Store trust is based on this marker, not the spoofable
/// `agent_name` string (F0547/F0548/F0556).
pub(crate) const TRUSTED_VAULT_IMPORT_MARKER: &str = "_ns_trusted_vault_import";

fn is_trusted_vault_import(metadata: &serde_json::Value) -> bool {
    metadata
        .get(TRUSTED_VAULT_IMPORT_MARKER)
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Whether metadata claims trusted vault provenance (either stamp).
fn metadata_claims_vault_provenance(metadata: &serde_json::Value) -> bool {
    metadata
        .get("vault_source")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        || metadata
            .get("exact_edge_targets")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

/// Strip caller-controlled vault provenance/capability markers in place.
///
/// F0555 write-path census (metadata-writing entry points that accept caller
/// payload metadata): `upsert()` honors only the trusted importer marker inside
/// the write transaction (F0553); `commit_action_batch()` unconditionally strips
/// all vault provenance and the marker because no kinetic action batch is a
/// trusted vault importer path; `write_machine_record()` (append/put) enforces
/// it before its write turn. `increment_metadata_counter()` mutates a single
/// counter key and does not accept caller vault provenance stamps.
/// Relocate/migration rewrites preserve existing row metadata rather than
/// minting new caller-supplied vault stamps.
fn strip_vault_provenance(metadata: &mut serde_json::Value) {
    if let Some(obj) = metadata.as_object_mut() {
        obj.remove("exact_edge_targets");
        obj.remove("vault_source");
        obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
    }
}

/// Source coordinates shared by every declaration on one row.
///
/// `upsert` reads them from the payload being written; a rebind reads the same
/// fields back from the stored row, so both paths compute the same evidence id
/// for the same declaration.
/// A graph edge with its source, validity window, generation, extractor and
/// optional provenance, as read from a relationship table.
type ProvenancedEdge = (String, String, String, Option<crate::rdf::EdgeProvenance>);

struct EdgeProvenanceSource {
    file: Option<String>,
    content_hash: Option<String>,
    line_start: Option<i64>,
    line_end: Option<i64>,
    /// The location's original line text, kept for the evidence id so it
    /// round-trips a non-range spelling unchanged.
    line_label: String,
}

impl EdgeProvenanceSource {
    fn from_row(metadata: &Value, location: &str, location_lines: &str, content: &str) -> Self {
        let file = metadata
            .get("absolute_path")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                if location.trim().is_empty() {
                    None
                } else {
                    Some(location.to_string())
                }
            });
        let content_hash = metadata
            .get("file_sha256")
            .or_else(|| metadata.get("span_sha256"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                use sha2::{Digest, Sha256};
                let mut hasher = Sha256::new();
                hasher.update(content.as_bytes());
                Some(hex::encode(hasher.finalize()))
            });
        let lines = (if location_lines.trim().is_empty() {
            None
        } else {
            Some(location_lines)
        })
        .or_else(|| metadata.get("location_lines").and_then(Value::as_str));
        let (line_start, line_end) = match lines {
            Some(s) if !s.trim().is_empty() => {
                let parts: Vec<&str> = s.split('-').collect();
                let start = parts.first().and_then(|p| p.trim().parse::<i64>().ok());
                let end = parts
                    .get(1)
                    .and_then(|p| p.trim().parse::<i64>().ok())
                    .or(start);
                (start, end)
            }
            _ => (None, None),
        };
        Self {
            file,
            content_hash,
            line_start,
            line_end,
            line_label: location_lines.trim().to_string(),
        }
    }
}

/// Normalize an evidence path for dedup: a one-hop undirected relation's endpoints are sorted; a directed relation is order-sensitive.
fn norm_path(
    edges: &[crate::traits::EvidenceEdge],
    kind: &crate::traits::EvidenceKind,
) -> Vec<(String, String, String)> {
    let relations = &crate::traits::memory_vocabulary()["relations"];
    edges
        .iter()
        .map(|e| {
            if *kind == crate::traits::EvidenceKind::OneHop
                && relations[e.relation.as_str()]["direction"] == "undirected"
            {
                let (a, b) = if e.source <= e.target {
                    (e.source.clone(), e.target.clone())
                } else {
                    (e.target.clone(), e.source.clone())
                };
                (a, e.relation.clone(), b)
            } else {
                (e.source.clone(), e.relation.clone(), e.target.clone())
            }
        })
        .collect()
}

/// A Cypher float-array literal for `vector`. There is no native bind in
/// lbug 0.20.4, so vectors are spelled into the query; every element is
/// written with a decimal point (0 as 0.0) because the ARRAY_DISTANCE binder
/// refuses a pure-integer array.
fn cypher_float_array(vector: &[f32]) -> String {
    let elements: Vec<String> = vector
        .iter()
        .map(|f| {
            let s = format!("{}", f);
            if s.contains('.') || s.contains('e') || s.contains('E') {
                s
            } else {
                format!("{}.0", s)
            }
        })
        .collect();
    format!("[{}]", elements.join(","))
}

pub(crate) fn escape_ladybug_string(s: &str) -> String {
    s.replace("\\", "\\\\").replace("'", "\\'")
}

/// Validates a Cypher relation (edge) type name before it is interpolated
/// into a query string. Relation types are compile-time constants today, but
/// this guard prevents a future code path that accepts user-supplied relation
/// names from becoming a Cypher-injection vector. Returns `true` only for
/// names matching `^[A-Z][A-Z0-9_]*$`.
fn is_valid_relation_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// How many edges go into one relinking statement. The pairs are written into
/// the query text, so this is what bounds how large that text can get.
const RELINK_BATCH: usize = 500;

/// Citations are keyed by relationship type first: one head may declare two
/// relationships to the same target, and each binding has its own citation.
type EdgeCitations = std::collections::HashMap<
    &'static str,
    std::collections::HashMap<(String, String), (String, Value)>,
>;

struct EdgeReplay<'a> {
    namespace: &'a str,
    generation: u64,
    now: i64,
    extractor: &'a str,
    /// Present for a vault declaration: the binding and its citation share an
    /// evidence id and the extractor reconciliation owns.
    citations: Option<&'a EdgeCitations>,
}

/// Replays one relationship type in a couple of statements instead of one per
/// edge.
///
/// The obvious spelling is a single UNWIND driving MERGE, which would say "link
/// these unless they are linked already" in one statement. lbug 0.15.3 cannot
/// run it: MERGE inside an UNWIND pipeline fails with an internal
/// `invalid unordered_map<K, T> key`, while the same UNWIND with MATCH, or the
/// same MERGE without UNWIND, both succeed. So the pairs that already exist are
/// read back and subtracted here, which makes CREATE safe and keeps the
/// statement count independent of the number of edges.
///
/// It also reports the truth. The loop this replaces counted statements that
/// did not error -- including every one whose MATCH found nothing -- so an
/// ingest that linked nothing still announced hundreds of relinked edges.
fn create_missing_edges(
    conn: &Connection,
    rel_type: &str,
    pairs: &[(String, String)],
    replay: &EdgeReplay<'_>,
) -> Result<usize> {
    let safe_extractor = escape_ladybug_string(replay.extractor);
    if !is_valid_relation_name(rel_type) {
        anyhow::bail!(
            "invalid relation name for Cypher interpolation: {:?}",
            rel_type
        );
    }
    let existing = conn.query(&format!(
        "MATCH (x:Memory)-[:{}]->(y:Memory) RETURN x.id, y.id",
        rel_type
    ))?;

    let mut present = std::collections::HashSet::new();
    for row in existing {
        let row = row.row_result()?;
        present.insert((format!("{}", row[0]), format!("{}", row[1])));
    }

    // The same edge can be declared by both ends, and CREATE would honour each
    // declaration separately, so the batch is deduplicated as well.
    let mut missing = Vec::new();
    for pair in pairs {
        if !present.contains(pair) {
            present.insert(pair.clone());
            missing.push(pair);
        }
    }

    let citations = replay.citations.and_then(|by_rel| by_rel.get(rel_type));
    let mut created = 0usize;
    // The bindings this statement actually materialised. Provenance may be
    // stamped only for these: a quarantined (or otherwise absent) endpoint
    // makes the row produce nothing, and claiming the citation anyway would
    // record an edge that does not exist (#7).
    let mut actually_created: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for chunk in missing.chunks(RELINK_BATCH) {
        // A cited chunk is the vault replay path: every endpoint was already
        // checked against the namespace id set, so the edge carries the same
        // evidence id as the citation written below.
        let cited =
            citations.is_some_and(|by_pair| chunk.iter().all(|pair| by_pair.contains_key(*pair)));
        let list = chunk
            .iter()
            .map(|pair| {
                if cited {
                    let entry = &citations
                        .and_then(|by_pair| by_pair.get(*pair))
                        .expect("cited chunk")
                        .1;
                    format!(
                        "{{f: '{}', t: '{}', e: '{}'}}",
                        escape_ladybug_string(&pair.0),
                        escape_ladybug_string(&pair.1),
                        escape_ladybug_string(
                            entry
                                .get("evidence_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                        )
                    )
                } else {
                    format!(
                        "{{f: '{}', t: '{}'}}",
                        escape_ladybug_string(&pair.0),
                        escape_ladybug_string(&pair.1)
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(", ");

        // Both ends must exist and be ordinary rows; a rule naming a file the
        // ingester never reached still produces nothing, exactly as before.
        // `#7`: a quarantined endpoint is not an ordinary row either, so the
        // non-quarantine predicate belongs in the same MATCH that binds them.
        let safe_ns = escape_ladybug_string(replay.namespace);
        let evidence = if cited { ", evidence_id: e.e" } else { "" };
        let query = format!(
            "UNWIND [{}] AS e MATCH (a:Memory {{id: e.f}}), (b:Memory {{id: e.t}}) WHERE {} AND {} CREATE (a)-[:{} {{source: '{}', valid_from: {}, valid_to: 0, generation: {}, extractor: '{}', confidence: 1.0, origin: 'local'{}}} ]->(b) RETURN a.id, b.id",
            list,
            non_quarantine_predicate("a"),
            non_quarantine_predicate("b"),
            rel_type, safe_ns, replay.now, replay.generation, safe_extractor, evidence
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let pair = (format!("{}", row[0]), format!("{}", row[1]));
            if actually_created.insert(pair) {
                created += 1;
            }
        }
    }

    if let Some(by_pair) = citations {
        // The edge and its citation are one fact: only a replay that actually
        // created the binding stamps its provenance.
        let mut by_declarer: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        for pair in &missing {
            if !actually_created.contains(*pair) {
                continue;
            }
            if let Some((declaring_id, entry)) = by_pair.get(*pair) {
                by_declarer
                    .entry(declaring_id.clone())
                    .or_default()
                    .push(entry.clone());
            }
        }
        let safe_ns = escape_ladybug_string(replay.namespace);
        for (declaring_id, entries) in by_declarer {
            let safe_id = escape_ladybug_string(&declaring_id);
            let read = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' RETURN m.metadata"
            );
            let mut rows = conn.query(&read)?;
            let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
                continue;
            };
            let lbug::Value::String(meta_str) = &row[0] else {
                continue;
            };
            let Ok(mut meta) = serde_json::from_str::<Value>(meta_str) else {
                continue;
            };
            let Some(obj) = meta.as_object_mut() else {
                continue;
            };
            let sources = obj
                .entry("edge_sources".to_string())
                .or_insert_with(|| serde_json::json!([]));
            if !sources.is_array() {
                *sources = serde_json::json!([]);
            }
            let sources = sources.as_array_mut().expect("array");
            let before = sources.len();
            for entry in entries {
                let cited = sources.iter().any(|existing| {
                    existing.get("rel_type") == entry.get("rel_type")
                        && existing.get("extractor") == entry.get("extractor")
                        && existing.get("resolved_target") == entry.get("resolved_target")
                });
                if !cited {
                    sources.push(entry);
                }
            }
            if sources.len() != before {
                if let Ok(new_meta) = serde_json::to_string(&meta) {
                    let update = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' SET m.metadata = '{}'",
                        escape_ladybug_string(&new_meta)
                    );
                    conn.query(&update)?;
                }
            }
        }
    }

    Ok(created)
}

/// Deletes the `upsert`-owned edges and citations of one declaration that its
/// current keep set no longer names. Shared with replay so the reconciliation
/// runs inside the caller's write turn instead of opening a nested one.
fn reconcile_declared_edges_on(
    conn: &Connection,
    namespace: &str,
    id: &str,
    rel_type: &str,
    keep: &[String],
) -> Result<usize> {
    // A caller that cannot name a real relation could interpolate arbitrary
    // Cypher into the label position.
    if !is_valid_relation_name(rel_type) {
        anyhow::bail!("invalid relation name for edge reconciliation: {rel_type}");
    }
    let safe_ns = escape_ladybug_string(namespace);
    let safe_id = escape_ladybug_string(id);
    // `upsert` is the only provenance this reconciler owns: mention
    // links are refreshed by their own pass, and hand-authored edges
    // have no declaration to reconcile against.
    let mut stale_query = format!(
        "MATCH (a:Memory {{id: '{safe_id}'}})-[r:{rel_type}]->(b:Memory) \
         WHERE a.namespace = '{safe_ns}' AND r.extractor = 'upsert'"
    );
    if !keep.is_empty() {
        let keep_list = keep
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        stale_query.push_str(&format!(" AND NOT b.id IN [{keep_list}]"));
    }
    stale_query.push_str(" RETURN b.id");
    let mut stale = Vec::new();
    for row in conn.query(&stale_query)? {
        let row = row.row_result()?;
        stale.push(format!("{}", row[0]));
    }
    if !stale.is_empty() {
        let stale_list = stale
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        let delete_query = format!(
            "MATCH (a:Memory {{id: '{safe_id}'}})-[r:{rel_type}]->(b:Memory) \
             WHERE a.namespace = '{safe_ns}' AND r.extractor = 'upsert' \
             AND b.id IN [{stale_list}] AND {} DELETE r",
            non_quarantine_predicate("b")
        );
        conn.query(&delete_query)?;
    }
    // Import preserves `edge_sources`, and `upsert` replaces it only
    // for a nonempty declaration, so a removed link leaves provenance
    // that cites a deleted edge. Retire that entry with the edge.
    let keep_set: std::collections::HashSet<&str> = keep.iter().map(String::as_str).collect();
    let meta_query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
         RETURN m.metadata"
    );
    let mut rows = conn.query(&meta_query)?;
    if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
        if let lbug::Value::String(meta_str) = &row[0] {
            if let Ok(mut meta) = serde_json::from_str::<serde_json::Value>(meta_str) {
                let mut changed = false;
                if let Some(sources) = meta.get_mut("edge_sources").and_then(|v| v.as_array_mut()) {
                    let before = sources.len();
                    sources.retain(|source| {
                        let owns_edge = source.get("rel_type").and_then(|v| v.as_str())
                            == Some(rel_type)
                            && source.get("extractor").and_then(|v| v.as_str()) == Some("upsert")
                            && source.get("orientation").and_then(|v| v.as_str())
                                == Some("self_to_target");
                        if !owns_edge {
                            return true;
                        }
                        source
                            .get("resolved_target")
                            .and_then(|v| v.as_str())
                            .map(|target| keep_set.contains(target))
                            .unwrap_or(true)
                    });
                    changed = sources.len() != before;
                }
                if changed {
                    if let Ok(new_meta) = serde_json::to_string(&meta) {
                        let update_query = format!(
                            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                             SET m.metadata = '{}'",
                            escape_ladybug_string(&new_meta)
                        );
                        conn.query(&update_query)?;
                    }
                }
            }
        }
    }
    Ok(stale.len())
}

/// Removes one parent -> child `CONTAINS` edge, with both endpoints scoped to
/// `namespace`, and retires the child's `edge_sources` citation for it.
///
/// A task move rewrites the child's `contained_by`, and `upsert` only replaces
/// `edge_sources` for a nonempty declaration -- so clearing a parent would
/// leave both the edge and its provenance behind. The delete names the old
/// parent and the child together, so the parent's other edges (and another
/// namespace's rows) are never touched.
fn reconcile_contains_parents_on(
    conn: &Connection,
    namespace: &str,
    child: &str,
    keep: &[String],
) -> Result<usize> {
    let safe_ns = escape_ladybug_string(namespace);
    let safe_child = escape_ladybug_string(child);
    // Find upsert-owned CONTAINS edges into this child within the same
    // namespace; parents not in `keep` are stale after a parent move/retry.
    let mut stale_query = format!(
        "MATCH (a:Memory {{namespace: '{safe_ns}'}})-[r:CONTAINS]->(b:Memory {{id: '{safe_child}', namespace: '{safe_ns}'}}) \
         WHERE r.extractor = 'upsert'"
    );
    if !keep.is_empty() {
        let keep_list = keep
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        stale_query.push_str(&format!(" AND NOT a.id IN [{keep_list}]"));
    }
    stale_query.push_str(" RETURN a.id");
    let mut stale = Vec::new();
    for row in conn.query(&stale_query)? {
        let row = row.row_result()?;
        stale.push(format!("{}", row[0]).trim_matches('"').to_string());
    }
    if stale.is_empty() {
        return Ok(0);
    }

    let stale_list = stale
        .iter()
        .map(|t| format!("'{}'", escape_ladybug_string(t)))
        .collect::<Vec<_>>()
        .join(", ");
    let endpoints = format!(
        "(a:Memory {{namespace: '{safe_ns}'}})-[r:CONTAINS]->(b:Memory {{id: '{safe_child}', namespace: '{safe_ns}'}})"
    );
    let mut rows = conn.query(&format!(
        "MATCH {endpoints} WHERE r.extractor = 'upsert' AND a.id IN [{stale_list}] RETURN count(r)"
    ))?;
    let removed = rows
        .next()
        .map(|row| row.row_result())
        .transpose()?
        .map(|row| format!("{}", row[0]).parse::<usize>().unwrap_or(0))
        .unwrap_or(0);
    if removed > 0 {
        conn.query(&format!(
            "MATCH {endpoints} WHERE r.extractor = 'upsert' AND a.id IN [{stale_list}] DELETE r"
        ))?;
    }

    // The entry `upsert` writes for a `contained_by` declaration lives on the
    // declaring (child) row: CONTAINS, upsert, target_to_self, resolved to the
    // parent. Retire entries whose resolved target is no longer kept.
    let meta_query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_child}' RETURN m.metadata"
    );
    let mut rows = conn.query(&meta_query)?;
    if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
        if let lbug::Value::String(meta_str) = &row[0] {
            if let Ok(mut meta) = serde_json::from_str::<Value>(meta_str) {
                let mut changed = false;
                if let Some(sources) = meta.get_mut("edge_sources").and_then(|v| v.as_array_mut()) {
                    let before = sources.len();
                    let keep_set: std::collections::HashSet<&str> =
                        keep.iter().map(String::as_str).collect();
                    sources.retain(|source| {
                        let owns_edge = source.get("rel_type").and_then(Value::as_str)
                            == Some("CONTAINS")
                            && source.get("extractor").and_then(Value::as_str) == Some("upsert")
                            && source.get("orientation").and_then(Value::as_str)
                                == Some("target_to_self");
                        if !owns_edge {
                            return true;
                        }
                        match source.get("resolved_target").and_then(Value::as_str) {
                            Some(target) => keep_set.contains(target),
                            None => true,
                        }
                    });
                    changed = sources.len() != before;
                }
                if changed {
                    if let Ok(new_meta) = serde_json::to_string(&meta) {
                        let update_query = format!(
                            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_child}' SET m.metadata = '{}'",
                            escape_ladybug_string(&new_meta)
                        );
                        conn.query(&update_query)?;
                    }
                }
            }
        }
    }
    Ok(removed)
}

impl LadybugStore {
    /// Public wrapper for internal list — used by SPARQL projection.
    pub async fn list_memories(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        self.list(namespace, user_id, memory_type).await
    }

    pub async fn active_generations_public(
        &self,
        namespace: &str,
    ) -> Result<std::collections::HashSet<u64>> {
        // `#8`: quarantine has no ingest pointers.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(std::collections::HashSet::new());
        }
        let namespace = namespace.to_string();
        self.read_with_turn_within(
            "reading active generations",
            READ_TURN_BUDGET,
            move |conn| active_generations_checked(conn, &namespace),
        )
        .await
    }

    /// Test-only read of the live staging markers of a namespace, so an
    /// ingest rollback test can assert that a failed generation left no
    /// orphaned `StagingGeneration` row behind (issue #417).
    #[cfg(test)]
    pub(crate) async fn staging_generations_for_test(&self, namespace: &str) -> Result<Vec<u64>> {
        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            let mut generations: Vec<u64> = staging_generations_of(conn, &namespace)?
                .into_iter()
                .collect();
            generations.sort_unstable();
            Ok(generations)
        })
        .await
    }

    /// Delete every row of one superseded generation in `namespace`.
    ///
    /// # Rollback constraint
    ///
    /// The active generation of each source is the pointer's target, and the
    /// generation immediately before it is the rollback target if a publish is
    /// reversed. This API refuses the active generation outright (move the
    /// pointer first) and [`Self::prune_generations`] always retains every
    /// active generation plus the newest `keep` generations, so the default
    /// keep of 2 leaves the rollback target intact. Deleting a *previous*
    /// generation through this method is possible only by naming it
    /// explicitly; callers that need rollback must not do that.
    #[cfg(test)]
    pub async fn delete_generation(&self, namespace: &str, generation: u64) -> Result<usize> {
        // Explicit operator purge: the caller may intentionally remove a
        // previous generation, so the rollback-target protection is off here.
        self.delete_generation_inner(namespace, generation, false)
            .await
    }

    /// Prune's delete: re-checks the rollback target inside the write turn.
    /// A concurrent publish can make the caller's pointer snapshot stale
    /// between selection and deletion.
    #[cfg(test)]
    async fn delete_generation_protected(&self, namespace: &str, generation: u64) -> Result<usize> {
        self.delete_generation_inner(namespace, generation, true)
            .await
    }

    /// Length of the metadata column a counter write will rewrite in full.
    /// A failed read is an error: admission must not estimate it as empty.
    async fn metadata_len_for_estimate(&self, namespace: &str, id: &str) -> Result<u64> {
        let safe_ns = escape_ladybug_string(namespace);
        let safe_id = escape_ladybug_string(id);
        self.with_conn(move |conn| {
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                 RETURN m.metadata"
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .map(|row| format!("{}", row[0]).len() as u64)
                .unwrap_or(0))
        })
        .await
    }

    /// Preflight stale upsert-owned CONTAINS parent ids for a child so
    /// reconciliation can size WAL admission conservatively before the write.
    /// Read errors propagate rather than shrinking the estimate.
    async fn stale_contains_parent_ids_for_estimate(
        &self,
        namespace: &str,
        child: &str,
        keep: &[String],
    ) -> Result<Vec<String>> {
        let namespace = namespace.to_string();
        let child = child.to_string();
        let keep = keep.to_vec();
        self.read_with_turn_within(
            "estimating stale containment edges",
            READ_TURN_BUDGET,
            move |conn| {
                let safe_ns = escape_ladybug_string(&namespace);
                let safe_child = escape_ladybug_string(&child);
                let mut q = format!(
                    "MATCH (a:Memory {{namespace: '{safe_ns}'}})-[r:CONTAINS]->(b:Memory {{id: '{safe_child}', namespace: '{safe_ns}'}}) \
                     WHERE r.extractor = 'upsert'"
                );
                if !keep.is_empty() {
                    let keep_list = keep
                        .iter()
                        .map(|t| format!("'{}'", escape_ladybug_string(t)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    q.push_str(&format!(" AND NOT a.id IN [{keep_list}]"));
                }
                q.push_str(" RETURN a.id");
                let mut out = Vec::new();
                for row in conn.query(&q)? {
                    let row = row.row_result()?;
                    out.push(format!("{}", row[0]).trim_matches('"').to_string());
                }
                Ok(out)
            },
        )
        .await
    }

    /// Count the rows a delete predicate will remove and the edges attached
    /// to them. The counts feed a conservative admission estimate before the
    /// write; a read failure propagates rather than shrinking the estimate.
    async fn count_delete_targets(&self, predicate: &str) -> Result<(u64, u64)> {
        let predicate = predicate.to_string();
        self.with_conn(move |conn| {
            let count = |query: String| -> Result<u64> {
                let mut rows = conn.query(&query)?;
                Ok(rows
                    .next()
                    .map(|row| row.row_result())
                    .transpose()?
                    .map(|row| format!("{}", row[0]).parse::<u64>().unwrap_or(0))
                    .unwrap_or(0))
            };
            let rows = count(format!(
                "MATCH (m:Memory) WHERE {predicate} RETURN count(*)"
            ))?;
            let outgoing = count(format!(
                "MATCH (m:Memory)-[r]->(:Memory) WHERE {predicate} RETURN count(*)"
            ))?;
            let incoming = count(format!(
                "MATCH (:Memory)-[r]->(m:Memory) WHERE {predicate} RETURN count(*)"
            ))?;
            Ok((rows, outgoing.saturating_add(incoming)))
        })
        .await
    }

    #[cfg(test)]
    async fn delete_generation_inner(
        &self,
        namespace: &str,
        generation: u64,
        protect_previous: bool,
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "deleting a generation")?;
        reject_embedded_namespace(namespace, "deleting a generation")?;
        if generation == 0 {
            anyhow::bail!("generation 0 is not generation-scoped");
        }
        let namespace_owned = namespace.to_string();
        let safe_ns = escape_ladybug_string(namespace);
        let prefix = crate::parser::ingest::generation_scoped_id(namespace, generation, "");
        let safe_prefix = escape_ladybug_string(&prefix);
        let predicate = format!("m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_prefix}'");
        let (rows, edges) = self.count_delete_targets(&predicate).await?;
        let incoming = estimate_bulk_delete_bytes(&[namespace, &prefix], rows, edges);
        self.write_with_deadline_recovery("pruning a superseded generation", incoming, move |conn| {
            // Both checks run INSIDE the write turn. A publication or rollback
            // (`publish_generation`) takes the same writer lock, so it cannot
            // move the pointer between the check and the delete. The checked
            // read propagates a query failure instead of treating it as "no
            // active generations", which would make every generation look
            // superseded.
            let active = active_generations_checked(conn, &namespace_owned)?;
            if active.contains(&generation) {
                anyhow::bail!(
                    "refusing to delete generation {generation} of '{namespace_owned}': it is active for a source; move the pointer first (it is the rollback target)"
                );
            }
            let staging = staging_generations_of(conn, &namespace_owned)?;
            if staging.contains(&generation) {
                anyhow::bail!(
                    "refusing to delete generation {generation} of '{namespace_owned}': an ingest is still staging it; publish or abort it first"
                );
            }
            if protect_previous {
                let previous = previous_generations_of(conn, &namespace_owned)?;
                if previous.contains(&generation) {
                    anyhow::bail!(
                        "refusing to prune generation {generation} of '{namespace_owned}': it is a source's rollback target; use the explicit delete API to purge it"
                    );
                }
            }
            let safe_ns = escape_ladybug_string(&namespace_owned);
            let prefix =
                crate::parser::ingest::generation_scoped_id(&namespace_owned, generation, "");
            let safe_prefix = escape_ladybug_string(&prefix);
            let count_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_prefix}' RETURN count(m)"
            );
            let count = conn
                .query(&count_query)?
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as usize)
                .unwrap_or(0);
            if count == 0 {
                return Ok(0);
            }
            let delete_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_prefix}' DETACH DELETE m"
            );
            conn.query(&delete_query)?;
            Ok(count)
        })
        .await
    }

    /// Prune superseded generations, keeping every active generation, every
    /// per-source previous generation (the rollback target), every staging
    /// generation, and the newest `keep` generations (clamped to 2).
    ///
    /// Returns the number of rows deleted. Generation numbers are
    /// namespace-wide across sources, so the newest-`keep` window alone cannot
    /// protect a quiet source's rollback target; the pointer rows record each
    /// source's previous generation and it is retained explicitly.
    #[cfg(test)]
    pub async fn prune_generations(&self, namespace: &str, keep: usize) -> Result<usize> {
        reject_quarantine_namespace(namespace, "pruning generations")?;
        reject_embedded_namespace(namespace, "pruning generations")?;
        let keep = keep.max(2);
        // A failed pointer read must fail the prune, not read as "nothing
        // active" (which would make every generation look superseded).
        let ns_for_pointers = namespace.to_string();
        let pointers = self
            .with_conn(move |conn| ingest_pointers_of(conn, &ns_for_pointers))
            .await?;
        let active: std::collections::HashSet<u64> = pointers
            .iter()
            .filter(|(_, active, _)| *active > 0)
            .map(|(_, active, _)| *active)
            .collect();
        // A store upgraded from before `previous_generation` existed has no
        // recorded rollback targets. Recover them from the retained rows'
        // source identities rather than pruning a source's history on the
        // first run after the upgrade.
        let needs_backfill = pointers
            .iter()
            .any(|(_, active, previous)| *active > 0 && *previous == 0);

        let ns_scan = namespace.to_string();
        let (generations, by_source) = self
            .with_conn(move |conn| {
                let safe_ns = escape_ladybug_string(&ns_scan);
                let base = format!(
                    "{}{}",
                    ns_scan,
                    crate::parser::ingest::NAMESPACE_SEPARATOR
                );
                let safe_base = escape_ladybug_string(&base);
                let query = if needs_backfill {
                    format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_base}' RETURN m.id, m.metadata"
                    )
                } else {
                    format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_base}' RETURN m.id"
                    )
                };
                let rows = conn.query(&query)?;
                let mut generations = std::collections::BTreeSet::new();
                let mut by_source: HashMap<String, std::collections::BTreeSet<u64>> =
                    HashMap::new();
                for row in rows {
                    let row = row.row_result()?;
                    let id = format!("{}", row[0]);
                    let Some((_, generation, _)) = split_scoped_id(&id) else {
                        continue;
                    };
                    generations.insert(generation);
                    if needs_backfill {
                        let metadata = parse_metadata_or_warn(
                            &format!("{}", row[1]),
                            "metadata",
                        );
                        if let Some(source) = row_source_key(&metadata) {
                            if !source.is_empty() {
                                by_source
                                    .entry(source.to_string())
                                    .or_default()
                                    .insert(generation);
                            }
                        }
                    }
                }
                Ok((generations, by_source))
            })
            .await?;
        if generations.is_empty() {
            return Ok(0);
        }

        // A crash between begin and publish/abort leaves a marker behind. Clear
        // markers past the TTL first so an abandoned generation does not stay
        // unprunable forever; the live set below then excludes generations
        // whose ingest is genuinely still running.
        let ns_cleanup = namespace.to_string();
        // The cleanup deletes every marker past the TTL, not one nominal
        // row: count them with the same predicate the delete uses and pay
        // for each at admission.
        let cutoff = chrono::Utc::now()
            .timestamp()
            .saturating_sub(STAGING_TTL_SECS);
        let stale_markers = self
            .with_conn({
                let namespace = namespace.to_string();
                move |conn| {
                    let query = format!(
                        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.created_at < {cutoff} RETURN count(*)",
                        escape_ladybug_string(&namespace)
                    );
                    let mut rows = conn.query(&query)?;
                    Ok(rows
                        .next()
                        .map(|row| row.row_result())
                        .transpose()?
                        .map(|row| format!("{}", row[0]).parse::<u64>().unwrap_or(0))
                        .unwrap_or(0))
                }
            })
            .await?;
        let incoming = estimate_maintenance_wal_bytes(&[namespace], stale_markers.max(1) as usize);
        self.write_with_deadline_recovery(
            "clearing abandoned staging markers",
            incoming,
            move |conn| clear_abandoned_staging(conn, &ns_cleanup, chrono::Utc::now().timestamp()),
        )
        .await?;
        let ns_for_staging = namespace.to_string();
        let staging = self
            .with_conn(move |conn| staging_generations_of(conn, &ns_for_staging))
            .await?;
        let mut retained: std::collections::BTreeSet<u64> = active.into_iter().collect();
        // A generation being staged is not superseded yet: pruning it would
        // leave the in-flight ingest to publish a pointer onto deleted rows.
        retained.extend(staging);
        // The newest-two window is namespace-wide, but rollback is per source:
        // retain each source's previous generation explicitly, or a quiet
        // source's rollback target could fall outside the window. For an
        // upgraded store without the recorded value, take the highest retained
        // generation below that source's active one from the row scan.
        let mut backfill: Vec<(String, u64)> = Vec::new();
        for (source, active, previous) in &pointers {
            if *previous > 0 {
                retained.insert(*previous);
            } else if let Some(history) = by_source.get(source) {
                if let Some(generation) = history.range(..*active).next_back() {
                    retained.insert(*generation);
                    backfill.push((source.clone(), *generation));
                }
            }
        }
        // Persist the recovered targets before deleting, with a CAS on
        // `previous_generation = 0`: a concurrent publish that recorded a
        // fresher value wins, and the delete-time recheck then sees whichever
        // value is current.
        if !backfill.is_empty() {
            let ns_backfill = namespace.to_string();
            // Each recovered target rewrites one pointer row. Count every
            // statement's identifier and generation digits, not a single flat
            // allowance, so a large backfill cannot slip under the cap.
            let mut fields: Vec<String> = Vec::with_capacity(backfill.len() * 2);
            for (source, generation) in &backfill {
                fields.push(crate::parser::ingest::generation_key(&ns_backfill, source));
                fields.push(generation.to_string());
            }
            let field_refs: Vec<&str> = fields.iter().map(String::as_str).collect();
            let incoming = estimate_maintenance_wal_bytes(&field_refs, backfill.len());
            self.write_with_deadline_within_cap(
                "recording recovered rollback targets",
                Some(incoming),
                move |conn| {
                    for (source, generation) in backfill.iter() {
                        let key = crate::parser::ingest::generation_key(&ns_backfill, source);
                        let query = format!(
                            "MATCH (g:IngestGeneration) WHERE g.id = '{}' AND g.previous_generation = 0 SET g.previous_generation = {}",
                            escape_ladybug_string(&key),
                            generation
                        );
                        conn.query(&query)?;
                    }
                    Ok(())
                },
            )
            .await?;
        }
        for generation in generations.iter().rev().take(keep) {
            retained.insert(*generation);
        }
        let prune: Vec<u64> = generations
            .iter()
            .filter(|generation| !retained.contains(generation))
            .copied()
            .collect();
        let mut deleted = 0usize;
        for generation in prune {
            deleted += self
                .delete_generation_protected(namespace, generation)
                .await?;
        }
        Ok(deleted)
    }

    pub async fn symbol_ids(&self, namespace: &str) -> Result<Vec<String>> {
        // `#8`: the recovery namespace contributes no symbols to mention
        // detection or lexical scoping.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let gens = self.active_generations_public(namespace).await?;
        let memories = self.list(namespace, Some("auto-ingestor"), None).await?;
        let mut out = Vec::new();
        for m in memories {
            let mt = m.payload.memory_type.as_str();
            if !matches!(
                mt,
                "code_ast" | "symbol" | "markdown" | "directory" | "file"
            ) {
                continue;
            }
            match crate::parser::ingest::split_scoped_id(&m.id) {
                Some((_, gen, _)) => {
                    if !gens.is_empty() && !gens.contains(&gen) {
                        continue;
                    }
                }
                None => {
                    if !gens.is_empty() {
                        continue;
                    }
                }
            }
            out.push(m.id);
        }
        Ok(out)
    }

    pub async fn mention_symbol_ids(&self, namespace: &str) -> Result<std::sync::Arc<Vec<String>>> {
        let gens = self.active_generations_public(namespace).await?;
        {
            let guard = self.mention_symbol_ids.read().await;
            if let Some((cached_gens, vec)) = guard.get(namespace) {
                if *cached_gens == gens {
                    return Ok(vec.clone());
                }
            }
        }
        // Only a complete list is cached: a busy read must not replace a good
        // cache entry with an empty one.
        let vec = std::sync::Arc::new(self.symbol_ids(namespace).await?);
        let mut guard = self.mention_symbol_ids.write().await;
        guard.insert(namespace.to_string(), (gens, vec.clone()));
        Ok(vec)
    }

    pub async fn dangling_edges(&self, namespace: &str) -> Result<Vec<serde_json::Value>> {
        // Diagnostic read-only query - no namespace hygiene repair
        // `#8`: quarantined rows are not part of any tenant's graph.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }

        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            // Collect active memory ids + metadata.
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.id, m.metadata",
                escape_ladybug_string(&namespace)
            );
            let res = conn.query(&query)?;
            let mut rows: Vec<(String, String)> = Vec::new();
            let now = chrono::Utc::now().timestamp();
            for row in res {
                let row = row.row_result()?;
                let id = if let lbug::Value::String(s) = &row[0] {
                    s.clone()
                } else {
                    continue;
                };
                let meta = if let lbug::Value::String(s) = &row[1] {
                    s.clone()
                } else {
                    continue;
                };
                let parsed_meta: serde_json::Value =
                    serde_json::from_str(&meta).unwrap_or(serde_json::json!({}));
                if is_archived(&parsed_meta) || is_retired_at(&parsed_meta, now) {
                    continue;
                }
                rows.push((id, meta));
            }

            let mut known_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (id, _) in &rows {
                known_ids.insert(id.clone());
            }

            let mut out: Vec<serde_json::Value> = Vec::new();
            for (declaring_id, meta_str) in &rows {
                let meta: serde_json::Value =
                    serde_json::from_str(meta_str).unwrap_or(serde_json::json!({}));
                // Skip registry rows.
                if meta.get("domain_registry").is_some() {
                    continue;
                }
                let specs = edge_specs(&meta);
                for spec in specs {
                    let mut resolution = if spec
                        .target_id
                        .contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
                    {
                        match exact_target_exists(conn, &spec.target_id) {
                            Ok(true) => {
                                crate::traits::TargetResolution::Resolved(spec.target_id.clone())
                            }
                            Ok(false) => {
                                if let Some(stripped) = spec.target_id.strip_prefix(&format!(
                                    "{}{}",
                                    namespace,
                                    crate::parser::ingest::NAMESPACE_SEPARATOR
                                )) {
                                    resolve_target_on_write(conn, &namespace, stripped)
                                } else {
                                    crate::traits::TargetResolution::Missing
                                }
                            }
                            Err(e) => crate::traits::TargetResolution::Failed(e.to_string()),
                        }
                    } else {
                        resolve_target_on_write(conn, &namespace, &spec.target_id)
                    };
                    // Unambiguous prefix resolution for short (>=7 char) IDs.
                    if matches!(resolution, crate::traits::TargetResolution::Missing)
                        && spec.target_id.len() >= 7
                    {
                        let matches: Vec<String> = known_ids
                            .iter()
                            .filter(|id| id.starts_with(&spec.target_id))
                            .cloned()
                            .collect();
                        if matches.len() == 1 {
                            resolution =
                                crate::traits::TargetResolution::Resolved(matches[0].clone());
                        }
                    }
                    let reason = match resolution {
                        crate::traits::TargetResolution::Missing => "missing",
                        crate::traits::TargetResolution::Ambiguous(_) => "ambiguous",
                        crate::traits::TargetResolution::Failed(_) => "unresolvable",
                        crate::traits::TargetResolution::Resolved(_) => continue,
                    };
                    out.push(serde_json::json!({
                        "rel_type": spec.rel_type,
                        "declaring_id": declaring_id,
                        "declaration_index": spec.declaration_index,
                        "declared_target": spec.target_id,
                        "reason": reason,
                    }));
                }
            }
            // Sort by (rel_type, declaring_id, declaration_index, declared_target, reason).
            out.sort_by(|a, b| {
                let ka = (
                    a.get("rel_type")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    a.get("declaring_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    a.get("declaration_index")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                    a.get("declared_target")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    a.get("reason")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
                let kb = (
                    b.get("rel_type")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    b.get("declaring_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    b.get("declaration_index")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                    b.get("declared_target")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    b.get("reason")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
                ka.cmp(&kb)
            });
            Ok(out)
        })
        .await
    }

    /// `list`, optionally narrowed in the engine to rows whose metadata text
    /// contains `metadata_contains`. The narrowing only drops rows the caller
    /// would discard anyway; every row it returns goes through the same
    /// generation and dedup rules as `list`.
    pub(crate) async fn list_rows(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
        metadata_contains: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        // Optional filters pushed into Cypher (R15).
        let mut conditions = Vec::new();
        if let Some(uid) = user_id {
            conditions.push(format!("m.user_id = '{}'", escape_ladybug_string(uid)));
        }
        if let Some(mt) = memory_type {
            conditions.push(format!("m.memory_type = '{}'", escape_ladybug_string(mt)));
        }
        if let Some(needle) = metadata_contains {
            conditions.push(format!(
                "m.metadata CONTAINS '{}'",
                escape_ladybug_string(needle)
            ));
        }
        self.list_rows_where(namespace, conditions).await
    }

    /// The body of `list_rows`: the rows of `namespace` that match every one
    /// of `conditions` (Cypher predicates over `m`, values already escaped),
    /// through the same generation and dedup rules as `list`. One scan with a
    /// filter returns rows in the same relative order as the unfiltered scan.
    async fn list_rows_where(
        &self,
        namespace: &str,
        conditions: Vec<String>,
    ) -> Result<Vec<SearchResult>> {
        let namespace = namespace.to_string();
        // `_quarantine` is reachable only through the explicit recovery path.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);

            // The active generations for this namespace, resolved per source so a
            // row is validated against the source that owns it (not just any
            // active generation in the namespace). Read once per search.
            let (by_source, active_set, max_code_gen) =
                checked_generations_by_source_of(conn, &namespace)?;

            let mut best_by_bare: HashMap<String, (u64, usize)> = HashMap::new();

            let filtered = !conditions.is_empty();
            let mut where_parts = vec![format!("m.namespace = '{}'", safe_ns)];
            where_parts.extend(conditions);
            let where_clause = where_parts.join(" AND ");

            let query = format!("MATCH (m:Memory) WHERE {} RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata", where_clause);

            let result = conn.query(&query)?;
            let mut results = Vec::new();

            for row in result {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let content: String = format!("{}", row[1]);
                let uid: String = format!("{}", row[2]);
                let memory_type: String = format!("{}", row[3]);
                let agent_name: String = format!("{}", row[4]);
                let location: String = format!("{}", row[5]);
                let location_lines: String = format!("{}", row[6]);
                let metadata_str: String = format!("{}", row[7]);

                let metadata_val: Value = parse_metadata_or_warn(&metadata_str, "metadata");

                // Wave 2.1 row filter: same generation-scoped reachability the
                // search path applies, so diagnostics never see superseded rows.
                if is_active_scoped_row(
                    &id,
                    &namespace,
                    &memory_type,
                    &metadata_val,
                    &by_source,
                    &active_set,
                    max_code_gen,
                ).is_none() {
                    continue;
                }

                let sr = SearchResult {
                    id: id.clone(),
                    score: 0.0,
                    payload: MemoryPayload {
                        content,
                        user_id: uid,
                        memory_type,
                        agent_name: Some(agent_name),
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                    evidence: None,
                };

                // Dedup by bare_id across generations: keep the highest
                // generation for each logical id. Unscoped rows (bare_id_of
                // returns None) are never deduped.
                if let Some(bare) = bare_id_of(&id) {
                    let gen = split_scoped_id(&id)
                        .map(|(_, g, _)| g)
                        .unwrap_or(0);
                    match best_by_bare.get(&bare) {
                        Some(&(existing_gen, idx)) if gen > existing_gen => {
                            results[idx] = sr.clone();
                            best_by_bare.insert(bare, (gen, idx));
                        }
                        Some(_) => {
                            // existing entry has higher or equal gen; skip.
                            continue;
                        }
                        None => {
                            let idx = results.len();
                            best_by_bare.insert(bare, (gen, idx));
                            results.push(sr);
                        }
                    }
                } else {
                    results.push(sr);
                }
            }

            // The filter ran before the dedup above, so a row can survive it
            // while a newer active generation of the same bare id, the row the
            // unfiltered list keeps, did not. Drop those rows: a filtered list
            // is the unfiltered list's rows that match, never a shadowed one.
            if filtered && !best_by_bare.is_empty() {
                let shadowed = bare_ids_with_a_newer_active_twin(
                    conn,
                    &namespace,
                    &best_by_bare,
                    &by_source,
                    &active_set,
                    max_code_gen,
                )?;
                if !shadowed.is_empty() {
                    let drop: HashSet<usize> = shadowed
                        .iter()
                        .filter_map(|bare| best_by_bare.get(bare).map(|&(_, idx)| idx))
                        .collect();
                    results = results
                        .into_iter()
                        .enumerate()
                        .filter(|(idx, _)| !drop.contains(idx))
                        .map(|(_, row)| row)
                        .collect();
                }
            }

            Ok(results)
        })
        .await
    }

    /// Repairs row shape and dangling refs.
    ///
    /// Two passes, so that no turn is long and no write rests on a stale read:
    ///   1. A read-only candidate pass pages through the namespace in id
    ///      order, resolves each distinct edge target once, reads the existing
    ///      edges once, and plans every row in Rust. It keeps only the ids of
    ///      the rows that need work; the plan itself is thrown away.
    ///   2. The candidates are repaired in chunks, each in ONE write turn that
    ///      re-reads its rows and everything they are planned from (keyed
    ///      lookups) and plans again before it writes. See
    ///      `hygiene_repair_chunk`.
    ///
    /// Do not go back to scanning and rewriting the whole namespace in one
    /// turn (it outlived the 30 s write deadline on a large namespace), or to a
    /// turn and several lookups per row for every row (about 193 s on the same
    /// namespace). Readers share the
    /// writer's lock, so keep every turn short.
    ///
    /// # Partial success
    ///
    /// Each 25-row chunk is its own write turn. A failed chunk does not abort
    /// the run: the chunks that committed keep their counts, the failure is
    /// logged with those counts, and the run ends with `Err` carrying the
    /// partial totals. A caller must not treat `Err` as "nothing happened":
    /// use the counts in the message for reporting, and leave any completion
    /// marker (the doctor's `last_run_version`) unchanged so the repair is
    /// retried.
    pub async fn repair_namespace_hygiene(&self, namespace: &str) -> Result<(usize, usize)> {
        reject_quarantine_namespace(namespace, "namespace hygiene repair")?;
        reject_embedded_namespace(namespace, "namespace hygiene repair")?;
        const PAGE: usize = 500;
        self.repair_namespace_hygiene_with_page(namespace, PAGE)
            .await
    }

    async fn repair_namespace_hygiene_with_page(
        &self,
        namespace: &str,
        page_size: usize,
    ) -> Result<(usize, usize)> {
        const RESOLVE_CHUNK: usize = 50;
        anyhow::ensure!(page_size > 0, "hygiene repair page size must be positive");
        let namespace = namespace.to_string();

        // 1. Pages of rows, ordered by id.
        let mut rows: Vec<HygieneRow> = Vec::new();
        let mut known_ids = std::collections::BTreeSet::new();
        let mut last = String::new();
        loop {
            let (ns, after) = (namespace.clone(), last.clone());
            let page: Vec<(HygieneRow, bool)> = self
                .with_conn(move |conn| {
                    let query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id > '{}' RETURN m.id, m.memory_type, m.location, m.content, m.metadata ORDER BY m.id LIMIT {}",
                        escape_ladybug_string(&ns),
                        escape_ladybug_string(&after),
                        page_size
                    );
                    let res = conn.query(&query)?;
                    let mut out = Vec::new();
                    for row in res {
                        let row = row.row_result()?;
                        let meta_str = format!("{}", row[4]);
                        let meta: Value = serde_json::from_str(&meta_str).unwrap_or(serde_json::json!({}));
                        let archived = meta.get("archived").and_then(|v| v.as_bool()).unwrap_or(false);
                        out.push((
                            HygieneRow {
                                id: format!("{}", row[0]),
                                mtype: format!("{}", row[1]),
                                loc: format!("{}", row[2]),
                                content: format!("{}", row[3]),
                                content_empty: format!("{}", row[3]).trim().is_empty(),
                                meta_str,
                            },
                            archived,
                        ));
                    }
                    Ok(out)
                })
                .await?;
            let Some((tail, _)) = page.last() else { break };
            last = tail.id.clone();
            let full = page.len() == page_size;
            for (row, archived) in page {
                if archived {
                    continue;
                }
                known_ids.insert(row.id.clone());
                rows.push(row);
            }
            if !full {
                break;
            }
        }

        // 2. Each distinct unknown edge target, resolved once.
        let mut unknown: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for row in &rows {
            let meta: Value = serde_json::from_str(&row.meta_str).unwrap_or(serde_json::json!({}));
            for k in HYGIENE_EDGE_KEYS {
                if let Some(arr) = meta.get(k).and_then(|v| v.as_array()) {
                    for t in arr.iter().filter_map(|v| v.as_str()) {
                        if t != "samples" && t != "total" && !known_ids.contains(t) {
                            unknown.insert(t.to_string());
                        }
                    }
                }
            }
        }
        let unknown: Vec<String> = unknown.into_iter().collect();
        let mut targets: HashMap<String, HygieneTarget> = HashMap::new();
        for chunk in unknown.chunks(RESOLVE_CHUNK) {
            let (ns, chunk) = (namespace.clone(), chunk.to_vec());
            let resolved = self
                .with_conn(move |conn| {
                    let mut out = Vec::new();
                    for t in chunk {
                        let exact = exact_target_exists(conn, &t).unwrap_or(false);
                        let resolved =
                            !exact && hygiene_target_resolves(conn, &ns, &t).unwrap_or(false);
                        out.push((t, HygieneTarget { exact, resolved }));
                    }
                    Ok(out)
                })
                .await?;
            targets.extend(resolved);
        }

        // 3. Edges that already exist, so only missing ones are merged.
        let ns_edges = namespace.clone();
        let existing: HashSet<(String, String, &'static str)> = self
            .with_conn(move |conn| {
                let safe = escape_ladybug_string(&ns_edges);
                let mut out = HashSet::new();
                for rel in ["GOVERNS", "RELATES_TO", "CONTAINS", "EXTRACTED_FROM", "DEPENDS_ON"] {
                    let q = format!(
                        "MATCH (a:Memory)-[r:{rel}]->(b:Memory) WHERE a.namespace = '{safe}' OR b.namespace = '{safe}' RETURN a.id, b.id"
                    );
                    if let Ok(mut res) = conn.query(&q) {
                        for row in res.by_ref() {
                            // A failed row is a failed scan: returning a partial
                            // edge set would let the repair treat missing edges
                            // as absent and re-create them.
                            let row = row.row_result()?;
                            out.insert((format!("{}", row[0]), format!("{}", row[1]), rel));
                        }
                    }
                }
                Ok(out)
            })
            .await?;

        // 4. Find the rows that need work. This pass only chooses candidates;
        // it writes nothing, and its plan is thrown away.
        let view = PrefetchedView {
            known_ids,
            targets,
            existing,
        };
        let mut candidates: Vec<String> = Vec::new();
        let mut scratch: Vec<HygieneWrite> = Vec::new();
        for row in &rows {
            // One row's plan at a time: only whether it is non-empty matters,
            // and the statements embed whole metadata copies.
            scratch.clear();
            plan_hygiene_row(row, &namespace, &view, &mut scratch);
            if !scratch.is_empty() {
                candidates.push(row.id.clone());
            }
        }
        // The chunks re-read what they need, so let go of the namespace-sized
        // data before the long write phase.
        drop(scratch);
        drop(view);
        drop(rows);

        // 5. Repair each chunk of candidates in ONE write turn that re-reads
        // the rows and everything they are planned from. Nothing planned
        // earlier is trusted at write time, so a row edited, or a target
        // published, since the read cannot be repaired from a stale copy.
        let (shape_updates, dangling_updates, failed_chunks) =
            self.run_hygiene_chunks(&namespace, &candidates).await?;
        if failed_chunks > 0 {
            return Err(hygiene_partial_error(
                &namespace,
                shape_updates,
                dangling_updates,
                failed_chunks,
            ));
        }
        Ok((shape_updates, dangling_updates))
    }

    /// Run the candidate chunks, one write turn each, continuing past a failed
    /// chunk. Returns `(shape_updates, dangling_updates, failed_chunks)`.
    ///
    /// A chunk failure is never swallowed: the caller reports the partial
    /// counts and refuses to mark the repair complete, so the next run retries
    /// the rows the failed chunk still needs.
    async fn run_hygiene_chunks(
        &self,
        namespace: &str,
        ids: &[String],
    ) -> Result<(usize, usize, usize)> {
        self.run_hygiene_chunks_with(namespace, ids, |ns, chunk| async move {
            let fields = chunk.iter().map(String::as_str).collect::<Vec<_>>();
            let incoming = estimate_maintenance_wal_bytes(&fields, chunk.len());
            self.write_with_deadline_recovery(
                "repairing namespace hygiene",
                incoming,
                move |conn| hygiene_repair_chunk(conn, &ns, &chunk),
            )
            .await
        })
        .await
    }

    /// The chunk-runner seam. Production passes the real write-turn closure;
    /// tests inject a failing chunk without a broken engine.
    async fn run_hygiene_chunks_with<F, Fut>(
        &self,
        namespace: &str,
        ids: &[String],
        mut run: F,
    ) -> Result<(usize, usize, usize)>
    where
        F: FnMut(String, Vec<String>) -> Fut,
        Fut: std::future::Future<Output = Result<(usize, usize)>>,
    {
        const REPAIR_CHUNK: usize = 25;
        let total = ids.chunks(REPAIR_CHUNK).count();
        let (mut shape, mut dangling, mut failed) = (0usize, 0usize, 0usize);
        for (index, chunk) in ids.chunks(REPAIR_CHUNK).enumerate() {
            match run(namespace.to_string(), chunk.to_vec()).await {
                Ok((sh, da)) => {
                    shape += sh;
                    dangling += da;
                }
                Err(e) => {
                    failed += 1;
                    tracing::warn!(
                        "hygiene repair chunk {}/{} failed for '{namespace}': {e}; keeping {shape} shape / {dangling} dangling updates from earlier chunks",
                        index + 1,
                        total
                    );
                }
            }
        }
        Ok((shape, dangling, failed))
    }

    /// Advisory shape warnings for every row in the namespace (F18). Never blocks.
    pub async fn shape_warnings(&self, namespace: &str) -> Result<Vec<serde_json::Value>> {
        let rows = self.list(namespace, None, None).await?;
        let mut out = Vec::new();
        for r in rows {
            // shacl validate
            for v in crate::rdf::validate_memory(&r.payload) {
                out.push(serde_json::json!({
                    "id": r.id,
                    "field": v.field,
                    "why": v.why,
                }));
            }
            // edge endpoint roles
            let source_type = r.payload.memory_type.clone();
            let meta = r.payload.metadata.clone();
            for (key, rel_type) in [
                ("related_to", "RELATES_TO"),
                ("contained_by", "CONTAINS"),
                ("governs", "GOVERNS"),
                ("extracted_from", "EXTRACTED_FROM"),
                ("depends_on", "DEPENDS_ON"),
            ] {
                if let Some(arr) = meta.get(key).and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(target) = item.as_str() {
                            // resolve target namespace
                            let (ns, tid) =
                                if target.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                                    let pos = target
                                        .find(crate::parser::ingest::NAMESPACE_SEPARATOR)
                                        .unwrap();
                                    let ns = &target[..pos];
                                    let id = &target
                                        [pos + crate::parser::ingest::NAMESPACE_SEPARATOR.len()..];
                                    (ns.to_string(), id.to_string())
                                } else {
                                    (namespace.to_string(), target.to_string())
                                };
                            // A target that does not exist contributes no
                            // warning, but a read that failed -- a busy turn
                            // above all -- must not be read as "no target".
                            let Some((_, tpayload)) = self.get(&ns, &tid).await? else {
                                continue;
                            };
                            let target_type = tpayload.memory_type;
                            if !crate::rdf::shacl::endpoint_role_allowed(
                                rel_type,
                                &source_type,
                                &target_type,
                            ) {
                                out.push(serde_json::json!({
                                    "id": r.id,
                                    "field": format!("metadata.{}", key),
                                    "why": format!("endpoint role mismatch: {} (source={} target={})", rel_type, source_type, target_type),
                                }));
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Advisory ontology warnings for a namespace (F21). Never blocks.
    pub async fn ontology_warnings(&self, namespace: &str) -> Vec<serde_json::Value> {
        // `#8`: quarantine rows are not tenant facts to validate.
        if namespace == QUARANTINE_NAMESPACE {
            return Vec::new();
        }
        crate::ontology_grounding::ontology_warnings(self, namespace).await
    }
}

impl LadybugStore {
    /// Build the lexical view of one stored row. The engine deliberately does
    /// not parse JSON, so every filter flag is decided here, next to the store's
    /// other row-class predicates.
    fn lexical_doc(namespace: &str, id: &str, payload: &MemoryPayload) -> crate::fts::LexicalDoc {
        let metadata = &payload.metadata;
        let mut doc = crate::fts::LexicalDoc::new(
            id.to_string(),
            namespace.to_string(),
            payload.memory_type.clone(),
            payload.content.clone(),
        );
        doc.symbol = metadata
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        doc.location = payload.location.clone();
        doc.valid_from = metadata.get("valid_from").and_then(|v| v.as_i64());
        // The in-house engine and the WASM export judge retirement from this
        // field alone, so it carries the same reading is_retired_at uses.
        doc.valid_to = effective_valid_to(metadata, chrono::Utc::now().timestamp());
        doc.archived = is_archived(metadata);
        // PAR-02 B4 owner parity: the vector route resolves the owner as
        // user_id, then metadata.user_id / mesh / lifecycle. Using the raw
        // payload field here made a row with an empty user_id and a metadata
        // owner unowned on the lexical route only.
        doc.user_id = crate::rebac::extract_resource_owner(&payload.user_id, metadata);
        // Canonical ACL extraction (string and {principal, role} entries, with
        // the fail-closed sentinel for wholly malformed arrays). A string-only
        // parse here made object-only ACLs look unrestricted to lexical search.
        doc.visible_to = crate::rebac::extract_visible_to(metadata);
        doc.domains = crate::domain::domain_keys(metadata);
        doc.structural = STRUCTURAL_MEMORY_TYPES.contains(&payload.memory_type.as_str());
        doc.registry = crate::registry::is_registry_row(metadata);
        doc.conflicting = is_mesh_conflicting(metadata);
        // #149: the id carries the staged generation; the source identity
        // carries the worktree whose pointer governs it. Both are absent on
        // legacy/unscoped rows, which stay visible.
        doc.generation = split_scoped_id(id)
            .map(|(_, generation, _)| generation)
            .unwrap_or(0);
        doc.source_key = row_source_key(metadata).unwrap_or_default().to_string();
        doc
    }

    fn lexical_apply_doc(&self, doc: crate::fts::LexicalDoc) {
        if let Some(ref idx) = *self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
        {
            let mut meta = serde_json::Map::new();
            if !doc.symbol.is_empty() {
                meta.insert("symbol".to_string(), Value::String(doc.symbol.clone()));
            }
            if let Some(vf) = doc.valid_from {
                meta.insert("valid_from".to_string(), Value::Number(vf.into()));
            }
            if let Some(vt) = doc.valid_to {
                meta.insert("valid_to".to_string(), Value::Number(vt.into()));
            }
            if doc.archived {
                meta.insert("archived".to_string(), Value::Number(1.into()));
            }
            // Preserve the exclusion flags lexical_doc decided: upsert_memory
            // re-derives them from payload metadata via is_registry_row /
            // is_conflicting_metadata, so dropping them here would index rows
            // the rebuild path (full payloads) correctly excludes.
            if doc.registry {
                meta.insert(
                    "domain_registry".to_string(),
                    serde_json::json!({"domains": []}),
                );
            }
            if doc.conflicting {
                meta.insert("mesh".to_string(), serde_json::json!({"conflict": true}));
            }
            let payload = MemoryPayload {
                content: doc.content.clone(),
                user_id: doc.user_id.clone(),
                memory_type: doc.memory_type.clone(),
                agent_name: None,
                location: doc.location.clone(),
                location_lines: String::new(),
                metadata: Value::Object(meta),
            };
            if let Err(e) = idx.upsert_memory(&doc.namespace, &doc.id, &payload) {
                tracing::warn!(
                    "tantivy upsert_memory failed for {}:{}: {e}",
                    doc.namespace,
                    doc.id
                );
            }
        }
        // A scoped write can stage an unpublished row or update an active one
        // (archive, metadata, content). Rather than resolving the pointer on
        // every ingest write, drop the in-memory partition: the next read
        // reloads the active view from the database. Staged rows therefore
        // never rank, and an active row's new payload is picked up. The
        // Tantivy copy is written either way; its query filter runs before
        // TopDocs collects.
        if doc.generation != 0 {
            self.invalidate_inhouse_lexical(&doc.namespace);
            return;
        }
        let loaded = self.lexical_loaded.read().expect("lexical loaded lock");
        if !loaded.contains(&doc.namespace) {
            return;
        }
        drop(loaded);
        self.lexical
            .write()
            .expect("lexical index lock")
            .upsert(doc);
    }

    fn lexical_remove_doc(&self, namespace: &str, id: &str) {
        if let Some(ref idx) = *self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
        {
            if let Err(e) = idx.delete_memory(namespace, id) {
                tracing::warn!("tantivy delete_memory failed for {namespace}:{id}: {e}");
            }
        }
        let loaded = self.lexical_loaded.read().expect("lexical loaded lock");
        if !loaded.contains(namespace) {
            return;
        }
        drop(loaded);
        self.lexical
            .write()
            .expect("lexical index lock")
            .remove(namespace, id);
    }

    fn lexical_remove_where<F>(&self, namespace: &str, predicate: F)
    where
        F: FnMut(&crate::fts::LexicalDoc) -> bool,
    {
        let loaded = self.lexical_loaded.read().expect("lexical loaded lock");
        if !loaded.contains(namespace) {
            return;
        }
        drop(loaded);
        self.lexical
            .write()
            .expect("lexical index lock")
            .remove_where(namespace, predicate);
    }

    /// `VectorStore::search` with explicit `include_code_ast` gating: when it
    /// is false, ingested code and document rows (`code_ast`, `doc_section`)
    /// are left out before the candidate budget is spent, so they never take
    /// a slot another memory could have filled.
    pub async fn search_with_code_ast(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_code_ast: bool,
    ) -> Result<Vec<SearchResult>> {
        let outcome = search_inner(
            self,
            SearchInnerRequest {
                namespace,
                vector,
                limit,
                include_tasks: false,
                include_archived: false,
                include_code_ast,
                domain_keys: HashSet::new(),
                query_text: None,
                exact: true,
                search_mode: crate::traits::SearchMode::Default,
            },
        )
        .await?;
        Ok(outcome.results)
    }

    /// Search with domain expansion, explicit `include_code_ast` gating, and
    /// configurable `SearchMode` (`Default` vs `Hybrid` RRF).
    pub async fn search_hybrid_with_domain(
        &self,
        request: HybridDomainSearchRequest<'_>,
    ) -> Result<DomainSearchOutcome> {
        let HybridDomainSearchRequest {
            namespace,
            vector,
            limit,
            include_tasks,
            include_archived,
            include_code_ast,
            domains,
            query_text,
            exact,
            search_mode,
        } = request;
        self.refresh_ontology(namespace).await;
        let ontology = self.get_ontology(namespace);

        let mut expanded: HashSet<String> = HashSet::new();
        let reasoner = crate::rdf::reasoning::ReasoningAdapter::new();
        for d in domains {
            if let Some(slug) = ontology.canonical_slug(d) {
                for e in reasoner.expand_domain(&ontology, &slug) {
                    expanded.insert(e);
                }
            } else if let Some(s) = crate::domain::normalize_domain_slug(d) {
                expanded.insert(s);
            }
        }
        let domain_keys: HashSet<String> = expanded;
        let query_owned = query_text.map(|s| s.to_string());
        let outcome = search_inner(
            self,
            SearchInnerRequest {
                namespace,
                vector,
                limit,
                include_tasks,
                include_archived,
                include_code_ast,
                domain_keys,
                query_text: query_owned,
                exact,
                search_mode,
            },
        )
        .await?;
        if outcome.incomplete {
            tracing::debug!(
                "search_with_domain in '{}' reached fetch_limit ({} results); outcome.incomplete=true",
                namespace,
                outcome.results.len()
            );
        }
        Ok(outcome)
    }

    async fn ensure_lexical_loaded(&self, namespace: &str) -> Result<()> {
        // `#8`: never index the recovery namespace into a tenant lexical
        // partition.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(());
        }
        if self
            .lexical_loaded
            .read()
            .expect("lexical loaded lock")
            .contains(namespace)
        {
            return Ok(());
        }

        // A publish/abort can land while the fetch is in flight. The epoch is
        // bumped before the cache is cleared, and re-checked under the index
        // lock, so a load that raced an invalidation cannot install the
        // superseded generation nor mark the namespace loaded.
        for _ in 0..2 {
            let epoch = self.lexical_epoch.load(std::sync::atomic::Ordering::SeqCst);
            let namespace_owned = namespace.to_string();
            let docs = self
                .with_conn(move |conn| {
                    let safe_ns = escape_ladybug_string(&namespace_owned);
                    let query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.id, m.content, m.user_id, m.memory_type, m.location, m.metadata",
                        safe_ns
                    );
                    let rows = conn.query(&query)?;
                    // #149: load only rows the active pointers still reach.
                    let active = ActiveGenerations::read_checked(conn, &namespace_owned)?;
                    let mut docs = Vec::new();
                    for row in rows {
                        let row = row.row_result()?;
                        let id: String = format!("{}", row[0]);
                        let content: String = format!("{}", row[1]);
                        let user_id: String = format!("{}", row[2]);
                        let memory_type: String = format!("{}", row[3]);
                        let location: String = format!("{}", row[4]);
                        let metadata_str: String = format!("{}", row[5]);
                        let metadata: Value =
                            parse_metadata_or_warn(&metadata_str, "metadata");
                        let payload = MemoryPayload {
                            content,
                            user_id,
                            memory_type,
                            agent_name: None,
                            location,
                            location_lines: String::new(),
                            metadata,
                        };
                        let doc = Self::lexical_doc(&namespace_owned, &id, &payload);
                        let source =
                            (!doc.source_key.is_empty()).then_some(doc.source_key.as_str());
                        if !active.reaches_source(
                            &doc.id,
                            &namespace_owned,
                            &doc.memory_type,
                            source,
                        ) {
                            continue;
                        }
                        docs.push(doc);
                    }
                    Ok(docs)
                })
                .await?;

            {
                let mut index = self.lexical.write().unwrap_or_else(|e| e.into_inner());
                if self.lexical_epoch.load(std::sync::atomic::Ordering::SeqCst) != epoch {
                    // Invalidated mid-load: fetch the active view again.
                    continue;
                }
                // Another search may have loaded the namespace meanwhile: rows
                // it holds already cost nothing here.
                for doc in docs {
                    index.add(doc);
                }
                self.lexical_loaded
                    .write()
                    .expect("lexical loaded lock")
                    .insert(namespace.to_string());
            }
            return Ok(());
        }

        // Two invalidations in a row: leave the partition unloaded so the next
        // read retries; this call degrades to "no in-house hits", never stale
        // ones.
        Ok(())
    }

    pub fn local_path(&self) -> &std::path::Path {
        &self.local_path
    }

    /// The store's current on-disk footprint (database plus both WAL sides).
    #[cfg(test)]
    pub fn current_store_bytes(&self) -> u64 {
        current_store_bytes_at(&self.local_path)
    }

    pub fn metrics(&self) -> &crate::time_series::TimeSeriesStore {
        &self.metrics
    }

    pub fn tantivy_index_dir(&self) -> PathBuf {
        let mut os = self.local_path.as_os_str().to_os_string();
        os.push(".tantivy");
        PathBuf::from(os)
    }

    fn ensure_tantivy_open(&self) -> Result<()> {
        if self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let dir = self.tantivy_index_dir();
        // An existing directory is opened as-is first: recreating it would
        // silently drop the persisted index. Only a fresh/failed open falls
        // back to create-or-rebuild semantics.
        let idx = if dir.exists() {
            match crate::lexical::TantivyLexicalIndex::open(&dir) {
                Ok(idx) => {
                    let _ = idx.index_dir();
                    idx
                }
                Err(_) => crate::lexical::TantivyLexicalIndex::open_or_create(&dir)?,
            }
        } else {
            crate::lexical::TantivyLexicalIndex::open_or_create(&dir)?
        };
        *self
            .tantivy_lexical
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(idx);
        Ok(())
    }

    /// Rebuild the disk-backed Tantivy lexical index from stored Memory rows.
    pub async fn rebuild_tantivy_lexical(
        &self,
        namespace: Option<&str>,
    ) -> Result<(usize, String)> {
        let _guard = self.lexical_refresh_lock.lock().await;
        self.rebuild_tantivy_lexical_locked(namespace).await
    }

    /// The rebuild body. Callers must hold `lexical_refresh_lock`: it
    /// serialises the fetch/install with `publish_generation`'s refresh, so a
    /// rebuild that read the pre-publish rows cannot replace the namespace
    /// after the refresh installed the new generation.
    async fn rebuild_tantivy_lexical_locked(
        &self,
        namespace: Option<&str>,
    ) -> Result<(usize, String)> {
        // `#8`: the recovery namespace is never part of the tenant index, and
        // a whole-store rebuild skips its rows below.
        if namespace == Some(QUARANTINE_NAMESPACE) {
            return Ok((0, crate::lexical::INDEX_VERSION.to_string()));
        }
        self.init("default").await?;
        let ns_opt = namespace.map(|s| s.to_string());
        let rows_data = self
            .with_conn(move |conn| {
                let query = match &ns_opt {
                    Some(ns) => format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.namespace, m.id, m.content, m.user_id, m.memory_type, m.location, m.agent_name, m.location_lines, m.metadata",
                        escape_ladybug_string(ns)
                    ),
                    None => "MATCH (m:Memory) RETURN m.namespace, m.id, m.content, m.user_id, m.memory_type, m.location, m.agent_name, m.location_lines, m.metadata".to_string(),
                };
                let rows = conn.query(&query)?;
                let mut out = Vec::new();
                // #149: index only rows the active pointers still reach. The
                // snapshot is per namespace; a whole-store rebuild reuses it.
                let mut snapshots: HashMap<String, ActiveGenerations> = HashMap::new();
                for row in rows {
                    let row = row.row_result()?;
                    let ns: String = format!("{}", row[0]);
                    // `#8`: a whole-store rebuild never indexes quarantine.
                    if ns == QUARANTINE_NAMESPACE {
                        continue;
                    }
                    let id: String = format!("{}", row[1]);
                    let content: String = format!("{}", row[2]);
                    let user_id: String = format!("{}", row[3]);
                    let memory_type: String = format!("{}", row[4]);
                    let location: String = format!("{}", row[5]);
                    let agent_name: String = format!("{}", row[6]);
                    let location_lines: String = format!("{}", row[7]);
                    let metadata_str: String = format!("{}", row[8]);
                    let metadata: Value =
                        parse_metadata_or_warn(&metadata_str, "metadata");
                    let payload = MemoryPayload {
                        content,
                        user_id,
                        memory_type,
                        agent_name: if agent_name.is_empty() || agent_name == "unknown" {
                            None
                        } else {
                            Some(agent_name)
                        },
                        location,
                        location_lines,
                        metadata,
                    };
                    let active = match snapshots.entry(ns.clone()) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(ActiveGenerations::read_checked(conn, &ns)?)
                        }
                    };
                    let source = row_source_key(&payload.metadata);
                    if !active.reaches_source(&id, &ns, &payload.memory_type, source) {
                        continue;
                    }
                    out.push((ns, id, payload));
                }
                Ok(out)
            })
            .await?;

        self.ensure_tantivy_open()?;
        let indexed = {
            let guard = self
                .tantivy_lexical
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let idx = guard.as_ref().expect("tantivy open");
            idx.rebuild_scoped(&rows_data, namespace)?
        };
        Ok((indexed, crate::lexical::INDEX_VERSION.to_string()))
    }

    /// #149 C3: drop the namespace's cached lexical view and rebuild it from
    /// the rows the new pointer reaches.
    ///
    /// Best-effort by design: the graph flip already committed, and every
    /// lexical read re-checks the row's generation against the pointers, so a
    /// failed refresh delays index hygiene but cannot surface a stale row. The
    /// next load/rebuild retries.
    async fn refresh_lexical_after_pointer_change(&self, namespace: &str) {
        // Hold the refresh lock across invalidation and rebuild: a concurrent
        // rebuild that fetched the pre-publish rows waits here instead of
        // replacing the namespace after the refresh completes.
        let _guard = self.lexical_refresh_lock.lock().await;
        self.invalidate_inhouse_lexical(namespace);
        let tantivy_open = self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if tantivy_open {
            if let Err(e) = self.rebuild_tantivy_lexical_locked(Some(namespace)).await {
                tracing::warn!("lexical refresh after publish failed for {namespace}: {e}");
            }
        }
    }

    /// Drop a namespace's in-memory partition. Bumps the epoch before
    /// clearing so a load that fetched before this point sees the new epoch
    /// under the index lock and refetches instead of marking the namespace
    /// loaded with superseded or stale documents.
    fn invalidate_inhouse_lexical(&self, namespace: &str) {
        self.lexical_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut index = self.lexical.write().unwrap_or_else(|e| e.into_inner());
        index.clear_namespace(namespace);
        self.lexical_loaded
            .write()
            .expect("lexical loaded lock")
            .remove(namespace);
    }

    /// Hydrate a slice of Tantivy hits into visible search results.
    ///
    /// The index entry is a derived, possibly stale view of the row. Every
    /// backstop the index promised (namespace, generation/source, task and
    /// code-AST gating, archive tombstone, registry/conflict exclusion,
    /// retirement, and ReBAC ACL including object-form `visible_to`) is
    /// re-asked of the store here, so a corrupted or stale index cannot leak
    /// a restricted row. Hits are returned in the same `(score, id)` order the
    /// index produced.
    async fn hydrate_lexical_hits(
        &self,
        namespace: &str,
        hits: &[crate::lexical::TantivyHit],
        active: &ActiveGenerations,
        options: &LexicalHydrationOptions<'_>,
    ) -> Result<Vec<crate::traits::SearchResult>> {
        // Defense in depth: the index query already scopes to `namespace`,
        // but a hit whose stored namespace drifted (stale cross-namespace
        // row) must not surface outside its own namespace.
        let hits = hits.iter().filter(|hit| hit.namespace == namespace);
        let mut rows =
            lexical_rows(self, namespace, hits.clone().map(|hit| hit.id.as_str())).await?;
        let mut candidates = Vec::new();
        for hit in hits {
            let Some(payload) = take_lexical_row(self, namespace, &mut rows, &hit.id).await? else {
                continue;
            };
            // #149 C2.4: a superseded or still-staged row must not surface
            // even when the index entry is stale. The row's own source
            // decides, so two worktrees sharing a namespace stay separate.
            if !active.reaches_source(
                &hit.id,
                namespace,
                &payload.memory_type,
                row_source_key(&payload.metadata),
            ) {
                continue;
            }
            if !options.include_tasks && payload.memory_type == "task" {
                continue;
            }
            if !options.include_code_ast
                && (payload.memory_type == "code_ast" || payload.memory_type == "doc_section")
            {
                continue;
            }
            // Defense in depth: never surface an archived row when the caller
            // excluded archived rows, even if its index entry predates the
            // tombstone fix. One predicate covers both tombstone shapes.
            if !options.include_archived && crate::lexical::archived_flag(&payload.metadata) {
                continue;
            }
            // Defense in depth: registry and mesh-conflicting rows are
            // excluded at index time, but a stale index entry must not
            // surface them either (the in-house engine's doc_visible
            // rejects both classes on every read).
            if is_registry_row(&payload.metadata) || is_mesh_conflicting(&payload.metadata) {
                continue;
            }
            // Defense in depth: never surface a retired row, even if its
            // index entry predates the valid_to handling. Uses the
            // is_retired_at predicate defined in this module: a non-null
            // valid_to that does not parse as an integer reads as 0,
            // i.e. retired.
            if is_retired_at(&payload.metadata, chrono::Utc::now().timestamp()) {
                continue;
            }
            if !crate::rebac::can_read_memory(
                options.principal,
                &payload.user_id,
                &payload.metadata,
            ) {
                continue;
            }
            candidates.push(crate::traits::SearchResult {
                id: hit.id.clone(),
                score: hit.score,
                payload,
                evidence: Some(vec![crate::traits::SearchEvidence {
                    kind: crate::traits::EvidenceKind::DirectMatch,
                    path: Vec::new(),
                    explanation: "Matched via Tantivy full-text lexical index.".to_string(),
                    derivation: vec!["lexical".to_string()],
                }]),
            });
        }
        Ok(candidates)
    }

    /// Search using the disk-backed Tantivy lexical index, hydrating payloads from LadybugDB.
    ///
    /// Test-only positional convenience over [`TantivyLexicalRequest`]; the
    /// production entry point is [`Self::search_tantivy_lexical_with_options`].
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub async fn search_tantivy_lexical(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
        visibility: SearchVisibility,
        caller: CallerScope<'_>,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let SearchVisibility {
            include_tasks,
            include_archived,
        } = visibility;
        let CallerScope { domains, principal } = caller;
        self.search_tantivy_lexical_with_options(TantivyLexicalRequest {
            namespace,
            query,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            include_code_ast: true,
        })
        .await
    }

    /// Search using the disk-backed Tantivy lexical index with explicit `include_code_ast` gating.
    pub async fn search_tantivy_lexical_with_options(
        &self,
        request: TantivyLexicalRequest<'_>,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let TantivyLexicalRequest {
            namespace,
            query,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            include_code_ast,
        } = request;
        self.search_tantivy_lexical_paged(
            namespace,
            query,
            SearchPage { offset: 0, limit },
            SearchVisibility {
                include_tasks,
                include_archived,
            },
            CallerScope { domains, principal },
            include_code_ast,
        )
        .await
    }

    /// Page a Tantivy lexical search. `offset` skips ranked candidates an
    /// earlier truncated page already consumed; `next_offset` reports where
    /// the next page resumes.
    ///
    /// A fixed window can come back short: hydration re-asks the store for
    /// every backstop the index promised, so a stale index entry (archived,
    /// retired, ACL-revoked, superseded generation) is dropped after it
    /// consumed a slot. The window therefore doubles until the page fills,
    /// the index runs out, or [`MAX_LEXICAL_SCAN_ROWS`] is reached; a page
    /// that still cannot be filled is reported as `incomplete` rather than
    /// silently presented as the end of the results.
    pub async fn search_tantivy_lexical_paged(
        &self,
        namespace: &str,
        query: &str,
        page: SearchPage,
        visibility: SearchVisibility,
        caller: CallerScope<'_>,
        include_code_ast: bool,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let SearchPage { offset, limit } = page;
        let SearchVisibility {
            include_tasks,
            include_archived,
        } = visibility;
        let CallerScope { domains, principal } = caller;
        // Recovery-only rows must not enter the disk-backed tenant index.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(crate::traits::LexicalSearchOutcome::new(Vec::new(), false));
        }
        self.init(namespace).await?;
        if self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            let _ = self.rebuild_tantivy_lexical(Some(namespace)).await?;
        }
        // #149: read the pointers once for the whole page, then use the same
        // snapshot for the query clause (no stale row consumes a slot) and
        // for hydration (per-source re-check).
        let ns_owned = namespace.to_string();
        // ns-748: fail closed on read errors. A swallowed read error used to
        // look like "no pointers" and skipped generation filtering, admitting
        // staged/superseded docs.
        let active = self
            .with_conn(move |conn| ActiveGenerations::read_checked(conn, &ns_owned))
            .await?;
        // ns-748: match shared reachability. With no pointer rows at all
        // (`is_empty`), nothing is superseded and `reaches` keeps scoped rows,
        // so pass None to keep them searchable. Once pointer rows exist, apply
        // the generation clause so staged/superseded scoped docs are excluded
        // before TopDocs even when the active set is empty (scoped gen>0 rows
        // drop, unscoped gen0 rows stay).
        let active_set = if active.is_empty() {
            None
        } else {
            Some(active.active_generations_u64())
        };
        // Clamp before any arithmetic: a hostile offset must not turn into an
        // unbounded TopDocs request or overflow the engine's internal x8.
        let offset = offset.min(MAX_LEXICAL_SCAN_ROWS);
        let hydration_options = LexicalHydrationOptions {
            include_tasks,
            include_archived,
            include_code_ast,
            principal,
        };
        let matches_domains = |result: &crate::traits::SearchResult| {
            if domains.is_empty() {
                return true;
            }
            let row_domains = crate::domain::domain_keys(&result.payload.metadata);
            domains.iter().any(|d| row_domains.contains(d))
        };
        // A request larger than the scan cap cannot be satisfied even when the
        // capped page comes back full: say so instead of implying completion.
        let cap_restricted = limit > MAX_LEXICAL_SCAN_ROWS;
        let target = limit.clamp(1, MAX_LEXICAL_SCAN_ROWS);
        // Keep the historical `limit * 4` first fetch as the floor, then
        // double only when hydration drops enough hits to shorten the page.
        let mut window = target
            .saturating_mul(4)
            .clamp(target, MAX_LEXICAL_SCAN_ROWS);
        let mut attempted: HashSet<String> = HashSet::new();
        let mut hydrated_by_id: HashMap<String, crate::traits::SearchResult> = HashMap::new();
        let mut candidates: Vec<crate::traits::SearchResult> = Vec::new();
        let mut unfiltered: Vec<crate::traits::SearchResult> = Vec::new();
        let mut examined: usize;
        let last_exhausted = loop {
            let fetch = offset
                .saturating_add(window)
                .min(MAX_LEXICAL_SCAN_ROWS.saturating_mul(2));
            let hits = {
                let guard = self
                    .tantivy_lexical
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                let idx = guard.as_ref().expect("tantivy open");
                idx.search_with_active_generations(crate::lexical::LexicalSearchRequest {
                    namespace,
                    query_str: query,
                    limit: fetch,
                    include_tasks,
                    include_archived,
                    as_of: None,
                    active_generations: active_set.as_ref(),
                    include_code_ast,
                })?
            };
            let fetched = hits.len();
            // The caller's cursor skips candidates an earlier page already
            // examined; those are never re-hydrated for this page.
            let page_hits: Vec<_> = hits.into_iter().skip(offset).collect();
            // Hydrate by id, not by prefix position. Widening a window can
            // shift tied hits across the old boundary; a positional slice
            // then re-hydrates a displaced row and skips the row that moved
            // into the prefix. `attempted` also keeps dropped hits from being
            // re-queried on every widening.
            let fresh: Vec<_> = page_hits
                .iter()
                .filter(|hit| attempted.insert(hit.id.clone()))
                .cloned()
                .collect();
            if !fresh.is_empty() {
                for result in self
                    .hydrate_lexical_hits(namespace, &fresh, &active, &hydration_options)
                    .await?
                {
                    hydrated_by_id.insert(result.id.clone(), result);
                }
            }
            // Read the page back in rank order so widening cannot reorder it.
            examined = 0;
            candidates.clear();
            unfiltered.clear();
            for hit in &page_hits {
                if candidates.len() >= target {
                    break;
                }
                examined += 1;
                if let Some(result) = hydrated_by_id.get(&hit.id) {
                    if matches_domains(result) {
                        candidates.push(result.clone());
                    }
                    unfiltered.push(result.clone());
                }
            }
            let exhausted_now = fetched < fetch;
            if candidates.len() >= target || exhausted_now || window >= MAX_LEXICAL_SCAN_ROWS {
                break exhausted_now;
            }
            window = window.saturating_mul(2).min(MAX_LEXICAL_SCAN_ROWS);
        };
        // Documented fallback: a requested domain that selects nothing on this
        // page returns the unfiltered page instead, and says the filter was
        // applied nowhere.
        let mut domain_filter_applied = !domains.is_empty() && !candidates.is_empty();
        if candidates.is_empty() && !domains.is_empty() {
            candidates = std::mem::take(&mut unfiltered);
            domain_filter_applied = false;
        }
        let mut results = candidates;
        // A short page with the index exhausted is the true end of the
        // results; a short page that hit the widening cap still hides rows
        // below the examined prefix. A request above the cap is truncated by
        // definition.
        let mut incomplete = (results.len() < limit && !last_exhausted) || cap_restricted;
        results.truncate(target);
        // Re-read pointers and payloads at the seam so a concurrent archive or
        // ACL revoke cannot survive into the response.
        let recheck_ns = namespace.to_string();
        let current = self
            .with_conn(move |conn| ActiveGenerations::read_checked(conn, &recheck_ns))
            .await?;
        let before_revalidation = results.len();
        let results = revalidate_lexical_results(
            self,
            RevalidateRequest {
                namespace,
                results,
                active: &current,
                principal,
                include_tasks,
                include_archived,
                include_code_ast,
                domains,
                check_domain: domain_filter_applied,
            },
        )
        .await?;
        incomplete |= results.len() < before_revalidation;
        Ok(crate::traits::LexicalSearchOutcome {
            results,
            domain_filter_applied,
            incomplete,
            next_offset: offset.saturating_add(examined),
        })
    }

    /// Flush buffered time-series metrics into the `MemoryMetric` node table.
    pub async fn flush_metrics(&self) -> Result<usize> {
        self.init("default").await?;
        let batch = self.metrics.take_unflushed(None);
        if batch.is_empty() {
            return Ok(0);
        }
        let mut total_written = 0usize;
        for (key, samples, max_seq) in batch {
            let (ns, kind, name) = key.clone();
            let kind_str = kind.as_str().to_string();
            let count = samples.len();
            // Merge the buffered samples into the in-memory aggregates before
            // the write takes ownership, so query_metrics sees one continuous
            // series across the flush boundary.
            let _merged = self.metrics.range(&key, 0, i64::MAX, &samples);
            // #453: a metrics flush inserts a new node per sample, so it must
            // pay for its rows at admission like any other growing write.
            let incoming = samples.iter().fold(0u64, |total, sample| {
                let labels =
                    serde_json::to_string(&sample.labels).unwrap_or_else(|_| "{}".to_string());
                total.saturating_add(estimate_field_row_bytes(&[
                    &sample.id, &ns, &kind_str, &name, &labels,
                ]))
            });
            self.write_with_deadline_within_cap(
                "flushing time-series metrics",
                Some(incoming),
                move |conn| {
                let safe_ns = escape_ladybug_string(&ns);
                let safe_kind = escape_ladybug_string(&kind_str);
                let safe_name = escape_ladybug_string(&name);
                for s in &samples {
                    let safe_id = escape_ladybug_string(&s.id);
                    let labels_json =
                        serde_json::to_string(&s.labels).unwrap_or_else(|_| "{}".to_string());
                    let safe_labels = escape_ladybug_string(&labels_json);
                    let q = format!(
                        "MERGE (m:MemoryMetric {{id: '{}'}}) SET m.namespace = '{}', m.kind = '{}', m.name = '{}', m.ts = {}, m.value = {}, m.labels = '{}'",
                        safe_id, safe_ns, safe_kind, safe_name, s.ts, s.value, safe_labels
                    );
                    conn.query(&q)?;
                }
                Ok(())
            },
            )
            .await?;
            self.metrics.mark_flushed(&key, max_seq);
            total_written += count;
        }
        self.dirty.mark();
        Ok(total_written)
    }

    /// Query persisted `MemoryMetric` samples from LadybugDB, merged with in-memory samples.
    pub async fn query_db_metrics(
        &self,
        namespace: &str,
        kind: crate::time_series::MetricKind,
        name: &str,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
        limit: usize,
    ) -> Result<Vec<crate::time_series::Sample>> {
        self.init(namespace).await?;
        let ns_owned = namespace.to_string();
        let kind_str = kind.as_str().to_string();
        let name_owned = name.to_string();
        let db_samples = self
            .with_conn(move |conn| {
                let safe_ns = escape_ladybug_string(&ns_owned);
                let safe_kind = escape_ladybug_string(&kind_str);
                let safe_name = escape_ladybug_string(&name_owned);
                let q = format!(
                    "MATCH (m:MemoryMetric) WHERE m.namespace = '{}' AND m.kind = '{}' AND m.name = '{}' RETURN m.id, m.ts, m.value, m.labels",
                    safe_ns, safe_kind, safe_name
                );
                let rows = conn.query(&q)?;
                let mut out = Vec::new();
                for row in rows {
                    let row = row.row_result()?;
                    let id = format!("{}", row[0]);
                    let ts = format!("{}", row[1]).parse::<i64>().unwrap_or(0);
                    let value = format!("{}", row[2]).parse::<f64>().unwrap_or(0.0);
                    let labels_str = format!("{}", row[3]);
                    let labels: std::collections::BTreeMap<String, String> = if !labels_str.trim().is_empty() {
                        match serde_json::from_str(&labels_str) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::warn!("failed to parse task labels JSON '{}': {e}", labels_str);
                                std::collections::BTreeMap::new()
                            }
                        }
                    } else {
                        std::collections::BTreeMap::new()
                    };
                    out.push(crate::time_series::Sample {
                        id,
                        seq: 0,
                        ts,
                        value,
                        labels,
                    });
                }
                Ok(out)
            })
            .await?;

        let key = (namespace.to_string(), kind, name.to_string());
        let mut samples = self.metrics.range(
            &key,
            since_ts.unwrap_or(i64::MIN),
            until_ts.unwrap_or(i64::MAX),
            &db_samples,
        );
        if limit > 0 && samples.len() > limit {
            let start = samples.len() - limit;
            samples = samples.split_off(start);
        }
        Ok(samples)
    }

    /// Export a namespace's lexical documents and graph edges for WASM edge snapshot.
    pub async fn export_wasm_snapshot(
        &self,
        namespace: &str,
        include_retired: bool,
    ) -> Result<(
        Vec<crate::fts::LexicalDoc>,
        Vec<crate::graph_read::related::EdgeSpec>,
    )> {
        // `#8`: check BEFORE `init` -- a snapshot of the recovery namespace
        // is empty by definition and must not perform tenant schema work.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok((Vec::new(), Vec::new()));
        }
        self.init(namespace).await?;
        let ns_owned = namespace.to_string();
        let warn_ns = ns_owned.clone();
        let now_ts = chrono::Utc::now().timestamp();
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&ns_owned);
            let q = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.id, m.content, m.user_id, m.memory_type, m.location, m.metadata",
                safe_ns
            );
            let rows = conn.query(&q)?;
            let mut docs = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                let id = format!("{}", row[0]);
                let content = format!("{}", row[1]);
                let user_id = format!("{}", row[2]);
                let memory_type = format!("{}", row[3]);
                let location = format!("{}", row[4]);
                let metadata_str = format!("{}", row[5]);
                let metadata: Value =
                    parse_metadata_or_warn(&metadata_str, "metadata");
                let payload = MemoryPayload {
                    content,
                    user_id,
                    memory_type,
                    agent_name: None,
                    location,
                    location_lines: String::new(),
                    metadata,
                };
                let doc = Self::lexical_doc(&ns_owned, &id, &payload);
                if !include_retired {
                    if let Some(vt) = doc.valid_to {
                        if vt <= now_ts {
                            continue;
                        }
                    }
                    if doc.archived {
                        continue;
                    }
                }
                docs.push(doc);
            }

            let mut edges = Vec::new();
            for (table, rel_name) in [
                ("RELATES_TO", "related_to"),
                ("CONTAINS", "contained_by"),
                ("GOVERNS", "governs"),
                ("EXTRACTED_FROM", "extracted_from"),
                ("DEPENDS_ON", "depends_on"),
            ] {
                let eq = format!(
                    "MATCH (a:Memory)-[r:{}]->(b:Memory) WHERE a.namespace = '{}' AND b.namespace = '{}' RETURN a.id, b.id, r.source, r.valid_from, r.valid_to",
                    table, safe_ns, safe_ns
                );
                match conn.query(&eq) {
                    Ok(erows) => {
                        for erow in erows {
                            let erow = erow.row_result()?;
                            let from = format!("{}", erow[0]);
                            let to = format!("{}", erow[1]);
                            let src_str = format!("{}", erow[2]);
                            let vf = format!("{}", erow[3]).parse::<i64>().ok().filter(|v| *v > 0);
                            let vt = format!("{}", erow[4]).parse::<i64>().ok().filter(|v| *v > 0);
                            if !include_retired {
                                if let Some(vt_val) = vt {
                                    if vt_val <= now_ts {
                                        continue;
                                    }
                                }
                            }
                            if !src_str.is_empty() && src_str != *warn_ns {
                                tracing::debug!(
                                    "edge in '{}' carries origin source '{}'",
                                    warn_ns,
                                    src_str
                                );
                            }
                            edges.push(crate::graph_read::related::EdgeSpec {
                                source: from,
                                relation: rel_name.to_string(),
                                target: to,
                                valid_from: vf.unwrap_or(0),
                                valid_to: vt.unwrap_or(0),
                            });
                        }
                    }
                    Err(e) => { tracing::warn!("export_wasm_snapshot edge query failed: {e}"); }
                }
            }

            Ok((docs, edges))
        })
        .await
    }
}

/// The namespace a row with no recoverable owner is moved into (`#408`).
///
/// Quarantine is a namespace, not a separate table: the row keeps its id,
/// content and edges, and every ordinary read stays scoped away from it. No
/// row is ever deleted by the store-open migration.
/// Internal, collision-resistant namespace for rows whose owner could not be
/// proven. A plain `_quarantine` name used to be a legal tenant namespace, so
/// reserving it verbatim would hide pre-existing tenant data after an upgrade.
/// The long engine-internal name makes an accidental tenant collision
/// implausible while keeping quarantine rows queryable by an operator.
///
/// The name is syntactically valid under current namespace validation, but
/// [`reject_quarantine_namespace`] and the store's ordinary read and mutator
/// guards refuse it, so no caller can create or address it as tenant data. A
/// legacy store that already holds rows under a tenant literally named
/// `"_quarantine"` keeps those rows completely intact and accessible: they are
/// ordinary tenant rows and the migration never touches them (#19).
pub const QUARANTINE_NAMESPACE: &str = "__neurostrata_migration_quarantine_408_b76e9591";

/// Refuse an operation that would read or mutate the store-migration namespace
/// as if it were a tenant (`#7`, `#8`).
///
/// Quarantine rows are recoverable only through the explicit
/// [`LadybugStore::get_quarantined`] path. Every ordinary mutator and read
/// surface funnels its namespace through this check so a quarantined row's
/// content and edges can never be rewritten, deleted, archived or exposed by a
/// caller that happened to learn the reserved name.
fn reject_quarantine_namespace(namespace: &str, operation: &str) -> Result<()> {
    if namespace == QUARANTINE_NAMESPACE {
        anyhow::bail!(
            "namespace '{}' is reserved for store migration; {} is refused",
            QUARANTINE_NAMESPACE,
            operation
        );
    }
    Ok(())
}

/// Refuse a Memory write into `_embedded`: that scope stores the shared
/// embedded SHACL graphs, so a tenant row there would share their storage
/// identity. The internal embedded projection writes RDF rows, never Memory
/// rows, and is unaffected.
fn reject_embedded_namespace(namespace: &str, operation: &str) -> Result<()> {
    if namespace == crate::store::ontology_catalog::EMBEDDED_NAMESPACE {
        anyhow::bail!(
            "namespace '{}' is reserved for the shared embedded ontology projection; {} is refused",
            crate::store::ontology_catalog::EMBEDDED_NAMESPACE,
            operation
        );
    }
    Ok(())
}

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

mod checkpoint;
mod files;
mod graph_read;
mod hygiene_meta;
mod identity;
mod intake;
mod lexical;
mod limits;
mod migration;
mod search;
mod turn;
mod vector_store;
mod wal_probe;
mod wal_recovery;
#[cfg(test)]
use self::alias_race_hook::pause_if_armed;
#[cfg(test)]
pub(crate) use self::turn::store_busy_error_for_test;
#[cfg(test)]
pub(crate) use self::turn::StoreCaller;
#[cfg(test)]
use self::turn::{
    annotate_store_busy, read_holder, TurnHolder, BUSY_WARN_INTERVAL, LONG_TURN_WARN, MAX_TAG_CHARS,
};
pub(crate) use self::turn::{
    as_current_caller, current_store_caller, in_background, with_store_caller,
};
use self::turn::{
    bounded, wait_for_turn, warn_if_still_held, HolderMark, HolderSlot, StoreTurn, READ_TURN_BUDGET,
};
pub use self::turn::{is_store_busy, store_busy_message, BusyRetry};
#[cfg(test)]
pub use self::turn::{
    is_store_busy_pre_dispatch, StoreBusy, BUSY_READ_ATTEMPTS, BUSY_RETRY_WINDOW,
};
use self::wal_probe::{try_wal_pair_sizes, wal_pair_sizes, WalSide};

use self::checkpoint::{
    guarded_checkpoint, stop_checkpoints_after_pool_failure, CheckpointLatch, CheckpointRun,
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
use self::graph_read::related_links_query;
use self::graph_read::RELATED_FETCH_LIMIT;
#[cfg(test)]
use self::lexical::hydrate_lexical_hits;
use self::lexical::lexical_rows;
use self::lexical::revalidate_lexical_results;
pub(crate) use self::lexical::revalidate_lexical_snapshot_page;
pub(crate) use self::lexical::search_lexical_paged;
use self::lexical::take_lexical_row;
use self::lexical::LexicalHydrationOptions;
use self::lexical::RevalidateRequest;
#[cfg(test)]
use self::lexical::LEXICAL_ROWS_PER_TURN;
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

/// Whether a row came from another instance through the mesh. Such a row is
/// sovereign: no local pass may rewrite it.
pub(crate) fn has_foreign_mesh_origin(metadata: &Value) -> bool {
    metadata
        .get("mesh")
        .and_then(Value::as_object)
        .and_then(|mesh| mesh.get("origin"))
        .and_then(Value::as_str)
        .is_some_and(|origin| {
            origin.eq_ignore_ascii_case("foreign") || origin.eq_ignore_ascii_case("mesh-import")
        })
}
/// A fallible catalog existence probe. Only a genuine "no such table" answer
/// reads as absent; every other catalog/transient error propagates, so callers
/// that must fail closed do.
fn table_exists_checked(conn: &Connection, table: &str) -> Result<bool> {
    match conn.query(&format!("CALL table_info('{table}') RETURN *")) {
        Ok(_) => Ok(true),
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                Ok(false)
            } else {
                Err(error.into())
            }
        }
    }
}

fn memory_payload_from_row(row: &[lbug::Value]) -> MemoryPayload {
    let text = |index: usize| {
        row.get(index)
            .map(|value| format!("{value}"))
            .unwrap_or_default()
    };
    let agent_name = text(3);
    MemoryPayload {
        content: text(0),
        user_id: text(1),
        memory_type: text(2),
        agent_name: if agent_name.is_empty() || agent_name == "unknown" {
            None
        } else {
            Some(agent_name)
        },
        location: text(4),
        location_lines: text(5),
        metadata: parse_metadata_or_warn(&text(6), "metadata"),
    }
}

/// Read one memory row's mutable payload inside a caller-owned connection and
/// transaction. `None` means the row is gone.
fn memory_payload_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
    id: &str,
) -> Result<Option<MemoryPayload>> {
    let query = format!(
        "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata LIMIT 1",
        escape_ladybug_string(id),
        escape_ladybug_string(namespace)
    );
    let Some(row) = conn
        .query(&query)?
        .next()
        .map(|row| row.row_result())
        .transpose()?
    else {
        return Ok(None);
    };
    Ok(Some(memory_payload_from_row(&row)))
}

/// Every registry-row candidate in a namespace: the canonical derived id plus
/// any row whose metadata contains the durable `domain_registry` mark. This is a
/// raw candidate set (no payload-shape or activity prefilter); the shared
/// registry selector decides which row qualifies for active authority vs stored
/// plain read/write use.
fn registry_rows_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Vec<(String, MemoryPayload)>> {
    let canonical_id = crate::registry::registry_row_id(namespace);
    let marker = escape_ladybug_string("\"domain_registry\"");
    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND (m.metadata CONTAINS '{}' OR m.id = '{}') RETURN m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata, m.id",
        escape_ladybug_string(namespace),
        marker,
        escape_ladybug_string(&canonical_id)
    );
    let mut rows = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let payload = memory_payload_from_row(&row);
        let id = format!("{}", row[7]);
        rows.push((id, payload));
    }
    rows.sort_by(|(a, _), (b, _)| {
        (a != &canonical_id)
            .cmp(&(b != &canonical_id))
            .then_with(|| a.cmp(b))
    });
    Ok(rows)
}

/// The active registry row for catalog and index authority: inactive rows own no
/// managed source, so an archived, retired or mesh-conflicting canonical row
/// does not shadow another active marked row. Ambiguity is refused.
fn active_registry_row_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
    now_ts: i64,
) -> Result<Option<(String, MemoryPayload)>> {
    let canonical_id = crate::registry::registry_row_id(namespace);
    let rows = registry_rows_in_conn(conn, namespace)?;
    crate::registry::select_registry_row(
        namespace,
        &canonical_id,
        rows,
        crate::registry::RegistryLookupMode::Active { now_ts },
    )
}

/// The stored registry row for plain readers and in-place writers: the canonical
/// derived id counts regardless of shape/activity, and a single metadata-marked
/// relocated row is found even when inactive. Ambiguity is refused.
fn stored_registry_row_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Option<(String, MemoryPayload)>> {
    let canonical_id = crate::registry::registry_row_id(namespace);
    let rows = registry_rows_in_conn(conn, namespace)?;
    crate::registry::select_registry_row(
        namespace,
        &canonical_id,
        rows,
        crate::registry::RegistryLookupMode::Stored,
    )
}

/// Commit a write transaction, rolling back on either an inner error or a
/// failed COMMIT. The rollback is best-effort: the original error is the one
/// the caller must see.
fn finish_write_tx<T>(conn: &Connection<'_>, result: Result<T>) -> Result<T> {
    match result {
        Ok(value) => match conn.query("COMMIT") {
            Ok(_) => Ok(value),
            Err(error) => {
                let error = anyhow::anyhow!("transaction commit failed: {error}");
                Err(rollback_or_report(conn, error))
            }
        },
        Err(error) => Err(rollback_or_report(conn, error)),
    }
}

/// Roll back after a failed write and never swallow the rollback's own
/// failure: a transaction left open (or half-rolled-back) is exactly the
/// state an operator needs to hear about, so it is attached as context to
/// the primary error instead of being dropped.
fn rollback_or_report(conn: &Connection<'_>, error: anyhow::Error) -> anyhow::Error {
    match conn.query("ROLLBACK") {
        Ok(_) => error,
        Err(rollback_error) => {
            let message = format!("{error}; transaction rollback also failed: {rollback_error}");
            error.context(message)
        }
    }
}

/// Roll back a failed action write without swallowing the rollback's own
/// failure. `ActionError` is a closed vocabulary, so the primary variant is
/// preserved: a `Storage` message carries the appended rollback failure, and
/// any other variant is reported through the log instead of being rewritten.
fn rollback_or_report_action(
    conn: &Connection<'_>,
    error: crate::rdf::action::ActionError,
) -> crate::rdf::action::ActionError {
    use crate::rdf::action::ActionError;
    match conn.query("ROLLBACK") {
        Ok(_) => error,
        Err(rollback_error) => match error {
            ActionError::Storage(message) => ActionError::Storage(format!(
                "{message}; transaction rollback also failed: {rollback_error}"
            )),
            other => {
                tracing::error!(
                    "action transaction rollback also failed after '{other}': {rollback_error}"
                );
                other
            }
        },
    }
}

fn strip_iri_token(value: &str) -> &str {
    value
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(value)
}

fn graph_name_in_scope(scope: &NamespaceProjectionScope, graph: &GraphName) -> bool {
    match graph {
        GraphName::NamedNode(node) => {
            node.as_str().starts_with(&scope.graph_prefix)
                || node.as_str().starts_with(&scope.embedded_prefix)
        }
        _ => false,
    }
}

fn ontology_projection_role(metadata: &OntologyMetadata) -> ontobug::SchemaRole {
    match metadata.schema_role {
        crate::store::ontology_catalog::OntologySchemaRole::Ontology => {
            ontobug::SchemaRole::Ontology
        }
        crate::store::ontology_catalog::OntologySchemaRole::Shacl => ontobug::SchemaRole::Shacl,
    }
}

fn ontology_projection_options(metadata: &OntologyMetadata) -> ontobug::AddOptions {
    ontobug::AddOptions {
        applies_to: metadata
            .applies_to
            .iter()
            .filter_map(|graph| NamedNode::new(graph).ok())
            .map(GraphName::NamedNode)
            .collect(),
        version: metadata.version.clone(),
        imports: metadata
            .imports
            .iter()
            .filter_map(|import| NamedNode::new(import).ok())
            .collect(),
        inactive: false,
    }
}

/// Test-only instrumentation at the real managed-projection helper: how many
/// graphs a namespace projected, and in what order. Keyed by the projection
/// scope's namespace key so concurrently running tests never share a counter.
/// Production builds compile this out entirely.
#[cfg(test)]
pub(crate) mod managed_projection_probe;

/// Drop one managed graph inside the caller's transaction. The test fault is
/// checked after the drop so a rollback must restore the projection too.
fn drop_managed_ontology_graph_on_conn(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    graph: &ManagedOntologyGraphId,
) -> ontobug::Result<()> {
    let named = NamedNode::new(graph.graph_iri())?;
    catalog.drop_graph_on(conn, GraphNameRef::NamedNode(named.as_ref()), scope)?;
    if fault_injected!(OntologyProjectionDrop) {
        return Err(ontobug::Error::Other(
            "injected ontology projection drop failure".to_string(),
        ));
    }
    Ok(())
}

/// Add one managed graph inside the caller's transaction. The test fault is
/// checked after the add so a rollback must restore the source and remove the
/// destination projection.
fn add_managed_ontology_graph_on_conn(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    graph: &ManagedOntologyGraphId,
    document: &[u8],
    role: ontobug::SchemaRole,
    options: &ontobug::AddOptions,
) -> ontobug::Result<()> {
    let named = NamedNode::new(graph.graph_iri())?;
    catalog.add_on(
        conn,
        ontobug::AddOnRequest {
            role,
            graph: GraphNameRef::NamedNode(named.as_ref()),
            document,
            format: ontobug::oxigraph::io::RdfFormat::Turtle,
            options,
            scope,
        },
    )?;
    #[cfg(test)]
    managed_projection_probe::record(&scope.namespace_key, graph.graph_iri());
    // ontobug's registration writes empty provenance defaults. The store owns
    // the source identity (§6.2), so it stamps the columns here, inside the
    // same transaction as the registration it describes.
    let provenance = format!(
        "MATCH (e:SchemaEntry) WHERE e.graph = '{}' SET e.sourceKind = '{}', e.sourceId = '{}', e.projectorVersion = '{}'",
        escape_ladybug_string(graph.graph_iri()),
        escape_ladybug_string(graph.source_kind().as_str()),
        escape_ladybug_string(graph.source_id()),
        ontobug::ladybug::PROJECTOR_VERSION,
    );
    conn.query(&provenance)
        .map_err(|error| ontobug::Error::Other(format!("stamp SchemaEntry provenance: {error}")))?;
    if fault_injected!(OntologyProjectionSync) {
        return Err(ontobug::Error::Other(
            "injected ontology projection sync failure".to_string(),
        ));
    }
    Ok(())
}

/// Refuse to remove `target` while another active ontology in the same scope
/// imports it, by graph name or ontology IRI. The check is deliberately before
/// the drop: a refused mutation leaves rows and projections untouched.
fn ensure_no_dependent_managed_imports_on_conn(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    target: &ManagedOntologyGraphId,
    extra_identities: &[String],
) -> ontobug::Result<()> {
    let entries = catalog.list_on(conn)?;
    let target_token = format!("<{}>", target.graph_iri());
    let mut identities: BTreeSet<String> = extra_identities.iter().cloned().collect();
    identities.insert(target.graph_iri().to_string());
    if let Some(entry) = entries
        .iter()
        .find(|entry| entry.graph.to_string() == target_token)
    {
        if let Some(iri) = &entry.iri {
            identities.insert(iri.as_str().to_string());
        }
    }
    let rdf_type = format!("<{}>", ontobug::registry::RDF_TYPE);
    let owl_ontology = format!("<{}>", ontobug::registry::owl::ONTOLOGY);
    let owl_imports = format!("<{}>", ontobug::registry::owl::IMPORTS);
    for triple in catalog.read_triples_on(conn, &target_token, scope)? {
        if triple.predicate == rdf_type && triple.object == owl_ontology {
            identities.insert(strip_iri_token(&triple.subject).to_string());
        }
    }

    let mut dependents = BTreeSet::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.active && entry.role == ontobug::SchemaRole::Ontology)
    {
        if entry.graph.to_string() == target_token || !graph_name_in_scope(scope, &entry.graph) {
            continue;
        }
        let mut imports: BTreeSet<String> = entry
            .imports
            .iter()
            .map(|import| import.as_str().to_string())
            .collect();
        for triple in catalog.read_triples_on(conn, &entry.graph.to_string(), scope)? {
            if triple.predicate == owl_imports {
                imports.insert(strip_iri_token(&triple.object).to_string());
            }
        }
        if imports.iter().any(|import| identities.contains(import)) {
            dependents.insert(entry.graph.to_string());
        }
    }
    if dependents.is_empty() {
        return Ok(());
    }
    Err(ontobug::Error::Other(format!(
        "cannot remove ontology graph <{}>: still imported by active ontology graph(s) {}",
        target.graph_iri(),
        dependents.into_iter().collect::<Vec<_>>().join(", ")
    )))
}

/// The catalog's table names and kinds as one snapshot. Artifact names are
/// preflighted against it before the ledger records them, so a user-owned table
/// can never be claimed, renamed aside, or dropped by recovery.
fn catalog_tables(conn: &Connection) -> Result<HashMap<String, bool>> {
    let mut tables = HashMap::new();
    for row in conn.query("CALL show_tables() RETURN *")? {
        let row = row.row_result()?;
        if let (Some(lbug::Value::String(name)), Some(lbug::Value::String(kind))) =
            (row.get(1), row.get(2))
        {
            tables.insert(name.clone(), kind.to_ascii_lowercase().contains("rel"));
        }
    }
    Ok(tables)
}

/// Copy one snapshot member, bracketed by its source `(len, mtime)` (#95, #209).
///
/// A writer mutating the member between the stat calls means the copied bytes
/// are not one instant. One observed change is retried (the second attempt may
/// catch a settled file); a second change aborts the snapshot rather than
/// pairing a torn member with the rest of the set.
fn copy_file_bracketed_with<F: FnMut(&std::path::Path)>(
    source: &std::path::Path,
    dest: &std::path::Path,
    label: &str,
    mut between: F,
) -> Result<()> {
    let stamp = |path: &std::path::Path| -> Result<(u64, Option<std::time::SystemTime>)> {
        let meta = std::fs::metadata(path).map_err(|e| {
            anyhow::anyhow!(
                "could not stat the {} {:?} during the snapshot copy: {}",
                label,
                path,
                e
            )
        })?;
        Ok((meta.len(), meta.modified().ok()))
    };

    let mut attempts = 0u8;
    loop {
        let before = stamp(source)?;
        std::fs::copy(source, dest).map_err(|e| {
            anyhow::anyhow!(
                "could not copy the {} {:?} into the snapshot: {}",
                label,
                source,
                e
            )
        })?;
        // Production runs no hook; the seam exists so the retry/abort
        // arithmetic is testable without racing a real writer.
        between(source);
        let after = stamp(source)?;
        if before == after {
            return Ok(());
        }
        attempts += 1;
        if attempts > 1 {
            return Err(anyhow::anyhow!(
                "the {} {:?} changed during the snapshot copy twice; its bytes are not one instant, so the snapshot is aborted (#209)",
                label,
                source
            ));
        }
    }
}

/// [`copy_file_bracketed_with`] with no hook: the production copy.
fn copy_file_bracketed(
    source: &std::path::Path,
    dest: &std::path::Path,
    label: &str,
) -> Result<()> {
    copy_file_bracketed_with(source, dest, label, |_| {})
}

/// Append a literal suffix to a path (never `with_extension`, which would
/// rewrite a name that already carries one).
fn append_suffix(base: &std::path::Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Which WAL sides a store presents on disk right now (#209).
///
/// A store does **not** always have at most one side: the engine's
/// `preflight_wal_headers` accepts a mixed pair (both sides parse and agree on
/// the checksum flag) as a usable single store. So a snapshot records `Both`
/// and carries both byte streams; preferring the active side here would drop
/// committed data from the copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalRole {
    Active,
    Frozen,
    Both,
    None,
}

impl WalRole {
    /// Which WAL sides the store presents on disk right now (#209).
    ///
    /// A side is either absent or a regular file. A symlink is not "the WAL
    /// is somewhere else" -- it is a pointer, and following it would copy
    /// whatever it points at into the snapshot under the WAL's name (#241).
    /// A broken symlink is still a symlink, so it is refused rather than
    /// read as "there is no WAL here" (which would write a manifest
    /// claiming a role the store does not have). Anything that is not a
    /// regular file is refused for the same reason.
    fn on_disk(source: &std::path::Path) -> Result<Self> {
        let side = |suffix: &str| -> Result<bool> {
            let path = append_suffix(source, suffix);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    let file_type = meta.file_type();
                    if file_type.is_symlink() {
                        return Err(anyhow::anyhow!(
                            "the write-ahead log side {:?} is a symlink; refusing to copy it into the snapshot (#241)",
                            path
                        ));
                    }
                    if !file_type.is_file() {
                        return Err(anyhow::anyhow!(
                            "the write-ahead log side {:?} is not a regular file; refusing to copy it into the snapshot (#241)",
                            path
                        ));
                    }
                    Ok(true)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(anyhow::anyhow!(
                    "could not stat the write-ahead log side {:?}: {}",
                    path,
                    e
                )),
            }
        };
        match (side(".wal")?, side(".wal.checkpoint")?) {
            (true, true) => Ok(WalRole::Both),
            (true, false) => Ok(WalRole::Active),
            (false, true) => Ok(WalRole::Frozen),
            (false, false) => Ok(WalRole::None),
        }
    }

    /// The `wal_kind` value this role records in the manifest.
    fn as_manifest(self) -> &'static str {
        match self {
            WalRole::Active => crate::storage::snapshot::WAL_KIND_ACTIVE,
            WalRole::Frozen => crate::storage::snapshot::WAL_KIND_FROZEN,
            WalRole::Both => crate::storage::snapshot::WAL_KIND_BOTH,
            WalRole::None => crate::storage::snapshot::WAL_KIND_NONE,
        }
    }
}

impl LadybugStore {
    /// The snapshot retention budget `export_database` prunes with. The
    /// operator override `NEUROSTRATA_SNAPSHOT_RETENTION_COUNT` wins over
    /// the hygiene config, floored at one snapshot: a configured count below
    /// the config's five must be honoured, not raised to it (issue #89).
    /// An unset or unparseable override falls through to the hygiene
    /// config loaded from the default `config.json` path, so the persisted
    /// `storage_hygiene.snapshot_retention_count` is honoured.
    pub(crate) fn configured_snapshot_retention_count() -> usize {
        std::env::var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or_else(|| {
                crate::config::Config::from_default_path()
                    .ok()
                    .map(|c| c.storage_hygiene.snapshot_retention_count)
                    .unwrap_or_else(|| {
                        crate::storage::snapshot::StorageHygieneConfig::default()
                            .snapshot_retention_count
                    })
            })
            .max(1)
    }

    /// Snapshot the on-disk database files (`<source>`, `<source>.wal`, and
    /// `<source>.store-state.json`) into `dir` without opening the database.
    /// Used both by `export_database` (after an online `CHECKPOINT`) and by
    /// `neurostrata-mcp backup --no-open` when strict WAL verification refuses
    /// to open the store (`#196`).
    ///
    /// This is the uncoordinated entry point: the caller does not hold the
    /// store, so the manifest records `coordinated: false` (#209).
    pub fn export_database_files(source: &std::path::Path, dir: &std::path::Path) -> Result<()> {
        Self::export_database_files_with_provenance(source, dir, false)
    }

    /// [`Self::export_database_files`] that reports every copied member to
    /// `during_copy` as it is written (#241).
    ///
    /// The observer runs while the copy is still in flight, so a caller can
    /// observe the store *during* the copy window instead of only before or
    /// after it. That is what makes "the store lock is held across the whole
    /// window" a fact a caller can check rather than a claim it has to
    /// believe.
    pub fn export_database_files_observed(
        source: &std::path::Path,
        dir: &std::path::Path,
        during_copy: &dyn Fn(&str),
    ) -> Result<()> {
        Self::export_database_files_with_provenance_observed(source, dir, false, during_copy)
    }

    /// [`Self::export_database_files`] with an explicit provenance: `true`
    /// only when the caller holds the store for the whole copy (the online
    /// `export_database` path).
    fn export_database_files_with_provenance(
        source: &std::path::Path,
        dir: &std::path::Path,
        coordinated: bool,
    ) -> Result<()> {
        Self::export_database_files_with_provenance_observed(source, dir, coordinated, &|_| {})
    }

    /// [`Self::export_database_files_with_provenance`] that reports each
    /// copied member to `during_copy` (#241).
    fn export_database_files_with_provenance_observed(
        source: &std::path::Path,
        dir: &std::path::Path,
        coordinated: bool,
        during_copy: &dyn Fn(&str),
    ) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let target = dir.join("ladybug.store");
        // Bracketed copy: an external writer mutating the file between the
        // stat calls means the copy is torn, so retry once and abort the
        // snapshot if it still changes (issue #95).
        copy_file_bracketed(source, &target, "source store")?;
        during_copy("ladybug.store");

        // A WAL left behind after the checkpoint (or before recovery in
        // `--no-open` mode) rides along, so a restore replays or preserves it.
        // Its role is recorded (#209): `.wal` is active, `.wal.checkpoint` is
        // the frozen WAL of a crashed checkpoint, and a mixed pair carries
        // BOTH byte streams (`wal_kind: both`) — the frozen side is never
        // silently dropped. The copies get the same bracket as the database: a
        // WAL copied at a different instant than the database is exactly the
        // tear this snapshot must refuse.
        let wal_role = WalRole::on_disk(source)?;
        let dest_wal = dir.join("ladybug.store.wal");
        let dest_checkpoint_wal = dir.join("ladybug.store.wal.checkpoint");
        // A member this export does not produce must not survive from an
        // earlier export into the same directory.
        let remove_stale = |path: &std::path::Path| -> Result<()> {
            if path.exists() {
                std::fs::remove_file(path).map_err(|e| {
                    anyhow::anyhow!(
                        "could not remove the stale snapshot member {}: {}",
                        path.display(),
                        e
                    )
                })?;
            }
            Ok(())
        };
        match wal_role {
            WalRole::None => {
                remove_stale(&dest_wal)?;
                remove_stale(&dest_checkpoint_wal)?;
            }
            WalRole::Active | WalRole::Frozen => {
                let wal_suffix = if wal_role == WalRole::Frozen {
                    ".wal.checkpoint"
                } else {
                    ".wal"
                };
                copy_file_bracketed(
                    &append_suffix(source, wal_suffix),
                    &dest_wal,
                    "write-ahead log",
                )?;
                during_copy("ladybug.store.wal");
                remove_stale(&dest_checkpoint_wal)?;
            }
            WalRole::Both => {
                copy_file_bracketed(
                    &append_suffix(source, ".wal"),
                    &dest_wal,
                    "active write-ahead log",
                )?;
                during_copy("ladybug.store.wal");
                copy_file_bracketed(
                    &append_suffix(source, ".wal.checkpoint"),
                    &dest_checkpoint_wal,
                    "frozen write-ahead log",
                )?;
                during_copy("ladybug.store.wal.checkpoint");
            }
        }
        // The pair must not have moved under the copies: if a side appeared
        // or vanished while the snapshot ran, the recorded role describes a
        // different instant than the copied WAL.
        let wal_role_after = WalRole::on_disk(source)?;
        if wal_role_after != wal_role {
            return Err(anyhow::anyhow!(
                "the write-ahead log role changed during the snapshot copy ({} -> {}); the snapshot is aborted (#209)",
                wal_role.as_manifest(),
                wal_role_after.as_manifest()
            ));
        }

        // The checkpoint shadow and its pinned marker are the engine's record
        // of a checkpoint that had committed but not yet been applied (#209):
        // without them a restored crashed store cannot replay the
        // checkpointed prefix, so they ride along under their own names.
        for (suffix, member, label) in [
            (".shadow", "ladybug.store.shadow", "checkpoint shadow"),
            (
                ".pinned.tmp",
                "ladybug.store.pinned.tmp",
                "pinned-checkpoint marker",
            ),
        ] {
            let from = append_suffix(source, suffix);
            let to = dir.join(member);
            if from.exists() {
                copy_file_bracketed(&from, &to, label)?;
                during_copy(member);
            } else if to.exists() {
                std::fs::remove_file(&to).map_err(|e| {
                    anyhow::anyhow!(
                        "could not remove the stale {} from the snapshot: {}",
                        member,
                        e
                    )
                })?;
            }
        }

        let sidecar = crate::model_choice::store_state_path(&db_alias_key(source));
        let dest_sidecar = dir.join("ladybug.store.store-state.json");
        if sidecar.exists() {
            std::fs::copy(&sidecar, &dest_sidecar).map_err(|e| {
                anyhow::anyhow!(
                    "could not copy the store-state sidecar into the snapshot: {}",
                    e
                )
            })?;
            during_copy("ladybug.store.store-state.json");
        } else if dest_sidecar.exists() {
            std::fs::remove_file(&dest_sidecar).map_err(|e| {
                anyhow::anyhow!(
                    "could not remove the stale store-state sidecar from the snapshot: {}",
                    e
                )
            })?;
        }
        let provenance = if coordinated {
            crate::storage::snapshot::PROVENANCE_COORDINATED
        } else {
            crate::storage::snapshot::PROVENANCE_UNVERIFIED
        };
        let manifest = serde_json::json!({
            "format": crate::storage::snapshot::SNAPSHOT_FORMAT,
            "version": crate::storage::snapshot::SNAPSHOT_VERSION,
            "created_at": chrono::Utc::now().to_rfc3339(),
            "source": source.display().to_string(),
            "bytes": std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0),
            "coordinated": coordinated,
            "provenance": provenance,
            "wal_kind": wal_role.as_manifest(),
        });
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        crate::storage::snapshot::write_checksums(dir)
            .map_err(|e| anyhow::anyhow!("could not write snapshot checksums: {}", e))?;

        if let Some(parent) = dir.parent() {
            let keep = Self::configured_snapshot_retention_count();
            let expired = crate::storage::snapshot::select_expired_snapshots(parent, keep);
            if let Ok(expired) = expired {
                if !expired.is_empty() {
                    tracing::debug!("{} expired snapshots eligible for pruning", expired.len());
                }
            }
            if std::env::var("NEUROSTRATA_PRUNE_SNAPSHOTS").is_ok() {
                if let Err(e) = crate::storage::snapshot::prune_expired_snapshots(parent, keep) {
                    tracing::warn!("prune_expired_snapshots failed: {e}");
                }
            }
        }
        Ok(())
    }
    /// Clear a relink pending marker only while the pointer still names
    /// `generation` and carries that generation's provenance. An empty tree
    /// has nothing to replay but is still a completed relink.
    async fn clear_pending_relink_if_active(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<()> {
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            namespace, source_key,
        ));
        let lease = escape_ladybug_string(&crate::parser::generation::stage_lease_id(
            namespace, source_key, generation,
        ));
        let safe_ns = escape_ladybug_string(namespace);
        let safe_sk = escape_ladybug_string(source_key);
        self.write_with_deadline("clearing a no-work relink marker", move |conn| {
            // Legacy rows predate leases: their owner columns are the only
            // provenance available, so they still get a guarded clear.
            let clear = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' AND g.active_generation = {generation} AND (g.stage_lease_id = '{lease}' OR (g.stage_lease_id = '' AND g.namespace = '{safe_ns}' AND g.source_key = '{safe_sk}')) SET g.relink_pending = false, g.stage_lease_id = '{lease}'"
            );
            conn.query(&clear)?;
            Ok(())
        })
        .await
    }
}

/// Test-only publication barrier used by the process-crash fixture.
///
/// When the parent arms a phase and a generation, the matching call writes a
/// marker file and then blocks forever. The parent waits for the marker and
/// `SIGKILL`s the child, so the store is reopened from a real crash at that
/// exact point rather than from a simulated in-process failure. Compiled out
/// of production builds.
#[cfg(test)]
fn publication_phase_barrier(phase: &str, generation: u64) {
    let Ok(wanted_phase) = std::env::var("NEUROSTRATA_TEST_PUBLICATION_PHASE") else {
        return;
    };
    if wanted_phase != phase {
        return;
    }
    let wanted_generation = std::env::var("NEUROSTRATA_TEST_PUBLICATION_GENERATION")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    if wanted_generation != Some(generation) {
        return;
    }
    if let Ok(marker) = std::env::var("NEUROSTRATA_TEST_PUBLICATION_MARKER") {
        let _ = std::fs::write(marker, phase);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(test)]
thread_local! {
    static LEXICAL_PUBLISH_AFTER_HYDRATION: std::cell::RefCell<
        std::collections::VecDeque<(String, u64)>,
    > = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

impl LadybugStore {
    /// Explicit recovery read for rows the store quarantined. Ordinary read
    /// paths must not expose `__neurostrata_migration_quarantine_408_b76e9591`;
    /// an operator-directed repair path can still reach a specific row by id.
    #[cfg(test)]
    pub async fn get_quarantined(&self, id: &str) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.get_row(QUARANTINE_NAMESPACE, id, true).await
    }

    /// Update the non-key columns of a row an earlier release stored under an
    /// id DR-2 now refuses (for example a data-pool registry row whose pool id
    /// carries a slash).
    ///
    /// The strict upsert refuses the address and the engine refuses a `SET` on
    /// a primary key, so the row keeps its legacy identity and is updated in
    /// place. Its embedding slot, edges and lexical identity stay attached;
    /// only the payload columns change. Returns `false` when no such row
    /// exists, so a caller cannot mistake a vanished row for a committed write.
    /// A new row is never minted under an invalid id: the caller writes the
    /// hashed identity instead.
    pub(crate) async fn put_legacy_row_in_place(
        &self,
        namespace: &str,
        id: &str,
        payload: &MemoryPayload,
    ) -> Result<bool> {
        if namespace == QUARANTINE_NAMESPACE {
            anyhow::bail!("namespace '{QUARANTINE_NAMESPACE}' is reserved for store migration");
        }
        reject_embedded_namespace(namespace, "updating a legacy row")?;
        crate::domain::validate_namespace(namespace)?;
        if crate::domain::validate_id(id).is_ok() {
            anyhow::bail!("refusing to bypass DR-2 for the valid id '{id}'");
        }
        // No namespace-prefix ownership check: a legacy composite is not a
        // qualified id, and a pool id may itself contain `::`, which would
        // misread a harmless segment as a foreign owner. The writer turn scopes
        // the update to this exact namespace and id, so it cannot reach another
        // tenant's row.
        let namespace_owned = namespace.to_string();
        let id_owned = id.to_string();
        let content = payload.content.clone();
        let user_id = payload.user_id.clone();
        let memory_type = payload.memory_type.clone();
        let agent_name = payload.agent_name.clone().unwrap_or_default();
        let location = payload.location.clone();
        let location_lines = payload.location_lines.clone();
        let metadata = payload.metadata.to_string();
        // An in-place update rewrites the row's payload fields in full, so
        // it is a growing write for the cap even though it creates no row:
        // admit it with the payload's estimate instead of the unmetered
        // compatibility wrapper.
        let incoming = estimate_memory_write_bytes(0, id, namespace, payload);
        let updated = self
            .write_with_deadline_within_cap("updating a legacy row", Some(incoming), move |conn| {
                let safe_ns = escape_ladybug_string(&namespace_owned);
                let safe_id = escape_ladybug_string(&id_owned);
                let exists = conn
                    .query(&format!(
                        "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' RETURN m.id LIMIT 1"
                    ))?
                    .next()
                    .is_some();
                if !exists {
                    return Ok(false);
                }
                conn.query(&format!(
                    "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' \
                     SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', \
                     m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', \
                     m.metadata = '{}'",
                    escape_ladybug_string(&content),
                    escape_ladybug_string(&user_id),
                    escape_ladybug_string(&memory_type),
                    escape_ladybug_string(&agent_name),
                    escape_ladybug_string(&location),
                    escape_ladybug_string(&location_lines),
                    escape_ladybug_string(&metadata),
                ))?;
                Ok(true)
            })
            .await?;
        if updated {
            self.lexical_apply_doc(Self::lexical_doc(namespace, id, payload));
        }
        Ok(updated)
    }

    async fn get_row(
        &self,
        namespace: &str,
        id: &str,
        include_quarantine: bool,
    ) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        if namespace == QUARANTINE_NAMESPACE && !include_quarantine {
            return Ok(None);
        }
        let aliased = if include_quarantine {
            Ok(None)
        } else {
            // A qualified read must find the row an older binary wrote bare,
            // through the same alias the write path uses.
            self.resolve_legacy_alias(namespace, id).await
        };
        // The error is kept whole, never flattened to a string: a read that
        // cannot consult the alias table must report the original chain, and a
        // direct hit that answers anyway must say the lookup failed.
        let (aliased, alias_error) = match aliased {
            Ok(aliased) => (aliased, None),
            Err(error) => (None, Some(error)),
        };
        let namespace = namespace.to_string();
        let id = id.to_string();
        let mut candidates = vec![id.clone()];
        if let Some(aliased) = aliased {
            if aliased != id {
                candidates.push(aliased);
            }
        }
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            for (index, candidate) in candidates.into_iter().enumerate() {
                let safe_id = escape_ladybug_string(&candidate);
                let query = format!("MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' RETURN m.embedding, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata", safe_ns, safe_id);
                let mut result = conn.query(&query)?;
                let Some(row) = result.next().map(|r| r.row_result()).transpose()? else { continue };
                if index == 0 {
                    if let Some(error) = &alias_error {
                        tracing::warn!(
                            "legacy alias lookup failed during read; the direct row answered: {error:#}"
                        );
                    }
                }
                let vec = vector_from_value(&row[0])?;
                let content: String = format!("{}", row[1]);
                let uid: String = format!("{}", row[2]);
                let memory_type: String = format!("{}", row[3]);
                let agent_name: String = format!("{}", row[4]);
                let location: String = format!("{}", row[5]);
                let location_lines: String = format!("{}", row[6]);
                let metadata_str: String = format!("{}", row[7]);
                let metadata_val: Value = parse_metadata_or_warn(&metadata_str, "metadata");
                return Ok(Some((
                    vec,
                    MemoryPayload {
                        content,
                        user_id: uid,
                        memory_type,
                        agent_name: Some(agent_name),
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                )));
            }
            // A failed alias lookup is only forgiven when the direct row was
            // found above: turning it into a read miss would be silent. The
            // original error (with its source chain) is what the caller gets.
            match alias_error {
                Some(error) => Err(error.context("legacy alias lookup failed during read")),
                None => Ok(None),
            }
        })
        .await
    }
}

/// Read a stored embedding cell into a plain vector. The column is `FLOAT[N]`
/// -- an ARRAY -- but older readers saw a LIST, so both shapes are accepted.
/// A non-numeric cell is corruption, not a shorter vector: it is refused
/// rather than silently dropped.
fn vector_from_value(value: &lbug::Value) -> Result<Vec<f32>> {
    let mut vector: Vec<f32> = Vec::new();
    if let lbug::Value::Array(_, values) | lbug::Value::List(_, values) = value {
        for value in values {
            match value {
                lbug::Value::Float(f) => vector.push(*f),
                lbug::Value::Double(d) => vector.push(*d as f32),
                other => anyhow::bail!(
                    "corrupt embedding cell: expected FLOAT or DOUBLE, found {other:?}"
                ),
            }
        }
    }
    Ok(vector)
}

/// Recheck a legacy-shaped address inside the write turn. The owner check can
/// go stale when another caller deletes the row first; without this a write
/// could recreate a row whose shape new writes refuse. The check is scoped to
/// the namespace that asked: a same-id row owned elsewhere is a collision, not
/// permission to update it.
fn legacy_row_still_present(conn: &Connection, namespace: &str, id: &str) -> Result<bool> {
    let query = format!(
        "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) RETURN m LIMIT 1",
        escape_ladybug_string(id),
        escape_ladybug_string(namespace)
    );
    let mut result = conn.query(&query)?;
    Ok(result.next().map(|r| r.row_result()).transpose()?.is_some())
}

impl LadybugStore {
    /// The write behind `append_record` and `put_record`: one write turn,
    /// no store reads before it.
    ///
    /// `upsert` reads the store before it writes: a legacy-alias lookup, an
    /// ontology refresh (a typed scan of the namespace) and the symbol list
    /// for mention detection. A machine-made record with no edges, topology or
    /// domain has nothing for the first two to resolve, and on a large store
    /// the ontology read alone took 114-127 ms of a 170-373 ms audit write
    /// (median of 9). The bus that writes these records drops a subscriber at
    /// 250 ms. Mention detection is skipped on purpose: a machine-made
    /// record's text is not about the code its words happen to match, so it
    /// gets no `mentions` and no mention-detector edges, and an update in
    /// place removes any it carried. Metadata `upsert` would resolve first is
    /// refused rather than stored unresolved.
    async fn write_machine_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        mut payload: MemoryPayload,
        replace: bool,
    ) -> Result<()> {
        crate::domain::validate_id_for_namespace(id, namespace)?;
        let id = crate::domain::canonicalize_id_for_namespace(id, namespace)?;
        crate::domain::validate_namespace(namespace)?;
        crate::domain::validate_id(&id)?;
        if namespace == QUARANTINE_NAMESPACE {
            anyhow::bail!("namespace '_quarantine' is reserved for store migration");
        }
        reject_embedded_namespace(namespace, "an ingested record")?;
        // An ontology row owns a managed projection that only the upsert path
        // validates and synchronizes; a machine record would desynchronize it.
        if payload.memory_type == ONTOLOGY_MEMORY_TYPE {
            anyhow::bail!("an ontology row owns a managed projection; use upsert");
        }
        if crate::registry::is_registry_row(&payload.metadata) {
            anyhow::bail!("a registry row owns a managed projection; use upsert");
        }
        if let Some(key) = [
            "related_to",
            "contained_by",
            "governs",
            "extracted_from",
            "depends_on",
            "topology",
            "domain",
            "mentions",
        ]
        .iter()
        .find(|key| payload.metadata.get(**key).is_some())
        {
            anyhow::bail!("a machine-made record does not resolve metadata.{key}; use upsert");
        }
        // `upsert` refreshes the namespace's ontology after writing these two.
        if payload.memory_type == "action_type"
            || crate::registry::is_registry_row(&payload.metadata)
            || id == crate::registry::registry_row_id(namespace)
        {
            anyhow::bail!("an action type or registry row refreshes the ontology; use upsert");
        }
        self.guard_first_write()?;
        self.check_data_bearing_identity()?;

        // F0547/F0548/F0555: strip spoofed vault provenance/capability markers.
        // Trust only the internal vault import marker (not spoofable agent_name,
        // not mutable existing-row vault_source metadata).
        if is_trusted_vault_import(&payload.metadata) {
            if let Some(obj) = payload.metadata.as_object_mut() {
                obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
            }
        } else if metadata_claims_vault_provenance(&payload.metadata) {
            strip_vault_provenance(&mut payload.metadata);
        } else if let Some(obj) = payload.metadata.as_object_mut() {
            obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
        }

        // An empty vector means what an all-zero one means: no embedder
        // produced it, so the record carries metadata only. Normalizing it to
        // the store's zero vector keeps this write path in agreement with
        // `upsert`, which treats `vec![]` the same way (#632).
        let vector = if vector.is_empty() {
            vec![0.0; self.dimensions]
        } else {
            vector
        };
        // A metadata-only record is not embedder output: it must not flip the
        // sidecar to data-bearing before a real vector lands (#587).
        let incoming_real = vector.iter().any(|component| *component != 0.0);
        let first_write_flip = self.first_write_flip(!incoming_real);

        let mut payload = payload;
        if payload.metadata.is_object() {
            crate::domain::materialize_facets_bitemporal(
                &payload.memory_type,
                &mut payload.metadata,
                chrono::Utc::now().timestamp(),
            );
        }
        let safe_id = escape_ladybug_string(&id);
        let safe_ns = escape_ladybug_string(namespace);
        let fields = [
            ("content", escape_ladybug_string(&payload.content)),
            ("user_id", escape_ladybug_string(&payload.user_id)),
            ("memory_type", escape_ladybug_string(&payload.memory_type)),
            (
                "agent_name",
                escape_ladybug_string(payload.agent_name.as_deref().unwrap_or("unknown")),
            ),
            ("location", escape_ladybug_string(&payload.location)),
            (
                "location_lines",
                escape_ladybug_string(&payload.location_lines),
            ),
            (
                "metadata",
                escape_ladybug_string(&serde_json::to_string(&payload.metadata)?),
            ),
        ];
        let vec_str = cypher_float_array(&vector);
        let create = format!(
            "CREATE (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}', {}, embedding: {vec_str}}})",
            fields
                .iter()
                .map(|(k, v)| format!("{k}: '{v}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        // An all-zero vector is metadata only: on an update in place it
        // preserves whatever embedding the row already holds instead of
        // erasing a stored real one, the same contract `upsert` keeps (#632).
        let embedding_assignment = if incoming_real {
            format!(", m.embedding = {vec_str}")
        } else {
            String::new()
        };
        let update = format!(
            "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) SET {}{embedding_assignment}",
            fields
                .iter()
                .map(|(k, v)| format!("m.{k} = '{v}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let owner_query =
            format!("MATCH (m:Memory {{id: '{safe_id}'}}) RETURN m.namespace LIMIT 1");
        let drop_mentions = format!(
            "MATCH (a:Memory {{id: '{safe_id}'}})-[r:RELATES_TO]->(b:Memory) WHERE r.extractor = 'mention-detector' DELETE r"
        );
        let namespace_owned = namespace.to_string();
        let id_for_turn = id.clone();
        let what = if replace {
            "writing a record"
        } else {
            "appending a record"
        };
        self.write_with_deadline(what, move |conn| {
            // The target row may already own a managed projection even when
            // this record's own payload is ordinary (a retype-out), and ids are
            // globally unique: probe by id alone so a managed row in ANOTHER
            // namespace gets the same actionable refusal instead of a raw
            // primary-key violation. Ordinary cross-namespace collisions keep
            // their existing handling below.
            let target = conn
                .query(&format!(
                    "MATCH (m:Memory {{id: '{safe_id}'}}) RETURN m.namespace, m.memory_type, m.metadata LIMIT 1"
                ))?
                .next()
                .map(|row| row.row_result())
                .transpose()?;
            if let Some(row) = target {
                let target_namespace = row
                    .first()
                    .map(|value| format!("{value}"))
                    .unwrap_or_default();
                let target_type = row
                    .get(1)
                    .map(|value| format!("{value}"))
                    .unwrap_or_default();
                let target_metadata = row
                    .get(2)
                    .map(|value| format!("{value}"))
                    .unwrap_or_default();
                // Fail closed on unreadable metadata: defaulting it to `{}`
                // would silently bypass the registry-target refusal below.
                // Empty metadata is absence (legacy rows), not malformed JSON.
                let target_metadata: Value = if target_metadata.trim().is_empty() {
                    Value::Null
                } else {
                    serde_json::from_str(&target_metadata).map_err(|error| {
                        anyhow::anyhow!(
                            "memory '{id_for_turn}' has unreadable metadata ({error}); refusing the machine-record write"
                        )
                    })?
                };
                let where_clause = if target_namespace == namespace_owned {
                    String::new()
                } else {
                    format!(" in namespace '{target_namespace}'")
                };
                if target_type == ONTOLOGY_MEMORY_TYPE {
                    anyhow::bail!(
                        "memory '{id_for_turn}' is an ontology row{where_clause}; its managed projection is refreshed only by upsert -- use upsert"
                    );
                }
                if crate::registry::is_registry_row(&target_metadata) {
                    anyhow::bail!(
                        "memory '{id_for_turn}' is a registry row{where_clause}; its managed projection is refreshed only by upsert -- use upsert"
                    );
                }
            }
            if replace {
                let owner = conn
                    .query(&owner_query)?
                    .next()
                    .map(|row| row.row_result())
                    .transpose()?
                    .map(|row| format!("{}", row[0]));
                match owner {
                    Some(owner) if owner != namespace_owned => anyhow::bail!(
                        "cross-namespace id collision: record belongs to namespace '{owner}', cannot write it into '{namespace_owned}'"
                    ),
                    Some(_) => {
                        // Links first: if this fails, the row is unchanged.
                        conn.query(&drop_mentions)?;
                        conn.query(&update)?;
                    }
                    None => {
                        conn.query(&create)?;
                    }
                }
            } else {
                conn.query(&create)?;
            }
            // Only flip the sidecar to data‑bearing for a real vector. An
            // all‑zero vector is metadata‑only, so the store does not
            // prematurely mark itself data‑bearing before a real vector lands
            // (#587).
            if incoming_real {
                first_write_flip.flip_store_state_to_data(false);
            }
            Ok(())
        })
        .await?;
        self.metrics.record(
            namespace,
            crate::telemetry::anomaly::MetricKind::MemoryCount,
            "upsert",
            chrono::Utc::now().timestamp(),
            1.0,
            std::collections::BTreeMap::new(),
        );
        self.lexical_apply_doc(Self::lexical_doc(namespace, &id, &payload));
        Ok(())
    }
}

impl crate::traits::AsAny for LadybugStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A zero vector of `dimensions` floats, decimal-formatted for the engine's
/// `ARRAY_DISTANCE` binder (R16) -- the shape structural nodes store.
fn zero_vector_str(dimensions: usize) -> String {
    format!("[{}]", vec!["0.0"; dimensions].join(","))
}

/// Materialises a stub `file` node for a `GOVERNS` target that does not exist
/// yet (spec §3.2). The stub carries the legacy two-segment qualified id
/// (`namespace::path`), so `logical_path_of` still recovers the bare path a
/// rule names, and a later ingest replaces it. `ON CREATE` only: an existing
/// node is never overwritten.
fn materialize_stub_file_node(
    conn: &Connection,
    namespace: &str,
    declared: &str,
    zero_vec: &str,
) -> Result<String> {
    // A declaration that names a directory carries a trailing slash (the same
    // convention `KnownIds::resolve` already honours); an unindexed ancestor
    // directory must materialise as `directory` so the graph-read's
    // `AncestorDirectory` match finds it.
    let is_directory = declared.ends_with('/');
    let node_path = crate::parser::ingest::normalize_node_path(declared);
    if node_path.is_empty() {
        anyhow::bail!("cannot materialise a stub node for an empty path");
    }
    let stub_id = crate::parser::ingest::qualified_id(namespace, &node_path);
    let safe_id = escape_ladybug_string(&stub_id);
    let safe_ns = escape_ladybug_string(namespace);
    let safe_location = escape_ladybug_string(&node_path);
    // `#7`: never adopt an id a quarantined row already holds. The MERGE is
    // keyed by id alone, so it would otherwise silently keep a recovery-only
    // row as a live edge endpoint (and `ON CREATE` would not even run).
    let quarantine_probe = format!(
        "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.id LIMIT 1",
        safe_id,
        escape_ladybug_string(QUARANTINE_NAMESPACE)
    );
    if conn
        .query(&quarantine_probe)?
        .next()
        .map(|r| r.row_result())
        .transpose()?
        .is_some()
    {
        anyhow::bail!(
            "refusing to materialise stub '{stub_id}': that id belongs to a quarantined row"
        );
    }
    let memory_type = if is_directory { "directory" } else { "file" };
    let metadata = serde_json::json!({ "stub": true, "absolute_path": node_path });
    let safe_metadata = escape_ladybug_string(&serde_json::to_string(&metadata)?);
    let query = format!(
        "MERGE (m:Memory {{id: '{}'}}) ON CREATE SET m.namespace = '{}', m.content = '', m.user_id = 'auto-ingestor', m.memory_type = '{}', m.agent_name = 'neurostrata-stub', m.location = '{}', m.location_lines = '', m.metadata = '{}', m.embedding = {}",
        safe_id, safe_ns, memory_type, safe_location, safe_metadata, zero_vec
    );
    conn.query(&query)?;
    Ok(stub_id)
}

/// Deletes stub nodes (`agent_name = 'neurostrata-stub'`) whose logical path is
/// now held by the published generation, so a placeholder never shadows the
/// real ingested node that replaced it.
fn retire_replaced_stubs(
    conn: &Connection,
    namespace: &str,
    active_paths: &std::collections::HashSet<String>,
) -> Result<usize> {
    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.agent_name = 'neurostrata-stub' RETURN m.id",
        escape_ladybug_string(namespace)
    );
    let rows = conn.query(&query)?;
    let mut stubs = Vec::new();
    for row in rows {
        let row = row.row_result()?;
        let id = format!("{}", row[0]);
        let path = crate::parser::ingest::logical_path_of(&id);
        if active_paths.contains(path) {
            stubs.push(id);
        }
    }
    let mut removed = 0usize;
    for id in stubs {
        let del = format!(
            "MATCH (m:Memory {{id: '{}'}}) DETACH DELETE m",
            escape_ladybug_string(&id)
        );
        conn.query(&del)?;
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
std::thread_local! {
    static BRIDGE_ENRICHMENT_TEST_ACTIVE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// The links of one row without the text of its neighbors. One start row is an
/// index lookup; an `IN` list scans the table. `None` when there are more links
/// than the limit: then the list decides which are kept, as it does for several
/// start rows, because another plan would keep other links.
fn links_by_key<'a>(
    conn: &'a Connection,
    link: &str,
    start: &str,
    ns_filter: &str,
) -> Result<Option<lbug::QueryResult<'a>>> {
    let start = format!("a.id = '{}'", escape_ladybug_string(start));
    let limit = RELATED_FETCH_LIMIT + 1;
    let found = conn.query(&related_links_query(link, &start, ns_filter, "", limit))?;
    Ok((found.get_num_tuples() as usize <= RELATED_FETCH_LIMIT).then_some(found))
}

/// Diagnostic counters for work handed to the engine.
///
/// Process-wide on purpose: there is one store per process, and the question
/// they exist to answer -- does blocking work pile up and never come back -- is
/// about the process, not about any one call.
///
/// `STARTED` minus `FINISHED` is how many engine calls are inside lbug right
/// now. If that number climbs and does not come down, a deadline that could not
/// cancel its statement has left the work running, which is the hypothesis these
/// were added to test.
pub static ENGINE_CALLS_STARTED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub static ENGINE_CALLS_FINISHED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Writes whose caller gave up. The statement may still be running.
pub static WRITES_ABANDONED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Times the engine refused a second write transaction.
pub static WRITE_COLLISIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Reads that gave up waiting for the store turn before an engine call began.
pub static READ_TURNS_BUSY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Held by every test that makes a read give up busy, so the test that
/// counts [`READ_TURNS_BUSY`] sees only its own increment. Async-aware, so
/// a guard may be held across awaits: each `#[tokio::test]` runs on its own
/// runtime and thread, and a waiter yields instead of blocking that runtime.
#[cfg(test)]
pub(crate) static READ_TURNS_BUSY_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// How many engine calls are inside lbug right now.
pub fn engine_in_flight() -> u64 {
    ENGINE_CALLS_STARTED
        .load(std::sync::atomic::Ordering::Relaxed)
        .saturating_sub(ENGINE_CALLS_FINISHED.load(std::sync::atomic::Ordering::Relaxed))
}

/// The counters as a line worth logging.
pub fn engine_stats() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "{} in flight ({} started, {} finished), {} abandoned, {} collisions, {} read-turns busy",
        engine_in_flight(),
        ENGINE_CALLS_STARTED.load(Relaxed),
        ENGINE_CALLS_FINISHED.load(Relaxed),
        WRITES_ABANDONED.load(Relaxed),
        WRITE_COLLISIONS.load(Relaxed),
        READ_TURNS_BUSY.load(Relaxed)
    )
}

/// How many times a write retries after being refused the write transaction.
/// Waits are 25ms, 50ms and so on, and the caller's deadline caps the total
/// regardless, so this only decides how patient a single attempt is.
const WRITE_COLLISION_RETRIES: u32 = 6;

/// The engine's refusal when something else already holds the write
/// transaction. Worth recognising by name: the fix is to wait a moment, not to
/// report a failure, and the in-process lock cannot prevent every case -- the
/// background checkpoint and any other process opening the same database are
/// both outside it.
fn is_write_collision(err: &anyhow::Error) -> bool {
    err.to_string()
        .contains("Cannot start a new write transaction")
}

/// Whether a memory has been retired: its `valid_to` has passed, or it names
/// the memory that replaced it (see `is_retired_at`).
///
/// A retired row has to stop surfacing wherever results come from: the vector
/// match, the graph around that match, and the edges relinking replays.
/// Filtering only the first lets the graph hand back what the match left out.
fn is_retired(metadata: &Value) -> bool {
    is_retired_at(metadata, chrono::Utc::now().timestamp())
}

/// The retirement check every read surface shares (search, file recall,
/// GraphQL, SPARQL, exports) and the task gate delegates to. Callers that
/// fetch many rows in one pass capture `now` once.
///
/// The time test is `formal_kernel::is_retired_at` on `effective_valid_to`.
/// `archived` is not part of this check, because `include_archived` reads it
/// on its own.
pub(crate) fn is_retired_at(metadata: &Value, now: i64) -> bool {
    crate::formal_kernel::is_retired_at(effective_valid_to(metadata, now), now)
}

/// Explicit retirement markers outside `valid_to`/`superseded_by`: the
/// kernel's `retired` tombstone (bool, or a stringified bool from an import)
/// and a mesh lifecycle state that says the row is no longer active. This is
/// the single reading the store, the task gate, and Lock 2 share, so a
/// marker-only row is retired on every surface, not forgiven on reads.
fn explicit_retirement_marker(metadata: &Value) -> bool {
    let retired = match metadata.get("retired") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    let lifecycle = metadata
        .get("lifecycle_state")
        .and_then(Value::as_str)
        .is_some_and(|s| {
            s.eq_ignore_ascii_case("superseded") || s.eq_ignore_ascii_case("tombstoned")
        });
    retired || lifecycle
}

/// A present `valid_to` value as an epoch second, in whichever shape a writer
/// chose: integer, finite float (truncated), or RFC 3339 string. A present but
/// unreadable value reads as 0 (retired); `null` reads as absent.
pub(crate) fn parse_valid_to_value(value: &Value) -> Option<i64> {
    if value.is_null() {
        return None;
    }
    if let Some(i) = value.as_i64() {
        return Some(i);
    }
    if let Some(f) = value.as_f64().filter(|f| f.is_finite()) {
        return Some(f as i64);
    }
    if let Some(epoch) = value
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp())
    {
        return Some(epoch);
    }
    Some(0)
}

/// A present `valid_to` as an epoch second, in whichever shape a writer
/// chose: integer, finite float (truncated), or RFC 3339 string. A present
/// but unreadable value reads as 0 (retired): an expiry nobody can parse
/// must not keep a row live on any surface.
pub(crate) fn parse_valid_to_epoch(metadata: &Value) -> Option<i64> {
    parse_valid_to_value(metadata.get("valid_to")?)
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

/// The expiry a row's metadata actually asserts at `now`: its `valid_to`, and
/// `min(valid_to, now)` when a supersede or explicit-retirement marker proves
/// the row retired with a `valid_to` present; a marker-only row with no
/// `valid_to` reads as epoch 0. A marker-only row must not stay live forever,
/// and an unreadable `valid_to` is fail-closed at epoch 0 by
/// [`parse_valid_to_epoch`].
///
/// Metadata-only by design: whether a row is published at all is generation
/// state, decided by the callers that pin generations, not by rewriting the
/// expiry this predicate reports. There is no "staged-effective" exception
/// here: staged rows are hidden by generation state (publish/promote), not by
/// `valid_to`/`effective_valid_to`. If a staged row must be hidden before
/// promotion, that decision belongs at the generation/staging boundary, not in
/// this metadata predicate.
pub(crate) fn effective_valid_to(metadata: &Value, now: i64) -> Option<i64> {
    let valid_to = parse_valid_to_epoch(metadata);
    if is_superseded(metadata) || explicit_retirement_marker(metadata) {
        Some(valid_to.map_or(0, |v| v.min(now)))
    } else {
        valid_to
    }
}

/// Whether `superseded_by` names a replacement: any value but null or a
/// blank string.
fn is_superseded(metadata: &Value) -> bool {
    match metadata.get("superseded_by") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}

/// The ids a declared edge target could stand for when it is not already a
/// qualified id: the declaration generation-scoped into the active generation,
/// and every separator-anchored suffix of it, bare and scoped. A suffix is how a
/// legacy absolute path finds the file it meant.
fn declared_target_candidates(namespace: &str, active_gen: u64, declared: &str) -> Vec<String> {
    let declared = declared.replace('\\', "/");
    let mut candidates = vec![crate::parser::ingest::generation_scoped_id(
        namespace, active_gen, &declared,
    )];
    for (cut, _) in declared.match_indices('/') {
        let suffix = &declared[cut + 1..];
        if !suffix.is_empty() {
            candidates.push(suffix.to_string());
            candidates.push(crate::parser::ingest::generation_scoped_id(
                namespace, active_gen, suffix,
            ));
        }
    }
    candidates
}

/// Chooses among the ids that exist: the memory's own namespace first (in the
/// active generation), then the id exactly as declared, then a suffix -- but
/// only one. An ambiguous suffix produces no edge, because a wrong edge is
/// worse than a missing one.
fn pick_declared_target(
    namespace: &str,
    active_gen: u64,
    declared: &str,
    found: &[String],
) -> crate::traits::TargetResolution {
    let qualified = crate::parser::ingest::generation_scoped_id(
        namespace,
        active_gen,
        &declared.replace('\\', "/"),
    );
    if found.contains(&qualified) {
        return crate::traits::TargetResolution::Resolved(qualified);
    }
    if found.iter().any(|id| id == declared) {
        return crate::traits::TargetResolution::Resolved(declared.to_string());
    }
    let suffixes: Vec<String> = found
        .iter()
        .filter(|id| **id != qualified && id.as_str() != declared)
        .cloned()
        .collect();
    match suffixes.len() {
        0 => crate::traits::TargetResolution::Missing,
        1 => crate::traits::TargetResolution::Resolved(suffixes[0].clone()),
        _ => crate::traits::TargetResolution::Ambiguous(suffixes),
    }
}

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

/// Adds one to `access_count` and leaves the rest of the blob alone. Empty
/// metadata (raw empty/whitespace or JSON `null`) counts as a fresh object.
/// Damaged/unparseable or non-null non-object metadata is preserved unchanged
/// so a read never erases an access list or other metadata; reading must never
/// error.
fn bump_access_count(metadata: &str) -> String {
    let mut value: Value = if metadata.trim().is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_str(metadata) {
            Ok(Value::Null) => serde_json::json!({}),
            Ok(v) => v,
            Err(_) => return metadata.to_string(),
        }
    };
    if !value.is_object() {
        return metadata.to_string();
    }
    if let Some(obj) = value.as_object_mut() {
        let count = obj
            .get("access_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        obj.insert(
            "access_count".to_string(),
            serde_json::json!(count.saturating_add(1)),
        );
    }
    value.to_string()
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

/// Store state a catalog write on a caller-owned connection needs.
///
/// Detached from `&LadybugStore` so it can be moved into the `'static` write
/// closures that own the connection: it carries no connection and takes no
/// write turn.
#[derive(Clone)]
pub(crate) struct OntobugCatalogOnConn {
    dirty: Arc<Dirty>,
    db: Arc<Database>,
    local_path: PathBuf,
}

/// One managed `SchemaEntry` row as the catalog read surface reports it.
#[derive(Debug, Clone)]
struct StoredCatalogEntry {
    graph_iri: String,
    sha256: String,
    source_kind: String,
    source_id: String,
    projector_version: String,
}

/// One authoritative managed source the catalog should be projecting.
struct AuthoritativeCatalogSource {
    graph: ManagedOntologyGraphId,
    document: std::result::Result<Vec<u8>, String>,
    role: ontobug::SchemaRole,
    options: ontobug::AddOptions,
}

impl AuthoritativeCatalogSource {
    fn shacl(graph: ManagedOntologyGraphId, document: Vec<u8>) -> Self {
        Self {
            graph,
            document: Ok(document),
            role: ontobug::SchemaRole::Shacl,
            options: ontobug::AddOptions::default(),
        }
    }
}

fn catalog_column_value(row: &[lbug::Value], index: usize) -> String {
    match row.get(index) {
        Some(value) => {
            let text = format!("{value}");
            if text == "null" {
                String::new()
            } else {
                text
            }
        }
        None => String::new(),
    }
}

/// Every registered graph with its stored provenance, in graph order. The
/// registrations come from the schema catalog itself (a read, never DDL); the
/// provenance columns are the store-owned fields stamped beside them.
fn stored_catalog_entries(
    conn: &Connection<'_>,
    catalog: &ontobug::Catalog,
) -> Result<Vec<StoredCatalogEntry>> {
    let registered = catalog.list_on(conn)?;
    let mut metadata: HashMap<String, (String, String, String)> = HashMap::new();
    let rows = conn.query(
        "MATCH (e:SchemaEntry) RETURN e.graph, e.sourceKind, e.sourceId, e.projectorVersion",
    )?;
    for row in rows {
        let row = row.row_result()?;
        metadata.insert(
            catalog_column_value(&row, 0),
            (
                catalog_column_value(&row, 1),
                catalog_column_value(&row, 2),
                catalog_column_value(&row, 3),
            ),
        );
    }
    let mut entries = Vec::new();
    for entry in registered {
        let graph_iri = match entry.graph {
            GraphName::NamedNode(node) => node.as_str().to_string(),
            _ => continue,
        };
        let (source_kind, source_id, projector_version) =
            metadata.remove(&graph_iri).unwrap_or_default();
        entries.push(StoredCatalogEntry {
            graph_iri,
            sha256: entry.sha256.unwrap_or_default(),
            source_kind,
            source_id,
            projector_version,
        });
    }
    entries.sort_by(|a, b| a.graph_iri.cmp(&b.graph_iri));
    Ok(entries)
}

/// How many lossless `Statement` rows a managed graph stores. Presence is not
/// enough: a partial or corrupt projection keeps at least one row, so callers
/// compare this exact count with the source's expected projected count.
fn catalog_projection_statement_count(conn: &Connection<'_>, graph_iri: &str) -> Result<usize> {
    if !table_exists_checked(conn, "Statement")? {
        return Ok(0);
    }
    let token = format!("<{graph_iri}>");
    let query = format!(
        "MATCH (a:RdfNode)-[s:Statement]->(b:RdfNode) WHERE s.graph = '{}' RETURN count(*)",
        escape_ladybug_string(&token)
    );
    let mut rows = conn.query(&query)?;
    let Some(row) = rows.next().map(|row| row.row_result()).transpose()? else {
        return Ok(0);
    };
    Ok(catalog_column_value(&row, 0).parse::<usize>().unwrap_or(0))
}

/// The authoritative managed sources for one namespace: the shared embedded
/// manifest, the active registry SHACL row, and every active ontology memory
/// row. The registry row is located by its metadata mark (canonical id first)
/// so a relocated row keeps owning its graph. A source that cannot be
/// projected is returned as an error so callers can report `invalid_source`
/// (verify) or fail closed (project).
fn load_authoritative_catalog_sources(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Vec<AuthoritativeCatalogSource>> {
    let mut sources: Vec<AuthoritativeCatalogSource> =
        crate::store::ontology_catalog::embedded_manifest()
            .into_iter()
            .map(|(graph, document)| AuthoritativeCatalogSource::shacl(graph, document))
            .collect();
    let now_ts = chrono::Utc::now().timestamp();

    if let Some((registry_id, payload)) = active_registry_row_in_conn(conn, namespace, now_ts)? {
        match crate::store::ontology_catalog::registry_projection_document(
            namespace,
            &registry_id,
            &payload,
        ) {
            Ok(Some((graph, document))) => {
                sources.push(AuthoritativeCatalogSource::shacl(graph, document));
            }
            Ok(None) => {}
            Err(error) => {
                if let Ok(graph) =
                    ManagedOntologyGraphId::registry_with_source(namespace, &registry_id)
                {
                    sources.push(AuthoritativeCatalogSource {
                        graph,
                        document: Err(error.to_string()),
                        role: ontobug::SchemaRole::Shacl,
                        options: ontobug::AddOptions::default(),
                    });
                }
            }
        }
    }

    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = '{}' RETURN m.id",
        escape_ladybug_string(namespace),
        escape_ladybug_string(ONTOLOGY_MEMORY_TYPE)
    );
    let rows = conn.query(&query)?;
    let mut ids = Vec::new();
    for row in rows {
        let row = row.row_result()?;
        ids.push(catalog_column_value(&row, 0));
    }
    ids.sort();
    ids.dedup();
    for id in ids {
        let Some(payload) = memory_payload_in_conn(conn, namespace, &id)? else {
            continue;
        };
        if payload.memory_type != ONTOLOGY_MEMORY_TYPE {
            continue;
        }
        let Some((_valid_from, id, payload)) = active_index_row(id, payload, now_ts) else {
            continue;
        };
        match crate::store::ontology_catalog::ontology_projection_document(namespace, &id, &payload)
        {
            Ok(Some((graph, document, metadata))) => {
                sources.push(AuthoritativeCatalogSource {
                    graph,
                    document: Ok(document),
                    role: ontology_projection_role(&metadata),
                    options: ontology_projection_options(&metadata),
                });
            }
            Ok(None) => {}
            Err(error) => {
                if let Ok(graph) = ManagedOntologyGraphId::memory(namespace, &id) {
                    sources.push(AuthoritativeCatalogSource {
                        graph,
                        document: Err(error.to_string()),
                        role: ontobug::SchemaRole::Shacl,
                        options: ontobug::AddOptions::default(),
                    });
                }
            }
        }
    }
    sources.sort_by(|a, b| a.graph.graph_iri().cmp(b.graph.graph_iri()));
    Ok(sources)
}

/// Namespace keys read per discovery page. The batch size is fixed at 256;
/// keyset pagination means there is no total-row cap.
const CATALOG_DISCOVERY_PAGE_SIZE: usize = 256;

/// The authoritative sources a startup reconcile should project for one
/// namespace: the active registry SHACL row and every active ontology memory
/// row.
///
/// Inactive (archived, retired or mesh-conflicting) rows are non-authoritative:
/// their managed graphs are omitted here and therefore become deterministic
/// drop targets. A source that exists but cannot be projected fails the
/// reconcile; it is reported, never destructively dropped.
fn load_reconcile_authoritative_sources(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Vec<AuthoritativeCatalogSource>> {
    use crate::store::ontology_catalog as catalog_surface;
    let mut sources = Vec::new();
    let now_ts = chrono::Utc::now().timestamp();

    // The registry row is authoritative like an ontology row: an archived,
    // retired or mesh-conflicting registry owns no projection and its managed
    // graph becomes a drop target. Metadata locates a relocated row's actual
    // id so its destination graph stays authoritative.
    if let Some((registry_id, payload)) = active_registry_row_in_conn(conn, namespace, now_ts)? {
        match catalog_surface::registry_projection_document(namespace, &registry_id, &payload) {
            Ok(Some((graph, document))) => {
                sources.push(AuthoritativeCatalogSource::shacl(graph, document));
            }
            Ok(None) => {}
            Err(error) => anyhow::bail!(
                "cannot reconcile invalid registry SHACL in namespace '{namespace}': {error}"
            ),
        }
    }

    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = '{}' RETURN m.id",
        escape_ladybug_string(namespace),
        escape_ladybug_string(ONTOLOGY_MEMORY_TYPE)
    );
    let mut ids = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        ids.push(catalog_column_value(&row, 0));
    }
    ids.sort();
    ids.dedup();
    for id in ids {
        let Some(payload) = memory_payload_in_conn(conn, namespace, &id)? else {
            continue;
        };
        if payload.memory_type != ONTOLOGY_MEMORY_TYPE {
            continue;
        }
        if active_index_row(id.clone(), payload.clone(), now_ts).is_none() {
            continue;
        }
        match catalog_surface::ontology_projection_document(namespace, &id, &payload) {
            Ok(Some((graph, document, metadata))) => sources.push(AuthoritativeCatalogSource {
                graph,
                document: Ok(document),
                role: ontology_projection_role(&metadata),
                options: ontology_projection_options(&metadata),
            }),
            Ok(None) => {}
            Err(error) => anyhow::bail!(
                "cannot reconcile invalid ontology source '{id}' in namespace '{namespace}': {error}"
            ),
        }
    }
    sources.sort_by(|a, b| a.graph.graph_iri().cmp(b.graph.graph_iri()));
    Ok(sources)
}

/// One scope's deterministic reconcile inside the caller's transaction.
///
/// For every managed graph in scope: skip when source kind, source id,
/// projector version, SHA-256 and projection presence all match; replace
/// otherwise; drop a managed graph whose authoritative source was removed or
/// went inactive. Only managed NeuroStrata graph IRIs owned by this scope are
/// ever considered, so unmanaged graphs survive untouched.
fn reconcile_managed_graphs_in_tx(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    namespace: &str,
    embedded_only: bool,
) -> Result<()> {
    use crate::store::ontology_catalog as catalog_surface;

    let mut desired: Vec<AuthoritativeCatalogSource> = if embedded_only {
        catalog_surface::embedded_manifest()
            .into_iter()
            .map(|(graph, document)| AuthoritativeCatalogSource::shacl(graph, document))
            .collect()
    } else {
        load_reconcile_authoritative_sources(conn, namespace)?
    };
    desired.sort_by(|a, b| a.graph.graph_iri().cmp(b.graph.graph_iri()));
    // Fail closed on any invalid source before the first mutation: no partial
    // managed set.
    for source in &desired {
        if let Err(error) = &source.document {
            anyhow::bail!("cannot reconcile {}: {error}", source.graph.graph_iri());
        }
    }

    let entries = stored_catalog_entries(conn, catalog)?;
    let owned: Vec<&StoredCatalogEntry> = entries
        .iter()
        .filter(|entry| {
            ManagedOntologyGraphId::parse(&entry.graph_iri).is_some_and(|graph| {
                graph.namespace_key() == scope.namespace_key
                    && if embedded_only {
                        graph.source_kind()
                            == catalog_surface::ManagedOntologySourceKind::EmbeddedShacl
                    } else {
                        graph.source_kind()
                            != catalog_surface::ManagedOntologySourceKind::EmbeddedShacl
                    }
            })
        })
        .collect();
    let stored: HashMap<&str, &StoredCatalogEntry> = owned
        .iter()
        .map(|entry| (entry.graph_iri.as_str(), *entry))
        .collect();

    let mut desired_iris: BTreeSet<&str> = BTreeSet::new();
    for source in &desired {
        let graph_iri = source.graph.graph_iri();
        desired_iris.insert(graph_iri);
        let document = source
            .document
            .as_ref()
            .expect("invalid sources were refused above");
        // The projection is exactly the Statement rows: compare the stored
        // count with the source's expected projected count. A document with
        // no triples legitimately expects zero, so it is healthy, not absent.
        let expected_statements =
            catalog_surface::projected_statement_count(graph_iri, document)
                .map_err(|error| anyhow::anyhow!("cannot reconcile {graph_iri}: {error}"))?;
        let existing = stored.get(graph_iri).copied();
        let stored_statements = match existing {
            None => 0,
            Some(_) => catalog_projection_statement_count(conn, graph_iri)?,
        };
        let matching = existing.is_some_and(|entry| {
            entry.sha256 == catalog_surface::sha256_hex(document)
                && entry.source_kind == source.graph.source_kind().as_str()
                && entry.source_id == source.graph.source_id()
                && entry.projector_version == ontobug::ladybug::PROJECTOR_VERSION
                && stored_statements == expected_statements
        });
        if matching {
            continue;
        }
        if existing.is_some() {
            drop_managed_ontology_graph_on_conn(catalog, conn, scope, &source.graph)?;
        }
        add_managed_ontology_graph_on_conn(
            catalog,
            conn,
            scope,
            &source.graph,
            document,
            source.role,
            &source.options,
        )?;
    }

    for entry in &owned {
        if desired_iris.contains(entry.graph_iri.as_str()) {
            continue;
        }
        let Some(graph) = ManagedOntologyGraphId::parse(&entry.graph_iri) else {
            continue;
        };
        drop_managed_ontology_graph_on_conn(catalog, conn, scope, &graph)?;
    }
    Ok(())
}

impl LadybugStore {
    /// Snapshot the store state
    /// [`Self::with_ontobug_catalog_on_conn`] needs for a caller-owned
    /// connection.
    pub(crate) fn ontobug_catalog_on_conn(&self) -> OntobugCatalogOnConn {
        OntobugCatalogOnConn {
            dirty: Arc::clone(&self.dirty),
            db: Arc::clone(&self.db),
            local_path: self.local_path.clone(),
        }
    }

    /// Executes `f` against an `ontobug::Catalog` while holding `self.write_lock`
    /// across both schema initialization and the caller's catalog operation.
    ///
    /// Only the explicit catalog `project` operator command uses this wrapper:
    /// ordinary reads use [`Self::ontology_catalog_read`] and ordinary source
    /// mutations use [`Self::with_ontobug_catalog_on_conn`].
    pub async fn with_ontobug_catalog<F, R>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut ontobug::Catalog) -> ontobug::Result<R>,
    {
        let _guard = self
            .acquire_write_turn_within(
                "updating the ontobug catalog",
                write_turn_budget(),
                std::panic::Location::caller(),
            )
            .await?;
        // Constructed only after the turn is held: a caller that gave up while
        // queued returns above and marks nothing, while schema init or a caller
        // mutation that ends in an error still leaves the flag set for a
        // checkpoint to flush.
        let _dirty = MarkDirtyOnDrop {
            dirty: Arc::clone(&self.dirty),
        };
        let mut catalog = ontobug::Catalog::from_database(self.db.clone(), &self.local_path)
            .map_err(|e| anyhow::anyhow!(e))?;
        f(&mut catalog).map_err(|e| anyhow::anyhow!(e))
    }

    /// Run catalog work on a connection and transaction the caller already
    /// owns. No write turn is taken here and no connection is opened: the
    /// helper only carries the store's database handle, path and dirty flag
    /// into the caller's existing write callback.
    pub(crate) fn with_ontobug_catalog_on_conn<T, F>(
        context: &OntobugCatalogOnConn,
        conn: &Connection<'_>,
        scope: &NamespaceProjectionScope,
        f: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce(
            &ontobug::Catalog,
            &Connection<'_>,
            &NamespaceProjectionScope,
        ) -> ontobug::Result<T>,
    {
        Self::with_ontobug_catalog_on_conn_inner(
            Arc::clone(&context.dirty),
            Arc::clone(&context.db),
            context.local_path.clone(),
            conn,
            scope,
            f,
        )
    }

    /// The body of [`Self::with_ontobug_catalog_on_conn`], taking the pieces a
    /// `'static` write closure can capture instead of `&self`.
    fn with_ontobug_catalog_on_conn_inner<T, F>(
        dirty: Arc<Dirty>,
        db: Arc<Database>,
        local_path: PathBuf,
        conn: &Connection<'_>,
        scope: &NamespaceProjectionScope,
        f: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce(
            &ontobug::Catalog,
            &Connection<'_>,
            &NamespaceProjectionScope,
        ) -> ontobug::Result<T>,
    {
        // Marked before the callback can mutate anything: an error after a
        // partial projection still leaves a checkpoint to flush the WAL.
        dirty.mark();
        let catalog = ontobug::Catalog::from_database_uninitialized(db, &local_path);
        f(&catalog, conn, scope).map_err(|e| anyhow::anyhow!(e))
    }

    /// Answer one `status`/`verify`/`graphs` catalog read.
    ///
    /// The caller validates the namespace and resolves the principal. This
    /// method never takes the catalog write wrapper, runs DDL or marks the
    /// store dirty: after a schema-ready probe it reads over the ordinary read
    /// connection, so a fresh or absent catalog is answered, never created.
    /// Namespace-scoped entries are filtered by ReBAC here; the shared
    /// embedded manifest stays readable by everyone.
    pub async fn ontology_catalog_read(
        &self,
        namespace: &str,
        request: crate::store::ontology_catalog::CatalogReadRequest,
        principal: &str,
    ) -> Result<Value> {
        use crate::store::ontology_catalog as catalog_surface;
        if catalog_surface::is_reserved_projection_namespace(namespace) {
            return Ok(catalog_surface::catalog_refused_reply(
                request.action,
                namespace,
                "QUARANTINE_NAMESPACE",
                "the migration quarantine namespace has no ontology catalog",
            ));
        }
        let namespace_owned = namespace.to_string();
        let principal_owned = principal.to_string();
        let db = Arc::clone(&self.db);
        let local_path = self.local_path.clone();
        self.with_conn(move |conn: &Connection| -> Result<Value> {
            if !table_exists_checked(conn, "SchemaEntry")? {
                return Ok(catalog_surface::catalog_uninitialized_reply(
                    request.action,
                    &namespace_owned,
                ));
            }
            let catalog =
                ontobug::Catalog::from_database_uninitialized(Arc::clone(&db), &local_path);
            let scope = catalog_surface::namespace_projection_scope(&namespace_owned)
                .map_err(|error| anyhow::anyhow!(error))?;
            let now_ts = chrono::Utc::now().timestamp();
            let registry = active_registry_row_in_conn(conn, &namespace_owned, now_ts)?
                .map(|(_registry_id, payload)| payload);
            let namespace_readable = registry.as_ref().is_some_and(|payload| {
                crate::rebac::can_read_memory(&principal_owned, &payload.user_id, &payload.metadata)
            });
            // A namespace-scoped graph is readable through its own source row's
            // policy; when the row is gone, only the namespace registry policy
            // can speak for it. Missing or unreadable rows never become visible.
            //
            // `effective_source_id` is the identity the catalog stored beside
            // the graph. Parsing a graph IRI cannot recover it: a memory IRI
            // carries only a hash and a relocated registry IRI the namespace
            // formula. Authoritative sources already carry their effective id,
            // so they pass `None`; entries pass their stored `sourceId`.
            let readable = |graph: &ManagedOntologyGraphId,
                            effective_source_id: Option<&str>|
             -> Result<bool> {
                if graph.source_kind()
                    == crate::store::ontology_catalog::ManagedOntologySourceKind::EmbeddedShacl
                {
                    return Ok(true);
                }
                let source_id = effective_source_id
                    .filter(|id| !id.trim().is_empty())
                    .unwrap_or_else(|| graph.source_id());
                if let Some(payload) = memory_payload_in_conn(conn, &namespace_owned, source_id)? {
                    return Ok(crate::rebac::can_read_memory(
                        &principal_owned,
                        &payload.user_id,
                        &payload.metadata,
                    ));
                }
                Ok(namespace_readable)
            };
            let in_scope = |graph: &ManagedOntologyGraphId| {
                graph.source_kind()
                    == crate::store::ontology_catalog::ManagedOntologySourceKind::EmbeddedShacl
                    || graph.namespace_key() == scope.namespace_key
            };

            let entries = stored_catalog_entries(conn, &catalog)?;
            let sources = load_authoritative_catalog_sources(conn, &namespace_owned)?;
            let mut source_map: HashMap<String, &AuthoritativeCatalogSource> = HashMap::new();
            for source in &sources {
                if readable(&source.graph, None)? {
                    source_map.insert(source.graph.graph_iri().to_string(), source);
                }
            }

            let mut visible_entries: Vec<crate::store::ontology_catalog::CatalogGraphEntry> =
                Vec::new();
            for entry in &entries {
                let Some(graph) = ManagedOntologyGraphId::parse(&entry.graph_iri) else {
                    continue;
                };
                if !in_scope(&graph) || !readable(&graph, Some(entry.source_id.as_str()))? {
                    continue;
                }
                let mut drift = Vec::new();
                match source_map.get(entry.graph_iri.as_str()) {
                    None => drift.push(catalog_surface::DRIFT_MISSING_SOURCE.to_string()),
                    Some(source) => match &source.document {
                        Err(_) => drift.push(catalog_surface::DRIFT_INVALID_SOURCE.to_string()),
                        Ok(document) => {
                            if entry.sha256 != catalog_surface::sha256_hex(document) {
                                drift.push(catalog_surface::DRIFT_STALE_HASH.to_string());
                            }
                            let expected = catalog_surface::projected_statement_count(
                                &entry.graph_iri,
                                document,
                            )
                            .map_err(|error| {
                                anyhow::anyhow!("cannot verify {}: {error}", entry.graph_iri)
                            })?;
                            if catalog_projection_statement_count(conn, &entry.graph_iri)?
                                != expected
                            {
                                drift.push(catalog_surface::DRIFT_MISSING_PROJECTION.to_string());
                            }
                        }
                    },
                }
                visible_entries.push(catalog_surface::CatalogGraphEntry {
                    graph_iri: entry.graph_iri.clone(),
                    source_kind: entry.source_kind.clone(),
                    source_id: entry.source_id.clone(),
                    projector_version: entry.projector_version.clone(),
                    sha256: entry.sha256.clone(),
                    drift,
                });
            }
            visible_entries.sort_by(|a, b| a.graph_iri.cmp(&b.graph_iri));

            if request.action == catalog_surface::CatalogAction::Verify {
                let mut findings: Vec<catalog_surface::CatalogDriftFinding> = Vec::new();
                // Like `readable`, the filter compares the effective source id
                // when the caller has it (entries) and the graph's own id
                // otherwise (authoritative sources).
                let matches_filter =
                    |graph: &ManagedOntologyGraphId, effective_source_id: Option<&str>| {
                        let source_id = effective_source_id
                            .filter(|id| !id.trim().is_empty())
                            .unwrap_or_else(|| graph.source_id());
                        request
                            .graph_iri
                            .as_deref()
                            .is_none_or(|iri| iri == graph.graph_iri())
                            && request
                                .source_id
                                .as_deref()
                                .is_none_or(|id| id == source_id)
                    };
                for source in &sources {
                    if !readable(&source.graph, None)? || !matches_filter(&source.graph, None) {
                        continue;
                    }
                    let stored = entries
                        .iter()
                        .find(|entry| entry.graph_iri == source.graph.graph_iri());
                    let code = match &source.document {
                        Err(_) => Some(catalog_surface::DRIFT_INVALID_SOURCE),
                        Ok(document) => {
                            let expected = catalog_surface::projected_statement_count(
                                source.graph.graph_iri(),
                                document,
                            )
                            .map_err(|error| {
                                anyhow::anyhow!(
                                    "cannot verify {}: {error}",
                                    source.graph.graph_iri()
                                )
                            })?;
                            match stored {
                                None => Some(catalog_surface::DRIFT_MISSING_PROJECTION),
                                Some(entry)
                                    if entry.sha256 != catalog_surface::sha256_hex(document) =>
                                {
                                    Some(catalog_surface::DRIFT_STALE_HASH)
                                }
                                Some(_)
                                    if catalog_projection_statement_count(
                                        conn,
                                        source.graph.graph_iri(),
                                    )? != expected =>
                                {
                                    Some(catalog_surface::DRIFT_MISSING_PROJECTION)
                                }
                                Some(_) => None,
                            }
                        }
                    };
                    if let Some(code) = code {
                        findings.push(catalog_surface::CatalogDriftFinding {
                            graph_iri: source.graph.graph_iri().to_string(),
                            source_kind: source.graph.source_kind().as_str().to_string(),
                            source_id: source.graph.source_id().to_string(),
                            code: code.to_string(),
                        });
                    }
                }
                for entry in &entries {
                    let Some(graph) = ManagedOntologyGraphId::parse(&entry.graph_iri) else {
                        continue;
                    };
                    if !in_scope(&graph)
                        || !readable(&graph, Some(entry.source_id.as_str()))?
                        || !matches_filter(&graph, Some(entry.source_id.as_str()))
                        || sources
                            .iter()
                            .any(|source| source.graph.graph_iri() == entry.graph_iri)
                    {
                        continue;
                    }
                    findings.push(catalog_surface::CatalogDriftFinding {
                        graph_iri: entry.graph_iri.clone(),
                        source_kind: entry.source_kind.clone(),
                        source_id: entry.source_id.clone(),
                        code: catalog_surface::DRIFT_MISSING_SOURCE.to_string(),
                    });
                }
                findings.sort_by(|a, b| {
                    (a.graph_iri.as_str(), a.code.as_str())
                        .cmp(&(b.graph_iri.as_str(), b.code.as_str()))
                });
                findings.dedup_by(|a, b| a.graph_iri == b.graph_iri && a.code == b.code);
                return Ok(catalog_surface::catalog_read_reply(
                    request.action,
                    &namespace_owned,
                    &[],
                    &findings,
                    request.include_graphs,
                ));
            }

            let total = visible_entries.len();
            if let Some(prefix) = &request.prefix {
                visible_entries.retain(|entry| entry.graph_iri.starts_with(prefix.as_str()));
            }
            visible_entries.truncate(request.graph_limit());
            let shown: &[crate::store::ontology_catalog::CatalogGraphEntry] = if request.action
                == catalog_surface::CatalogAction::Status
                && !request.include_graphs
            {
                &[]
            } else {
                &visible_entries
            };
            let mut reply = catalog_surface::catalog_read_reply(
                request.action,
                &namespace_owned,
                shown,
                &[],
                request.include_graphs,
            );
            if request.action == catalog_surface::CatalogAction::Status {
                reply["graph_count"] = serde_json::json!(total);
            }
            Ok(reply)
        })
        .await
    }

    /// Reconcile or rebuild the managed catalog from authoritative sources.
    ///
    /// `project` is the one catalog operation that may run DDL: it takes the
    /// write turn through [`Self::with_ontobug_catalog`], marks the store dirty
    /// and mutates inside that turn. Authorization is decided before the turn,
    /// so a denied request creates nothing.
    pub async fn ontology_catalog_project(
        &self,
        namespace: &str,
        mode: crate::store::ontology_catalog::CatalogProjectMode,
        source: crate::store::ontology_catalog::CatalogProjectSource,
        principal: &str,
    ) -> Result<Value> {
        use crate::store::ontology_catalog as catalog_surface;
        if catalog_surface::is_reserved_projection_namespace(namespace) {
            return Ok(catalog_surface::catalog_refused_reply(
                catalog_surface::CatalogAction::Project,
                namespace,
                "QUARANTINE_NAMESPACE",
                "the migration quarantine namespace has no ontology catalog",
            ));
        }
        let namespace_owned = namespace.to_string();
        let principal_owned = principal.to_string();
        let registry = {
            let namespace_for_read = namespace_owned.clone();
            self.with_conn(move |conn: &Connection| -> Result<Option<MemoryPayload>> {
                let now_ts = chrono::Utc::now().timestamp();
                Ok(
                    active_registry_row_in_conn(conn, &namespace_for_read, now_ts)?
                        .map(|(_registry_id, payload)| payload),
                )
            })
            .await?
        };
        let authorized = match registry {
            Some(payload) => crate::rebac::can_write_memory(
                &principal_owned,
                &payload.user_id,
                &payload.metadata,
            ),
            None => crate::rebac::can_write_namespace(self, namespace, Some(&principal_owned)),
        };
        if !authorized {
            return Ok(catalog_surface::catalog_refused_reply(
                catalog_surface::CatalogAction::Project,
                namespace,
                "FORBIDDEN",
                "project requires an editor or admin role",
            ));
        }

        self.with_ontobug_catalog(
            move |catalog: &mut ontobug::Catalog| -> ontobug::Result<Value> {
                let conn = catalog.connect()?;
                let scope = catalog_surface::namespace_projection_scope(&namespace_owned)
                    .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                let sources = load_authoritative_catalog_sources(&conn, &namespace_owned)
                    .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                let selected: Vec<AuthoritativeCatalogSource> = sources
                    .into_iter()
                    .filter(|candidate| source.includes(candidate.graph.source_kind()))
                    .collect();
                for candidate in &selected {
                    if let Err(error) = &candidate.document {
                        return Err(ontobug::Error::Other(format!(
                            "cannot project {}: {error}",
                            candidate.graph.graph_iri()
                        )));
                    }
                }
                let entries = stored_catalog_entries(&conn, catalog)
                    .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                let mut projected = Vec::new();
                let mut skipped = Vec::new();
                let mut dropped = Vec::new();
                for candidate in selected {
                    let document = candidate
                        .document
                        .expect("invalid selected sources were refused above");
                    let graph_iri = candidate.graph.graph_iri().to_string();
                    let existing = entries.iter().find(|entry| entry.graph_iri == graph_iri);
                    let expected =
                        catalog_surface::projected_statement_count(&graph_iri, &document)
                            .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                    let stored_statements = if existing.is_some() {
                        catalog_projection_statement_count(&conn, &graph_iri)
                            .map_err(|error| ontobug::Error::Other(error.to_string()))?
                    } else {
                        0
                    };
                    let matching = existing.is_some_and(|entry| {
                        entry.sha256 == catalog_surface::sha256_hex(&document)
                            && entry.projector_version == ontobug::ladybug::PROJECTOR_VERSION
                            && stored_statements == expected
                    });
                    if mode == catalog_surface::CatalogProjectMode::Reconcile && matching {
                        skipped.push(graph_iri);
                        continue;
                    }
                    if existing.is_some() {
                        drop_managed_ontology_graph_on_conn(
                            catalog,
                            &conn,
                            &scope,
                            &candidate.graph,
                        )?;
                        dropped.push(graph_iri.clone());
                    }
                    add_managed_ontology_graph_on_conn(
                        catalog,
                        &conn,
                        &scope,
                        &candidate.graph,
                        &document,
                        candidate.role,
                        &candidate.options,
                    )?;
                    projected.push(graph_iri);
                }
                Ok(serde_json::json!({
                    "action": "project",
                    "namespace": namespace_owned,
                    "initialized": true,
                    "ok": true,
                    "mode": mode.as_str(),
                    "source": source.as_str(),
                    "projected": projected,
                    "skipped": skipped,
                    "dropped": dropped,
                }))
            },
        )
        .await
    }

    /// Discover every namespace that owns catalog state: registry rows,
    /// ontology rows, and managed `SchemaEntry` graph IRIs, paged by namespace
    /// key in batches of 256 with no total-row cap.
    pub(crate) async fn discover_ontology_catalog_namespaces(&self) -> Result<Vec<String>> {
        let mut namespaces: BTreeSet<String> = BTreeSet::new();
        let registry_marker = escape_ladybug_string("\"domain_registry\"");
        let registry_pages = self
            .catalog_discovery_page(|after| match after {
                Some(after) => format!(
                    "MATCH (m:Memory) WHERE m.metadata CONTAINS '{}' AND m.namespace > '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    registry_marker,
                    escape_ladybug_string(after),
                    CATALOG_DISCOVERY_PAGE_SIZE
                ),
                None => format!(
                    "MATCH (m:Memory) WHERE m.metadata CONTAINS '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    registry_marker, CATALOG_DISCOVERY_PAGE_SIZE
                ),
            })
            .await?;
        namespaces.extend(registry_pages);

        let ontology_type = escape_ladybug_string(ONTOLOGY_MEMORY_TYPE);
        let ontology_pages = self
            .catalog_discovery_page(|after| match after {
                Some(after) => format!(
                    "MATCH (m:Memory) WHERE m.memory_type = '{}' AND m.namespace > '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    ontology_type,
                    escape_ladybug_string(after),
                    CATALOG_DISCOVERY_PAGE_SIZE
                ),
                None => format!(
                    "MATCH (m:Memory) WHERE m.memory_type = '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    ontology_type, CATALOG_DISCOVERY_PAGE_SIZE
                ),
            })
            .await?;
        namespaces.extend(ontology_pages);

        // A namespace whose Memory rows are already gone survives only as its
        // managed SchemaEntry graphs; discovering them is what lets reopen
        // reconcile drop the stale projection.
        let schema_entries_present = self
            .with_conn(|conn| table_exists_checked(conn, "SchemaEntry"))
            .await?;
        if schema_entries_present {
            let graph_pages = self
                .catalog_discovery_page(|after| match after {
                    Some(after) => format!(
                        "MATCH (e:SchemaEntry) WHERE e.graph > '{}' RETURN e.graph \
                         ORDER BY e.graph LIMIT {}",
                        escape_ladybug_string(after),
                        CATALOG_DISCOVERY_PAGE_SIZE
                    ),
                    None => format!(
                        "MATCH (e:SchemaEntry) RETURN e.graph ORDER BY e.graph LIMIT {}",
                        CATALOG_DISCOVERY_PAGE_SIZE
                    ),
                })
                .await?;
            for graph_iri in graph_pages {
                if let Some(namespace) =
                    ManagedOntologyGraphId::parse(&graph_iri).and_then(|graph| graph.namespace())
                {
                    namespaces.insert(namespace);
                }
            }
        }

        Ok(namespaces.into_iter().collect())
    }

    /// Page one keyset query by its string key until a short page. The query
    /// builder receives the last key of the previous page, so rows are never
    /// skipped or repeated and there is no total-row cap.
    async fn catalog_discovery_page<F>(&self, query: F) -> Result<BTreeSet<String>>
    where
        F: Fn(Option<&str>) -> String,
    {
        let mut found = BTreeSet::new();
        let mut after: Option<String> = None;
        loop {
            let statement = query(after.as_deref());
            let page: Vec<String> = self
                .with_conn(move |conn| {
                    let mut values = Vec::new();
                    for row in conn.query(&statement)? {
                        let row = row.row_result()?;
                        values.push(catalog_column_value(&row, 0));
                    }
                    Ok(values)
                })
                .await?;
            let short = page.len() < CATALOG_DISCOVERY_PAGE_SIZE;
            for value in page {
                after = Some(value.clone());
                found.insert(value);
            }
            if short {
                return Ok(found);
            }
        }
    }

    /// Eagerly reconcile every managed ontology projection before the daemon
    /// serves. Runs only after `VectorStore::init` attested the store, takes one
    /// write turn and one transaction per scope, and never touches an
    /// authoritative `Memory` row.
    pub(crate) async fn reconcile_ontology_catalog_on_startup(&self) -> Result<()> {
        if !self.schema_ready.load(std::sync::atomic::Ordering::Acquire) {
            anyhow::bail!(
                "ontology catalog reconcile requires a completed VectorStore::init attestation \
                 before it may run catalog DDL; call init first"
            );
        }
        let namespaces = self.discover_ontology_catalog_namespaces().await?;
        // Shared embedded graphs are physically singular: reconcile them once
        // in their own storage scope before any namespace page.
        self.reconcile_ontology_catalog_scope("_embedded", true)
            .await?;
        for namespace in namespaces {
            if crate::store::ontology_catalog::is_reserved_projection_namespace(&namespace) {
                // Migration quarantine is recovery evidence, never a
                // projection target; startup does not fail because such rows
                // exist, and it never projects them.
                continue;
            }
            self.reconcile_ontology_catalog_scope(&namespace, false)
                .await?;
        }
        Ok(())
    }

    /// Reconcile one scope in one write turn and one transaction.
    async fn reconcile_ontology_catalog_scope(
        &self,
        namespace: &str,
        embedded_only: bool,
    ) -> Result<()> {
        let namespace = namespace.to_string();
        self.with_ontobug_catalog(move |catalog| {
            let scope = NamespaceProjectionScope::new(&namespace);
            let conn = catalog.connect()?;
            conn.query("BEGIN TRANSACTION").map_err(|error| {
                ontobug::Error::Other(format!("begin ontology catalog reconcile: {error}"))
            })?;
            let outcome =
                reconcile_managed_graphs_in_tx(catalog, &conn, &scope, &namespace, embedded_only);
            finish_write_tx(&conn, outcome)
                .map_err(|error| ontobug::Error::Other(format!("{error:#}")))
        })
        .await
    }

    pub async fn list_edges(&self, namespace: &str) -> Result<Vec<ProvenancedEdge>> {
        // `#8`: quarantined edges are recovery evidence, never ordinary graph
        // data.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace_owned = namespace.to_string();
        self.with_conn(move |conn: &Connection| -> Result<Vec<ProvenancedEdge>> {
            let safe_ns = escape_ladybug_string(&namespace_owned);
            let mut out: Vec<ProvenancedEdge> =
                Vec::new();
            let tables = ["RELATES_TO", "CONTAINS", "GOVERNS", "EXTRACTED_FROM", "DEPENDS_ON"];
            for table in tables {
                let query = format!(
                    "MATCH (a:Memory)-[r:{}]->(b:Memory) WHERE a.namespace = '{}' AND b.namespace = '{}' RETURN a.id, b.id, r.source, r.valid_from, r.valid_to, r.generation, r.extractor",
                    table, safe_ns, safe_ns
                );
                let rows = conn.query(&query).map_err(|e| {
                    anyhow::anyhow!(
                        "list_edges query failed for table {table} in namespace '{namespace_owned}': {e}"
                    )
                })?;
                for row in rows {
                    // A failed row is a failed scan: a truncated edge list
                    // would project an incomplete graph.
                    let row = row.row_result()?;
                    let from = format!("{}", row[0]);
                    let to = format!("{}", row[1]);
                    let source = match format!("{}", row[2]).as_str() {
                        "" | "null" => None,
                        s => Some(s.to_string()),
                    };
                    let valid_from = format!("{}", row[3]).parse::<i64>().ok();
                    let valid_to = format!("{}", row[4]).parse::<i64>().ok();
                    let gen = format!("{}", row[5]).parse::<i64>().ok();
                    let extractor = match format!("{}", row[6]).as_str() {
                        "" | "null" => None,
                        s => Some(s.to_string()),
                    };
                    out.push((
                        from,
                        table.to_string(),
                        to,
                        Some(crate::rdf::EdgeProvenance {
                            source,
                            valid_from,
                            valid_to,
                            generation: gen,
                            extractor,
                        }),
                    ));
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn project_namespace_rdf(
        &self,
        namespace: &str,
        tier: crate::rdf::Tier,
        generation: u64,
    ) -> Result<Vec<crate::rdf::Quad>> {
        // `#8`: the recovery namespace has no RDF projection.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let memories = crate::traits::VectorStore::list(self, namespace, None, None).await?;
        let rows: Vec<(String, crate::traits::MemoryPayload)> =
            memories.into_iter().map(|m| (m.id, m.payload)).collect();
        let edges = self.list_edges(namespace).await?;

        Ok(crate::rdf::rows_to_quads(
            &rows, namespace, tier, generation, &edges,
        ))
    }
}

/// The ontology inputs a refresh reads in one store turn: the registry row id
/// and metadata, plus the three payload sets (action, concept, ontology rows).
type OntologyLoad = (
    Option<(String, serde_json::Value)>,
    Vec<(String, MemoryPayload)>,
    Vec<(String, MemoryPayload)>,
    Vec<(String, MemoryPayload)>,
);

/// Shared active-row filter for the ontology index: archived, retired
/// (`valid_to`), and mesh-conflicting rows never load. Sorted callers use the
/// returned `(valid_from, id)` prefix.
fn active_index_row(
    id: String,
    payload: MemoryPayload,
    now_ts: i64,
) -> Option<(i64, String, MemoryPayload)> {
    if crate::registry::index_row_is_inactive(&payload.metadata, now_ts) {
        return None;
    }
    let valid_from = payload
        .metadata
        .get("valid_from")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    Some((valid_from, id, payload))
}

/// Revalidate a stored registry SHACL document before it can mutate the index.
/// The registry row is historical input like an ontology row, so the same byte
/// and triple bounds plus Turtle syntax gate applies.
fn prevalidate_registry_shacl(ttl: &str) -> anyhow::Result<()> {
    check_ontology_source_bounds(ttl.as_bytes(), 0)?;
    let triples = parse_ontology_source(ttl.as_bytes())?;
    check_ontology_source_bounds(ttl.as_bytes(), triples.len())?;
    Ok(())
}

/// Load one stored ontology row into the in-memory index. Bounds and Turtle
/// syntax are rechecked here because historical rows predate the write gate.
fn load_ontology_row_into_index(
    idx: &mut crate::rdf::OntologyIndex,
    row_id: &str,
    payload: &MemoryPayload,
) -> anyhow::Result<()> {
    let metadata = OntologyMetadata::from_metadata(&payload.metadata)?;
    let source = source_bytes(payload);
    check_ontology_source_bounds(source, 0)?;
    let triples = parse_ontology_source(source)?;
    check_ontology_source_bounds(source, triples.len())?;
    match metadata.schema_role {
        OntologySchemaRole::Shacl => {
            idx.merge_shacl_document(&payload.content, row_id)?;
        }
        OntologySchemaRole::Ontology => {
            let mut row_idx = crate::rdf::OntologyIndex::default();
            row_idx.load_ontology_assertions(&triples, row_id);
            idx.overlay_higher_priority(&row_idx, row_id);
        }
    }
    Ok(())
}

impl LadybugStore {
    pub async fn refresh_ontology(&self, namespace: &str) {
        // `#8`: the recovery namespace never contributes ontology rows.
        if namespace == QUARANTINE_NAMESPACE {
            return;
        }
        let namespace_owned = namespace.to_string();
        let loaded = self
            .with_conn(
                move |conn: &Connection| -> Result<OntologyLoad> {
                    let safe_ns = escape_ladybug_string(&namespace_owned);
                    let mut registry = None;
                    if let Some((id, payload)) = active_registry_row_in_conn(
                        conn,
                        &namespace_owned,
                        chrono::Utc::now().timestamp(),
                    )? {
                        // Registry authority is shared with the catalog. Read/ambiguity
                        // errors fail this load so the outer refresh path preserves the
                        // last good cache instead of silently dropping registry input.
                        registry = Some((id, payload.metadata));
                    }

                    let mut actions = Vec::new();
                    let action_query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = 'action_type' RETURN m.id, m.content, m.user_id, m.agent_name, m.location, m.location_lines, m.metadata",
                        safe_ns
                    );
                    if let Ok(rows) = conn.query(&action_query) {
                        for row in rows {
                            let row = row.row_result()?;
                            let id = format!("{}", row[0]);
                            let content = format!("{}", row[1]);
                            let user_id = format!("{}", row[2]);
                            let agent_name_str = format!("{}", row[3]);
                            let location = format!("{}", row[4]);
                            let location_lines = format!("{}", row[5]);
                            let meta_str = format!("{}", row[6]);
                            let metadata = serde_json::from_str::<serde_json::Value>(&meta_str)
                                .unwrap_or_else(|_| serde_json::json!({}));
                            actions.push((
                                id,
                                MemoryPayload {
                                    content,
                                    user_id,
                                    memory_type: "action_type".to_string(),
                                    agent_name: if agent_name_str.is_empty()
                                        || agent_name_str == "unknown"
                                    {
                                        None
                                    } else {
                                        Some(agent_name_str)
                                    },
                                    location,
                                    location_lines,
                                    metadata,
                                },
                            ));
                        }
                    }

                    let mut concepts = Vec::new();
                    let concept_query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = 'concept' RETURN m.id, m.content, m.user_id, m.agent_name, m.location, m.location_lines, m.metadata",
                        safe_ns
                    );
                    if let Ok(rows) = conn.query(&concept_query) {
                        for row in rows {
                            let row = row.row_result()?;
                            let id = format!("{}", row[0]);
                            let content = format!("{}", row[1]);
                            let user_id = format!("{}", row[2]);
                            let agent_name_str = format!("{}", row[3]);
                            let location = format!("{}", row[4]);
                            let location_lines = format!("{}", row[5]);
                            let meta_str = format!("{}", row[6]);
                            let metadata = serde_json::from_str::<serde_json::Value>(&meta_str)
                                .unwrap_or_else(|_| serde_json::json!({}));
                            concepts.push((
                                id,
                                MemoryPayload {
                                    content,
                                    user_id,
                                    memory_type: "concept".to_string(),
                                    agent_name: if agent_name_str.is_empty()
                                        || agent_name_str == "unknown"
                                    {
                                        None
                                    } else {
                                        Some(agent_name_str)
                                    },
                                    location,
                                    location_lines,
                                    metadata,
                                },
                            ));
                        }
                    }

                    // Ontology rows are authoritative index input: a failed
                    // read keeps the last good cache instead of silently
                    // refreshing as if the namespace had no ontology rows.
                    let mut ontologies = Vec::new();
                    let ontology_query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = '{}' RETURN m.id, m.content, m.user_id, m.agent_name, m.location, m.location_lines, m.metadata",
                        safe_ns, ONTOLOGY_MEMORY_TYPE
                    );
                    for row in conn.query(&ontology_query)? {
                        let row = row.row_result()?;
                        let id = format!("{}", row[0]);
                        let content = format!("{}", row[1]);
                        let user_id = format!("{}", row[2]);
                        let agent_name_str = format!("{}", row[3]);
                        let location = format!("{}", row[4]);
                        let location_lines = format!("{}", row[5]);
                        let meta_str = format!("{}", row[6]);
                        let metadata = serde_json::from_str::<serde_json::Value>(&meta_str)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        ontologies.push((
                            id,
                            MemoryPayload {
                                content,
                                user_id,
                                memory_type: ONTOLOGY_MEMORY_TYPE.to_string(),
                                agent_name: if agent_name_str.is_empty()
                                    || agent_name_str == "unknown"
                                {
                                    None
                                } else {
                                    Some(agent_name_str)
                                },
                                location,
                                location_lines,
                                metadata,
                            },
                        ));
                    }

                    Ok((registry, actions, concepts, ontologies))
                },
            )
            .await;
        let (registry, action_rows, concept_rows, ontology_rows) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                // A busy or failed read must leave the last good index in
                // place. Replacing it with a default index would silently drop
                // custom action types, SHACL shapes, and domains until the
                // next successful refresh.
                tracing::warn!(
                    "keeping the cached ontology for namespace '{}': refresh read failed: {}",
                    namespace,
                    error
                );
                return;
            }
        };
        let now_ts = chrono::Utc::now().timestamp();
        let mut idx = registry
            .as_ref()
            .map(|(_, metadata)| crate::rdf::OntologyIndex::from_registry_metadata(metadata))
            .unwrap_or_default();
        // The shipped vocabulary relations (sub-classes, equivalences,
        // sub-properties, symmetric/transitive properties...) are always in
        // the index; ontology rows and the registry may refine or extend them.
        idx.load_vocabulary_value(crate::traits::memory_vocabulary());

        // Ontology rows load in deterministic (valid_from, id) order. Each
        // row overlays the previous one, so the later row wins on a conflicting
        // term or shape definition.
        let mut active_ontology: Vec<(i64, String, MemoryPayload)> = ontology_rows
            .into_iter()
            .filter_map(|(id, payload)| active_index_row(id, payload, now_ts))
            .collect();
        active_ontology.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_vf, row_id, payload) in active_ontology {
            if let Err(error) = load_ontology_row_into_index(&mut idx, &row_id, &payload) {
                // A stored historical row can be malformed even though the
                // write path refuses new ones: warn with the row id and skip
                // it for index load only.
                tracing::warn!(
                    "skipping ontology row '{}' in namespace '{}': {}",
                    row_id,
                    namespace,
                    error
                );
            }
        }

        // Registry metadata is the namespace control plane and loads last:
        // its vocabulary and SHACL shapes outrank every ontology row.
        if let Some((registry_id, m)) = registry.as_ref() {
            if let Some(v) = m.get("vocabulary") {
                let mut registry_vocab = crate::rdf::OntologyIndex::default();
                registry_vocab.load_vocabulary_value(v);
                idx.overlay_higher_priority(&registry_vocab, registry_id);
            }
            if let Some(ttl) = m.get("shacl_shapes").and_then(|v| v.as_str()) {
                // Pre-validate before any index mutation: an oversize or
                // malformed historical registry document must warn and skip,
                // naming its source row, not allocate or panic mid-merge.
                match prevalidate_registry_shacl(ttl) {
                    Ok(()) => {
                        if let Err(error) = idx.merge_shacl_document(ttl, registry_id) {
                            tracing::warn!(
                                "skipping registry SHACL shapes from '{}' in namespace '{}': {}",
                                registry_id,
                                namespace,
                                error
                            );
                        }
                    }
                    Err(error) => tracing::warn!(
                        "skipping registry SHACL shapes from '{}' in namespace '{}': {}",
                        registry_id,
                        namespace,
                        error
                    ),
                }
            }
            if let Some(extra_dom) = m.get("default_domain").and_then(|v| v.as_str()) {
                idx.add_domain(crate::rdf::ontology::DomainEntry {
                    slug: extra_dom.to_string(),
                    parent: None,
                    aliases: Vec::new(),
                    concept_iri: None,
                });
            }
        }

        // Hydrate concept taxonomy rows into the OntologyIndex cache.
        idx.load_concept_rows(&concept_rows, now_ts);

        // Compile active action_type rows in deterministic (valid_from, id) order.
        let mut active_actions: Vec<(i64, String, MemoryPayload)> = action_rows
            .into_iter()
            .filter_map(|(id, payload)| active_index_row(id, payload, now_ts))
            .collect();
        active_actions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_vf, row_id, payload) in active_actions {
            match crate::rdf::action::ActionTypeDefinition::from_payload(&payload) {
                Ok(def) => {
                    let violations = def.validate_definition();
                    if violations.is_empty() {
                        idx.action_types.insert(def.slug.clone(), def);
                    } else {
                        tracing::warn!(
                            "skipping invalid action_type '{}' in namespace '{}': {:?}",
                            row_id,
                            namespace,
                            violations
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "skipping malformed action_type '{}' in namespace '{}': {}",
                        row_id,
                        namespace,
                        err
                    );
                }
            }
        }
        // Keep the read-side accessors honest for every registry shape: an
        // empty global domain must degenerate to "no children / not
        // symmetric" rather than panicking.
        let global_budget = crate::rdf::ontology::QueryBudget::default();
        let _ = (
            idx.domains().len(),
            idx.domain("global"),
            idx.children_of("global"),
            idx.is_symmetric("RELATES_TO"),
            idx.closure_governs("global", &[], &global_budget),
        );
        // Insert into per-namespace map (read-modify-write on ArcSwap).
        let cur = self.ontology.load();
        let mut map: std::collections::BTreeMap<String, crate::rdf::OntologyIndex> =
            (**cur).clone();
        map.insert(namespace.to_string(), idx);
        self.ontology.store(std::sync::Arc::new(map));
    }

    /// Get the cached ontology index for a namespace, building on demand (empty if missing).
    pub fn get_ontology(&self, namespace: &str) -> crate::rdf::OntologyIndex {
        let cur = self.ontology.load();
        cur.get(namespace).cloned().unwrap_or_default()
    }

    /// Access the counterfactual scenario overlay registry for this store.
    pub fn scenarios(&self) -> &crate::rdf::scenario::ScenarioRegistry {
        &self.scenarios
    }

    /// Check whether a directed relationship `(from)-[r:relation]->(to)` exists between two rows in `namespace`.
    pub async fn has_edge(
        &self,
        namespace: &str,
        from: &str,
        relation: &str,
        to: &str,
    ) -> Result<bool> {
        // `#8`: the recovery namespace is not an ordinary graph. Answer the
        // same empty result `list_edges` does before opening any query, so a
        // caller cannot observe recovery-only edges.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(false);
        }
        let rel = match relation {
            "GOVERNS" | "DEPENDS_ON" | "RELATES_TO" | "CONTAINS" | "EXTRACTED_FROM" => {
                relation.to_string()
            }
            _ => anyhow::bail!("unsupported relation '{relation}'"),
        };
        let ns = namespace.to_string();
        let src = from.to_string();
        let dst = to.to_string();
        self.with_conn(move |conn| {
            let q = format!(
                "MATCH (a:Memory {{id: '{}', namespace: '{}'}})-[r:{rel}]->(b:Memory {{id: '{}', namespace: '{}'}}) RETURN a.id LIMIT 1",
                escape_ladybug_string(&src),
                escape_ladybug_string(&ns),
                escape_ladybug_string(&dst),
                escape_ladybug_string(&ns)
            );
            let mut res = conn.query(&q)?;
            Ok(res.next().map(|r| r.row_result()).transpose()?.is_some())
        })
        .await
    }

    #[cfg(test)]
    pub fn set_action_batch_fail_after_writes(&self, n: Option<usize>) {
        let mut map = action_batch_fail_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match n {
            Some(limit) => {
                map.insert(self.local_path.clone(), limit);
            }
            None => {
                map.remove(&self.local_path);
            }
        }
    }

    #[cfg(test)]
    fn action_batch_fail_limit(&self) -> Option<usize> {
        action_batch_fail_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.local_path)
            .copied()
    }

    #[cfg(not(test))]
    fn action_batch_fail_limit(&self) -> Option<usize> {
        None
    }

    /// Minimal pre-write enrichment for batch-staged memory rows (concept_iri/facets).
    /// Used by task completion atomic path so completion-written memories carry the
    /// same metadata enrichment as normal upsert.
    pub async fn enrich_payload_for_batch(
        &self,
        namespace: &str,
        _id: &str,
        payload: &mut MemoryPayload,
    ) {
        if payload.metadata.is_object() {
            let now_ts = chrono::Utc::now().timestamp();
            crate::domain::materialize_facets_bitemporal(
                &payload.memory_type,
                &mut payload.metadata,
                now_ts,
            );
        }
        if payload.metadata.get("concept_iri").is_none() {
            if let Some(domain_val) = payload.metadata.get("domain").cloned() {
                let domains: Vec<String> = match &domain_val {
                    serde_json::Value::String(s) => vec![s.clone()],
                    serde_json::Value::Array(arr) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect(),
                    _ => vec![],
                };
                let mut slugs: Vec<String> = domains
                    .iter()
                    .filter_map(|d| crate::domain::normalize_domain_slug(d))
                    .collect();
                slugs.sort();
                slugs.dedup();
                if !slugs.is_empty() {
                    let reg_payload_opt = match self.stored_registry_row(namespace).await {
                        Ok(v) => v,
                        Err(e) => {
                            let reason = if crate::registry::is_ambiguous_registry_error(&e) {
                                "ambiguous registry rows"
                            } else {
                                "store read failed"
                            };
                            tracing::warn!(
                                "enrich_payload_for_batch registry read failed for '{namespace}': {reason}"
                            );
                            None
                        }
                    };
                    let mut iris: Vec<String> = Vec::new();
                    if let Some((_, reg_payload)) = &reg_payload_opt {
                        let entries =
                            crate::registry::registry_domain_entries(&reg_payload.metadata);
                        for slug in &slugs {
                            for e in &entries {
                                if e.get("slug").and_then(|s| s.as_str()) == Some(slug.as_str()) {
                                    if let Some(iri) = e.get("concept_iri").and_then(|v| v.as_str())
                                    {
                                        if !iri.trim().is_empty()
                                            && !iris.contains(&iri.to_string())
                                        {
                                            iris.push(iri.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if iris.is_empty() {
                        let reg_meta = reg_payload_opt
                            .as_ref()
                            .map(|(_, p)| p.metadata.clone())
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(cfg) = crate::ontology_grounding::resolve_config(&reg_meta) {
                            if let Ok(vocab) = crate::ontology_grounding::load_vocabulary(&cfg.path)
                            {
                                iris = crate::ontology_grounding::concept_iris_from_vocabulary(
                                    &vocab, &slugs,
                                );
                            }
                        }
                    }
                    if !iris.is_empty() {
                        let val = if iris.len() == 1 {
                            serde_json::json!(iris[0])
                        } else {
                            let mut s = iris.clone();
                            s.sort();
                            s.dedup();
                            serde_json::json!(s)
                        };
                        if let Some(obj) = payload.metadata.as_object_mut() {
                            obj.insert("concept_iri".to_string(), val);
                        }
                    }
                }
            }
        }
    }

    /// Compute mention RELATES_TO edge deltas for a batch-staged memory row.
    /// Also stamps `metadata.mentions` to match upsert behavior.
    pub async fn mention_edge_deltas_for_batch(
        &self,
        namespace: &str,
        id: &str,
        payload: &mut MemoryPayload,
    ) -> Result<Vec<crate::rdf::action::EdgeDelta>, String> {
        if payload.user_id == "auto-ingestor" {
            return Ok(Vec::new());
        }
        let ids = self
            .mention_symbol_ids(namespace)
            .await
            .map_err(|e| e.to_string())?;
        let known = crate::store::ladybug::KnownIds::new(ids.iter().map(|s| s.as_str()));
        let mut mentions =
            crate::mention::detect_mentions(&payload.content, &payload.location, &known);
        // Exclude every spelling the row may be known by: the caller's raw
        // address and the namespace-canonical address. A self-mention under
        // either must not create an edge to itself.
        let raw_id = id.to_string();
        let canonical_id = crate::domain::canonicalize_id_for_namespace(id, namespace)
            .unwrap_or_else(|_| raw_id.clone());
        mentions.retain(|m| m != &raw_id && m != &canonical_id);
        if let Some(arr) = payload
            .metadata
            .get("related_to")
            .and_then(|v| v.as_array())
        {
            let declared: std::collections::HashSet<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            mentions.retain(|m| !declared.contains(m));
        }
        if let Some(obj) = payload.metadata.as_object_mut() {
            if mentions.is_empty() {
                obj.remove("mentions");
            } else {
                obj.insert("mentions".to_string(), serde_json::json!(mentions.clone()));
            }
        }
        let mut out = Vec::new();
        for m in mentions {
            out.push(crate::rdf::action::EdgeDelta {
                source: id.to_string(),
                relation: "RELATES_TO".to_string(),
                target: m,
                existed_before: false,
                op: crate::rdf::action::EdgeMutationOp::EnsurePresent,
            });
        }
        Ok(out)
    }

    /// Upsert-parity edge-target enrichment for a batch-staged memory row
    /// (issue #532): rewrite unqualified targets in `payload.metadata` to
    /// their resolved, unpinned spelling when unambiguous, and stage the stub
    /// file or directory node a rule's unqualified `governs` target names
    /// when it resolves to nothing yet, together with the `GOVERNS` edge
    /// delta that anchors it. `exact_edge_targets` opts out exactly as it
    /// does for an upsert.
    pub async fn rewrite_targets_and_stub_nodes_for_batch(
        &self,
        namespace: &str,
        id: &str,
        payload: &mut MemoryPayload,
    ) -> Result<
        (
            Vec<crate::rdf::action::StagedMemoryWrite>,
            Vec<crate::rdf::action::EdgeDelta>,
        ),
        String,
    > {
        use crate::rdf::action::{EdgeDelta, EdgeMutationOp, StagedMemoryWrite};
        const EDGE_KEYS: [&str; 5] = [
            "related_to",
            "contained_by",
            "governs",
            "extracted_from",
            "depends_on",
        ];
        if payload
            .metadata
            .get("exact_edge_targets")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok((Vec::new(), Vec::new()));
        }
        let has_unqualified = EDGE_KEYS.iter().any(|key| {
            payload
                .metadata
                .get(*key)
                .and_then(|v| v.as_array())
                .is_some_and(|arr| {
                    arr.iter().any(|item| {
                        item.as_str().is_some_and(|s| {
                            !s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
                        })
                    })
                })
        });
        if !has_unqualified {
            return Ok((Vec::new(), Vec::new()));
        }
        // Fresh symbol list, not `mention_symbol_ids`: that cache is keyed to
        // the active generations and assumes symbol rows only ever appear
        // through ingest (which bumps a generation). A completion can name a
        // file row written since the cache was seeded — a direct API upsert,
        // or a stub materialised by an earlier upsert — so the one-shot batch
        // path pays for a fresh read instead of trusting a stale entry.
        let ids = self
            .symbol_ids(namespace)
            .await
            .map_err(|e| e.to_string())?;
        let known = KnownIds::new(ids.iter().map(|s| s.as_str()));
        let mut stub_writes: Vec<StagedMemoryWrite> = Vec::new();
        let mut stub_edges: Vec<EdgeDelta> = Vec::new();
        for key in EDGE_KEYS {
            let Some(arr) = payload
                .metadata
                .get(key)
                .and_then(|v| v.as_array())
                .cloned()
            else {
                continue;
            };
            let mut new_arr = Vec::with_capacity(arr.len());
            let mut changed = false;
            for item in arr {
                let Some(s) = item.as_str() else {
                    new_arr.push(item);
                    continue;
                };
                if s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                    new_arr.push(Value::String(s.to_string()));
                    continue;
                }
                if let Some(resolved) = known.resolve(s) {
                    // Never pin a rule to one ingest generation: the stored
                    // spelling is the unpinned `ns::path` form, as in upsert.
                    let stored = match crate::parser::ingest::unpinned_target(&resolved) {
                        Some(stored) => stored,
                        None => resolved,
                    };
                    new_arr.push(Value::String(stored));
                    changed = true;
                    continue;
                }
                // Unqualified and unresolvable: a rule's governs target
                // stages the same stub file node an upsert would
                // materialise (spec §3.2), so the declaration still anchors
                // instead of deferring forever.
                if key == "governs" && payload.memory_type == "rule" {
                    let node_path = crate::parser::ingest::normalize_node_path(s);
                    if node_path.is_empty() {
                        new_arr.push(Value::String(s.to_string()));
                        continue;
                    }
                    let stub_id = crate::parser::ingest::qualified_id(namespace, &node_path);
                    let already_staged = stub_writes.iter().any(|w| w.id == stub_id);
                    let exists = if already_staged {
                        true
                    } else {
                        self.get(namespace, &stub_id)
                            .await
                            .map_err(|e| e.to_string())?
                            .is_some()
                    };
                    if !exists {
                        stub_writes.push(StagedMemoryWrite {
                            id: stub_id.clone(),
                            // The same zero vector an upsert's stub carries
                            // (R16): zeros of the store's width, not embedder
                            // output, so no producer identity is recorded.
                            vector: vec![0.0f32; self.dimensions],
                            payload: MemoryPayload {
                                content: String::new(),
                                user_id: "auto-ingestor".to_string(),
                                memory_type: if s.ends_with('/') {
                                    "directory".to_string()
                                } else {
                                    "file".to_string()
                                },
                                agent_name: Some("neurostrata-stub".to_string()),
                                location: node_path.clone(),
                                location_lines: String::new(),
                                metadata: serde_json::json!({
                                    "stub": true,
                                    "absolute_path": node_path,
                                }),
                            },
                        });
                    }
                    stub_edges.push(EdgeDelta {
                        source: id.to_string(),
                        relation: "GOVERNS".to_string(),
                        target: stub_id,
                        existed_before: false,
                        op: EdgeMutationOp::EnsurePresent,
                    });
                }
                new_arr.push(Value::String(s.to_string()));
            }
            if changed {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.insert(key.to_string(), Value::Array(new_arr));
                }
            }
        }
        Ok((stub_writes, stub_edges))
    }

    /// Atomically commit a staged kinetic `ActionWriteSet` inside a single LadybugDB write turn
    /// (`BEGIN TRANSACTION` -> ExpectedHead CAS -> row writes + edge mutations -> `COMMIT`,
    /// with `ROLLBACK` on any failure). Derived FTS and ontology indexes are refreshed only after
    /// `COMMIT` succeeds.
    pub async fn commit_action_batch(
        &self,
        namespace: &str,
        mut batch: crate::rdf::action::ActionWriteSet,
    ) -> std::result::Result<(), crate::rdf::action::ActionError> {
        use crate::rdf::action::{ActionError, EdgeMutationOp, ExpectedHead};

        // DR-1/DR-2 before any write turn: one illegal row refuses the whole
        // batch, so a transaction never begins with a malformed address.
        crate::domain::validate_namespace(namespace)
            .map_err(|e| ActionError::Storage(e.to_string()))?;
        // Kinetic action batches are tenant writes: the recovery-only
        // quarantine namespace is not addressable (#7). Refused here, before
        // id validation, vault provenance or any other pre-turn work.
        if namespace == QUARANTINE_NAMESPACE {
            return Err(ActionError::Storage(format!(
                "namespace '{}' is reserved for store migration; a kinetic action batch is refused",
                QUARANTINE_NAMESPACE
            )));
        }
        // A batch stages arbitrary MemoryPayload rows under one namespace:
        // `_embedded` stores the shared embedded graphs, so committing tenant
        // rows there would recreate the scope collision refused everywhere
        // else. Checked before any read, identity gate or write turn.
        reject_embedded_namespace(namespace, "a kinetic action batch")
            .map_err(|e| ActionError::Storage(e.to_string()))?;
        // Validate ownership/syntax here and retain BOTH spellings: the one the
        // caller used and the exact one this namespace canonicalizes to. The
        // transaction resolves which spelling names a live row; rewriting the
        // batch here would lose the raw address an older release persisted and
        // could fork a second row under the canonical spelling. A foreign
        // prefix is still refused for row addresses; edge endpoints that
        // legitimately name another namespace are left as declared.
        let mut id_pairs: Vec<ActionIdPair> = Vec::new();
        for w in &batch.writes {
            let canonical = crate::domain::canonicalize_id_for_namespace(&w.id, namespace)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            // Rows an earlier release wrote under a read-compatible legacy
            // spelling (a bare file path, the historical `file:` spelling, or
            // a tilde taxonomy row) may only be retired/updated in place,
            // proved inside the transaction at step 1b; a new create under
            // such a shape is never allowed, so only spellings the read gate
            // accepts get a validation pass here. Creates stay strict: any
            // other strict failure keeps the DR-2 error.
            if let Err(err) = crate::domain::validate_id(&canonical) {
                if crate::domain::validate_id_for_read(&canonical).is_err() {
                    return Err(ActionError::Storage(err.to_string()));
                }
            }
            id_pairs.push(ActionIdPair {
                raw: w.id.clone(),
                canonical,
                is_write: true,
            });
        }
        // Expected heads and edge endpoints are query keys too. Validating
        // only the staged row ids lets a malformed reference reach a Cypher
        // query, and an unmatched EnsurePresent can commit row writes while
        // silently skipping the requested edge. They are addressed with the
        // read gate: a row an earlier release wrote under a legacy bare path
        // stays linkable, while a malformed address is still refused. A new
        // row is only ever staged write-side, where the strict gate applies.
        for head in &batch.expected_heads {
            match head {
                ExpectedHead::ActiveRow { row_id, .. } => {
                    crate::domain::validate_id_for_read(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::AbsentOrInactive { row_id } => {
                    // Absent-or-inactive asserts no row is about to be
                    // created under this address, so it keeps the write gate.
                    crate::domain::validate_id(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::RowFingerprint { row_id, .. } => {
                    crate::domain::validate_id_for_read(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::RowPresent { row_id } => {
                    crate::domain::validate_id_for_read(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::EdgeState { source, target, .. } => {
                    for endpoint in [source, target] {
                        crate::domain::validate_id_for_read(endpoint)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        // Edge endpoints may legitimately name another
                        // namespace; only an owned (or bare) address is
                        // resolved against this transaction's owner map.
                        if let Ok(canonical) =
                            crate::domain::canonicalize_id_for_namespace(endpoint, namespace)
                        {
                            id_pairs.push(ActionIdPair {
                                raw: endpoint.clone(),
                                canonical,
                                is_write: false,
                            });
                        }
                    }
                }
                ExpectedHead::UniqueActionSlug { .. } => {}
            }
        }
        for ed in &batch.edge_deltas {
            for endpoint in [&ed.source, &ed.target] {
                crate::domain::validate_id_for_read(endpoint)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                if let Ok(canonical) =
                    crate::domain::canonicalize_id_for_namespace(endpoint, namespace)
                {
                    id_pairs.push(ActionIdPair {
                        raw: endpoint.clone(),
                        canonical,
                        is_write: false,
                    });
                }
            }
        }
        let ns = namespace.to_string();
        // §8.2 before the write lock: a managed ontology/registry payload is
        // parsed and bounded here, so a malformed source never holds a turn.
        // The transaction repeats the check against each resolved row id.
        for (index, write) in batch.writes.iter().enumerate() {
            let address = id_pairs
                .get(index)
                .map(|pair| pair.canonical.as_str())
                .unwrap_or(write.id.as_str());
            validate_managed_payload(&ns, address, &write.payload)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }
        self.guard_first_write()
            .map_err(|e| ActionError::Storage(e.to_string()))?;
        // Metadata-only batches embed nothing and bypass identity checks.
        if batch
            .writes
            .iter()
            .any(|write| write.vector.iter().any(|component| *component != 0.0))
        {
            self.check_data_bearing_identity()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }
        // A batch owes identity gates only for rows that actually carry a
        // real vector. Edge-only batches and all-zero metadata writes embed
        // nothing: they must neither be refused by a marker disagreement nor
        // pin the store to a model that produced no vectors (#457 re-review).
        let has_vector = batch
            .writes
            .iter()
            .any(|write| write.vector.iter().any(|component| *component != 0.0));
        if has_vector {
            self.check_embedding_marker_identity()
                .await
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }

        // Metadata-only batches still flip the sidecar to data-bearing: the
        // row exists. Only the persisted embedding marker is skipped (#457
        // re-review).
        let first_write_flip = self.first_write_flip(false);
        let first_write_marker = self.first_write_marker(!has_vector);
        let now_ts = crate::rdf::action::current_action_timestamp();
        let ontology = self.get_ontology(&ns);

        let mut lexical_docs = Vec::with_capacity(batch.writes.len());
        let mut refresh_ont = false;

        for (index, w) in batch.writes.iter_mut().enumerate() {
            if let Some(topology) = w.payload.metadata.get_mut("topology") {
                crate::rdf::canonicalize_topology(topology, &ontology);
            }
            if w.payload.metadata.is_object() {
                crate::domain::materialize_facets_bitemporal(
                    &w.payload.memory_type,
                    &mut w.payload.metadata,
                    now_ts,
                );
            }
            let effective_id = id_pairs
                .get(index)
                .map(|pair| pair.canonical.as_str())
                .unwrap_or(w.id.as_str());
            if w.payload.memory_type == "action_type"
                || w.payload.memory_type == "thesis"
                || w.payload.memory_type == "concept"
                || crate::registry::is_registry_row_payload(effective_id, &ns, &w.payload)
            {
                refresh_ont = true;
            }
            lexical_docs.push(Self::lexical_doc(&ns, &w.id, &w.payload));
        }

        // A managed post-image needs the catalog tables before BEGIN: DDL is
        // not allowed inside the transaction. Any other write may still
        // retire or retype a managed pre-image, so a plain probe decides
        // whether drops are possible; an ordinary fresh batch pays one
        // metadata read and no DDL.
        let post_managed = batch.writes.iter().enumerate().any(|(index, write)| {
            let effective_id = id_pairs
                .get(index)
                .map(|pair| pair.canonical.as_str())
                .unwrap_or(write.id.as_str());
            write.payload.memory_type == ONTOLOGY_MEMORY_TYPE
                || crate::registry::is_registry_row_payload(effective_id, &ns, &write.payload)
        });
        let probe_catalog = !batch.writes.is_empty();
        let catalog_context = self.ontobug_catalog_on_conn();

        let fail_after = self.action_batch_fail_limit();
        let ns_for_tx = ns.clone();
        let expected_heads = batch.expected_heads;
        let writes_for_tx = batch.writes;
        let edge_deltas = batch.edge_deltas;
        let incoming_bytes = estimate_action_write_bytes(&writes_for_tx, &edge_deltas, &ns);

        let tx_outcome = self
            .write_with_deadline_within_cap(
                "committing a kinetic action batch",
                Some(incoming_bytes),
                move |conn| {
                let mut writes = writes_for_tx.clone();
                // `CALL table_info` is a catalog read that ends an explicit
                // transaction, so the probe and any DDL happen before BEGIN.
                let catalog_tables = if post_managed {
                    let catalog = ontobug::Catalog::from_database_uninitialized(
                        Arc::clone(&catalog_context.db),
                        &catalog_context.local_path,
                    );
                    catalog
                        .ensure_table_on(conn)
                        .map_err(|error| ActionError::Storage(error.to_string()))?;
                    true
                } else if probe_catalog {
                    table_exists_checked(conn, "SchemaEntry")
                        .map_err(|error| ActionError::Storage(error.to_string()))?
                } else {
                    false
                };
                conn.query("BEGIN TRANSACTION")?;

                let inner: std::result::Result<Vec<String>, ActionError> = (|| {
                    let safe_ns = escape_ladybug_string(&ns_for_tx);

                    // F0547/F0548/F0553/P1: no kinetic action batch is a trusted
                    // vault importer path. Every write strips vault provenance and
                    // the capability marker unconditionally so action metadata
                    // templates (or any other staged write) cannot mint
                    // vault_source/exact_edge_targets or carry the marker into
                    // provenance-dependent resolution and AC4 classification.
                    for write in &mut writes {
                        strip_vault_provenance(&mut write.payload.metadata);
                    }

                    let owner_of = |conn: &Connection,
                                    candidate: &str|
                     -> std::result::Result<Option<String>, ActionError> {
                        let q = format!(
                            "MATCH (m:Memory {{id: '{}'}}) RETURN m.namespace LIMIT 1",
                            escape_ladybug_string(candidate)
                        );
                        let mut res = conn
                            .query(&q)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        Ok(res.next().map(|row| row.row_result()).transpose().map_err(|e| ActionError::Storage(e.to_string()))?.map(|row| format!("{}", row[0])))
                    };

                    // 1. Resolve every distinct address against the transaction's
                    // current state. Only a row *write* is authoritative: an owned
                    // prefix has two spellings, and if either one names a live row
                    // owned by another namespace, the write would steal that row,
                    // so the batch is refused. Expected heads and edge endpoints
                    // are query keys, not writes: they may legitimately reference a
                    // row another namespace owns, so they must never abort the
                    // batch, and a bare address has a single spelling that needs no
                    // lookup at all.
                    let mut resolved: std::collections::BTreeMap<String, String> =
                        std::collections::BTreeMap::new();
                    for pair in id_pairs.iter().filter(|pair| pair.is_write) {
                        if resolved.contains_key(&pair.raw) {
                            continue;
                        }
                        let raw_owner = if pair.raw != pair.canonical {
                            owner_of(conn, &pair.raw)?
                        } else {
                            None
                        };
                        let canon_owner = owner_of(conn, &pair.canonical)?;
                        for (candidate, owner) in
                            [(&pair.raw, &raw_owner), (&pair.canonical, &canon_owner)]
                        {
                            if let Some(existing_ns) = owner {
                                if *existing_ns != ns_for_tx {
                                    // The owner's name is deliberately withheld:
                                    // a caller must not learn which other
                                    // namespace holds the row from this refusal.
                                    return Err(ActionError::Storage(format!(
                                        "cross-namespace id collision: memory '{}' is owned by another namespace, cannot write into '{}'",
                                        candidate, ns_for_tx
                                    )));
                                }
                            }
                        }
                        let effective = if pair.raw != pair.canonical
                            && raw_owner.as_deref() == Some(ns_for_tx.as_str())
                            && canon_owner.is_none()
                        {
                            pair.raw.clone()
                        } else {
                            pair.canonical.clone()
                        };
                        resolved.insert(pair.raw.clone(), effective);
                    }
                    for pair in id_pairs.iter().filter(|pair| !pair.is_write) {
                        // A bare address equals its canonical spelling, so a row
                        // under it may belong to any namespace without becoming a
                        // collision. A write already resolved this key differently.
                        if pair.raw == pair.canonical || resolved.contains_key(&pair.raw) {
                            continue;
                        }
                        let raw_owner = owner_of(conn, &pair.raw)?;
                        let canon_owner = owner_of(conn, &pair.canonical)?;
                        // Resolve strictly inside this namespace: the raw spelling
                        // wins only when this namespace owns it and the canonical
                        // spelling is not ours. Ownership elsewhere is not an error
                        // for a reference and is never named.
                        let effective = if raw_owner.as_deref() == Some(ns_for_tx.as_str())
                            && canon_owner.as_deref() != Some(ns_for_tx.as_str())
                        {
                            pair.raw.clone()
                        } else {
                            pair.canonical.clone()
                        };
                        resolved.insert(pair.raw.clone(), effective);
                    }

                    // Apply the resolution to every key the transaction uses,
                    // so heads, writes and edges all address the same rows.
                    // The closure is `Fn` (a write turn may be retried), so
                    // work on clones rather than moving the captured sets.
                    let mut writes = writes.clone();
                    for w in &mut writes {
                        if let Some(effective) = resolved.get(&w.id) {
                            w.id = effective.clone();
                        }
                    }
                    let mut expected_heads = expected_heads.clone();
                    for head in &mut expected_heads {
                        match head {
                            ExpectedHead::ActiveRow { row_id, .. }
                            | ExpectedHead::AbsentOrInactive { row_id }
                            | ExpectedHead::RowPresent { row_id }
                            | ExpectedHead::RowFingerprint { row_id, .. } => {
                                if let Some(effective) = resolved.get(row_id) {
                                    *row_id = effective.clone();
                                }
                            }
                            ExpectedHead::EdgeState { source, target, .. } => {
                                if let Some(effective) = resolved.get(source) {
                                    *source = effective.clone();
                                }
                                if let Some(effective) = resolved.get(target) {
                                    *target = effective.clone();
                                }
                            }
                            ExpectedHead::UniqueActionSlug { .. } => {}
                        }
                    }
                    let mut edge_deltas = edge_deltas.clone();
                    for ed in &mut edge_deltas {
                        if let Some(effective) = resolved.get(&ed.source) {
                            ed.source = effective.clone();
                        }
                        if let Some(effective) = resolved.get(&ed.target) {
                            ed.target = effective.clone();
                        }
                    }
                    let effective_write_ids: Vec<String> =
                        writes.iter().map(|w| w.id.clone()).collect();

                    // 1b. A read-compatible legacy row may only be retired or
                    // updated where it already lives. The batch validator
                    // admitted the shape for that purpose; prove existence in
                    // this namespace, against the pre-batch state, so a
                    // transaction can never create one.
                    for w in &writes {
                        if crate::domain::validate_id(&w.id).is_err()
                            && crate::domain::validate_id_for_read(&w.id).is_ok()
                        {
                            let q = format!(
                                "MATCH (m:Memory {{id: '{}', namespace: '{safe_ns}'}}) RETURN m.id LIMIT 1",
                                escape_ladybug_string(&w.id)
                            );
                            let present = conn
                                .query(&q)
                                .map_err(|e| ActionError::Storage(e.to_string()))?
                                .next()
                                .is_some();
                            if !present {
                                let message = if crate::domain::is_legacy_taxonomy_row_id(&w.id)
                                {
                                    format!(
                                        "legacy taxonomy row '{}' is not present in namespace '{}'; refusing to create it",
                                        w.id, ns_for_tx
                                    )
                                } else {
                                    format!(
                                        "legacy-shaped memory '{}' is not present in namespace '{}'; refusing to create it",
                                        w.id, ns_for_tx
                                    )
                                };
                                return Err(ActionError::Storage(message));
                            }
                        }
                    }

                    // 2. Re-read and verify every ExpectedHead under the single-writer transaction.
                    for head in &expected_heads {
                        match head {
                            ExpectedHead::ActiveRow {
                                row_id,
                                twin_id,
                                expected_twin_version,
                                expected_task_status,
                                expected_updated_at,
                            } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.metadata LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let Some(row) = res.next().map(|r| r.row_result()).transpose().map_err(|e| ActionError::Storage(e.to_string()))? else {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: "missing".to_string(),
                                    });
                                };
                                let meta_str = format!("{}", row[0]);
                                let meta: Value = serde_json::from_str(&meta_str)
                                    .unwrap_or_else(|_| serde_json::json!({}));
                                let dummy_payload = MemoryPayload {
                                    content: String::new(),
                                    user_id: String::new(),
                                    memory_type: String::new(),
                                    agent_name: None,
                                    location: String::new(),
                                    location_lines: String::new(),
                                    metadata: meta.clone(),
                                };
                                if !crate::rdf::action::is_active_payload(&dummy_payload, now_ts) {
                                    let sup = meta
                                        .get("superseded_by")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("retired")
                                        .to_string();
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: sup,
                                    });
                                }
                                if let Some(exp_ver) = expected_twin_version {
                                    let actual_ver = meta
                                        .get("twin")
                                        .and_then(|t| t.get("version"))
                                        .or_else(|| {
                                            meta.get("digital_twin")
                                                .and_then(|t| t.get("version"))
                                        })
                                        .and_then(|v| v.as_u64());
                                    if actual_ver != Some(*exp_ver) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: format!("version:{}", actual_ver.unwrap_or(0)),
                                        });
                                    }
                                    if let Some(tid) = twin_id {
                                        let q_twins = format!(
                                            "MATCH (m:Memory {{namespace: '{safe_ns}', memory_type: 'digital_twin'}}) RETURN m.id, m.metadata"
                                        );
                                        let res_twins = conn
                                            .query(&q_twins)
                                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                                        for trow in res_twins {
                                            let trow = trow.row_result().map_err(|e| ActionError::Storage(e.to_string()))?;
                                            let other_id = format!("{}", trow[0]);
                                            if &other_id == row_id {
                                                continue;
                                            }
                                            let other_meta_str = format!("{}", trow[1]);
                                            let other_meta: Value =
                                                serde_json::from_str(&other_meta_str)
                                                    .unwrap_or_else(|_| serde_json::json!({}));
                                            let other_dummy = MemoryPayload {
                                                content: String::new(),
                                                user_id: String::new(),
                                                memory_type: "digital_twin".to_string(),
                                                agent_name: None,
                                                location: String::new(),
                                                location_lines: String::new(),
                                                metadata: other_meta.clone(),
                                            };
                                            if !crate::rdf::action::is_active_payload(&other_dummy, now_ts) {
                                                continue;
                                            }
                                            let other_tid = other_meta
                                                .get("twin")
                                                .and_then(|t| t.get("id"))
                                                .or_else(|| {
                                                    other_meta
                                                        .get("digital_twin")
                                                        .and_then(|t| t.get("twin_id").or_else(|| t.get("id")))
                                                })
                                                .and_then(|v| v.as_str());
                                            if other_tid == Some(tid.as_str()) {
                                                let other_ver = other_meta
                                                    .get("twin")
                                                    .and_then(|t| t.get("version"))
                                                    .or_else(|| {
                                                        other_meta
                                                            .get("digital_twin")
                                                            .and_then(|t| t.get("version"))
                                                    })
                                                    .and_then(|v| v.as_u64())
                                                    .unwrap_or(0);
                                                if other_ver > *exp_ver {
                                                    return Err(ActionError::ConflictWithNewerVersion {
                                                        receipt_id: row_id.clone(),
                                                        superseded_by: other_id,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(exp_status) = expected_task_status {
                                    let actual_status = meta
                                        .get("task")
                                        .and_then(|t| t.get("status"))
                                        .and_then(|v| v.as_str());
                                    if actual_status != Some(exp_status.as_str()) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: actual_status
                                                .unwrap_or("unknown")
                                                .to_string(),
                                        });
                                    }
                                }
                                if let Some(exp_upd) = expected_updated_at {
                                    let actual_upd = extract_row_updated_at_epoch(&meta);
                                    if actual_upd != Some(*exp_upd) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: format!(
                                                "updated_at:{}",
                                                actual_upd.unwrap_or(0)
                                            ),
                                        });
                                    }
                                }
                            }
                            ExpectedHead::AbsentOrInactive { row_id } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.metadata LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                if let Some(row) = res.next().map(|r| r.row_result()).transpose().map_err(|e| ActionError::Storage(e.to_string()))? {
                                    let meta_str = format!("{}", row[0]);
                                    let meta: Value = serde_json::from_str(&meta_str)
                                        .unwrap_or_else(|_| serde_json::json!({}));
                                    let dummy_payload = MemoryPayload {
                                        content: String::new(),
                                        user_id: String::new(),
                                        memory_type: String::new(),
                                        agent_name: None,
                                        location: String::new(),
                                        location_lines: String::new(),
                                        metadata: meta,
                                    };
                                    if crate::rdf::action::is_active_payload(&dummy_payload, now_ts) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: row_id.clone(),
                                        });
                                    }
                                }
                            }
                            ExpectedHead::RowPresent { row_id } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.id LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let present = res
                                    .next()
                                    .map(|r| r.row_result())
                                    .transpose()
                                    .map_err(|e| ActionError::Storage(e.to_string()))?
                                    .is_some();
                                if !present {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: "missing".to_string(),
                                    });
                                }
                            }
                            ExpectedHead::RowFingerprint { row_id, expected_fingerprint } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let live_payload: Option<MemoryPayload> = res
                                    .next()
                                    .map(|row| row.row_result())
                                    .transpose().map_err(|e| ActionError::Storage(e.to_string()))?
                                    .map(|row| {
                                        let content = format!("{}", row[0]);
                                        let user_id = format!("{}", row[1]);
                                        let memory_type = format!("{}", row[2]);
                                        let agent_name_str = format!("{}", row[3]);
                                        let location = format!("{}", row[4]);
                                        let location_lines = format!("{}", row[5]);
                                        let metadata_str = format!("{}", row[6]);
                                        let metadata: Value =
                                            serde_json::from_str(&metadata_str)
                                                .unwrap_or_else(|_| serde_json::json!({}));
                                        let agent_name = if agent_name_str.is_empty()
                                            || agent_name_str == "unknown"
                                        {
                                            None
                                        } else {
                                            Some(agent_name_str)
                                        };
                                        MemoryPayload {
                                            content,
                                            user_id,
                                            memory_type,
                                            agent_name,
                                            location,
                                            location_lines,
                                            metadata,
                                        }
                                    });
                                let actual_live_fp =
                                    crate::rdf::scenario::fingerprint_live_row(live_payload.as_ref(), now_ts);
                                let (matches, reported_fp) = match live_payload.as_ref() {
                                    Some(payload)
                                        if !crate::rdf::action::is_active_payload(payload, now_ts) =>
                                    {
                                        let stored_fp =
                                            crate::rdf::scenario::fingerprint_stored_row(payload);
                                        // Inactive stored rows are guarded by the stored-content
                                        // fingerprint so a read->mutate->commit cannot silently
                                        // overwrite a concurrent in-place change. Legacy
                                        // absent/retired sentinels are not accepted for stored rows.
                                        let ok = *expected_fingerprint == stored_fp;
                                        (ok, stored_fp)
                                    }
                                    _ => (*expected_fingerprint == actual_live_fp, actual_live_fp),
                                };
                                if !matches {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: format!("fingerprint:{reported_fp:016x}"),
                                    });
                                }
                            }
                            ExpectedHead::EdgeState {
                                source,
                                relation,
                                target,
                                expected_exists,
                            } => {
                                if !is_valid_relation_name(relation) {
                                    return Err(ActionError::Storage(format!(
                                        "invalid relation '{relation}'"
                                    )));
                                }
                                let q = format!(
                                    "MATCH (a:Memory {{id: '{}', namespace: '{safe_ns}'}})-[r:{relation}]->(b:Memory {{id: '{}', namespace: '{safe_ns}'}}) RETURN a.id LIMIT 1",
                                    escape_ladybug_string(source),
                                    escape_ladybug_string(target)
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let exists = res
                                    .next()
                                    .map(|r| r.row_result())
                                    .transpose()
                                    .map_err(|e| ActionError::Storage(e.to_string()))?
                                    .is_some();
                                if exists != *expected_exists {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: format!("{source}-[{relation}]->{target}"),
                                        superseded_by: format!("edge_exists:{exists}"),
                                    });
                                }
                            }
                            ExpectedHead::UniqueActionSlug { slug } => {
                                let q = format!(
                                    "MATCH (m:Memory {{namespace: '{safe_ns}', memory_type: 'action_type'}}) RETURN m.metadata"
                                );
                                let res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                for row in res {
                                    let row = row.row_result().map_err(|e| ActionError::Storage(e.to_string()))?;
                                    let meta_str = format!("{}", row[0]);
                                    let meta: Value = serde_json::from_str(&meta_str)
                                        .unwrap_or_else(|_| serde_json::json!({}));
                                    let dummy_payload = MemoryPayload {
                                        content: String::new(),
                                        user_id: String::new(),
                                        memory_type: "action_type".to_string(),
                                        agent_name: None,
                                        location: String::new(),
                                        location_lines: String::new(),
                                        metadata: meta.clone(),
                                    };
                                    if !crate::rdf::action::is_active_payload(&dummy_payload, now_ts) {
                                        continue;
                                    }
                                    let row_slug = meta
                                        .get("action_type")
                                        .and_then(|v| v.get("slug"))
                                        .and_then(|v| v.as_str());
                                    if row_slug == Some(slug.as_str()) {
                                        return Err(ActionError::DuplicateActionSlug {
                                            namespace: ns_for_tx.clone(),
                                            slug: slug.clone(),
                                        });
                                    }
                                }
                            }
                        }
                    }

                    // 3. Apply staged memory writes inside the transaction.
                    let mut writes_done = 0usize;
                    let mut touches_taxonomy = false;
                    // Managed-graph changes of this batch, folded per graph and
                    // applied once before COMMIT.
                    let mut projection = ManagedBatchAccumulator::default();
                    // `Some(0)` is the pre-commit fault: fail before the first
                    // row is written so the transaction aborts with zero rows.
                    if fail_after == Some(0) {
                        return Err(ActionError::Storage(
                            "injected action batch fault after 0 writes".to_string(),
                        ));
                    }
                    // #409: record the store's embedding identity inside this
                    // writer's turn, before the first vector lands. A marker
                    // failure aborts the transaction with zero rows written,
                    // matching the single-row upsert's contract. An edge-only
                    // or otherwise empty batch writes no vector and must not
                    // pin the store to this process's embedder.
                    if has_vector {
                        first_write_marker
                            .ensure_written_before_first_vector(conn, false)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                    }
                    for w in &writes {
                        if w.payload.memory_type == "thesis" || w.payload.memory_type == "concept" {
                            touches_taxonomy = true;
                        }
                        // Decide update-vs-create from the transaction's own
                        // view: a same-id row owned by another namespace was
                        // refused above, so this only asks whether this
                        // namespace already owns the resolved address. The
                        // pre-image is also what a managed projection must
                        // diff against, and it must be read before the row
                        // write overwrites it.
                        let pre_image = memory_payload_in_conn(conn, &ns_for_tx, &w.id)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        let row_exists = pre_image.is_some();
                        if catalog_tables {
                            // The final id decides managed validation:
                            // resolution can rewrite the caller's spelling.
                            validate_managed_payload(&ns_for_tx, &w.id, &w.payload)
                                .map_err(|e| ActionError::Storage(e.to_string()))?;
                        }
                        conn_upsert_action_row(
                            conn,
                            &ns_for_tx,
                            &w.id,
                            &w.vector,
                            &w.payload,
                            now_ts,
                            row_exists,
                        )
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                        writes_done += 1;
                        if catalog_tables {
                            let transition = managed_batch_row_transition(
                                &ns_for_tx,
                                &w.id,
                                pre_image.as_ref(),
                                &w.payload,
                                crate::rdf::action::is_active_payload(&w.payload, now_ts),
                            )
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                            projection.apply(transition);
                        }
                        if fail_after == Some(writes_done) {
                            return Err(ActionError::Storage(format!(
                                "injected action batch fault after {writes_done} writes"
                            )));
                        }
                    }

                    // 3b. Enforce post-image taxonomy invariants (singleton active thesis,
                    // unique active concept slug, and global DAG + SKOS S27 disjointness)
                    // inside the single-writer transaction before COMMIT.
                    if touches_taxonomy {
                        let q_tax = format!(
                            "MATCH (m:Memory {{namespace: '{safe_ns}'}}) WHERE m.memory_type = 'thesis' OR m.memory_type = 'concept' RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata"
                        );
                        let res_tax = conn
                            .query(&q_tax)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        let mut active_thesis_ids: Vec<String> = Vec::new();
                        let mut seen_concept_slugs: std::collections::BTreeMap<String, String> =
                            std::collections::BTreeMap::new();
                        let mut post_forest: std::collections::BTreeMap<
                            String,
                            crate::rdf::taxonomy::ConceptSpec,
                        > = std::collections::BTreeMap::new();
                        for trow in res_tax {
                            let trow = trow.row_result().map_err(|e| ActionError::Storage(e.to_string()))?;
                            let tid = format!("{}", trow[0]);
                            let content = format!("{}", trow[1]);
                            let user_id = format!("{}", trow[2]);
                            let memory_type = format!("{}", trow[3]);
                            let agent_name_str = format!("{}", trow[4]);
                            let location = format!("{}", trow[5]);
                            let location_lines = format!("{}", trow[6]);
                            let meta_str = format!("{}", trow[7]);
                            let metadata: Value = serde_json::from_str(&meta_str)
                                .unwrap_or_else(|_| serde_json::json!({}));
                            let agent_name =
                                if agent_name_str.is_empty() || agent_name_str == "unknown" {
                                    None
                                } else {
                                    Some(agent_name_str)
                                };
                            let pl = MemoryPayload {
                                content,
                                user_id,
                                memory_type: memory_type.clone(),
                                agent_name,
                                location,
                                location_lines,
                                metadata,
                            };
                            if !crate::rdf::action::is_active_payload(&pl, now_ts) {
                                continue;
                            }
                            if memory_type == "thesis" {
                                active_thesis_ids.push(tid);
                            } else if memory_type == "concept" {
                                if let Some(spec) =
                                    crate::rdf::taxonomy::ConceptSpec::from_payload(&pl)
                                {
                                    if let Some(prev_id) =
                                        seen_concept_slugs.insert(spec.slug.clone(), tid.clone())
                                    {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: tid,
                                            superseded_by: format!(
                                                "duplicate_active_concept_slug:{}:{prev_id}",
                                                spec.slug
                                            ),
                                        });
                                    }
                                    post_forest.insert(spec.slug.clone(), spec);
                                }
                            }
                        }
                        if active_thesis_ids.len() > 1 {
                            active_thesis_ids.sort();
                            return Err(ActionError::ConflictWithNewerVersion {
                                receipt_id: "thesis".to_string(),
                                superseded_by: format!(
                                    "multiple_active_theses:{}",
                                    active_thesis_ids.join(",")
                                ),
                            });
                        }
                        if !post_forest.is_empty() {
                            crate::rdf::taxonomy::validate_concept_forest(&post_forest).map_err(
                                |e| ActionError::ConflictWithNewerVersion {
                                    receipt_id: "taxonomy_forest".to_string(),
                                    superseded_by: e,
                                },
                            )?;
                        }
                    }

                    // 4. Apply staged edge mutations inside the transaction.
                    for ed in &edge_deltas {
                        if !is_valid_relation_name(&ed.relation) {
                            return Err(ActionError::Storage(format!(
                                "invalid relation '{}'",
                                ed.relation
                            )));
                        }
                        let safe_src = escape_ladybug_string(&ed.source);
                        let safe_dst = escape_ladybug_string(&ed.target);
                        match ed.op {
                            EdgeMutationOp::EnsurePresent => {
                                let q = format!(
                                    "MATCH (a:Memory {{id: '{safe_src}', namespace: '{safe_ns}'}}), (b:Memory {{id: '{safe_dst}', namespace: '{safe_ns}'}}) MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{safe_ns}', r.valid_from = {now_ts}, r.valid_to = 0, r.generation = 0, r.extractor = 'action', r.confidence = 1.0, r.evidence_id = '{safe_src}', r.origin = 'local' ON MATCH SET r.source = '{safe_ns}', r.valid_from = {now_ts}, r.valid_to = 0, r.extractor = 'action', r.evidence_id = '{safe_src}'",
                                    ed.relation
                                );
                                conn.query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                            }
                            EdgeMutationOp::Remove => {
                                let q = format!(
                                    "MATCH (a:Memory {{id: '{safe_src}', namespace: '{safe_ns}'}})-[r:{}]->(b:Memory {{id: '{safe_dst}', namespace: '{safe_ns}'}}) DELETE r",
                                    ed.relation
                                );
                                conn.query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                            }
                        }
                    }

                    // 5. Project the managed ontology/registry graphs once for
                    // the whole batch, inside this transaction: imports are
                    // ordered dependencies-first, and a failed projection
                    // rolls every row and edge above back with it.
                    if catalog_tables && !projection.is_empty() {
                        let scope =
                            crate::store::ontology_catalog::namespace_projection_scope(
                                &ns_for_tx,
                            )
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        LadybugStore::with_ontobug_catalog_on_conn(
                            &catalog_context,
                            conn,
                            &scope,
                            |catalog, conn, scope| {
                                let entries = catalog.list_on(conn)?;
                                let mut registered: std::collections::BTreeMap<String, String> =
                                    std::collections::BTreeMap::new();
                                for entry in &entries {
                                    // Only an active, in-scope graph can satisfy
                                    // an import -- the same set the dependent-import
                                    // refusal resolves over. An inactive or
                                    // foreign-namespace registration would leave
                                    // the importer with a dangling import.
                                    if !entry.active || !graph_name_in_scope(scope, &entry.graph) {
                                        continue;
                                    }
                                    let GraphName::NamedNode(node) = &entry.graph else {
                                        continue;
                                    };
                                    let graph = node.as_str().to_string();
                                    registered.insert(graph.clone(), graph.clone());
                                    if let Some(iri) = &entry.iri {
                                        registered.insert(iri.as_str().to_string(), graph);
                                    }
                                }
                                let plan = projection
                                    .finish(&registered)
                                    .map_err(|e| ontobug::Error::Other(e.to_string()))?;
                                for graph in &plan.drops {
                                    ensure_no_dependent_managed_imports_on_conn(
                                        catalog, conn, scope, graph, &[],
                                    )?;
                                }
                                for graph in &plan.drops {
                                    drop_managed_ontology_graph_on_conn(
                                        catalog, conn, scope, graph,
                                    )?;
                                }
                                for write in &plan.writes {
                                    let (role, options) = match &write.ontology {
                                        Some(metadata) => (
                                            ontology_projection_role(metadata),
                                            ontology_projection_options(metadata),
                                        ),
                                        None => (
                                            ontobug::SchemaRole::Shacl,
                                            ontobug::AddOptions::default(),
                                        ),
                                    };
                                    add_managed_ontology_graph_on_conn(
                                        catalog,
                                        conn,
                                        scope,
                                        &write.graph,
                                        &write.document,
                                        role,
                                        &options,
                                    )?;
                                }
                                Ok(())
                            },
                        )
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    }

                    Ok(effective_write_ids)
                })();

                match inner {
                    Ok(effective_write_ids) => {
                        if let Err(e) = conn.query("COMMIT") {
                            return Ok(Err(rollback_or_report_action(
                                conn,
                                ActionError::Storage(format!(
                                    "transaction commit failed: {e}"
                                )),
                            )));
                        }
                        first_write_flip.flip_store_state_to_data(false);
                        Ok(Ok(effective_write_ids))
                    }
                    Err(action_err) => {
                        Ok(Err(rollback_or_report_action(conn, action_err)))
                    }
                }
            })
            .await
            .map_err(|e| ActionError::Storage(e.to_string()))?;

        if let Ok(effective_write_ids) = &tx_outcome {
            // A pre-existing noncanonical row updated in place keeps its raw
            // id: the lexical document must address the row that exists, not
            // the spelling the caller asked for (or the canonical one that
            // never landed).
            for (doc, effective_id) in lexical_docs.into_iter().zip(effective_write_ids.iter()) {
                let mut doc = doc;
                if doc.id != *effective_id {
                    doc.id = effective_id.clone();
                }
                self.lexical_apply_doc(doc);
            }
            if refresh_ont {
                self.refresh_ontology(&ns).await;
            }
        }
        tx_outcome.map(|_| ())
    }
}

#[cfg(test)]
fn action_batch_fail_map() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, usize>> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// One row address as the caller spelled it and the exact spelling its owning
/// namespace gives it. The action transaction resolves which spelling names a
/// live row (see `LadybugStore::commit_action_batch`).
///
/// `is_write` separates an authoritative row write from a mere query key: only
/// a write may be refused because another namespace owns the address, so a
/// reference to a foreign row never aborts the batch.
#[derive(Clone)]
struct ActionIdPair {
    raw: String,
    canonical: String,
    is_write: bool,
}

fn conn_upsert_action_row(
    conn: &Connection,
    namespace: &str,
    id: &str,
    vector: &[f32],
    payload: &MemoryPayload,
    edge_now: i64,
    row_exists: bool,
) -> Result<()> {
    let safe_id = escape_ladybug_string(id);
    let safe_ns = escape_ladybug_string(namespace);
    let safe_content = escape_ladybug_string(&payload.content);
    let safe_user_id = escape_ladybug_string(&payload.user_id);
    let safe_memory_type = escape_ladybug_string(&payload.memory_type);
    let safe_agent_name = escape_ladybug_string(payload.agent_name.as_deref().unwrap_or("unknown"));
    let safe_location = escape_ladybug_string(&payload.location);
    let safe_location_lines = escape_ladybug_string(&payload.location_lines);
    let safe_metadata = escape_ladybug_string(&serde_json::to_string(&payload.metadata)?);

    let vec_str = cypher_float_array(vector);

    if row_exists {
        // Update only the row this namespace owns. A foreign row with the same
        // id was refused before this write, and the transaction's own view is
        // authoritative, so no unscoped MERGE can relocate it.
        let update_query = format!(
            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', m.metadata = '{}', m.embedding = {}",
            safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata, vec_str
        );
        conn.query(&update_query)?;
    } else {
        // No row exists for this address anywhere (step 1 refused a foreign
        // owner), so a plain CREATE lands exactly one row here.
        let insert_query = format!(
            "CREATE (m:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '{}', location: '{}', location_lines: '{}', metadata: '{}', embedding: {}}})",
            safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata, vec_str
        );
        conn.query(&insert_query)?;
    }

    for edge in edge_specs(&payload.metadata) {
        if !is_valid_relation_name(edge.rel_type) {
            continue;
        }
        if let crate::traits::TargetResolution::Resolved(target) =
            resolve_target_on_write(conn, namespace, &edge.target_id)
        {
            let target_safe = escape_ladybug_string(&target);
            let (from, to) = if edge.points_at_target {
                (safe_id.as_str(), target_safe.as_str())
            } else {
                (target_safe.as_str(), safe_id.as_str())
            };
            let edge_query = format!(
                "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{}', r.valid_from = {}, r.valid_to = 0, r.generation = 0, r.extractor = 'upsert', r.confidence = 1.0, r.evidence_id = '{}', r.origin = 'local' ON MATCH SET r.source = '{}', r.valid_from = {}, r.extractor = 'upsert', r.evidence_id = '{}'",
                from,
                to,
                non_quarantine_predicate("a"),
                non_quarantine_predicate("b"),
                edge.rel_type, safe_ns, edge_now, safe_id, safe_ns, edge_now, safe_id
            );
            conn.query(&edge_query)?;
        }
    }
    Ok(())
}

/// Store-open migration contract (`#408`, Wave 3 Step 3).
///
/// These tests pin the legacy-store behaviour at open: a NULL namespace is
/// recovered (or quarantined), a table whose `id` is not the primary key fails
/// loudly instead of half-migrating, a bare-id row is found by identity rather
/// than duplicated, unverified recovery opens skip migration entirely, and a
/// second open changes nothing.
#[cfg(test)]
mod store_migration;

#[cfg(test)]
mod identity_properties;

#[cfg(test)]
mod store_identity;

#[cfg(test)]
mod ontology_projection_tx_tests;
