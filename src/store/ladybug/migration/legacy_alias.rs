use crate::store::ladybug::catalog_tables;
use crate::store::ladybug::escape_ladybug_string;
#[cfg(test)]
use crate::store::ladybug::fault_injection;
use crate::store::ladybug::inspect_memory_columns;
use crate::store::ladybug::logical_path_in_namespace;
use crate::store::ladybug::migration_value_string;
use crate::store::ladybug::row_is_foreign_surface;
use crate::store::ladybug::row_is_protected;
use crate::store::ladybug::row_is_qualified_identity;
use crate::store::ladybug::row_logical_path;
use crate::store::ladybug::table_exists_checked;
use crate::store::ladybug::RowResult;
use crate::store::ladybug::QUARANTINE_NAMESPACE;
use crate::store::ladybug::STAGING_TTL_SECS;
use anyhow::Result;
use lbug::Connection;
use std::collections::HashSet;

/// Durable completion ledger for the alias leg of the store-open migration
/// (`#17`).
///
/// `LegacyIdAlias` is written one auto-committed statement at a time, so a
/// failure partway through leaves a real but incomplete table behind. A table
/// is therefore authoritative only when this ledger's sentinel row says the
/// last pass reached `complete`; anything else makes the next verified load
/// rebuild the map instead of trusting it.
pub(in crate::store::ladybug) const ALIAS_MIGRATION_STATE_TABLE: &str = "LegacyAliasMigrationState";

/// The single ledger row that records the alias leg's durable state.
pub(in crate::store::ladybug) const ALIAS_MIGRATION_SENTINEL_ID: &str =
    "__legacy_alias_migration__";

/// The durable owner token the migration writes into its own ledger row.
///
/// `#5`: the table name alone cannot prove ownership. A ledger is treated as
/// this store's only when its exact schema matches and its single sentinel row
/// carries both this token and a migration state, so a user table that merely
/// collides on name (or on name and schema) is never overwritten.
pub(in crate::store::ladybug) const ALIAS_MIGRATION_OWNER_TOKEN: &str =
    "__neurostrata_migration_408_alias_ledger__";

/// Whether the alias leg of the store-open migration last ran to completion
/// (`#17`).
///
/// A missing ledger table or a missing/unfinished sentinel answers `false`, so
/// the caller reconciles instead of publishing a partial map.
pub(in crate::store::ladybug) fn alias_migration_complete(conn: &Connection) -> Result<bool> {
    if !table_exists_checked(conn, ALIAS_MIGRATION_STATE_TABLE)? {
        return Ok(false);
    }
    validate_alias_migration_state_table(conn)?;
    let query = format!(
        "MATCH (s:{ALIAS_MIGRATION_STATE_TABLE} {{id: '{}'}}) RETURN s.state LIMIT 1",
        escape_ladybug_string(ALIAS_MIGRATION_SENTINEL_ID)
    );
    let state = conn
        .query(&query)?
        .next()
        .map(|row| row.row_result())
        .transpose()?
        .and_then(|row| match row.first() {
            Some(lbug::Value::String(state)) => Some(state.clone()),
            _ => None,
        });
    Ok(state.as_deref() == Some("complete"))
}

