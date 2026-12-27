use crate::store::ladybug::RowResult;
use anyhow::Result;
use lbug::Connection;

/// The Memory schema DDL at `dimensions`: the node-table string
/// and the five rel-table strings `init`'s schema closure runs.
/// Single-sourced so the #74 provenance re-attestation at stamp
/// time (see
/// `LadybugStore::reattest_and_upgrade_empty_locked_unknown_store_state`)
/// reconciles with exactly the DDL the schema closure used — the
/// strings are deterministic from `dimensions`.
pub(in crate::store::ladybug) fn memory_table_ddl(
    dimensions: usize,
) -> (String, [&'static str; 5]) {
    let create_node_table = format!(
        "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{}], PRIMARY KEY (id))",
        dimensions
    );
    let create_rel_table = "CREATE REL TABLE RELATES_TO (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)";
    let create_contains_table = "CREATE REL TABLE CONTAINS (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)";
    let create_governs_table = "CREATE REL TABLE GOVERNS (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)";
    // Vocabulary v10: extraction edges (memory -> task) behind Lock 2.
    let create_extracted_table = "CREATE REL TABLE EXTRACTED_FROM (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)";
    // F7: dependency edges (directed).
    let create_depends_table = "CREATE REL TABLE DEPENDS_ON (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)";
    (
        create_node_table,
        [
            create_rel_table,
            create_contains_table,
            create_governs_table,
            create_extracted_table,
            create_depends_table,
        ],
    )
}

/// One column as `CALL table_info('Memory')` reports it (`#408`).
///
/// The engine's own cell 4 is the primary-key flag; the migration decision is
/// expressed over this shape so it can be pinned without a PK-less table,
/// which lbug 0.22.3 refuses to create at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    pub is_primary_key: bool,
}

/// Whether a `Memory` catalog needs the primary-key leg of the store-open
/// migration (`#408`): `id` must be the table's ONLY primary-key column. A
/// composite key that merely contains `id` is not a uniqueness contract keyed
/// by id — reads and `MERGE` would still match on the whole tuple — so it is
/// rebuilt as well.
pub fn needs_primary_key_rebuild(columns: &[ColumnInfo]) -> bool {
    let mut primary_keys = columns.iter().filter(|column| column.is_primary_key);
    !matches!(primary_keys.next(), Some(column) if column.name == "id")
        || primary_keys.next().is_some()
}

/// Legacy type kept for callers that still pattern-match a refused open.
///
/// A foreign primary key is no longer fatal: the store-open migration copies
/// the table into a new `Memory` keyed by `id` (see
/// [`rebuild_memory_table_with_id_key`]). The typed error remains part of the
/// public surface so older diagnostics keep compiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyPrimaryKeyMigrationError {
    pub detail: String,
}

impl std::fmt::Display for LegacyPrimaryKeyMigrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "legacy store migration refused the open: {}",
            self.detail
        )
    }
}

impl std::error::Error for LegacyPrimaryKeyMigrationError {}

/// Keep the typed refusal at the top of the error chain, so a caller can tell
/// a primary-key migration failure from any other open failure even when the
/// underlying engine error arrived as a plain `anyhow` error (#13).
pub(in crate::store::ladybug) fn legacy_primary_key_error(error: anyhow::Error) -> anyhow::Error {
    if error
        .downcast_ref::<LegacyPrimaryKeyMigrationError>()
        .is_some()
    {
        return error;
    }
    LegacyPrimaryKeyMigrationError {
        detail: error.to_string(),
    }
    .into()
}

/// What the store-open migration did (`#408`).
///
/// `run` is false only when the migration was skipped before touching the
/// store (no pre-existing table, or an unverified recovery open). Every count
/// is the number of rows/aliases changed by this open, so a second open over
/// the same store reports zeroes while still reporting `run = true`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MigrationReport {
    pub run: bool,
    pub pk_rebuilt: bool,
    pub null_namespace_recovered: usize,
    pub quarantined: usize,
    pub aliases_recorded: usize,
    pub skipped_reason: Option<String>,
}

/// The Memory columns `CALL table_info('Memory')` reports.
pub(in crate::store::ladybug) fn inspect_memory_columns(
    conn: &Connection,
) -> Result<Vec<ColumnInfo>> {
    let mut columns = Vec::new();
    for row in conn.query("CALL table_info('Memory') RETURN *")? {
        let row = row.row_result()?;
        let Some(lbug::Value::String(name)) = row.get(1) else {
            continue;
        };
        columns.push(ColumnInfo {
            name: name.clone(),
            is_primary_key: matches!(row.get(4), Some(lbug::Value::Bool(true))),
        });
    }
    Ok(columns)
}

pub(in crate::store::ladybug) fn migration_value_string(
    value: Option<&lbug::Value>,
) -> Option<String> {
    match value {
        Some(lbug::Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// Whether a store-open migration report records a leg that must be retried
/// before a qualified write can trust the store (`#17`).
///
/// A partial alias table is the fail-open case: the open succeeded, so the
/// store keeps serving, but the alias map it would publish is incomplete.
pub(in crate::store::ladybug) fn migration_report_needs_retry(report: &MigrationReport) -> bool {
    let Some(reason) = report.skipped_reason.as_deref() else {
        return false;
    };
    reason.starts_with("namespace_recovery_failed:")
        || reason.starts_with("alias_recording_failed:")
}

impl LegacyPrimaryKeyMigrationError {
    pub(in crate::store::ladybug) fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}
