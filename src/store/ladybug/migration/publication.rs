use crate::store::ladybug::QUARANTINE_NAMESPACE;
use crate::store::ladybug::RowResult;
use crate::store::ladybug::escape_ladybug_string;
#[cfg(test)]
use crate::store::ladybug::fault_injection;
use crate::store::ladybug::inspect_memory_columns;
use crate::store::ladybug::legacy_alias_exists;
use crate::store::ladybug::migrate_legacy_id_aliases;
use crate::store::ladybug::migration_value_string;
use crate::store::ladybug::quarantined_superseded_row_exists;
use crate::store::ladybug::row_is_foreign_surface;
use crate::store::ladybug::row_is_protected;
use crate::store::ladybug::row_is_qualified_identity;
use crate::store::ladybug::row_logical_path;
use crate::store::ladybug::superseded_metadata;
use crate::store::ladybug::table_exists_checked;
use anyhow::Result;
use lbug::Connection;

/// The journal's view of a property: `None` means the engine returned NULL or
/// no cell, `Some("")` is a genuine empty string. Collapsing the two would let a
/// rollback turn a NULL property into `''` (#M1, recommended #1).
fn journal_property(value: Option<&lbug::Value>) -> Option<String> {
    match value {
        Some(lbug::Value::String(text)) => Some(text.clone()),
        None | Some(lbug::Value::Null(_)) => None,
        Some(other) => Some(format!("{other}")),
    }
}

/// Render a journaled optional string as a Cypher literal, keeping NULL.
fn journal_literal(value: Option<&String>) -> String {
    match value {
        Some(text) => format!("'{}'", escape_ladybug_string(text)),
        None => "NULL".to_string(),
    }
}

/// Durable publication phase. The pointer flip and the reconciliation queries
/// are separate engine turns, so a crash between them must be resumable before
/// reads are served: the marker is written first and removed only last.
pub(in crate::store::ladybug) const PUBLICATION_STATE_TABLE: &str = "IngestPublication408";

pub(in crate::store::ladybug) fn publication_marker_id(
    namespace: &str,
    source_key: &str,
    generation: u64,
) -> String {
    format!(
        "{}::{}",
        crate::parser::ingest::generation_key(namespace, source_key),
        generation
    )
}

pub(in crate::store::ladybug) fn ensure_publication_state(conn: &Connection) -> Result<()> {
    if !table_exists_checked(conn, PUBLICATION_STATE_TABLE)? {
        conn.query(&format!(
            "CREATE NODE TABLE {PUBLICATION_STATE_TABLE} (id STRING, namespace STRING, source_key STRING, generation INT64, phase STRING, PRIMARY KEY (id))"
        ))?;
    }
    Ok(())
}

pub(in crate::store::ladybug) fn mark_publication(
    conn: &Connection,
    namespace: &str,
    source_key: &str,
    generation: u64,
) -> Result<()> {
    ensure_publication_state(conn)?;
    let id = escape_ladybug_string(&publication_marker_id(namespace, source_key, generation));
    conn.query(&format!(
        "MERGE (p:{PUBLICATION_STATE_TABLE} {{id: '{id}'}}) ON CREATE SET p.namespace = '{ns}', p.source_key = '{sk}', p.generation = {generation}, p.phase = 'reconciling' ON MATCH SET p.phase = 'reconciling'",
        ns = escape_ladybug_string(namespace),
        sk = escape_ladybug_string(source_key),
    ))?;
    Ok(())
}

pub(in crate::store::ladybug) fn clear_publication_marker(
    conn: &Connection,
    namespace: &str,
    source_key: &str,
    generation: u64,
) -> Result<()> {
    if !table_exists_checked(conn, PUBLICATION_STATE_TABLE)? {
        return Ok(());
    }
    let id = escape_ladybug_string(&publication_marker_id(namespace, source_key, generation));
    conn.query(&format!(
        "MATCH (p:{PUBLICATION_STATE_TABLE} {{id: '{id}'}}) DELETE p"
    ))?;
    Ok(())
}

/// Whether this exact `(namespace, source_key, generation)` has a publication
/// marker. A real catalog error propagates so callers that must fail closed do.
pub(in crate::store::ladybug) fn publication_marker_exists(
    conn: &Connection,
    namespace: &str,
    source_key: &str,
    generation: u64,
) -> Result<bool> {
    if !table_exists_checked(conn, PUBLICATION_STATE_TABLE)? {
        return Ok(false);
    }
    let id = escape_ladybug_string(&publication_marker_id(namespace, source_key, generation));
    Ok(conn
        .query(&format!(
            "MATCH (p:{PUBLICATION_STATE_TABLE} {{id: '{id}'}}) RETURN p.phase"
        ))?
        .next()
        .is_some())
}

