use crate::store::ladybug::inspect_memory_columns;
use crate::store::ladybug::legacy_primary_key_error;
use crate::store::ladybug::migrate_legacy_id_aliases;
use crate::store::ladybug::migrate_null_namespaces;
use crate::store::ladybug::needs_primary_key_rebuild;
use crate::store::ladybug::rebuild_memory_table_with_id_key;
use crate::store::ladybug::MigrationReport;
use anyhow::Result;
use lbug::Connection;

/// Run the store-open migration once for this open (`#408`).
///
/// A foreign or composite primary key is rebuilt keyed by `id` so the store
/// opens instead of refusing. The namespace and alias legs are recovery work,
/// so their failures are reported in `skipped_reason` and never brick the open.
pub(in crate::store::ladybug) fn migrate_legacy_store(
    conn: &Connection,
) -> Result<MigrationReport> {
    let columns = inspect_memory_columns(conn)?;
    let mut rebuilt = false;
    if needs_primary_key_rebuild(&columns) {
        rebuild_memory_table_with_id_key(conn).map_err(legacy_primary_key_error)?;
        rebuilt = true;
    }

    let mut report = MigrationReport {
        run: true,
        pk_rebuilt: rebuilt,
        ..MigrationReport::default()
    };
    match migrate_null_namespaces(conn) {
        Ok((recovered, quarantined)) => {
            report.null_namespace_recovered = recovered;
            report.quarantined = quarantined;
            // `#17`: aliases are only meaningful once namespaces are settled.
            // Recording them after a failed recovery would create the exact
            // state that suppressed recovery on the next lazy load (an existing
            // alias table beside still-NULL rows), so skip the alias leg and
            // let the next verified open/write retry both.
            match migrate_legacy_id_aliases(conn) {
                Ok(recorded) => report.aliases_recorded = recorded,
                Err(error) => {
                    // `#13`: a retryable leg failure is an operator signal, not
                    // just a string in the report. Emit structured fields so
                    // log routing can alert on it without parsing prose.
                    tracing::warn!(
                        leg = "legacy_id_aliases",
                        retry_pending = true,
                        error = %error,
                        "store-open migration leg failed and will be retried"
                    );
                    let reason = format!("alias_recording_failed: {error}");
                    report.skipped_reason = Some(match report.skipped_reason.take() {
                        Some(existing) => format!("{existing}; {reason}"),
                        None => reason,
                    });
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                leg = "null_namespace_recovery",
                retry_pending = true,
                error = %error,
                "store-open migration leg failed and will be retried"
            );
            report.skipped_reason = Some(format!("namespace_recovery_failed: {error}"));
        }
    }
    Ok(report)
}