/// Validate that an existing `LegacyAliasMigrationState` table is exactly the
/// node table this store owns before reading or writing it (`#5`).
///
/// A table under this name may belong to a user or an older/foreign schema.
/// Reading it as the ledger could publish a bogus `complete`, and merging into
/// it would overwrite rows this store does not own. Every catalog fact is
/// checked: the table kind (node, not rel), the exact column count, names,
/// types and the `id` primary key. Then the ownership row is checked: exactly
/// one row, at the sentinel id, carrying this migration's owner token and a
/// legal state. An empty pre-existing table, extra user rows, a wrong/NULL
/// owner or an invalid state all refuse the open leg instead of touching it.
fn validate_alias_migration_state_table(conn: &Connection) -> Result<()> {
    let incompatible = || {
        anyhow::anyhow!(
            "table '{ALIAS_MIGRATION_STATE_TABLE}' exists but is not owned by store migration (incompatible schema or foreign rows); refusing to overwrite it"
        )
    };
    let tables = catalog_tables(conn)?;
    // `true` means a relationship table; the ledger must be a node table.
    if tables.get(ALIAS_MIGRATION_STATE_TABLE) != Some(&false) {
        return Err(incompatible());
    }
    let mut columns: Vec<(String, String, bool)> = Vec::new();
    for row in conn.query(&format!(
        "CALL table_info('{ALIAS_MIGRATION_STATE_TABLE}') RETURN *"
    ))? {
        let row = row.row_result()?;
        let (Some(lbug::Value::String(name)), Some(lbug::Value::String(ty))) =
            (row.get(1), row.get(2))
        else {
            return Err(incompatible());
        };
        columns.push((
            name.to_ascii_lowercase(),
            ty.to_ascii_uppercase(),
            matches!(row.get(4), Some(lbug::Value::Bool(true))),
        ));
    }
    let expected = [("id", true), ("state", false), ("owner", false)];
    let matches_expected = columns.len() == expected.len()
        && expected.iter().all(|(expected_name, expected_pk)| {
            columns.iter().any(|(name, ty, is_pk)| {
                name.as_str() == *expected_name && ty.as_str() == "STRING" && *is_pk == *expected_pk
            })
        });
    if !matches_expected {
        return Err(incompatible());
    }
    let mut ledger = conn.query(&format!(
        "MATCH (s:{ALIAS_MIGRATION_STATE_TABLE}) RETURN s.id, s.state, s.owner"
    ))?;
    let owned = match ledger.next() {
        Some(row) => {
            let row = row.row_result()?;
            let id = migration_value_string(row.first());
            let state = migration_value_string(row.get(1));
            let owner = migration_value_string(row.get(2));
            id.as_deref() == Some(ALIAS_MIGRATION_SENTINEL_ID)
                && owner.as_deref() == Some(ALIAS_MIGRATION_OWNER_TOKEN)
                && matches!(state.as_deref(), Some("in_progress") | Some("complete"))
        }
        None => false,
    };
    // More than one row means the table holds rows this migration did not
    // write, even when the first one looks like the sentinel.
    if !owned || ledger.next().map(|r| r.row_result()).transpose()?.is_some() {
        return Err(incompatible());
    }
    Ok(())
}

/// Initialization attempts for the alias ledger, so each staged table name is
/// unique within one process even when several stores initialize at once
/// (`#16`).
static ALIAS_LEDGER_INIT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Record the alias leg's durable state (`in_progress` / `complete`) (`#17`).
///
/// The write is idempotent: the ledger table is created if absent and the one
/// sentinel row is merged with the migration owner token, so a retried pass
/// always leaves a single owned row. An existing table is validated first
/// (`#5`), including one a concurrent creator won the race to create, so a
/// user-owned table is never merged into.
///
/// Initial creation is staged (`#16`). Engine DDL is auto-commit, so a bare
/// `CREATE` and a following crash would leave an empty, unowned table under the
/// ledger name that every retry refuses, blocking the alias leg forever.
/// Instead the table is created under an unoccupied scratch name, its ownership
/// sentinel row is committed there, and one atomic `ALTER TABLE ... RENAME TO`
/// publishes it — so an interrupted first open leaves no ledger behind and the
/// retry simply stages again.
fn set_alias_migration_state(conn: &Connection, state: &str) -> Result<()> {
    let sentinel = escape_ladybug_string(ALIAS_MIGRATION_SENTINEL_ID);
    let state_escaped = escape_ladybug_string(state);
    let owner = escape_ladybug_string(ALIAS_MIGRATION_OWNER_TOKEN);
    if !table_exists_checked(conn, ALIAS_MIGRATION_STATE_TABLE)? {
        // Re-check against one catalog snapshot: a concurrent creator that
        // published between the probe and the snapshot is validated below.
        let present = catalog_tables(conn)?;
        if !present.contains_key(ALIAS_MIGRATION_STATE_TABLE) {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let pid = std::process::id();
            let seq = ALIAS_LEDGER_INIT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut staging = format!("{ALIAS_MIGRATION_STATE_TABLE}__init408_{stamp}_{pid}_{seq}");
            let mut suffix = 0u64;
            // Never stage onto a name the catalog already owns.
            while present.contains_key(&staging) {
                suffix += 1;
                staging =
                    format!("{ALIAS_MIGRATION_STATE_TABLE}__init408_{stamp}_{pid}_{seq}_{suffix}");
            }
            conn.query(&format!(
                "CREATE NODE TABLE {staging} (id STRING, state STRING, owner STRING, PRIMARY KEY (id))"
            ))?;
            if fault_injected!(AliasLedgerInitBeforeSentinel) {
                anyhow::bail!("injected fault before alias ledger sentinel insert");
            }
            conn.query(&format!(
                "CREATE (:{staging} {{id: '{sentinel}', state: '{state_escaped}', owner: '{owner}'}})"
            ))?;
            if fault_injected!(AliasLedgerPublishRename) {
                anyhow::bail!("injected fault before alias ledger publish rename");
            }
            match conn.query(&format!(
                "ALTER TABLE {staging} RENAME TO {ALIAS_MIGRATION_STATE_TABLE}"
            )) {
                Ok(_) => return Ok(()),
                Err(error) => {
                    // A concurrent creator may have published the ledger first;
                    // then this pass validates and merges into what the winner
                    // wrote instead of failing the leg.
                    if !table_exists_checked(conn, ALIAS_MIGRATION_STATE_TABLE)? {
                        return Err(error.into());
                    }
                }
            }
        }
    }
    validate_alias_migration_state_table(conn)?;
    conn.query(&format!(
        "MERGE (s:{ALIAS_MIGRATION_STATE_TABLE} {{id: '{sentinel}'}}) ON CREATE SET s.state = '{state_escaped}', s.owner = '{owner}' ON MATCH SET s.state = '{state_escaped}', s.owner = '{owner}'"
    ))?;
    Ok(())
}