/// What one reconciliation attempt changed, so a publication that fails after
/// the pointer flip can put the previous generation back exactly as it was
/// (#1). Only rows this attempt touched are recorded; recovery replays never
/// journal, because their job is to finish a publication, not to undo one.
#[derive(Default)]
pub(in crate::store::ladybug) struct PublicationJournal {
    /// `(bare id, old namespace, old metadata)` for every quarantined row.
    /// `None` metadata was NULL, not an empty string.
    bare_rows: Vec<(String, String, Option<String>)>,
    /// `(canonical id, existed before, old id, old namespace)` per alias.
    aliases: Vec<(String, bool, Option<String>, Option<String>)>,
}

impl PublicationJournal {
    /// Undo every row and alias this attempt touched. Every restore is
    /// attempted and the failures are aggregated: a partial rollback must never
    /// be reported as success, because the caller then decides whether the
    /// pointer may move at all (#M1).
    pub(in crate::store::ladybug) fn rollback(&self, conn: &Connection) -> Result<()> {
        let mut failures: Vec<String> = Vec::new();
        for (bare_id, old_namespace, old_metadata) in &self.bare_rows {
            if fault_injected!(JournalRollback) || fault_injected!(JournalBareRowRollback) {
                failures.push(format!("bare row {bare_id}: injected rollback failure"));
                continue;
            }
            let restore = format!(
                "MATCH (m:Memory {{id: '{}'}}) SET m.namespace = '{}', m.metadata = {}",
                escape_ladybug_string(bare_id),
                escape_ladybug_string(old_namespace),
                journal_literal(old_metadata.as_ref()),
            );
            if let Err(error) = conn.query(&restore) {
                failures.push(format!("bare row {bare_id}: {error}"));
            }
        }
        for (canonical_id, existed, old_id, old_namespace) in &self.aliases {
            if fault_injected!(JournalRollback) {
                failures.push(format!(
                    "legacy alias {canonical_id}: injected rollback failure"
                ));
                continue;
            }
            let result = if *existed {
                conn.query(&format!(
                    "MERGE (a:LegacyIdAlias {{canonical_id: '{}'}}) SET a.id = {}, a.namespace = {}",
                    escape_ladybug_string(canonical_id),
                    journal_literal(old_id.as_ref()),
                    journal_literal(old_namespace.as_ref()),
                ))
            } else {
                conn.query(&format!(
                    "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) DELETE a",
                    escape_ladybug_string(canonical_id)
                ))
            };
            if let Err(error) = result {
                failures.push(format!("legacy alias {canonical_id}: {error}"));
            }
        }
        if failures.is_empty() {
            return Ok(());
        }
        Err(anyhow::anyhow!(
            "publication rollback could not restore {} journaled change(s): {}",
            failures.len(),
            failures.join("; ")
        ))
    }
}

/// The reconciliation half of a publication. Idempotent: re-running it after
/// an interrupted attempt re-points the alias, archives any bare row the
/// interrupted pass left behind, and clears the staging marker; an
/// already-archived bare row is no longer a candidate. An alias is recorded
/// only for a path that superseded a genuine legacy bare row — a staged row
/// with no bare predecessor owns its canonical identity directly.
fn reconcile_publication(
    conn: &Connection,
    namespace: &str,
    source_key: &str,
    generation: u64,
) -> Result<()> {
    reconcile_publication_journaled(conn, namespace, source_key, generation, None)
}

