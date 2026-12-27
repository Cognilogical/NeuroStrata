use anyhow::Result;
use serde_json::Value;

/// The id prefix of one ordered chunk row: `<sentinel>::chunk::<12-digit index>`.
/// The fixed-width index keeps the rows legible in the catalog; the reader sorts
/// by parsed index and requires the sequence to be contiguous from zero.
pub const NAMESPACE_RECOVERY_CHUNK_PREFIX: &str = "__legacy_namespace_recovery__::chunk::";

/// The three verdicts the sentinel payload carries. Ids are read separately so
/// a retry never depends on one statement's string bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamespaceRecoveryHeader {
    pub has_namespace_column: bool,
    pub pristine_legacy_store: bool,
    pub saw_scoped_row: bool,
}

impl NamespaceRecoveryHeader {
    /// Parse the sentinel payload strictly. A missing field or a wrong type is
    /// refused rather than half-restored: partial evidence would silently grant
    /// or deny the pristine-legacy exception to the wrong rows.
    pub fn from_payload(payload: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(payload).ok()?;
        let object = value.as_object()?;
        Some(Self {
            has_namespace_column: object.get("has_namespace_column")?.as_bool()?,
            pristine_legacy_store: object.get("pristine_legacy_store")?.as_bool()?,
            saw_scoped_row: object.get("saw_scoped_row")?.as_bool()?,
        })
    }
}

/// The chunk index encoded in a ledger row id, or `None` when the id is not a
/// chunk row this migration could have written.
pub fn namespace_recovery_chunk_index(id: &str) -> Option<usize> {
    id.strip_prefix(NAMESPACE_RECOVERY_CHUNK_PREFIX)?
        .parse()
        .ok()
}

/// Migration-wide swap marker in the ledger. It is a phase, not a table:
/// `committed` means every replacement was renamed and validated, so recovery
/// must keep the swapped-in tables and only drop the backups. Its absence
/// (or `swapping`) means the whole migration is rolled back as one unit.
pub const REBUILD_COMMIT_SENTINEL: &str = "__swap_commit__";

/// `^[A-Za-z_][A-Za-z0-9_]*$`: the only unquoted identifier shape the rebuild
/// interpolates into `DROP TABLE`/`ALTER TABLE`. Anything else in the ledger is
/// either corrupt or an injection attempt.
fn is_safe_unquoted_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Validate one ledger row before any destructive DDL. A malformed row is a
/// refusal, never a silent skip: skipping would forget a real artifact, and
/// interpolating an unvalidated name would let the ledger redirect DDL.
pub fn validate_rebuild_ledger_row(artifact: &str, original: &str, phase: &str) -> Result<()> {
    if !is_safe_unquoted_identifier(artifact) {
        anyhow::bail!("malformed rebuild ledger row: unsafe artifact name {artifact:?}");
    }
    if !is_safe_unquoted_identifier(original) {
        anyhow::bail!("malformed rebuild ledger row: unsafe original table name {original:?}");
    }
    if artifact == REBUILD_COMMIT_SENTINEL {
        // The sentinel is a migration-wide phase, not a physical table.
        if original != "Memory" {
            anyhow::bail!(
                "malformed rebuild ledger row: the commit sentinel names original {original:?}"
            );
        }
        if !matches!(phase, "swapping" | "committed") {
            anyhow::bail!("malformed rebuild ledger row: the commit sentinel has phase {phase:?}");
        }
        return Ok(());
    }
    if !matches!(phase, "scratch" | "backup") {
        anyhow::bail!("malformed rebuild ledger row: artifact {artifact} has phase {phase:?}");
    }
    Ok(())
}