/// Read every recorded alias as `(canonical_id, stored_id)` pairs. The loader
/// and the lazy migration both use this one reader, so the cache can never be
/// built with a different query than the one the migration wrote.
pub(in crate::store::ladybug) fn read_legacy_alias_pairs(
    conn: &Connection,
) -> Result<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for row in conn.query("MATCH (a:LegacyIdAlias) RETURN a.canonical_id, a.id")? {
        let row = row.row_result()?;
        if let (Some(lbug::Value::String(canonical_id)), Some(lbug::Value::String(id))) =
            (row.first(), row.get(1))
        {
            pairs.push((canonical_id.clone(), id.clone()));
        }
    }
    Ok(pairs)
}

/// `LegacyIdAlias (id, namespace, canonical_id)` (`#408`): the canonical,
/// generation-agnostic identity (`<namespace>::<logical path>`) of a row an
/// older binary wrote as a bare id. `id` is that stored row -- keeping it is
/// what preserves the row's edges -- and `upsert` resolves a qualified request
/// through this map before its `MERGE`.
///
/// A bare row is only aliased when no scoped/canonical row already owns the
/// identity: with bare+scoped coexistence the scoped row is the current-binary
/// target, and an alias on the bare row would divert writes away from it.
pub(in crate::store::ladybug) fn migrate_legacy_id_aliases(conn: &Connection) -> Result<usize> {
    // `#17`: mark the pass as running BEFORE the table exists or any alias is
    // written. A pass that dies partway therefore leaves `in_progress`, which
    // every reader treats as "not complete" and reconciles before trusting the
    // table.
    set_alias_migration_state(conn, "in_progress")?;
    if let Err(error) = conn.query(
        "CREATE NODE TABLE LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))",
    ) {
        if !format!("{error}").to_lowercase().contains("already exists") {
            return Err(error.into());
        }
    }

    let mut existing: HashSet<String> = HashSet::new();
    for row in conn.query("MATCH (a:LegacyIdAlias) RETURN a.canonical_id")? {
        let row = row.row_result()?;
        if let Some(canonical_id) = migration_value_string(row.first()) {
            existing.insert(canonical_id);
        }
    }

    // `location` distinguishes a genuine qualified identity (`alpha::foo`
    // with location `foo`) from a legacy bare path that merely begins with
    // `"alpha::"` (location `alpha::foo`) — the two must not be conflated when
    // deciding which canonical identity a row owns (`#11`).
    let has_location = inspect_memory_columns(conn)?
        .iter()
        .any(|column| column.name == "location");
    let location_projection = if has_location {
        ", COALESCE(m.location, '')"
    } else {
        ""
    };

    type MigrationRow = (String, Option<String>, Option<String>, Option<String>);
    let mut rows: Vec<MigrationRow> = Vec::new();
    let row_query = format!(
        "MATCH (m:Memory) RETURN m.id, m.namespace, COALESCE(m.metadata, ''){location_projection}"
    );
    for row in conn.query(&row_query)? {
        let row = row.row_result()?;
        let Some(id) = migration_value_string(row.first()) else {
            continue;
        };
        let location = if has_location {
            migration_value_string(row.get(3))
        } else {
            None
        };
        rows.push((
            id,
            migration_value_string(row.get(1)),
            migration_value_string(row.get(2)),
            location,
        ));
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0));

    // Live `(namespace, exact id)` pairs. A bare row must never be aliased
    // onto a canonical identity whose exact id is already owned by another
    // live row: qualified writes would be diverted onto the bare row and the
    // real owner would go stale (`#11`).
    let exact_ids: HashSet<(String, String)> = rows
        .iter()
        .filter_map(|(id, namespace, _, _)| {
            namespace
                .as_ref()
                .filter(|namespace| *namespace != QUARANTINE_NAMESPACE)
                .map(|namespace| (namespace.clone(), id.clone()))
        })
        .collect();

    // Canonical identities already owned by a scoped/canonical row: a
    // generation-scoped (`ns::7::path`) or namespace-qualified (`ns::path`)
    // id is a current-binary identity, and a bare row must not be recorded as
    // its alias. Doing so would make a later qualified re-ingest resolve onto
    // the bare row and leave the scoped row stale (bare+scoped coexistence).
    let mut scoped_identities: HashSet<String> = HashSet::new();
    for (id, namespace, _, location) in &rows {
        let Some(namespace) = namespace else {
            continue;
        };
        if namespace == QUARANTINE_NAMESPACE {
            continue;
        }
        // A protected qualified row still owns its canonical identity for
        // suppression purposes: the bare row must not be aliased onto it, even
        // though the protected row itself is never an alias target.
        if !row_is_qualified_identity(id, namespace, location.as_deref()) {
            // A legacy bare id derives its canonical identity below; it does
            // not itself own a scoped identity.
            continue;
        }
        scoped_identities.insert(crate::parser::ingest::qualified_id(
            namespace,
            row_logical_path(id, namespace, location.as_deref()),
        ));
    }

    let mut recorded = 0usize;
    // Alias candidates this pass reached. The injected mid-recording failure
    // keys on it so a retried pass over a partially populated table still
    // fails after the alias that already landed (`#17`).
    let mut seen = 0usize;
    for (id, namespace, metadata, location) in rows {
        let Some(namespace) = namespace else {
            continue;
        };
        if namespace == QUARANTINE_NAMESPACE {
            continue;
        }
        // Identity is structural, not provenance-based: every bare legacy id
        // owns its qualified identity regardless of which older binary wrote
        // it (user_id varies across versions). Protected rows are aliased so
        // qualified reads find them instead of creating a duplicate; the
        // writer-turn resolver refuses to modify a protected alias target.
        // A row a foreign surface owns (a vault import note carries
        // `metadata.vault_source`) owns its exact id outright: no alias is
        // recorded for it, so a qualified ingest of the same path writes its
        // own row instead of being redirected onto — and overwriting —
        // content another surface owns.
        if row_is_foreign_surface(metadata.as_deref()) {
            continue;
        }
        // A genuine qualified identity (including a generation-scoped id) is
        // already a current-binary identity. A legacy bare path may itself
        // start with `ns::`; `row_is_qualified_identity` keeps that case in
        // the alias flow while excluding the real qualified rows.
        if row_is_qualified_identity(&id, &namespace, location.as_deref()) {
            continue;
        }
        let canonical_id = crate::parser::ingest::qualified_id(
            &namespace,
            row_logical_path(&id, &namespace, location.as_deref()),
        );
        if canonical_id == id {
            continue;
        }
        seen += 1;
        // A scoped/canonical row now owns this identity, or a live row already
        // holds the exact canonical id. Retire any earlier alias so the
        // in-memory map cannot keep redirecting qualified writes onto the
        // superseded bare row after the next reload. A failed delete is fatal:
        // an alias left active would keep diverting writes.
        if scoped_identities.contains(&canonical_id)
            || exact_ids.contains(&(namespace.clone(), canonical_id.clone()))
        {
            let delete = format!(
                "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) DELETE a",
                escape_ladybug_string(&canonical_id)
            );
            conn.query(&delete)?;
            existing.remove(&canonical_id);
            continue;
        }
        if existing.contains(&canonical_id) {
            continue;
        }
        // `#17`: a failure after the first alias has landed leaves a real but
        // partially populated table. `seen` counts every alias candidate this
        // pass reaches, so a retried pass over an incomplete table hits the
        // same injection after the alias that already landed instead of
        // quietly completing.
        if (recorded >= 1 || seen > 1) && fault_injected!(AliasRecordingAfterFirstInsert) {
            anyhow::bail!("alias recording failed after first insert (injected fault)");
        }
        conn.query(&format!(
            "MERGE (a:LegacyIdAlias {{canonical_id: '{}'}}) ON CREATE SET a.id = '{}', a.namespace = '{}'",
            escape_ladybug_string(&canonical_id),
            escape_ladybug_string(&id),
            escape_ladybug_string(&namespace)
        ))?;
        existing.insert(canonical_id);
        recorded += 1;
    }
    set_alias_migration_state(conn, "complete")?;
    Ok(recorded)
}

