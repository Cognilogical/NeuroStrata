use crate::store::ladybug::catalog_tables;
use crate::store::ladybug::escape_ladybug_string;
use crate::store::ladybug::migration_value_string;
use crate::store::ladybug::namespace_recovery_chunk_index;
use crate::store::ladybug::table_exists_checked;
use crate::store::ladybug::NamespaceRecoveryHeader;
use crate::store::ladybug::RowResult;
use crate::store::ladybug::NAMESPACE_RECOVERY_CHUNK_PREFIX;
use anyhow::Result;
use lbug::Connection;
use std::collections::BTreeSet;

/// Durable eligibility ledger for NULL-namespace recovery (PR #485 review,
/// PRRT_kwDOSGVZFM69QU8y).
///
/// The pristine-legacy exceptions are decided from evidence the pass itself
/// destroys: recovering the first row gives the store a non-NULL namespace, so
/// a retried pass would read "not pristine" and quarantine the remaining
/// metadata-only rows an uninterrupted pass recovers. Two unrelated bare rows
/// that both name `alpha` therefore recover uninterrupted but not after an
/// interruption. This ledger is published before the first mutation and holds
/// the exact evidence the interrupted pass started from, so its retry can
/// finish the job instead of destroying rows.
///
/// It is modeled on [`ALIAS_MIGRATION_STATE_TABLE`]: a staged first creation
/// (scratch table, committed sentinel, one atomic rename), an exact-schema and
/// ownership-token check so a colliding user table is never read or written,
/// and a `state` column (`in_progress` / `complete`).
///
/// The eligibility ids are *not* stored in one cell. A large pristine store
/// would otherwise splice the whole pending set into a single string literal,
/// and the `CREATE`/`MERGE` that carries it could exceed the engine's
/// per-statement or per-value bound exactly when recovery is needed most. Ids
/// therefore live in ordered chunk rows under the same ledger, each payload
/// bounded by [`NAMESPACE_RECOVERY_CHUNK_MAX_BYTES`], and the sentinel row only
/// carries the three verdicts (PR #485 review, `PRRT_kwDOSGVZFM69QU8y`).
pub(in crate::store::ladybug) const NAMESPACE_RECOVERY_STATE_TABLE: &str =
    "LegacyNamespaceRecoveryState";

/// The single ledger row that records the namespace leg's durable eligibility.
pub(in crate::store::ladybug) const NAMESPACE_RECOVERY_SENTINEL_ID: &str =
    "__legacy_namespace_recovery__";

/// The durable owner token that proves this store wrote the ledger (`#5`).
pub(in crate::store::ladybug) const NAMESPACE_RECOVERY_OWNER_TOKEN: &str =
    "__neurostrata_migration_408_namespace_ledger__";

/// The largest escaped payload literal any one chunk row may carry. A chunk is
/// filled until the *escaped* array would exceed this, so the statement that
/// writes it stays bounded no matter how many rows are pending. A single id
/// whose own escaped literal is larger gets a chunk to itself, so the real bound
/// is `max(this, largest single id)`.
pub(in crate::store::ladybug) const NAMESPACE_RECOVERY_CHUNK_MAX_BYTES: usize = 4096;

/// The evidence a NULL-namespace recovery pass decides its exceptions from,
/// captured before the first mutation and stored in
/// [`NAMESPACE_RECOVERY_STATE_TABLE`] so an interrupted pass can restore it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::store::ladybug) struct NamespaceRecoveryEvidence {
    /// Whether the store already had a `namespace` column when recovery began.
    /// The pass adds the column, so a retry always reads `true` regardless.
    pub(in crate::store::ladybug) has_namespace_column: bool,
    /// The `#9` verdict: no non-NULL namespace, no `IngestGeneration` row and no
    /// `LegacyIdAlias` row existed when recovery began.
    pub(in crate::store::ladybug) pristine_legacy_store: bool,
    /// Whether a pending row's own id named a generation-scoped owner. Durable
    /// evidence of a modern write surface, whether pass 1 recovers or
    /// quarantines it, so it disqualifies the uncorroborated-metadata path.
    pub(in crate::store::ladybug) saw_scoped_row: bool,
    /// The rows pending when the evidence was captured. A resumed pass applies
    /// the restored evidence to these ids only, so a row inserted after the
    /// interruption cannot inherit the exception.
    pub(in crate::store::ladybug) eligible_ids: BTreeSet<String>,
}

