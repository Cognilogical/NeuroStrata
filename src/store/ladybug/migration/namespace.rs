use crate::parser::ingest::split_scoped_id;
use crate::store::ladybug::escape_ladybug_string;
#[cfg(test)]
use crate::store::ladybug::fault_injection;
use crate::store::ladybug::has_foreign_mesh_origin;
use crate::store::ladybug::inspect_memory_columns;
use crate::store::ladybug::migration_value_string;
use crate::store::ladybug::namespace_recovery_evidence;
use crate::store::ladybug::set_namespace_recovery_state;
use crate::store::ladybug::table_exists_checked;
use crate::store::ladybug::NamespaceRecoveryEvidence;
use crate::store::ladybug::RowResult;
use crate::store::ladybug::QUARANTINE_NAMESPACE;
use anyhow::Result;
use lbug::Connection;
use serde_json::Value;
use std::collections::HashSet;

/// Whether `namespace` can name a tenant scope (`#9`).
///
/// A well-formed value is non-empty, not the reserved quarantine namespace,
/// bounded in length and free of separators, path characters and control or
/// whitespace characters. Both `metadata.namespace` recovery and generation-
/// scoped Pass 1 recovery consult this one rule, so an invalid or reserved
/// namespace can never be assigned to `Memory.namespace`.
fn is_recoverable_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace != QUARANTINE_NAMESPACE
        && namespace.len() <= 128
        && !namespace.contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
        && !namespace.contains('/')
        && !namespace.contains('\\')
        && !namespace
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
}

/// A `metadata.namespace` value is the row's own stated owner. Issue #408
/// requires a NULL-namespace row that names a namespace in metadata to be
/// RESTORED to that namespace, so a well-formed value is accepted directly;
/// only rows with no recoverable namespace at all are quarantined. Malformed
/// values — empty, reserved, qualified, or containing separators/control
/// characters — cannot name a tenant namespace and are rejected.
fn namespace_from_metadata(raw: &str) -> Option<String> {
    let metadata: Value = serde_json::from_str(raw).ok()?;
    metadata
        .get("namespace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|namespace| is_recoverable_namespace(namespace))
        .map(str::to_string)
}

/// Strip a known namespace prefix before reading a logical path. A legacy bare
/// path may itself contain `::`; treating its first separator as a namespace
/// would truncate the identity and mis-scope the row (`#408`).
pub(in crate::store::ladybug) fn logical_path_in_namespace<'a>(
    id: &'a str,
    namespace: &str,
) -> &'a str {
    let prefix = format!("{namespace}{}", crate::parser::ingest::NAMESPACE_SEPARATOR);
    let Some(rest) = id.strip_prefix(&prefix) else {
        return id;
    };
    if let Some(second) = rest.find(crate::parser::ingest::NAMESPACE_SEPARATOR) {
        if rest[..second].parse::<u64>().is_ok() {
            return &rest[second + crate::parser::ingest::NAMESPACE_SEPARATOR.len()..];
        }
    }
    rest
}

/// Whether a row carries provenance that makes it a protected import: foreign
/// mesh provenance (`metadata.mesh`) or private eligibility. Such a row must
/// never become the target of a legacy alias — a qualified re-ingest would
/// overwrite content this process does not own.
/// External mesh provenance or private eligibility makes a row sovereign.
/// Local mesh annotations (conflict/update/lifecycle metadata) do not: taxonomy
/// and other in-process stewards must still be able to maintain those rows.
pub(in crate::store::ladybug) fn row_is_protected(metadata: Option<&str>) -> bool {
    let Some(metadata) = metadata else {
        return false;
    };
    let Ok(metadata) = serde_json::from_str::<Value>(metadata) else {
        // Corrupt provenance must fail closed: an unparseable metadata string
        // cannot prove the row is safe to overwrite.
        return !metadata.trim().is_empty();
    };
    has_foreign_mesh_origin(&metadata)
        || metadata
            .get("eligibility")
            .and_then(Value::as_str)
            .is_some_and(|value| value.eq_ignore_ascii_case("private"))
}