pub(in crate::store::ladybug) fn reconcile_publication_journaled(
    conn: &Connection,
    namespace: &str,
    source_key: &str,
    generation: u64,
    mut journal: Option<&mut PublicationJournal>,
) -> Result<()> {
    let safe_ns = escape_ladybug_string(namespace);
    let safe_sk = escape_ladybug_string(source_key);
    let prefix = crate::parser::ingest::generation_scoped_id(namespace, generation, "");
    let staged_query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{}' RETURN m.id",
        escape_ladybug_string(&prefix)
    );
    let mut staged_rows = Vec::new();
    for row in conn.query(&staged_query)? {
        let row = row.row_result()?;
        if let Some(lbug::Value::String(id)) = row.first() {
            staged_rows.push(id.clone());
        }
    }
    if !staged_rows.is_empty() {
        if let Err(error) = conn.query("MATCH (a:LegacyIdAlias) RETURN a.canonical_id LIMIT 1") {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                migrate_legacy_id_aliases(conn)?;
            } else {
                return Err(error.into());
            }
        }
    }
    for scoped_id in staged_rows {
        let Some(logical_path) = scoped_id.strip_prefix(&prefix) else {
            continue;
        };
        let canonical_id = crate::parser::ingest::qualified_id(namespace, logical_path);
        // `#11`: a legacy bare path may itself begin with `"ns::"`. Location
        // separates it from a genuine qualified row, so the archival decision
        // reads it when the catalog has the column.
        let has_location = inspect_memory_columns(conn)?
            .iter()
            .any(|column| column.name == "location");
        let candidates = if has_location {
            format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' RETURN m.id, m.metadata, COALESCE(m.location, '')"
            )
        } else {
            format!("MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' RETURN m.id, m.metadata")
        };
        let mut bare_rows = Vec::new();
        for row in conn.query(&candidates)? {
            let row = row.row_result()?;
            if let Some(lbug::Value::String(id)) = row.first() {
                let location = if has_location {
                    migration_value_string(row.get(2))
                } else {
                    None
                };
                let location = location.as_deref();
                if id == &scoped_id || row_logical_path(id, namespace, location) != logical_path {
                    continue;
                }
                // `None` is a NULL metadata column, not an empty string: the
                // rollback must restore the exact prior property (#M1).
                let metadata = journal_property(row.get(1));
                // Only a genuine legacy bare row is archived. Protected rows,
                // scoped rows of any generation, qualified rows and rows a
                // foreign surface (e.g. the vault import) owns stay put. A
                // legacy bare path that begins with `"ns::"` is NOT qualified
                // (its location proves it), so it is archived like any other
                // bare row and its alias moves to the published generation.
                if row_is_protected(metadata.as_deref())
                    || row_is_foreign_surface(metadata.as_deref())
                    || row_is_qualified_identity(id, namespace, location)
                {
                    continue;
                }
                bare_rows.push((id.clone(), metadata));
            }
        }
        // Point the legacy identity at the row that superseded it — when this
        // publication archived the bare row that owned the path, or when an
        // earlier publication already recorded the bridge and this generation
        // is its new owner. The repoint happens BEFORE archiving the bare row,
        // so an interrupted publication resumes cleanly: a crash between the
        // statements leaves the alias already repointed and the bare row a
        // live candidate the re-run can archive.
        if !bare_rows.is_empty()
            || legacy_alias_exists(conn, &canonical_id)?
            || quarantined_superseded_row_exists(conn, generation, &scoped_id)?
        {
            if let Some(journal) = journal.as_deref_mut() {
                // A read error must NOT read as "no alias": rollback would then
                // delete a pre-existing alias the MERGE below merely repointed
                // (#M2). Only a query that returns no row means absent.
                //
                // Tests corrupt the query itself (rather than short-circuiting
                // here) so the engine produces the `Err` this `?` propagates.
                #[cfg(test)]
                let corrupt_snapshot =
                    fault_injected!(AliasSnapshotRead) && legacy_alias_exists(conn, &canonical_id)?;
                #[cfg(not(test))]
                let corrupt_snapshot = false;
                let snapshot_query = if corrupt_snapshot {
                    "MATCH (a:NonExistentSnapshotTable408) RETURN a.id".to_string()
                } else {
                    format!(
                        "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) RETURN a.id, a.namespace",
                        escape_ladybug_string(&canonical_id)
                    )
                };
                let mut existing = conn.query(&snapshot_query).map_err(|error| {
                    anyhow::anyhow!(
                        "publication could not read the previous legacy alias for \
                         {canonical_id}; refusing to repoint it: {error}"
                    )
                })?;
                match existing.next() {
                    Some(row) => {
                        let row = row.row_result()?;
                        journal.aliases.push((
                            canonical_id.clone(),
                            true,
                            journal_property(row.first()),
                            journal_property(row.get(1)),
                        ));
                    }
                    None => {
                        journal
                            .aliases
                            .push((canonical_id.clone(), false, None, None));
                    }
                }
            }
            conn.query(&format!(
                "MERGE (a:LegacyIdAlias {{canonical_id: '{}'}}) ON CREATE SET a.id = '{}', a.namespace = '{}' ON MATCH SET a.id = '{}', a.namespace = '{}'",
                escape_ladybug_string(&canonical_id),
                escape_ladybug_string(&scoped_id),
                safe_ns,
                escape_ladybug_string(&scoped_id),
                safe_ns
            ))?;
            for (bare_id, raw) in bare_rows {
                if let Some(journal) = journal.as_deref_mut() {
                    journal
                        .bare_rows
                        .push((bare_id.clone(), namespace.to_string(), raw.clone()));
                }
                let metadata = superseded_metadata(raw.as_deref(), generation, &scoped_id);
                conn.query(&format!(
                    "MATCH (m:Memory {{id: '{}'}}) SET m.namespace = '{}', m.metadata = '{}'",
                    escape_ladybug_string(&bare_id),
                    escape_ladybug_string(QUARANTINE_NAMESPACE),
                    escape_ladybug_string(&metadata)
                ))?;
            }
        }
        // A staged row whose path no legacy identity owns gets NO alias of
        // its own. The alias is the bridge from a legacy bare row to
        // wherever that row now lives; fabricating one for every staged path
        // would redirect qualified reads, live-generation scoped reads, and
        // bare-id writes onto this generation's row — deleted paths would
        // resurrect through the previous generation, a retired stub's
        // qualified id would find the real node, and a vault import of the
        // same path would collide with an ingested node it does not own.
    }
    let clear_staging = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{safe_ns}' AND s.source_key = '{safe_sk}' AND s.generation = {generation} DELETE s"
    );
    if fault_injected!(PublicationReconcile) {
        anyhow::bail!("injected reconciliation failure while publishing generation {generation}");
    }
    conn.query(&clear_staging)?;
    Ok(())
}