impl NamespaceRecoveryEvidence {
    /// The sentinel payload: strict JSON with the three verdicts and no ids, so
    /// the one row every reader loads is always the same small literal. The ids
    /// travel in ordered chunk rows (see [`namespace_recovery_chunk_payloads`]).
    pub(in crate::store::ladybug) fn to_payload(&self) -> String {
        serde_json::json!({
            "has_namespace_column": self.has_namespace_column,
            "pristine_legacy_store": self.pristine_legacy_store,
            "saw_scoped_row": self.saw_scoped_row,
        })
        .to_string()
    }
}

/// The id of chunk row `index`. Fixed width keeps the sequence order-stable in
/// the catalog, though the reader always sorts by the parsed index.
fn namespace_recovery_chunk_id(index: usize) -> String {
    format!("{NAMESPACE_RECOVERY_CHUNK_PREFIX}{index:012}")
}

/// Serialize `ids` into ordered chunk payloads, each a strict JSON array whose
/// escaped Cypher literal stays within [`NAMESPACE_RECOVERY_CHUNK_MAX_BYTES`].
///
/// The size is measured on the escaped form because that is what the statement
/// actually carries; measuring the raw JSON would undercount backslashes and
/// quotes. A single id larger than the cap becomes its own chunk, so the bound
/// degrades to the largest single id instead of to the whole pending set.
pub(in crate::store::ladybug) fn namespace_recovery_chunk_payloads(
    ids: &BTreeSet<String>,
) -> Vec<String> {
    let mut payloads: Vec<String> = Vec::new();
    // The array text so far, without its closing bracket.
    let mut current = String::from("[");
    // Elements already in `current`.
    let mut elements = 0usize;
    for id in ids {
        let encoded = serde_json::to_string(id).expect("a memory id is serializable");
        let mut candidate = current.clone();
        if elements > 0 {
            candidate.push(',');
        }
        candidate.push_str(&encoded);
        candidate.push(']');
        let fits = escape_ladybug_string(&candidate).len() <= NAMESPACE_RECOVERY_CHUNK_MAX_BYTES;
        if !fits && elements > 0 {
            payloads.push(format!("{current}]"));
            current = format!("[{encoded}");
            elements = 1;
        } else {
            // `candidate` closed the array; keep the open form for the next id.
            candidate.pop();
            current = candidate;
            elements += 1;
        }
    }
    if elements > 0 {
        payloads.push(format!("{current}]"));
    }
    payloads
}

/// The evidence an interrupted NULL-namespace pass left behind, if any.
///
/// Only an `in_progress` ledger is consulted: a `complete` pass settled every
/// row that was pending when its evidence was captured, so its eligibility is
/// spent and the next pass recomputes from the store (which is no longer
/// pristine, exactly as before this ledger existed). A missing ledger means no
/// row was mutated either — the ledger is published before the first mutation —
/// so recomputation is sound there too.
pub(in crate::store::ladybug) fn namespace_recovery_evidence(
    conn: &Connection,
) -> Result<Option<NamespaceRecoveryEvidence>> {
    if !table_exists_checked(conn, NAMESPACE_RECOVERY_STATE_TABLE)? {
        return Ok(None);
    }
    validate_namespace_recovery_state_table(conn)?;
    let query = format!(
        "MATCH (s:{NAMESPACE_RECOVERY_STATE_TABLE} {{id: '{}'}}) RETURN s.state, s.payload LIMIT 1",
        escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
    );
    let Some(row) = conn
        .query(&query)?
        .next()
        .map(|r| r.row_result())
        .transpose()?
    else {
        return Ok(None);
    };
    if migration_value_string(row.first()).as_deref() != Some("in_progress") {
        return Ok(None);
    }
    let payload = migration_value_string(row.get(1)).ok_or_else(|| {
        anyhow::anyhow!(
            "table '{NAMESPACE_RECOVERY_STATE_TABLE}' records an in-progress namespace recovery without a payload; refusing to retry it without its original eligibility"
        )
    })?;
    let header = NamespaceRecoveryHeader::from_payload(&payload).ok_or_else(|| {
        anyhow::anyhow!(
            "table '{NAMESPACE_RECOVERY_STATE_TABLE}' records an unreadable namespace recovery payload; refusing to retry the pass on partial evidence"
        )
    })?;
    Ok(Some(NamespaceRecoveryEvidence {
        has_namespace_column: header.has_namespace_column,
        pristine_legacy_store: header.pristine_legacy_store,
        saw_scoped_row: header.saw_scoped_row,
        eligible_ids: read_namespace_recovery_chunk_ids(conn)?,
    }))
}

