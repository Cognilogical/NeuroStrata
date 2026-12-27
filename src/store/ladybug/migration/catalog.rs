use crate::store::ladybug::RowResult;
use anyhow::Result;
use lbug::Connection;

/// The raw catalog facts the two width reconciliations consult
/// (#83): exactly what the engine returned. `embedding` is the
/// `embedding` property's catalog type cell (None when the table has
/// no such property); `count` is the count cell of the first row of
/// `MATCH (m:Memory) RETURN count(m)` (None when that query returned
/// no row). Query-execution errors propagate unchanged — value-shape
/// interpretation is each wrapper's policy, so the fail-open
/// (LockedUnknown) and fail-closed (recorded pristine) wrappers keep
/// their exact messages and downgrade/refusal decisions.
pub(in crate::store::ladybug) struct MemoryCatalogFacts {
    embedding: Option<lbug::Value>,
    count: Option<lbug::Value>,
}

impl MemoryCatalogFacts {
    /// The physical embedding width when the catalog attests a
    /// `FLOAT[width]` column; any other shape reads as none.
    pub(in crate::store::ladybug) fn physical_width(&self) -> Option<usize> {
        match self.embedding.as_ref() {
            Some(lbug::Value::String(ty)) => ty
                .strip_prefix("FLOAT[")
                .and_then(|rest| rest.strip_suffix(']'))
                .and_then(|digits| digits.parse::<usize>().ok()),
            _ => None,
        }
    }

    /// The attested row count when the count query returned an Int64
    /// cell.
    pub(in crate::store::ladybug) fn row_count(&self) -> Option<i64> {
        match self.count.as_ref() {
            Some(lbug::Value::Int64(n)) => Some(*n),
            _ => None,
        }
    }
}

/// The shared catalog inspection both width-reconcile paths perform
/// (#83): `CALL table_info('Memory') RETURN *` for the `embedding`
/// property's catalog type, then `MATCH (m:Memory) RETURN count(m)`
/// for the attested row count. Execution errors propagate — the
/// wrapper decides whether they downgrade or refuse.
pub(in crate::store::ladybug) fn inspect_memory_embedding_and_count(
    conn: &Connection,
) -> Result<MemoryCatalogFacts> {
    let mut embedding: Option<lbug::Value> = None;
    for row in conn.query("CALL table_info('Memory') RETURN *")? {
        let row = row.row_result()?;
        let name = match row.get(1) {
            Some(lbug::Value::String(s)) => s.as_str(),
            _ => continue,
        };
        if name != "embedding" {
            continue;
        }
        embedding = row.get(2).cloned();
    }
    let mut count_rows = conn.query("MATCH (m:Memory) RETURN count(m)")?;
    let count = count_rows
        .next()
        .map(|row| row.row_result())
        .transpose()?
        .and_then(|row| row.first().cloned());
    Ok(MemoryCatalogFacts { embedding, count })
}

/// Whether any row holds a real (non-all-zero) embedding. Metadata-only
/// pointers are written with a zero vector and must not count as data from
/// an embedding space when the store's producer is established (#409
/// re-review). The probe is capped; an oversized scan is treated as
/// data-bearing so an unknown store fails closed.
pub(in crate::store::ladybug) fn store_has_real_vector(conn: &Connection) -> Result<bool> {
    const PROBE_LIMIT: usize = 5000;
    for (seen, row) in conn
        .query(&format!(
            "MATCH (m:Memory) RETURN m.embedding LIMIT {}",
            PROBE_LIMIT + 1
        ))?
        .enumerate()
    {
        if seen >= PROBE_LIMIT {
            return Ok(true);
        }
        let row = row.row_result()?;
        if let Some(lbug::Value::Array(_, vals) | lbug::Value::List(_, vals)) = row.first() {
            for value in vals {
                match value {
                    lbug::Value::Float(f) if *f != 0.0 => return Ok(true),
                    lbug::Value::Double(d) if *d != 0.0 => return Ok(true),
                    _ => {}
                }
            }
        }
    }
    Ok(false)
}

/// The shared drop/recreate write leg both width reconciliations
/// perform (#83): drop the `Memory` node table and its five rel
/// tables and recreate them from the caller's DDL strings (the rel
/// tables reference `Memory`, so they go first). Safe only on an
/// engine-attested empty table — edges require Memory nodes, so
/// both callers attest emptiness before invoking it.
/// Failures propagate: the schema may have been altered.
fn drop_and_recreate_memory_schema(
    conn: &Connection,
    create_node_table: &str,
    create_rel_tables: &[&str],
) -> Result<()> {
    for table in [
        "RELATES_TO",
        "CONTAINS",
        "GOVERNS",
        "EXTRACTED_FROM",
        "DEPENDS_ON",
        "Memory",
    ] {
        conn.query(&format!("DROP TABLE {table}"))?;
    }
    conn.query(create_node_table)?;
    for ddl in create_rel_tables {
        conn.query(ddl)?;
    }
    Ok(())
}

