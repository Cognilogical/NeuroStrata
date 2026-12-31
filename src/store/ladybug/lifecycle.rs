use super::alias_migration_complete;
#[cfg(test)]
use super::cypher_float_array;
use super::db_alias_state;
use super::escape_ladybug_string;
use super::exact_prefixed_bare_row;
use super::generation_is_closed;
use super::has_pending_rebuild_artifacts;
use super::inspect_memory_columns;
use super::logical_path_in_namespace;
use super::migrate_legacy_id_aliases;
use super::migrate_null_namespaces;
use super::needs_primary_key_rebuild;
use super::observe_wal_side;
use super::preflight_wal_headers;
use super::preserve_wal_pair;
use super::read_legacy_alias_pairs;
use super::recover_from_wal_failure;
use super::resolved_store_limits;
use super::run_recovery_arm;
#[cfg(test)]
use super::store_fault_key;
use super::table_exists_checked;
use super::verifying_config_for;
use super::Arc;
use super::ArmRequest;
use super::CheckpointLatch;
use super::Dirty;
use super::HashMap;
use super::LadybugStore;
use super::LegacyPrimaryKeyMigrationError;
#[cfg(test)]
use super::MemoryPayload;
use super::MigrationReport;
use super::OpenProvenance;
use super::PathBuf;
use super::RecoveryArmId;
use super::Result;
use super::RowResult;
use super::StoreLimits;
use super::SystemConfig;
#[cfg(test)]
use super::TestCleanupDir;
use super::WalSide;
use super::ALIAS_MIGRATION_STATE_TABLE;
use super::LATCHED_CLOSE_OPEN_HINT;
use super::STAGING_TTL_SECS;