/// Whether a row declares that a surface other than ingestion owns it. The
/// vault import owns its exact bare note ids (`metadata.vault_source`,
/// PR #363), so a published generation whose logical path happens to match a
/// note id must never archive or rebind that note. Recognition stays broad —
/// the store-open migration still records a bare vault row's identity alias —
/// but taking the row away from its namespace is not recognition, it is
/// loss of the note's tenant visibility.
pub(in crate::store::ladybug) fn row_is_foreign_surface(metadata: Option<&str>) -> bool {
    let Some(metadata) = metadata else {
        return false;
    };
    let Ok(metadata) = serde_json::from_str::<Value>(metadata) else {
        return false;
    };
    metadata
        .get("vault_source")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Whether a legacy identity alias is already recorded for `canonical_id`.
/// Publication reconciliation uses this to keep an existing bridge pointed
/// at the generation that currently owns the path. A missing alias table
/// means no bridge exists anywhere.
pub(in crate::store::ladybug) fn legacy_alias_exists(
    conn: &Connection,
    canonical_id: &str,
) -> Result<bool> {
    match conn.query(&format!(
        "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) RETURN a.id LIMIT 1",
        escape_ladybug_string(canonical_id)
    )) {
        Ok(mut rows) => Ok(rows.next().map(|r| r.row_result()).transpose()?.is_some()),
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                Ok(false)
            } else {
                Err(error.into())
            }
        }
    }
}

/// Whether a bare row archived by a publication of `(generation, scoped_id)`
/// is still in the reserved `__neurostrata_migration_quarantine_408_b76e9591` namespace.
///
/// Recovery uses this as bridge evidence when a partial rollback restored an
/// alias's absence but could not restore the bare row: the quarantined row's
/// `superseded_by_generation` / `quarantine.scoped_id` record proves this
/// generation superseded that legacy identity, so the alias may be rebuilt
/// without inventing one for a staged path that never had a bare predecessor.
pub(in crate::store::ladybug) fn quarantined_superseded_row_exists(
    conn: &Connection,
    generation: u64,
    scoped_id: &str,
) -> Result<bool> {
    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.metadata",
        escape_ladybug_string(QUARANTINE_NAMESPACE)
    );
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let Some(lbug::Value::String(raw)) = row.first() else {
            continue;
        };
        let Ok(metadata) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if metadata.get("archived").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if metadata
            .get("superseded_by_generation")
            .and_then(Value::as_u64)
            != Some(generation)
        {
            continue;
        }
        let quarantine = metadata.get("quarantine");
        if quarantine
            .and_then(|quarantine| quarantine.get("reason"))
            .and_then(Value::as_str)
            != Some("superseded_by_generation")
        {
            continue;
        }
        if quarantine
            .and_then(|quarantine| quarantine.get("scoped_id"))
            .and_then(Value::as_str)
            == Some(scoped_id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `id` is a legacy **bare** id that merely happens to begin with
/// `"{namespace}::"` (`#11`).
///
/// A file whose real logical path is `alpha::foo` is stored by an older
/// binary as the bare id `alpha::foo` with `location = "alpha::foo"`; the same
/// string under a current binary is a qualified identity whose `location` is
/// the bare `foo`. Only the location distinguishes them, so identity
/// classification must consult it.
fn row_is_bare_with_namespace_prefix(id: &str, namespace: &str, location: Option<&str>) -> bool {
    let Some(location) = location.filter(|location| !location.is_empty()) else {
        return false;
    };
    let prefix = format!("{namespace}{}", crate::parser::ingest::NAMESPACE_SEPARATOR);
    if !id.starts_with(&prefix) || !location.starts_with(&prefix) {
        return false;
    }
    id == location || id.starts_with(&format!("{location}#"))
}

/// The generation-scoped tenant a pending row's own id names, when that id is a
/// genuine scoped identity rather than a legacy bare path that merely begins
/// with `"ns::"` (`#11`). `None` means pass 2 decides.
///
/// Both the eligibility ledger's up-front `saw_scoped_row` capture and pass 1
/// itself use this one predicate, so the evidence a retry restores can never
/// disagree with what the interrupted pass classified.
fn pending_scoped_namespace(id: &str, location: Option<&str>) -> Option<String> {
    let (scoped_namespace, _, _) = split_scoped_id(id)?;
    if row_is_bare_with_namespace_prefix(id, &scoped_namespace, location) {
        return None;
    }
    Some(scoped_namespace)
}

/// Whether `id` names `namespace` structurally — a generation-scoped id
/// (`alpha::7::path`) or a namespace-qualified id (`alpha::path`) — as opposed
/// to a legacy bare path that only looks qualified (`#11`).
pub(in crate::store::ladybug) fn row_is_qualified_identity(
    id: &str,
    namespace: &str,
    location: Option<&str>,
) -> bool {
    (crate::parser::generation::split_scoped_id(id)
        .is_some_and(|(scoped_namespace, _, _)| scoped_namespace == namespace)
        || crate::parser::ingest::is_qualified(namespace, id))
        && !row_is_bare_with_namespace_prefix(id, namespace, location)
}

/// The logical path a row owns **inside** `namespace` (`#11`).
///
/// A bare row whose own id begins with `"{namespace}::"` owns that literal
/// path; a genuinely qualified row owns the path left after stripping the
/// namespace and any generation segment.
pub(in crate::store::ladybug) fn row_logical_path<'a>(
    id: &'a str,
    namespace: &str,
    location: Option<&str>,
) -> &'a str {
    if row_is_bare_with_namespace_prefix(id, namespace, location) {
        id
    } else {
        logical_path_in_namespace(id, namespace)
    }
}