/// Resume any publication whose phase marker survived a crash.
///
/// Two phases exist. `reconciling` is a publication interrupted between the
/// pointer flip and its cleanup, and is completed forward. `rolled_back` is a
/// publication whose rows were already restored by `publish_generation`: it must
/// never be reconciled or advanced again, only its leftovers removed (#M1).
pub(in crate::store::ladybug) fn recover_interrupted_publications(conn: &Connection) -> Result<()> {
    if !table_exists_checked(conn, PUBLICATION_STATE_TABLE)? {
        return Ok(());
    }
    let query = format!(
        "MATCH (p:{PUBLICATION_STATE_TABLE}) WHERE p.phase = 'reconciling' OR p.phase = 'rolled_back' RETURN p.namespace, p.source_key, p.generation, p.phase"
    );
    let mut pending: Vec<(String, String, u64, String)> = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        if let (
            Some(lbug::Value::String(namespace)),
            Some(lbug::Value::String(source_key)),
            Some(lbug::Value::Int64(generation)),
            Some(lbug::Value::String(phase)),
        ) = (row.first(), row.get(1), row.get(2), row.get(3))
        {
            pending.push((
                namespace.clone(),
                source_key.clone(),
                *generation as u64,
                phase.clone(),
            ));
        }
    }
    // Oldest generation first: a later marker for the same source must be
    // replayed after the one it built on, and a stale marker must be
    // recognised before it can roll the pointer back (#10).
    pending.sort();
    for (namespace, source_key, generation, phase) in pending {
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            &namespace,
            &source_key,
        ));
        let read = format!(
            "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.active_generation"
        );
        let active = conn
            .query(&read)?
            .next()
            .map(|row| row.row_result())
            .transpose()?
            .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as u64)
            .unwrap_or(0);
        let clear_staging = format!(
            "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.source_key = '{}' AND s.generation = {generation} DELETE s",
            escape_ladybug_string(&namespace),
            escape_ladybug_string(&source_key)
        );
        if phase == "rolled_back" {
            if active == generation {
                // The atomic rollback commit writes `rolled_back` and restores
                // the pointer in one statement, so this combination means the
                // durable state was tampered with or torn. Reconciling or
                // advancing from it would resurrect a generation the caller was
                // told was rolled back: fail closed and leave everything alone.
                anyhow::bail!(
                    "publication marker for generation {generation} of source {source_key} \
                     in namespace {namespace} says rolled_back, but the active pointer still \
                     names that generation; refusing to reconcile or advance it"
                );
            }
            conn.query(&clear_staging)?;
            clear_publication_marker(conn, &namespace, &source_key, generation)?;
            continue;
        }
        if active > generation {
            // A newer generation is already active. Re-running this
            // reconciliation would rebind its legacy identity and then move
            // the pointer backwards; drop only this generation's leftovers.
            conn.query(&clear_staging)?;
            clear_publication_marker(conn, &namespace, &source_key, generation)?;
            continue;
        }
        reconcile_publication(conn, &namespace, &source_key, generation)?;
        if active < generation {
            // Every pointer move bumps the publication stamp, including this
            // recovery advance: a bracket pinned before it must not match
            // afterwards even though it may observe the same generation
            // number later (A→B→A).
            conn.query(&format!(
                "MATCH (g:IngestGeneration {{id: '{pointer_id}'}}) SET g.active_generation = {generation}, g.previous_generation = {active}, g.publication_version = coalesce(g.publication_version, 0) + 1"
            ))?;
        }
        clear_publication_marker(conn, &namespace, &source_key, generation)?;
    }
    Ok(())
}