/// The embedder config folder of a `for_testing` store: `<name>.embed-config`
/// beside the database. Built from the database's canonical path (the
/// database itself when it exists, else its canonical folder joined with its
/// name), so spellings that resolve to one database (a symlink, a relative
/// path, a trailing separator) get the same sibling folder, never one inside
/// the database. A spelling that cannot be resolved (say `alias/` where
/// `alias` links to a file) falls back to its own folder and name. Refuses a
/// database whose name, as given or canonical, would itself be such a folder.
#[cfg(test)]
pub(in crate::store::ladybug) fn test_embed_config_dir(
    local_path: &std::path::Path,
) -> Result<PathBuf> {
    const SUFFIX: &str = ".embed-config";
    let canonical = dunce::canonicalize(local_path)
        .ok()
        .or_else(|| {
            let name = local_path.file_name()?;
            let parent = match local_path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => std::path::Path::new("."),
            };
            dunce::canonicalize(parent).ok().map(|p| p.join(name))
        })
        .unwrap_or_else(|| local_path.to_path_buf());
    let mut names = Vec::new();
    for path in [local_path, canonical.as_path()] {
        let Some(name) = path.file_name() else {
            anyhow::bail!("test database path {} has no file name", path.display());
        };
        let lowered = name.to_string_lossy().to_ascii_lowercase();
        if lowered.trim_end_matches(['.', ' ']).ends_with(SUFFIX) {
            anyhow::bail!(
                "test database path {} ends in {SUFFIX}, the name of a test store's \
                 embedder config folder; pick another name",
                path.display()
            );
        }
        names.push(name.to_os_string());
    }
    let mut dir_name = names.pop().expect("the canonical name");
    dir_name.push(SUFFIX);
    let config = canonical.with_file_name(dir_name);
    // A config folder that is a symlink could be another store's folder, and
    // two stores sharing one config bring back the deletion race.
    match std::fs::symlink_metadata(&config) {
        Ok(m) if m.file_type().is_symlink() => anyhow::bail!(
            "test embedder config folder {} is a symlink; a test store keeps its own folder",
            config.display()
        ),
        Ok(m) if !m.is_dir() => anyhow::bail!(
            "test embedder config folder {} exists and is not a folder",
            config.display()
        ),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => anyhow::bail!(
            "test embedder config folder {} cannot be checked: {e}",
            config.display()
        ),
    }
    Ok(config)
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
    ///
    /// In unit tests a store from this constructor reads its embedder config
    /// (`embedders.json`) from a folder beside its database, not from HOME:
    /// tests that point HOME at a temporary folder run in parallel, and a
    /// store built in that window kept a config folder that was deleted under
    /// it, after which its vector searches were refused. A test that needs a
    /// particular config still passes `with_embed_config_dir`. The production
    /// constructors keep reading HOME, also in unit tests, because tests of
    /// production paths set an isolated HOME's `embedders.json` on purpose;
    /// `LadybugStore::new` reaches this constructor only when
    /// `NEUROSTRATA_TEST_DB_CONFIG` is set. A database whose name ends in
    /// `.embed-config` (any letter case, trailing dots or spaces ignored, as
    /// Windows ignores them) is refused, since it would be another test
    /// store's config folder.
    pub fn for_testing(local_path: impl Into<PathBuf>, dimensions: usize) -> Result<Self> {
        let local_path = local_path.into();
        #[cfg(test)]
        let embed_config_dir = test_embed_config_dir(&local_path)?;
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
        let store = Self::with_system_config_and_limits(
            local_path,
            dimensions,
            cfg,
            StoreLimits {
                buffer_pool_bytes: 0,
                max_db_bytes: 0,
            },
        )?;
        #[cfg(test)]
        let store = store.with_embed_config_dir(embed_config_dir);
        Ok(store)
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

    /// Test-only: create `count` rows `{prefix}-{i}` in one statement, each
    /// with the same vector, owner and metadata, for scans too large to seed
    /// one upsert at a time.
    #[cfg(test)]
    pub(crate) async fn create_rows_for_test(
        &self,
        namespace: &str,
        prefix: &str,
        count: usize,
        vector: &[f32],
        payload: &MemoryPayload,
    ) -> Result<()> {
        // `range` is inclusive, so a count of 0 would still create one row.
        if count == 0 {
            return Ok(());
        }
        let query = format!(
            "UNWIND range(0, {}) AS i CREATE (:Memory {{id: concat('{}-', CAST(i AS STRING)), namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: CAST({} AS FLOAT[{}])}})",
            count.saturating_sub(1),
            escape_ladybug_string(prefix),
            escape_ladybug_string(namespace),
            escape_ladybug_string(&payload.content),
            escape_ladybug_string(&payload.user_id),
            escape_ladybug_string(&payload.memory_type),
            escape_ladybug_string(&serde_json::to_string(&payload.metadata)?),
            cypher_float_array(vector),
            vector.len()
        );
        self.write_with_deadline_unmetered("test bulk rows", move |conn| {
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

    pub(super) fn with_system_config_and_limits(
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
            // Through stderr_line, like every store print, so these lines
            // cannot panic on a full disk behind stderr.
            crate::util::stderr_line(format_args!(
                "WARNING: the last shutdown was not clean -- a {} byte write-ahead log was left behind. Recovering what it still holds.",
                std::fs::metadata(active).map(|m| m.len()).unwrap_or(0)
            ));
            crate::util::stderr_line(format_args!(
                "A copy was kept at {:?} in case recovery is incomplete.",
                active
            ));
            // A latched process (#198, #211) leaves exactly this WAL behind
            // on a clean close. The shutdown was not unclean, so name the
            // likelier cause with its recovery step.
            crate::util::stderr_line(format_args!("{}", LATCHED_CLOSE_OPEN_HINT));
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

    /// Test-only: remove `dir` (the folder holding this store's database and
    /// its `.embed-config` folder) when the store is dropped.
    #[cfg(test)]
    pub(crate) fn removing_dir_on_drop(mut self, dir: PathBuf) -> Self {
        self.test_cleanup_dir = Some(TestCleanupDir(dir));
        self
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
    pub(super) fn serving_descriptor(&self) -> Option<crate::traits::EmbeddingDescriptor> {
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
    pub(super) async fn resolve_legacy_alias(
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
    pub(super) fn invalidate_legacy_aliases(&self) {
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
    pub(super) async fn load_legacy_aliases(&self) -> Result<()> {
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