/// The LockedUnknown counterpart of
/// [`reconcile_pristine_embedding_width`] (issue #74): attest from the
/// engine whether the Memory table is empty, reconciling its physical
/// width with `dimensions` first when it is. Returns `true` only when
/// the engine attests the table holds no rows (and, on a width
/// mismatch, the empty tables were recreated at `dimensions`). Every
/// other outcome — rows present, an unreadable catalog width, an
/// unreadable row count, or an attestation query that fails to
/// execute — returns `false` and leaves the store
/// exactly as found: unlike the pristine path this helper never
/// refuses an open, because a genuine pre-sidecar store with data
/// must behave exactly as it did before the recorded-identity
/// feature. A failure of the drop/recreate itself is propagated: the
/// schema may have been altered, so the init must not proceed to
/// record an identity over it.
pub(in crate::store::ladybug) fn reconcile_empty_locked_unknown_width(
    conn: &Connection,
    dimensions: usize,
    create_node_table: &str,
    create_rel_tables: &[&str],
) -> Result<bool> {
    // A query-EXECUTION failure attests nothing either: downgrade
    // it to the same leave-as-found `false` as an unreadable width
    // below — this helper never refuses an open (panel condition 2,
    // finding P4-F3). The failure is logged, so a store whose
    // attestation persistently fails is distinguishable from a
    // healthy legacy store.
    let facts = match inspect_memory_embedding_and_count(conn) {
        Ok(facts) => facts,
        Err(e) => {
            tracing::warn!(
                "provenance attestation could not execute ({e}); leaving the store as found"
            );
            return Ok(false);
        }
    };
    let Some(physical) = facts.physical_width() else {
        return Ok(false);
    };
    let Some(rows) = facts.row_count() else {
        return Ok(false);
    };
    if rows > 0 {
        return Ok(false);
    }

    if physical != dimensions {
        // The table is engine-attested empty, and a store with no
        // Memory rows has no rel rows either (edges require Memory
        // nodes), so dropping and recreating loses nothing — the
        // same mechanism the pristine reconciliation proved.
        drop_and_recreate_memory_schema(conn, create_node_table, create_rel_tables)?;
    }
    Ok(true)
}

/// Reconcile the physical width of `Memory.embedding` with the width
/// this process serves, on a store the caller has already armed for
/// reconciliation (recorded pristine, or fresh and unrecorded — see
/// `VectorStore::init`). The physical width is read from the engine
/// catalog (`CALL table_info('Memory')` — rows of
/// (id, name, type, default, primary key); the embedding row's type is
/// rendered `FLOAT[n]`), never inferred from the sidecar: the engine
/// is the only witness that can attest both the column's width and
/// the table's row count. A width mismatch is reconciled only when
/// the engine attests the table is empty, by dropping `Memory` and
/// its five rel tables and recreating them from the caller's DDL
/// strings (the rel tables go first: they reference `Memory`). The
/// narrower alternative — `ALTER TABLE Memory DROP embedding` plus
/// `ALTER TABLE … ADD embedding FLOAT[n]` — was spiked first and
/// rejected on evidence: the DDL succeeds, but the engine then
/// segfaults on the production MERGE upsert against the re-added
/// column, so the recreated table (fresh, contiguous property ids)
/// is the mechanism the spike proved. A pristine-labelled table that
/// is not empty is the stale-label residual class: the open is
/// refused with a plain error naming the inconsistency, and nothing
/// is altered. An unparseable or missing physical width is likewise
/// an error — fail closed, never a guess.
pub(in crate::store::ladybug) fn reconcile_pristine_embedding_width(
    conn: &Connection,
    dimensions: usize,
    create_node_table: &str,
    create_rel_tables: &[&str],
) -> Result<()> {
    let facts = inspect_memory_embedding_and_count(conn)?;
    let ty = match facts.embedding {
        Some(lbug::Value::String(ty)) => ty,
        Some(other) => {
            anyhow::bail!(
                "cannot reconcile the embedding width: the Memory table's embedding property has an unreadable catalog type ({other:?})"
            )
        }
        None => {
            anyhow::bail!(
                "cannot reconcile the embedding width: the Memory table has no embedding property in the engine catalog"
            )
        }
    };
    let physical = ty
        .strip_prefix("FLOAT[")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|digits| digits.parse::<usize>().ok())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cannot reconcile the embedding width: the Memory table's embedding property type '{ty}' is not a FLOAT[width] column"
            )
        })?;
    if physical == dimensions {
        return Ok(());
    }

    let rows = match facts.count {
        Some(lbug::Value::Int64(n)) => n,
        Some(other) => {
            anyhow::bail!(
                "cannot reconcile the embedding width: the Memory row count came back unreadable ({other:?})"
            )
        }
        None => {
            anyhow::bail!(
                "cannot reconcile the embedding width: the Memory row count query returned no rows"
            )
        }
    };
    if rows > 0 {
        anyhow::bail!(
            "refusing to reconcile the embedding width of a store recorded as pristine: the Memory table already holds {rows} row(s), its embedding column is FLOAT[{physical}], and this process serves FLOAT[{dimensions}]; the recorded pristine state is inconsistent with the table's contents, so the store is left unchanged — open it under its recorded model, or investigate the stale store-state sidecar"
        );
    }

    // The table is engine-attested empty, and a pristine store's rel
    // tables are empty by construction (edges require Memory nodes),
    // so dropping and recreating loses nothing.
    drop_and_recreate_memory_schema(conn, create_node_table, create_rel_tables)?;
    Ok(())
}