/// The structural answer to "which single namespace owns this bare logical
/// path?" (`#9`).
///
/// Three states, not an `Option`: two different tenants corroborating the same
/// logical path is *ambiguous*, and collapsing that to "no owner" would let an
/// unverified metadata claim win. Ambiguity must quarantine.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StructuralOwner {
    Unique(String),
    Ambiguous,
    None,
}

/// The one namespace whose qualified identity owns `bare_id`'s logical path
/// (`#9`, `#11`).
///
/// A candidate row must be genuinely qualified by its own namespace (so a
/// sibling that is itself a bare path beginning with `ns::` does not count),
/// and its logical path must equal the bare id exactly. More than one tenant
/// is ambiguous rather than absent.
fn structural_owner_for_bare_id(
    id: &str,
    location: Option<&str>,
    rows: &[(String, Option<String>, Option<String>)],
) -> StructuralOwner {
    // The row's own logical path: a bare legacy path keeps its literal id
    // (its location proves it is not a qualified id); a genuinely scoped row
    // that reached pass 2 compares by its stripped path.
    let bare_logical = match split_scoped_id(id) {
        Some((scoped_namespace, _, _))
            if !row_is_bare_with_namespace_prefix(id, &scoped_namespace, location) =>
        {
            logical_path_in_namespace(id, &scoped_namespace)
        }
        _ => id,
    };
    let mut namespaces: HashSet<&str> = HashSet::new();
    for (other_id, namespace, other_location) in rows {
        if other_id == id {
            continue;
        }
        let Some(namespace) = namespace else {
            continue;
        };
        if namespace.as_str() == QUARANTINE_NAMESPACE {
            continue;
        }
        if !row_is_qualified_identity(other_id, namespace, other_location.as_deref()) {
            continue;
        }
        if row_logical_path(other_id, namespace, other_location.as_deref()) == bare_logical {
            namespaces.insert(namespace.as_str());
        }
    }
    match namespaces.len() {
        0 => StructuralOwner::None,
        1 => StructuralOwner::Unique(
            namespaces
                .into_iter()
                .next()
                .expect("one namespace")
                .to_string(),
        ),
        _ => StructuralOwner::Ambiguous,
    }
}

/// The relationship tables whose incident edges carry structural, caller-
/// independent namespace evidence (`#9`).
const EDGE_TABLES: [&str; 5] = [
    "RELATES_TO",
    "CONTAINS",
    "GOVERNS",
    "EXTRACTED_FROM",
    "DEPENDS_ON",
];