/// The freshness of a staging marker, checked inside the writer turn so a
/// concurrent `begin_generation` cannot change the answer after resolution.
pub(in crate::store::ladybug) enum StagingMarkerState {
    Fresh,
    Expired,
    Absent,
}

pub(in crate::store::ladybug) fn staging_marker_state(
    conn: &Connection,
    namespace: &str,
    generation: u64,
) -> Result<StagingMarkerState> {
    let query = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.generation = {} RETURN s.created_at",
        escape_ladybug_string(namespace),
        generation
    );
    match conn.query(&query) {
        Ok(mut rows) => {
            let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
                return Ok(StagingMarkerState::Absent);
            };
            let created_at = format!("{}", row[0]).parse::<i64>().unwrap_or(0);
            let now = chrono::Utc::now().timestamp();
            Ok(if now.saturating_sub(created_at) <= STAGING_TTL_SECS {
                StagingMarkerState::Fresh
            } else {
                StagingMarkerState::Expired
            })
        }
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                Ok(StagingMarkerState::Absent)
            } else {
                Err(error.into())
            }
        }
    }
}

/// A generation is closed when it can no longer be published: it was aborted
/// or superseded. Its scoped ids must never fall through a legacy alias onto
/// the live bare row, or a write the generation discarded would be
/// resurrected.
///
/// The decision inspects **every** `IngestGeneration` row that belongs to the
/// namespace, not just the namespace counter row: a store opened before
/// `begin_generation` wrote `g.id = '{namespace}'` can present a
/// source-keyed pointer (`{namespace}::{source}`) whose counter proves the
/// generation was allocated. The maximum counter is the real high-water mark;
/// a generation above it was never begun and stays ordinary alias-eligible,
/// while an allocated generation that no pointer still names is closed (#12).
///
/// The table itself is probed first: a store that never began a generation has
/// no `IngestGeneration` table at all, and "no generation was ever begun" is an
/// open answer, not an engine error.
pub(in crate::store::ladybug) fn generation_is_closed(
    conn: &Connection,
    namespace: &str,
    generation: u64,
) -> Result<bool> {
    if generation == 0 || !table_exists_checked(conn, "IngestGeneration")? {
        return Ok(false);
    }
    // Counters live under the bare namespace while each source's active
    // pointer lives under `generation_key(namespace, source_key)`. A scoped id
    // does not name its source, so consult every pointer in the namespace:
    // the counter is the maximum any source has issued, and the generation is
    // open only while some source still names it as active. A store that
    // never began a generation has no rows and keeps alias resolution.
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' RETURN g.counter, g.active_generation",
        escape_ladybug_string(namespace)
    );
    let mut counter = 0u64;
    let mut active = false;
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let issued = format!("{}", row[0]).parse::<u64>().unwrap_or(0);
        counter = counter.max(issued);
        if format!("{}", row[1]).parse::<u64>().ok() == Some(generation) {
            active = true;
        }
    }
    if generation > counter {
        return Ok(false);
    }
    Ok(!active)
}