/// Reassemble the eligible-id set from the ledger's ordered chunk rows.
///
/// Each row is one bounded JSON array, so no single statement was ever asked to
/// carry the whole pending set. A gap, a duplicate index, or an unreadable
/// payload refuses the leg: retrying on a partial id set would silently narrow
/// which rows keep their pristine-legacy exception, and the rows it omitted
/// would be quarantined.
fn read_namespace_recovery_chunk_ids(conn: &Connection) -> Result<BTreeSet<String>> {
    let query = format!(
        "MATCH (s:{NAMESPACE_RECOVERY_STATE_TABLE}) WHERE s.id <> '{}' RETURN s.id, s.payload",
        escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
    );
    let mut chunks: Vec<(usize, String)> = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let id = migration_value_string(row.first())
            .ok_or_else(|| unreadable_namespace_recovery_chunks("a chunk row has no id"))?;
        let index = namespace_recovery_chunk_index(&id).ok_or_else(|| {
            unreadable_namespace_recovery_chunks(&format!("row '{id}' is not a chunk row"))
        })?;
        let payload = migration_value_string(row.get(1)).ok_or_else(|| {
            unreadable_namespace_recovery_chunks(&format!("chunk row '{id}' has no payload"))
        })?;
        chunks.push((index, payload));
    }
    chunks.sort_by_key(|(index, _)| *index);
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for (position, (index, payload)) in chunks.iter().enumerate() {
        if *index != position {
            return Err(unreadable_namespace_recovery_chunks(&format!(
                "chunk sequence is not contiguous at position {position}"
            )));
        }
        let chunk: Vec<String> = serde_json::from_str(payload).map_err(|_| {
            unreadable_namespace_recovery_chunks(&format!("chunk {index} is not a JSON id array"))
        })?;
        ids.extend(chunk);
    }
    Ok(ids)
}

fn unreadable_namespace_recovery_chunks(detail: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "table '{NAMESPACE_RECOVERY_STATE_TABLE}' records an unreadable namespace recovery id ledger ({detail}); refusing to retry the pass on partial evidence"
    )
}

