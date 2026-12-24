mod catalog;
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