/// Re-read the alias inside the writer turn. A publication may have repointed
/// it since the earlier async lookup; using a stale mapping writes to an
/// archived row and leaves a duplicate identity visible.
///
/// This is the shared second-lookup contract, so it never records the `#11`
/// prefixed-bare bridge: [`VectorStore::delete`] resolves a row through it and
/// would otherwise persist a `LegacyIdAlias` for the row it is about to
/// remove, leaving a dangling alias. Only
/// [`legacy_alias_in_conn_for_upsert`] owns that write.
pub(in crate::store::ladybug) fn legacy_alias_in_conn(
    conn: &Connection,
    namespace: &str,
    requested_id: &str,
) -> Result<Option<String>> {
    legacy_alias_in_conn_inner(conn, namespace, requested_id, false)
}

/// The `upsert` form of [`legacy_alias_in_conn`]: it also records the durable
/// `LegacyIdAlias` bridge when the prefixed-bare fallback resolves the row
/// (`#11`).
///
/// Only an upsert may create the bridge. That write rewrites the row's
/// `location`, so without the recorded alias a later read could no longer
/// re-derive that the row is a prefixed bare identity. A delete must not,
/// because the alias would outlive the row it names.
pub(in crate::store::ladybug) fn legacy_alias_in_conn_for_upsert(
    conn: &Connection,
    namespace: &str,
    requested_id: &str,
) -> Result<Option<String>> {
    legacy_alias_in_conn_inner(conn, namespace, requested_id, true)
}

