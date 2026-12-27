mod catalog;
mod codec;
mod legacy_alias;
mod legacy_store;
mod namespace;
mod namespace_recovery;
mod publication;
mod rebuild;
mod schema;

pub(super) use self::catalog::inspect_memory_embedding_and_count;
pub(super) use self::catalog::reconcile_empty_locked_unknown_width;
pub(super) use self::catalog::reconcile_pristine_embedding_width;
pub(super) use self::catalog::store_has_real_vector;
pub(super) use self::schema::inspect_memory_columns;
pub(super) use self::schema::legacy_primary_key_error;
pub(super) use self::schema::memory_table_ddl;
pub(super) use self::schema::migration_report_needs_retry;
pub(super) use self::schema::migration_value_string;
pub use self::schema::needs_primary_key_rebuild;
#[cfg(test)]
pub use self::schema::ColumnInfo;
pub use self::schema::LegacyPrimaryKeyMigrationError;
pub use self::schema::MigrationReport;

pub(super) use self::codec::namespace_recovery_chunk_index;
pub(super) use self::codec::validate_rebuild_ledger_row;
pub(super) use self::codec::NamespaceRecoveryHeader;
pub(super) use self::codec::NAMESPACE_RECOVERY_CHUNK_PREFIX;
pub(super) use self::codec::REBUILD_COMMIT_SENTINEL;
pub(super) use self::namespace::legacy_alias_exists;
pub(super) use self::namespace::logical_path_in_namespace;
pub(super) use self::namespace::migrate_null_namespaces;
pub(super) use self::namespace::quarantined_superseded_row_exists;
pub(super) use self::namespace::row_is_foreign_surface;
pub(super) use self::namespace::row_is_protected;
pub(super) use self::namespace::row_is_qualified_identity;
pub(super) use self::namespace::row_logical_path;
pub(super) use self::namespace::superseded_metadata;
#[cfg(test)]
pub(super) use self::namespace_recovery::namespace_recovery_chunk_payloads;
pub(super) use self::namespace_recovery::namespace_recovery_evidence;
pub(super) use self::namespace_recovery::set_namespace_recovery_state;
pub(super) use self::namespace_recovery::NamespaceRecoveryEvidence;
#[cfg(test)]
pub(super) use self::namespace_recovery::NAMESPACE_RECOVERY_CHUNK_MAX_BYTES;
#[cfg(test)]
pub(super) use self::namespace_recovery::NAMESPACE_RECOVERY_OWNER_TOKEN;
#[cfg(test)]
pub(super) use self::namespace_recovery::NAMESPACE_RECOVERY_SENTINEL_ID;
#[cfg(test)]
pub(super) use self::namespace_recovery::NAMESPACE_RECOVERY_STATE_TABLE;

pub(super) use self::legacy_alias::alias_migration_complete;
pub(super) use self::legacy_alias::exact_prefixed_bare_row;
pub(super) use self::legacy_alias::generation_is_closed;
pub(super) use self::legacy_alias::legacy_alias_in_conn;
pub(super) use self::legacy_alias::legacy_alias_in_conn_for_upsert;
pub(super) use self::legacy_alias::migrate_legacy_id_aliases;
pub(super) use self::legacy_alias::read_legacy_alias_pairs;
pub(super) use self::legacy_alias::retire_legacy_alias;
pub(super) use self::legacy_alias::staging_marker_state;
pub(super) use self::legacy_alias::StagingMarkerState;
#[cfg(test)]
pub(super) use self::legacy_alias::ALIAS_MIGRATION_OWNER_TOKEN;
#[cfg(test)]
pub(super) use self::legacy_alias::ALIAS_MIGRATION_SENTINEL_ID;
pub(super) use self::legacy_alias::ALIAS_MIGRATION_STATE_TABLE;
#[cfg(test)]
pub(super) use self::rebuild::derived_legacy_id;
pub(super) use self::rebuild::has_pending_rebuild_artifacts;
#[cfg(test)]
pub(super) use self::rebuild::legacy_rel_table;
pub(super) use self::rebuild::rebuild_memory_table_with_id_key;
pub(super) use self::rebuild::recover_interrupted_rebuild;
#[cfg(test)]
pub(super) use self::rebuild::LEGACY_NODE_TABLE;
#[cfg(test)]
pub(super) use self::rebuild::REBUILD_STATE_TABLE;

pub(super) use self::legacy_store::migrate_legacy_store;
pub(super) use self::publication::clear_publication_marker;
#[cfg(test)]
pub(super) use self::publication::ensure_publication_state;
pub(super) use self::publication::mark_publication;
pub(super) use self::publication::publication_marker_exists;
pub(super) use self::publication::publication_marker_id;
pub(super) use self::publication::reconcile_publication_journaled;
pub(super) use self::publication::recover_interrupted_publications;
pub(super) use self::publication::PublicationJournal;
pub(super) use self::publication::PUBLICATION_STATE_TABLE;

use super::db_alias_key;
use super::HolderSlot;
use std::path::PathBuf;
use std::sync::Arc;

/// State shared by every handle to one database file opened in this process.
/// LadybugDB permits one write transaction at a time, so handles opened
/// through different aliases must not own separate writer locks. The sidecar
/// classification is read from disk per handle: sharing it across independent
/// opens would let a stale classification survive a changed embedder
/// configuration.
pub(super) struct DbAliasState {
    pub(super) write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Bumped by every write turn on this database, so an observer (the
    /// row-identity audit) can witness writes that leave row counts
    /// unchanged. Shared across this process's handles exactly like
    /// `write_lock` (#579). It is an in-process witness, not a cross-process
    /// one: a writer in another process is serialized by the engine's own
    /// file lock, which this counter cannot observe.
    pub(super) write_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Who holds `write_lock` right now. Shared exactly like the lock, so
    /// every alias of one file reports the same holder.
    pub(super) turn_holder: HolderSlot,
    /// Bumped by every alias rewrite on this database, so each handle can
    /// detect that its cached alias map predates a publication on a sibling
    /// handle. Shared exactly like `write_lock`; a different database has its
    /// own epoch.
    pub(super) legacy_alias_epoch: Arc<std::sync::atomic::AtomicU64>,
}

pub(super) fn db_alias_state(path: &std::path::Path) -> Arc<DbAliasState> {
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