/// The edge tables that actually exist, each with whether its schema carries a
/// `source` column. Resolved once per recovery pass so the per-row edge probe
/// does not re-issue a `table_info` call for every pending row (a legacy store
/// with thousands of bare rows otherwise spends the whole write budget on
/// schema probes for tables that do not exist).
fn edge_tables_with_source(conn: &Connection) -> Result<Vec<(&'static str, bool)>> {
    let mut existing: Vec<(&'static str, bool)> = Vec::new();
    for table in EDGE_TABLES {
        if !table_exists_checked(conn, table)? {
            continue;
        }
        // `#4`: the probe decides whether `r.source` is read. A silent failure
        // would omit that structural evidence and could recover a row with a
        // conflicting edge `source` into the wrong tenant, so the failure must
        // abort recovery instead.
        if fault_injected!(EdgeTableInfoProbe) {
            anyhow::bail!("table_info probe failed for edge table '{table}' (injected fault)");
        }
        // A relationship table's property columns are catalog-visible; read
        // `source` only when this schema actually has it.
        let table_info = conn.query(&format!("CALL table_info('{table}') RETURN *"))?;
        let mut has_source = false;
        for row in table_info {
            let row = row.row_result()?;
            if matches!(row.get(1), Some(lbug::Value::String(name)) if name == "source") {
                has_source = true;
                break;
            }
        }
        existing.push((table, has_source));
    }
    Ok(existing)
}

/// Every tenant namespace an edge incident on `id` touches (`#9`).
///
/// A row that declares one owner must not be recovered into it when an
/// existing edge already pins it to a different tenant: edges are structural,
/// caller-independent evidence. Both orientations are read because the store's
/// mesh edges are directed while several declarations are not, and every
/// relationship table is probed for its own `source` column so a schema an
/// older binary wrote (only `source STRING`) reads cleanly.
///
/// `edge_tables` is the [`edge_tables_with_source`] snapshot for this pass,
/// computed once so the probe never re-issues schema lookups per row.
fn incident_edge_namespaces(
    conn: &Connection,
    id: &str,
    edge_tables: &[(&'static str, bool)],
) -> Result<HashSet<String>> {
    let mut out: HashSet<String> = HashSet::new();
    let safe_id = escape_ladybug_string(id);
    for &(table, has_source) in edge_tables {
        let projection = if has_source { ", r.source" } else { "" };
        let outgoing = format!(
            "MATCH (m:Memory {{id: '{safe_id}'}})-[r:{table}]->(o:Memory) RETURN o.namespace{projection}"
        );
        collect_edge_namespaces(conn, &outgoing, has_source, &mut out)?;
        let incoming = format!(
            "MATCH (o:Memory)-[r:{table}]->(m:Memory {{id: '{safe_id}'}}) RETURN o.namespace{projection}"
        );
        collect_edge_namespaces(conn, &incoming, has_source, &mut out)?;
    }
    Ok(out)
}

/// Fold one incident-edge query's rows into `out`: a neighbour's namespace and
/// (when present) the relationship's `source`, skipping NULL, empty and
/// reserved values.
fn collect_edge_namespaces(
    conn: &Connection,
    query: &str,
    has_source: bool,
    out: &mut HashSet<String>,
) -> Result<()> {
    let rows = match conn.query(query) {
        Ok(rows) => rows,
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                return Ok(());
            }
            return Err(error.into());
        }
    };
    for row in rows {
        let row = row.row_result()?;
        for index in 0..if has_source { 2 } else { 1 } {
            if let Some(lbug::Value::String(value)) = row.get(index) {
                if !value.is_empty() && value != QUARANTINE_NAMESPACE {
                    out.insert(value.clone());
                }
            }
        }
    }
    Ok(())
}

/// Whether the structural evidence collected for a row contradicts
/// `candidate`: any other tenant present is a conflict.
fn edge_conflicts_with(edges: &HashSet<String>, candidate: &str) -> bool {
    edges.iter().any(|namespace| namespace != candidate)
}

fn set_memory_namespace(conn: &Connection, id: &str, namespace: &str) -> Result<()> {
    conn.query(&format!(
        "MATCH (m:Memory {{id: '{}'}}) SET m.namespace = '{}'",
        escape_ladybug_string(id),
        escape_ladybug_string(namespace)
    ))?;
    Ok(())
}

/// One engine turn for both halves of a quarantine. Two separate `SET`s can be
/// torn by a crash, leaving a non-NULL row with no record of why it moved; a
/// single `SET` cannot be half-applied by this store's auto-commit writes.
fn quarantine_row(conn: &Connection, id: &str, metadata: &str) -> Result<()> {
    conn.query(&format!(
        "MATCH (m:Memory {{id: '{}'}}) SET m.namespace = '{}', m.metadata = '{}'",
        escape_ladybug_string(id),
        escape_ladybug_string(QUARANTINE_NAMESPACE),
        escape_ladybug_string(metadata)
    ))?;
    Ok(())
}

fn quarantined_metadata(raw: Option<&str>, id: &str) -> String {
    let parsed = raw.and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let mut metadata = parsed.clone().unwrap_or_else(|| serde_json::json!({}));
    if !metadata.is_object() {
        metadata = serde_json::json!({ "original_metadata": metadata });
    }
    if let Some(object) = metadata.as_object_mut() {
        let mut quarantine = serde_json::json!({
            "reason": "unrecoverable_namespace",
            "original_id": id,
        });
        // An unparseable legacy value is evidence, not garbage: keep the raw
        // bytes so an operator can still recover what the row used to hold.
        if parsed.is_none() {
            if let Some(raw) = raw {
                if !raw.trim().is_empty() {
                    quarantine["raw_metadata"] = Value::String(raw.to_string());
                }
            }
        }
        object.insert("quarantine".to_string(), quarantine);
    }
    metadata.to_string()
}

/// Metadata stamped on a legacy bare row when a published generation takes
/// ownership of its logical path. The row is moved out of the tenant namespace
/// (so ordinary reads and re-ingests cannot see or overwrite it) but its id,
/// content and edges stay intact for recovery.
pub(in crate::store::ladybug) fn superseded_metadata(
    raw: Option<&str>,
    generation: u64,
    scoped_id: &str,
) -> String {
    let mut metadata = raw
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if !metadata.is_object() {
        metadata = serde_json::json!({ "original_metadata": metadata });
    }
    if let Some(object) = metadata.as_object_mut() {
        object.insert("archived".to_string(), Value::Bool(true));
        object.insert(
            "superseded_by_generation".to_string(),
            Value::Number(generation.into()),
        );
        object.insert(
            "quarantine".to_string(),
            serde_json::json!({
                "reason": "superseded_by_generation",
                "scoped_id": scoped_id,
            }),
        );
    }
    metadata.to_string()
}

/// Recover every `NULL` namespace in two passes (`#408`, `#9`, `#11`):
///
/// **Pass 1** recovers identities that carry their owner in the row's own
/// generation-scoped id, but only when independent structural evidence
/// corroborates that owner: an incident edge already pinned to the tenant, or
/// exactly one qualified sibling that owns the same logical path. A well-formed
/// scoped id is forgeable on its own, so it is never sufficient (`#3`). A row
/// whose id only *looks* scoped (a legacy bare path that begins with
/// `"alpha::"`, distinguished by its location) is left for pass 2.
///
/// **Pass 2** re-reads the namespace map (including every row pass 1 just
/// recovered) and resolves remaining bare rows from structural evidence: a
/// unique qualified sibling, a known two-segment namespace prefix, and the
/// edges already attached to the row. A row's `metadata.namespace` is honoured
/// only when it agrees with that structural evidence; the single exception is
/// a genuine pre-namespace-column legacy store, which is exactly the issue
/// `#408`/`eval/registry.json` upgrade.
///
/// That exception is bounded by durable evidence: any pre-existing non-NULL
/// namespace (**including the reserved quarantine namespace**), or any
/// `IngestGeneration`/`LegacyIdAlias` entry, proves a modern binary has written
/// the store. A generation-scoped row that was pending when the pass began
/// counts as the same evidence, whether the pass went on to recover or
/// quarantine it, so an uncorroborated metadata claim is quarantined instead of
/// exposed and a forged claim can never leak a row into another tenant (`#9`).
/// Pass 1 applies the exception only when the namespace column did not exist
/// yet, or when the row's own metadata names exactly the scoped tenant.
///
/// Only rows with no recoverable owner are quarantined, atomically with their
/// reason recorded in metadata. Protected imports remain sovereign: they are
/// recovered only when structural evidence corroborates their metadata, and
/// otherwise stay untouched rather than being quarantined.
///
/// Both pristine-legacy exceptions are decided from evidence this pass itself
/// destroys: the first recovered row gives the store a non-NULL namespace. The
/// evidence — the original `namespace` column presence, the pristine verdict,
/// the scoped-row signal and the ids pending at that moment — is therefore
/// persisted in [`NAMESPACE_RECOVERY_STATE_TABLE`] before the first mutation,
/// so an interrupted pass is retried with its original eligibility instead of
/// quarantining rows the uninterrupted pass recovers. Only those original rows
/// inherit it; a row that appears after the interruption does not. The ids are
/// persisted in bounded chunk rows and the ledger is settled after the last row
/// mutation, so neither a large store nor a crash at the final step changes
/// that outcome.
pub(in crate::store::ladybug) fn migrate_null_namespaces(
    conn: &Connection,
) -> Result<(usize, usize)> {
    #[cfg(test)]
    if fault_injected!(NullNamespaceRecovery) {
        anyhow::bail!("injected null namespace recovery failure");
    }
    let columns = inspect_memory_columns(conn)?;
    let has_namespace_column = columns.iter().any(|column| column.name == "namespace");
    let has_metadata_column = columns.iter().any(|column| column.name == "metadata");
    // `location` is what separates a genuine qualified identity from a legacy
    // bare path that begins with `"ns::"` (`#11`). A table without the column
    // cannot carry that distinction; every row is then classified by id alone.
    let has_location = columns.iter().any(|column| column.name == "location");
    let location_projection = if has_location {
        ", COALESCE(m.location, '')"
    } else {
        ""
    };

    // Read the pending set before adding any column or touching any row: a
    // legacy table without `namespace` has no NULL filter to apply (every row
    // is pending), and one without `metadata` has no claim to project. Doing
    // this first is what lets the eligibility evidence below be captured
    // exactly as the store was when recovery started.
    let metadata_projection = if has_metadata_column {
        ", COALESCE(m.metadata, '')"
    } else {
        ""
    };
    let pending_query = format!(
        "MATCH (m:Memory){} RETURN m.id{metadata_projection}{location_projection}",
        if has_namespace_column {
            " WHERE m.namespace IS NULL"
        } else {
            ""
        },
    );
    let metadata_index = has_metadata_column.then_some(1);
    let location_index = match (has_metadata_column, has_location) {
        (true, true) => Some(2),
        (false, true) => Some(1),
        _ => None,
    };
    let mut pending: Vec<(String, Option<String>, bool, Option<String>)> = Vec::new();
    for row in conn.query(&pending_query)? {
        let row = row.row_result()?;
        let Some(id) = migration_value_string(row.first()) else {
            continue;
        };
        let metadata = metadata_index.and_then(|index| migration_value_string(row.get(index)));
        let location = location_index.and_then(|index| migration_value_string(row.get(index)));
        // Protected imports are sovereign: their metadata is never rewritten
        // and an unproven row is never quarantined. They still participate in
        // recovery when trusted structural evidence corroborates ownership.
        let protected = row_is_protected(metadata.as_deref());
        pending.push((id, metadata, protected, location));
    }
    // An interrupted pass can strand its ledger `in_progress` after the last
    // row mutation: the crash landed between that mutation and the settlement
    // below. Reading it before the empty-pending early return is what lets a
    // retry settle that ledger instead of leaving the store permanently
    // "retryable" (PR #485 review, `PRRT_kwDOSGVZFM69QU9h`).
    let interrupted = namespace_recovery_evidence(conn)?;
    if pending.is_empty() {
        // Still settle the schema: an empty legacy table must carry the columns
        // later writes expect. No row can be mutated here, so there is no
        // eligibility to preserve beyond the ledger read above.
        if !has_namespace_column {
            conn.query("ALTER TABLE Memory ADD namespace STRING")?;
        }
        if !has_metadata_column {
            conn.query("ALTER TABLE Memory ADD metadata STRING")?;
        }
        if let Some(existing) = interrupted {
            set_namespace_recovery_state(conn, "complete", &existing)?;
        }
        return Ok((0, 0));
    }

    // Durable recovery eligibility (PR #485 review, PRRT_kwDOSGVZFM69QU8y).
    //
    // `pristine_legacy_store` is read before pass 1 because that pass never
    // writes `IngestGeneration` or `LegacyIdAlias`, but it does write
    // namespaces. A ledger published by an interrupted pass is therefore the
    // original evidence, restored verbatim: recomputing it from the rows pass 1
    // already moved would read "not pristine" and quarantine the remaining
    // metadata-only rows the uninterrupted pass recovers.
    let (evidence, resumed) = match interrupted {
        Some(existing) => (existing, true),
        None => {
            let has_any_preexisting_namespace = has_namespace_column
                && conn
                    .query("MATCH (m:Memory) WHERE m.namespace IS NOT NULL RETURN m.id LIMIT 1")?
                    .next()
                    .is_some();
            let has_any_ingest_generation = table_exists_checked(conn, "IngestGeneration")?
                && conn
                    .query("MATCH (g:IngestGeneration) RETURN g.id LIMIT 1")?
                    .next()
                    .is_some();
            let has_any_legacy_alias = table_exists_checked(conn, "LegacyIdAlias")?
                && conn
                    .query("MATCH (a:LegacyIdAlias) RETURN a.canonical_id LIMIT 1")?
                    .next()
                    .is_some();
            let pristine_legacy_store = !has_any_preexisting_namespace
                && !has_any_ingest_generation
                && !has_any_legacy_alias;
            let evidence = NamespaceRecoveryEvidence {
                has_namespace_column,
                pristine_legacy_store,
                // A pending row whose own id names a generation owner is
                // durable evidence of a modern write surface, whether pass 1
                // recovers it or quarantines it. Classified here with the same
                // predicate pass 1 uses, so a retry cannot disagree.
                saw_scoped_row: pending.iter().any(|(id, _, _, location)| {
                    pending_scoped_namespace(id, location.as_deref()).is_some()
                }),
                eligible_ids: pending.iter().map(|(id, _, _, _)| id.clone()).collect(),
            };
            // Only a pristine store can grant either exception, so only then is
            // there eligibility to preserve. Publishing it now — staged table
            // plus ownership sentinel, exactly as the alias ledger does — puts
            // it on disk before the first namespace mutation.
            if evidence.pristine_legacy_store {
                set_namespace_recovery_state(conn, "in_progress", &evidence)?;
            }
            (evidence, false)
        }
    };
    // A resumed pass applies the restored evidence only to the rows that were
    // pending when it was captured. A row that appeared after the interruption
    // has its own structural evidence or none, never an inherited exception.
    let is_original = |id: &str| !resumed || evidence.eligible_ids.contains(id);

    // Quarantine needs a metadata column to carry its reason and every recovery
    // writes the namespace column. Both are added only now, after the
    // eligibility evidence is durable, so a crash here cannot lose it.
    if !has_namespace_column {
        conn.query("ALTER TABLE Memory ADD namespace STRING")?;
    }
    if !has_metadata_column {
        conn.query("ALTER TABLE Memory ADD metadata STRING")?;
    }

    // Read every row (id, namespace, location) before resolving. Pass 2 then
    // sees both the pre-existing tenants and every row pass 1 recovered.
    let all_query = format!("MATCH (m:Memory) RETURN m.id, m.namespace{location_projection}");
    let mut all_rows: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    for row in conn.query(&all_query)? {
        let row = row.row_result()?;
        let Some(id) = migration_value_string(row.first()) else {
            continue;
        };
        let location = if has_location {
            migration_value_string(row.get(2))
        } else {
            None
        };
        all_rows.push((id, migration_value_string(row.get(1)), location));
    }

    // Resolve the edge-table schema once, before either pass probes incident
    // edges. The probe is per-row; the set of relationship tables (and whether
    // each carries a `source` column) is per-store, so probing it per row would
    // issue thousands of redundant `table_info` calls on a large legacy store.
    let edge_tables = edge_tables_with_source(conn)?;

    let mut known_namespaces: HashSet<String> = all_rows
        .iter()
        .filter_map(|(_, namespace, _)| namespace.clone())
        .filter(|namespace| namespace != QUARANTINE_NAMESPACE)
        .collect();

    let mut recovered = 0usize;
    let mut quarantined = 0usize;
    let mut row_mutations = 0usize;

    let record_recovery = |all_rows: &mut Vec<(String, Option<String>, Option<String>)>,
                           known: &mut HashSet<String>,
                           id: &str,
                           namespace: &str,
                           location: &Option<String>| {
        known.insert(namespace.to_string());
        match all_rows.iter_mut().find(|(row_id, _, _)| row_id == id) {
            Some(row) => row.1 = Some(namespace.to_string()),
            None => all_rows.push((
                id.to_string(),
                Some(namespace.to_string()),
                location.clone(),
            )),
        }
    };

    // ---- Pass 1: generation-scoped identities -----------------------------
    let mut remaining: Vec<(String, Option<String>, bool, Option<String>)> = Vec::new();
    for (id, metadata, protected, location) in pending {
        // A legacy bare path that merely begins with "ns::" is not structurally
        // qualified; pass 2 decides with full evidence.
        let Some(scoped_namespace) = pending_scoped_namespace(&id, location.as_deref()) else {
            remaining.push((id, metadata, protected, location));
            continue;
        };
        let declared = metadata.as_deref().and_then(namespace_from_metadata);
        let edges = incident_edge_namespaces(conn, &id, &edge_tables)?;
        // `#3`: a well-formed scoped id is forgeable, so it is never ownership
        // evidence by itself. Corroboration must come from outside the row's
        // own id: an edge already pins it to the tenant, or exactly one
        // qualified sibling owns the same logical path.
        let structurally_corroborated = edges.contains(&scoped_namespace)
            || matches!(
                structural_owner_for_bare_id(&id, location.as_deref(), &all_rows),
                StructuralOwner::Unique(ref owner) if owner == &scoped_namespace
            );
        // The bounded `#408` pristine-legacy exception. A store that never had
        // a namespace column cannot have written a modern scoped row, and a
        // pristine store whose own metadata names exactly the scoped tenant
        // describes the genuine upgrade fixture. Anything else must be
        // corroborated structurally. A resumed pass restores the evidence, but
        // only for the rows that were pending when it was captured.
        let legacy_scoped_exception = is_original(&id)
            && evidence.pristine_legacy_store
            && (!evidence.has_namespace_column
                || declared.as_deref() == Some(scoped_namespace.as_str()));
        let recoverable = is_recoverable_namespace(&scoped_namespace)
            && !edge_conflicts_with(&edges, &scoped_namespace)
            && (structurally_corroborated || legacy_scoped_exception)
            && if protected {
                declared.as_deref() == Some(scoped_namespace.as_str())
            } else {
                declared.is_none() || declared.as_deref() == Some(scoped_namespace.as_str())
            };
        if recoverable {
            set_memory_namespace(conn, &id, &scoped_namespace)?;
            row_mutations += 1;
            note_namespace_mutation(row_mutations)?;
            recovered += 1;
            record_recovery(
                &mut all_rows,
                &mut known_namespaces,
                &id,
                &scoped_namespace,
                &location,
            );
        } else if protected {
            // Sovereign import with an unproven claim: leave it exactly as the
            // older binary wrote it (pass 2 may still corroborate it).
            remaining.push((id, metadata, protected, location));
        } else {
            let record = quarantined_metadata(metadata.as_deref(), &id);
            quarantine_row(conn, &id, &record)?;
            row_mutations += 1;
            note_namespace_mutation(row_mutations)?;
            quarantined += 1;
        }
    }

    // An uncorroborated metadata claim may be trusted only on the evidence
    // captured before pass 1: a pristine store with no generation-scoped row.
    let allow_uncorroborated_metadata = evidence.pristine_legacy_store && !evidence.saw_scoped_row;

    // ---- Pass 2: bare identities -----------------------------------------
    for (id, metadata, protected, location) in remaining {
        let declared = metadata.as_deref().and_then(namespace_from_metadata);
        let edges = incident_edge_namespaces(conn, &id, &edge_tables)?;

        // Structural owner from a unique qualified sibling...
        let mut owner = structural_owner_for_bare_id(&id, location.as_deref(), &all_rows);
        // ...corroborated by a known two-segment namespace prefix. A bare path
        // that merely begins with the prefix (see `row_is_bare_with_namespace_prefix`)
        // is not structural evidence.
        if let Some(prefix) = crate::graph_read::traversal::extract_namespace_prefix(&id) {
            if known_namespaces.contains(prefix)
                && !row_is_bare_with_namespace_prefix(&id, prefix, location.as_deref())
            {
                owner = match owner {
                    StructuralOwner::None => StructuralOwner::Unique(prefix.to_string()),
                    StructuralOwner::Unique(current) if current == prefix => {
                        StructuralOwner::Unique(current)
                    }
                    // Any disagreement (including Ambiguous already) is
                    // ambiguity: never pick a winner by accident.
                    _ => StructuralOwner::Ambiguous,
                };
            }
        }

        let resolved = if protected {
            // Never inferred from metadata alone: a corroborated claim is
            // required, and a conflict leaves the sovereign row untouched.
            match (declared.as_deref(), &owner) {
                (Some(declared), StructuralOwner::Unique(trusted))
                    if declared == trusted && !edge_conflicts_with(&edges, declared) =>
                {
                    Some(declared.to_string())
                }
                _ => None,
            }
        } else {
            match (declared.as_deref(), &owner) {
                (_, StructuralOwner::Ambiguous) => None,
                (Some(declared), StructuralOwner::Unique(trusted))
                    if declared == trusted && !edge_conflicts_with(&edges, declared) =>
                {
                    Some(declared.to_string())
                }
                (None, StructuralOwner::Unique(trusted))
                    if !edge_conflicts_with(&edges, trusted) =>
                {
                    Some(trusted.clone())
                }
                (Some(declared), StructuralOwner::None)
                    if allow_uncorroborated_metadata
                        && is_original(&id)
                        && !edge_conflicts_with(&edges, declared) =>
                {
                    // The genuine pre-namespace-column upgrade (#408): there
                    // is no tenant row, generation-scoped row, or migration
                    // record on disk to forge a claim against.
                    Some(declared.to_string())
                }
                _ => None,
            }
        };

        match resolved {
            Some(namespace) => {
                set_memory_namespace(conn, &id, &namespace)?;
                row_mutations += 1;
                note_namespace_mutation(row_mutations)?;
                recovered += 1;
                record_recovery(
                    &mut all_rows,
                    &mut known_namespaces,
                    &id,
                    &namespace,
                    &location,
                );
            }
            None if protected => {
                // Sovereign import: leave its NULL namespace and metadata
                // exactly as the older binary wrote them.
            }
            None => {
                let record = quarantined_metadata(metadata.as_deref(), &id);
                quarantine_row(conn, &id, &record)?;
                row_mutations += 1;
                note_namespace_mutation(row_mutations)?;
                quarantined += 1;
            }
        }
    }
    // The pass reached its end, so the captured eligibility is spent: a later
    // open recomputes from the store and never hands this evidence to a row
    // that appears afterwards. The ledger is settled *after* every row
    // mutation and before this return, so a crash in between must be settled by
    // the retry's empty-pending path (see the early return above).
    #[cfg(test)]
    if row_mutations > 0 && fault_injected!(NamespaceRecoveryBeforeComplete) {
        anyhow::bail!("injected fault after the final null namespace row mutation");
    }
    if resumed || evidence.pristine_legacy_store {
        set_namespace_recovery_state(conn, "complete", &evidence)?;
    }
    Ok((recovered, quarantined))
}

/// The test-only fault point after the first row this pass mutates
/// (PR #485 review, PRRT_kwDOSGVZFM69QU8y): a crash there is exactly the state
/// a durable eligibility ledger has to survive.
fn note_namespace_mutation(mutations: usize) -> Result<()> {
    #[cfg(test)]
    if mutations == 1 && fault_injected!(NamespaceRecoveryAfterFirstRowMutation) {
        anyhow::bail!("injected fault after the first null namespace row mutation");
    }
    let _ = mutations;
    Ok(())
}