fn legacy_alias_in_conn_inner(
    conn: &Connection,
    namespace: &str,
    requested_id: &str,
    record_bridge: bool,
) -> Result<Option<String>> {
    if let Some((scoped_namespace, generation, _)) =
        crate::parser::generation::split_scoped_id(requested_id)
    {
        if scoped_namespace == namespace && generation_is_closed(conn, namespace, generation)? {
            return Ok(None);
        }
    }
    let canonical_id = crate::parser::ingest::qualified_id(
        namespace,
        logical_path_in_namespace(requested_id, namespace),
    );
    let query = format!(
        "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) RETURN a.id",
        escape_ladybug_string(&canonical_id)
    );
    let alias_rows = match conn.query(&query) {
        Ok(rows) => Some(rows),
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                // No alias table yet (a pre-init write through an unverified
                // view). The prefixed fallback below still resolves the row;
                // recording the bridge is skipped, not fatal.
                None
            } else {
                return Err(error.into());
            }
        }
    };
    if let Some(rows) = alias_rows {
        for row in rows {
            let row = row.row_result()?;
            let Some(lbug::Value::String(stored)) = row.first() else {
                continue;
            };
            let protected = conn
                .query(&format!(
                    "MATCH (m:Memory {{id: '{}'}}) RETURN COALESCE(m.metadata, '')",
                    escape_ladybug_string(stored)
                ))?
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| migration_value_string(row.first()))
                .map(|metadata| row_is_protected(Some(&metadata)))
                .unwrap_or(false);
            if protected && stored != requested_id {
                anyhow::bail!(
                    "legacy row '{}' is protected; refusing to modify it through alias '{}'",
                    stored,
                    canonical_id
                );
            }
            // Naming the protected row by its exact stored id is direct
            // stewardship (taxonomy and other owners do this), not alias
            // redirection; preserve that existing contract.
            return Ok(Some(stored.clone()));
        }
    }

    // `#11`: a legacy bare row whose id itself begins with `"ns::"` is not
    // distinguishable from a qualified identity by its id, so the alias table
    // (correctly) leaves it alone. A qualified request for
    // `"ns::ns::path"` must still land on that row instead of creating a
    // duplicate, so fall back to an exact-id lookup of the prefixed path.
    if let Some(stored) = exact_prefixed_bare_row(conn, namespace, requested_id)? {
        let protected = conn
            .query(&format!(
                "MATCH (m:Memory {{id: '{}'}}) RETURN COALESCE(m.metadata, '')",
                escape_ladybug_string(&stored)
            ))?
            .next()
            .map(|row| row.row_result())
            .transpose()?
            .and_then(|row| migration_value_string(row.first()))
            .map(|metadata| row_is_protected(Some(&metadata)))
            .unwrap_or(false);
        if protected && stored != requested_id {
            anyhow::bail!(
                "legacy row '{}' is protected; refusing to modify it through qualified id '{}'",
                stored,
                requested_id
            );
        }
        if record_bridge {
            // Persist the bridge inside the same write turn. The row's
            // `location` is rewritten by this very write, so without the
            // recorded alias a later read could no longer re-derive that it is
            // a prefixed bare identity; the alias table is the durable answer.
            record_prefixed_bare_alias(conn, namespace, requested_id, &stored)?;
        }
        return Ok(Some(stored));
    }
    Ok(None)
}

