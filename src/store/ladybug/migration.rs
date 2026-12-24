mod catalog;
mod codec;
mod namespace;
mod namespace_recovery;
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