/// Validate that an existing `LegacyNamespaceRecoveryState` table is exactly
/// the node table this store owns before reading or writing it (`#5` pattern).
///
/// A user table under this name must never be read as the ledger (a bogus
/// `in_progress` row would hijack the pass's eligibility) or merged into. Every
/// catalog fact is checked — table kind, exact columns, names, types and `id`
/// primary key — and then the rows: exactly one sentinel at the reserved id
/// carrying this migration's owner token and a legal state, and nothing else
/// except the chunk rows that token also covers. A foreign extra row, a forged
/// owner, or a second sentinel refuses the leg without touching the table.
fn validate_namespace_recovery_state_table(conn: &Connection) -> Result<()> {
    let incompatible = || {
        anyhow::anyhow!(
            "table '{NAMESPACE_RECOVERY_STATE_TABLE}' exists but is not owned by store migration (incompatible schema or foreign rows); refusing to overwrite it"
        )
    };
    let tables = catalog_tables(conn)?;
    // `true` means a relationship table; the ledger must be a node table.
    if tables.get(NAMESPACE_RECOVERY_STATE_TABLE) != Some(&false) {
        return Err(incompatible());
    }
    let mut columns: Vec<(String, String, bool)> = Vec::new();
    for row in conn.query(&format!(
        "CALL table_info('{NAMESPACE_RECOVERY_STATE_TABLE}') RETURN *"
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
    let expected = [
        ("id", true),
        ("state", false),
        ("owner", false),
        ("payload", false),
    ];
    let matches_expected = columns.len() == expected.len()
        && expected.iter().all(|(expected_name, expected_pk)| {
            columns.iter().any(|(name, ty, is_pk)| {
                name.as_str() == *expected_name && ty.as_str() == "STRING" && *is_pk == *expected_pk
            })
        });
    if !matches_expected {
        return Err(incompatible());
    }
    let sentinel_query = format!(
        "MATCH (s:{NAMESPACE_RECOVERY_STATE_TABLE} {{id: '{}'}}) RETURN s.state, s.owner",
        escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
    );
    let mut sentinel = conn.query(&sentinel_query)?;
    let owned = match sentinel.next() {
        Some(row) => {
            let row = row.row_result()?;
            let state = migration_value_string(row.first());
            let owner = migration_value_string(row.get(1));
            owner.as_deref() == Some(NAMESPACE_RECOVERY_OWNER_TOKEN)
                && namespace_recovery_state_is_legal(state.as_deref())
        }
        None => false,
    };
    if !owned {
        return Err(incompatible());
    }
    // Chunk rows are the only other rows this migration writes. Anything else
    // is a row this store did not write, even when the sentinel looks right.
    let rows_query = format!(
        "MATCH (s:{NAMESPACE_RECOVERY_STATE_TABLE}) WHERE s.id <> '{}' RETURN s.id, s.state, s.owner",
        escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
    );
    for row in conn.query(&rows_query)? {
        let row = row.row_result()?;
        let id = migration_value_string(row.first());
        let state = migration_value_string(row.get(1));
        let owner = migration_value_string(row.get(2));
        let chunk_row = id
            .as_deref()
            .is_some_and(|id| namespace_recovery_chunk_index(id).is_some());
        if !chunk_row
            || owner.as_deref() != Some(NAMESPACE_RECOVERY_OWNER_TOKEN)
            || !namespace_recovery_state_is_legal(state.as_deref())
        {
            return Err(incompatible());
        }
    }
    Ok(())
}

/// The only two states this leg writes. Anything else on a ledger row means the
/// table is not the ledger this migration maintains.
fn namespace_recovery_state_is_legal(state: Option<&str>) -> bool {
    matches!(state, Some("in_progress") | Some("complete"))
}

/// Initialization attempts for the namespace ledger, so each staged table name
/// is unique within one process (`#16` pattern).
static NAMESPACE_LEDGER_INIT_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Insert one chunk row per bounded payload into `table`, in chunk order.
///
/// Each `CREATE` is its own auto-committed statement carrying one bounded
/// array, which is the point: the statement that persists eligibility never
/// grows with the size of the pending set. Order is recorded in the id so a
/// reader can require a contiguous sequence.
fn insert_namespace_recovery_chunks(
    conn: &Connection,
    table: &str,
    state: &str,
    payloads: &[String],
) -> Result<()> {
    let state_escaped = escape_ladybug_string(state);
    let owner = escape_ladybug_string(NAMESPACE_RECOVERY_OWNER_TOKEN);
    for (index, payload) in payloads.iter().enumerate() {
        let id = escape_ladybug_string(&namespace_recovery_chunk_id(index));
        let payload = escape_ladybug_string(payload);
        conn.query(&format!(
            "CREATE (:{table} {{id: '{id}', state: '{state_escaped}', owner: '{owner}', payload: '{payload}'}})"
        ))?;
    }
    Ok(())
}

/// Drop every chunk row, leaving only the sentinel. Only rows this migration
/// wrote can reach here: [`validate_namespace_recovery_state_table`] refuses a
/// table with anything else in it.
fn clear_namespace_recovery_chunks(conn: &Connection) -> Result<()> {
    conn.query(&format!(
        "MATCH (s:{NAMESPACE_RECOVERY_STATE_TABLE}) WHERE s.id <> '{}' DELETE s",
        escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
    ))?;
    Ok(())
}

/// Record the namespace leg's durable state (`in_progress` / `complete`) and
/// the eligibility evidence it captured.
///
/// The write is idempotent: the table is created if absent and the sentinel row
/// is merged with the migration owner token. An existing table is validated
/// first, including one a concurrent creator won the race to create, so a
/// user-owned table is never merged into. Initial creation is staged exactly
/// like [`set_alias_migration_state`]: engine DDL is auto-commit, so a bare
/// `CREATE` plus a crash would leave an empty unowned table that every retry
/// refuses. The scratch table gets its sentinel and chunk rows before one
/// atomic rename publishes it.
///
/// The sentinel is the commit point for an existing table. `in_progress` writes
/// its chunk rows first and merges the sentinel last, so a crash can only leave
/// a `complete` sentinel beside fresh chunks (ignored, and replaced by the next
/// attempt). `complete` merges the sentinel first and drops the chunks after,
/// so its sentinel never carries an id payload and a crash can never leave
/// `in_progress` beside a ledger whose ids were already discarded.
pub(in crate::store::ladybug) fn set_namespace_recovery_state(
    conn: &Connection,
    state: &str,
    evidence: &NamespaceRecoveryEvidence,
) -> Result<()> {
    let sentinel = escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID);
    let state_escaped = escape_ladybug_string(state);
    let owner = escape_ladybug_string(NAMESPACE_RECOVERY_OWNER_TOKEN);
    let payload = escape_ladybug_string(&evidence.to_payload());
    // Only an unfinished leg needs its ids back; a complete ledger is never
    // read for eligibility again, so its sentinel carries no id payload.
    let chunk_payloads = if state == "in_progress" {
        namespace_recovery_chunk_payloads(&evidence.eligible_ids)
    } else {
        Vec::new()
    };
    if !table_exists_checked(conn, NAMESPACE_RECOVERY_STATE_TABLE)? {
        // Re-check against one catalog snapshot: a concurrent creator that
        // published between the probe and the snapshot is validated below.
        let present = catalog_tables(conn)?;
        if !present.contains_key(NAMESPACE_RECOVERY_STATE_TABLE) {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let pid = std::process::id();
            let seq = NAMESPACE_LEDGER_INIT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut staging =
                format!("{NAMESPACE_RECOVERY_STATE_TABLE}__init408_{stamp}_{pid}_{seq}");
            let mut suffix = 0u64;
            // Never stage onto a name the catalog already owns.
            while present.contains_key(&staging) {
                suffix += 1;
                staging = format!(
                    "{NAMESPACE_RECOVERY_STATE_TABLE}__init408_{stamp}_{pid}_{seq}_{suffix}"
                );
            }
            conn.query(&format!(
                "CREATE NODE TABLE {staging} (id STRING, state STRING, owner STRING, payload STRING, PRIMARY KEY (id))"
            ))?;
            insert_namespace_recovery_chunks(conn, &staging, state, &chunk_payloads)?;
            conn.query(&format!(
                "CREATE (:{staging} {{id: '{sentinel}', state: '{state_escaped}', owner: '{owner}', payload: '{payload}'}})"
            ))?;
            match conn.query(&format!(
                "ALTER TABLE {staging} RENAME TO {NAMESPACE_RECOVERY_STATE_TABLE}"
            )) {
                Ok(_) => return Ok(()),
                Err(error) => {
                    // A concurrent creator may have published the ledger first;
                    // then this pass validates and merges into what the winner
                    // wrote instead of failing the leg.
                    if !table_exists_checked(conn, NAMESPACE_RECOVERY_STATE_TABLE)? {
                        return Err(error.into());
                    }
                }
            }
        }
    }
    validate_namespace_recovery_state_table(conn)?;
    let merge = format!(
        "MERGE (s:{NAMESPACE_RECOVERY_STATE_TABLE} {{id: '{sentinel}'}}) ON CREATE SET s.state = '{state_escaped}', s.owner = '{owner}', s.payload = '{payload}' ON MATCH SET s.state = '{state_escaped}', s.owner = '{owner}', s.payload = '{payload}'"
    );
    if state == "in_progress" {
        clear_namespace_recovery_chunks(conn)?;
        insert_namespace_recovery_chunks(
            conn,
            NAMESPACE_RECOVERY_STATE_TABLE,
            state,
            &chunk_payloads,
        )?;
        conn.query(&merge)?;
    } else {
        conn.query(&merge)?;
        clear_namespace_recovery_chunks(conn)?;
    }
    Ok(())
}