/// Record the durable bridge for a legacy bare row whose id begins with
/// `"{namespace}::"` (`#11`).
///
/// `upsert`/`get` resolve `"ns::ns::path"` to the stored row `"ns::path"`
/// through [`exact_prefixed_bare_row`]; that decision depends on the row's
/// `location`, which a re-ingest legitimately rewrites. Persisting the alias
/// makes every later read independent of the rewritten location. A store
/// without the alias table (an unverified pre-init write) simply skips it.
fn record_prefixed_bare_alias(
    conn: &Connection,
    namespace: &str,
    requested_id: &str,
    stored_id: &str,
) -> Result<()> {
    let canonical_id = crate::parser::ingest::qualified_id(
        namespace,
        logical_path_in_namespace(requested_id, namespace),
    );
    let query = format!(
        "MERGE (a:LegacyIdAlias {{canonical_id: '{}'}}) \
         ON CREATE SET a.id = '{}', a.namespace = '{}' \
         ON MATCH SET a.id = '{}', a.namespace = '{}'",
        escape_ladybug_string(&canonical_id),
        escape_ladybug_string(stored_id),
        escape_ladybug_string(namespace),
        escape_ladybug_string(stored_id),
        escape_ladybug_string(namespace)
    );
    match conn.query(&query) {
        Ok(_) => Ok(()),
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                Ok(())
            } else {
                Err(error.into())
            }
        }
    }
}

/// Resolve a qualified request to a legacy bare row whose own id begins with
/// `"{namespace}::"` (`#11`).
///
/// For request `"alpha::alpha::bar"` inside `"alpha"` the logical path is
/// `"alpha::bar"`; if a live row in `"alpha"` holds exactly that id and its
/// `location` is empty or names the same path (a bare path, or a symbol under
/// it), that row is the identity being re-ingested. A row a foreign surface
/// owns is never a target. A bare row that coexists with a live canonical
/// (`ns::ns::path`) or generation-scoped (`ns::7::ns::path`) owner of the same
/// canonical identity is never a target either: the owner keeps its claim, the
/// same suppression `migrate_legacy_id_aliases` applies. Callers apply the
/// protection refusal at the writer turn (reads must still find protected
/// rows).
pub(in crate::store::ladybug) fn exact_prefixed_bare_row(
    conn: &Connection,
    namespace: &str,
    requested_id: &str,
) -> Result<Option<String>> {
    // Defense in depth: the quarantine namespace is recovery-only, never tenant
    // scope, so its rows are never a bare fallback target.
    if namespace == QUARANTINE_NAMESPACE {
        return Ok(None);
    }
    let logical_path = logical_path_in_namespace(requested_id, namespace);
    let prefix = format!("{namespace}{}", crate::parser::ingest::NAMESPACE_SEPARATOR);
    if !logical_path.starts_with(&prefix) {
        return Ok(None);
    }
    // A store that never created `Memory` has no prefixed bare row to find;
    // probing its columns would turn a read miss into an engine error.
    if !table_exists_checked(conn, "Memory")? {
        return Ok(None);
    }
    let canonical_id = crate::parser::ingest::qualified_id(namespace, logical_path);
    let has_location = inspect_memory_columns(conn)?
        .iter()
        .any(|column| column.name == "location");
    // A live row that already owns the canonical identity keeps it.
    // `migrate_legacy_id_aliases` refuses to alias the bare row onto an
    // identity a canonical or generation-scoped row already owns, so this
    // fallback must refuse it too. Otherwise a qualified upsert would overwrite
    // the bare row and leave the real owner stale, and a qualified delete would
    // remove the wrong row (`#11`). A bare symbol row
    // (`id = "alpha::foo#fn"`, `location = "alpha::foo"`) is not a qualified
    // identity (`row_is_bare_with_namespace_prefix` says so), so it never
    // suppresses the bare path it belongs to.
    let owner_query = if has_location {
        format!(
            "MATCH (m:Memory) WHERE m.namespace = '{ns}' AND m.id STARTS WITH '{prefix}' \
             RETURN m.id, COALESCE(m.location, '')",
            ns = escape_ladybug_string(namespace),
            prefix = escape_ladybug_string(&prefix),
        )
    } else {
        format!(
            "MATCH (m:Memory) WHERE m.namespace = '{ns}' AND m.id STARTS WITH '{prefix}' \
             RETURN m.id",
            ns = escape_ladybug_string(namespace),
            prefix = escape_ladybug_string(&prefix),
        )
    };
    for row in conn.query(&owner_query)? {
        let row = row.row_result()?;
        let Some(id) = migration_value_string(row.first()) else {
            continue;
        };
        // The exact canonical or requested id is already held by a live row:
        // that row is the write/read target, never the bare fallback.
        if id.as_str() == canonical_id.as_str() || id.as_str() == requested_id {
            return Ok(None);
        }
        // The bare row itself: it is the fallback target, not an owner.
        if id.as_str() == logical_path {
            continue;
        }
        let location = if has_location {
            migration_value_string(row.get(1))
        } else {
            None
        };
        // A generation-scoped (`ns::7::path`) or namespace-qualified row owns
        // `canonical_id` exactly like the owner set
        // `migrate_legacy_id_aliases` builds.
        if crate::parser::ingest::qualified_id(
            namespace,
            row_logical_path(&id, namespace, location.as_deref()),
        ) == canonical_id
            && row_is_qualified_identity(&id, namespace, location.as_deref())
        {
            return Ok(None);
        }
    }
    let query = if has_location {
        format!(
            "MATCH (m:Memory) WHERE m.namespace = '{ns}' AND m.id = '{id}' \
             RETURN COALESCE(m.metadata, ''), COALESCE(m.location, '')",
            ns = escape_ladybug_string(namespace),
            id = escape_ladybug_string(logical_path),
        )
    } else {
        format!(
            "MATCH (m:Memory) WHERE m.namespace = '{ns}' AND m.id = '{id}' \
             RETURN COALESCE(m.metadata, '')",
            ns = escape_ladybug_string(namespace),
            id = escape_ladybug_string(logical_path),
        )
    };
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let metadata = migration_value_string(row.first());
        if row_is_foreign_surface(metadata.as_deref()) {
            continue;
        }
        let location = if has_location {
            migration_value_string(row.get(1))
        } else {
            None
        };
        let location = location.as_deref().unwrap_or("");
        // Empty (a location-less bare row) or the same path (a bare file row)
        // proves this row is the identity, not a different file that merely
        // shares a prefix. A symbol row carries the *prefix* as its location
        // (`id = "alpha::foo#fn_bar"`, `location = "alpha::foo"`), which is the
        // same direction `row_is_bare_with_namespace_prefix` asserts; testing
        // the reverse would instead match a file row that merely names a
        // symbol, and would never see a symbol under a prefixed bare path.
        let location_matches = location.is_empty()
            || location == logical_path
            || logical_path.starts_with(&format!("{location}#"));
        if location_matches {
            return Ok(Some(logical_path.to_string()));
        }
    }
    Ok(None)
}

/// Forget the alias for `requested_id`'s canonical identity. A write that
/// finds the alias names no live row retires it here, so the next qualified
/// write cannot be redirected onto — and recreate — a deleted legacy row.
pub(in crate::store::ladybug) fn retire_legacy_alias(
    conn: &Connection,
    namespace: &str,
    requested_id: &str,
) -> Result<()> {
    let canonical_id = crate::parser::ingest::qualified_id(
        namespace,
        logical_path_in_namespace(requested_id, namespace),
    );
    conn.query(&format!(
        "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) DELETE a",
        escape_ladybug_string(&canonical_id)
    ))?;
    Ok(())
}
