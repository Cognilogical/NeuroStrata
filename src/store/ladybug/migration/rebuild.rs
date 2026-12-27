use crate::store::ladybug::catalog_tables;
use crate::store::ladybug::escape_ladybug_string;
#[cfg(test)]
use crate::store::ladybug::fault_injection;
use crate::store::ladybug::migration_value_string;
use crate::store::ladybug::table_exists_checked;
use crate::store::ladybug::validate_rebuild_ledger_row;
use crate::store::ladybug::RowResult;
use crate::store::ladybug::REBUILD_COMMIT_SENTINEL;
use anyhow::Result;
use lbug::Connection;
use std::collections::HashMap;
use std::collections::HashSet;

/// The property names and catalog type strings of `Memory`, used verbatim when
/// a legacy table is copied so no column (e.g. `name` on an older binary) is
/// silently dropped by the rebuild.
fn migration_column_specs(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut columns = Vec::new();
    for row in conn.query("CALL table_info('Memory') RETURN *")? {
        let row = row.row_result()?;
        let Some(lbug::Value::String(name)) = row.get(1) else {
            continue;
        };
        let ty = match row.get(2) {
            Some(lbug::Value::String(ty)) => ty.clone(),
            _ => "STRING".to_string(),
        };
        columns.push((name.clone(), ty));
    }
    Ok(columns)
}

/// Render one engine value as a Cypher literal. `None` means a NULL property,
/// which the copy omits rather than spelling as an empty string.
fn migration_literal(value: Option<&lbug::Value>) -> Option<String> {
    match value {
        None | Some(lbug::Value::Null(_)) => None,
        Some(lbug::Value::String(text)) => Some(format!("'{}'", escape_ladybug_string(text))),
        Some(lbug::Value::Int64(number)) => Some(number.to_string()),
        Some(lbug::Value::Double(number)) => Some(number.to_string()),
        Some(lbug::Value::Float(number)) => Some(number.to_string()),
        Some(lbug::Value::Bool(flag)) => Some(flag.to_string()),
        Some(lbug::Value::Array(_, values)) | Some(lbug::Value::List(_, values)) => {
            // A NULL entry is data: dropping it would shorten the list and
            // shift every entry after it (#4). `NULL` is the Cypher spelling
            // the engine accepts in both a list and a fixed-width array.
            let parts: Vec<String> = values
                .iter()
                .map(|value| migration_literal(Some(value)).unwrap_or_else(|| "NULL".to_string()))
                .collect();
            Some(format!("[{}]", parts.join(",")))
        }
        Some(other) => Some(format!("'{}'", escape_ladybug_string(&format!("{other}")))),
    }
}

/// A stable identity for one source row, built from every source property.
/// Edges carry no internal row handle; they identify endpoints by these values,
/// so a row-level map (not a legacy-id map) is required when ids are absent,
/// NULL, or duplicated across distinct rows.
fn migration_row_key(values: &[Option<String>]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for value in values {
        hasher.update(value.as_deref().unwrap_or("<null>").as_bytes());
        hasher.update(b"\0");
    }
    hex::encode(hasher.finalize())
}

/// Scratch catalog names owned by the rebuild. The legacy source is never
/// overwritten until every copied row and edge has been counted and matched.
const REBUILD_NODE_TABLE: &str = "Memory__rebuild408";

pub(in crate::store::ladybug) const LEGACY_NODE_TABLE: &str = "Memory__legacy408";

/// The only authority on which tables are migration artifacts. A suffix is
/// never enough: a user-owned table may carry the same ending.
pub(in crate::store::ladybug) const REBUILD_STATE_TABLE: &str = "RebuildState408";

fn rebuild_rel_table(name: &str) -> String {
    format!("{name}__rebuild408")
}

pub(in crate::store::ladybug) fn legacy_rel_table(name: &str) -> String {
    format!("{name}__legacy408")
}

fn rebuild_state_table_exists(conn: &Connection) -> Result<bool> {
    if fault_injected!(RebuildLedgerProbe) {
        return Err(anyhow::anyhow!(
            "injected rebuild ledger catalog probe failure"
        ));
    }
    table_exists_checked(conn, REBUILD_STATE_TABLE)
}

/// Retire a migration-owned table by renaming it aside. Engine DDL is
/// auto-commit, so a rename is the only reversible catalog operation: no
/// table is ever dropped and an operator can still inspect the archived copy.
fn retire_artifact(conn: &Connection, table: &str) -> Result<()> {
    if !table_exists_checked(conn, table)? {
        return Ok(());
    }
    let stamp = chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let mut archive = format!("{table}__archived408_{stamp}");
    let present = catalog_tables(conn)?;
    if present.contains_key(&archive) {
        archive = format!("{archive}_{}", present.len());
    }
    conn.query(&format!("ALTER TABLE {table} RENAME TO {archive}"))?;
    Ok(())
}

/// Refuse any artifact name the catalog already owns. A collision must fail
/// before the ledger claims the table, otherwise recovery would treat a
/// user-owned table as scratch space.
fn ensure_artifact_names_free(
    conn: &Connection,
    artifacts: impl IntoIterator<Item = String>,
    role: &str,
) -> Result<()> {
    let present = catalog_tables(conn)?;
    for artifact in artifacts {
        if present.contains_key(&artifact) {
            anyhow::bail!(
                "refusing the primary-key rebuild: the {role} artifact name {artifact} \
                 already exists in the catalog and is not owned by this rebuild"
            );
        }
    }
    Ok(())
}

/// Whether the rebuild ledger records any artifact at all. An unverified open
/// must not create a fresh `Memory` table while one is pending: its view of the
/// rows is unauthenticated, so it can neither resume nor roll back the swap.
pub(in crate::store::ladybug) fn has_pending_rebuild_artifacts(conn: &Connection) -> Result<bool> {
    if !rebuild_state_table_exists(conn)? {
        return Ok(false);
    }
    Ok(conn
        .query(&format!(
            "MATCH (a:{REBUILD_STATE_TABLE}) RETURN a.artifact LIMIT 1"
        ))?
        .next()
        .is_some())
}

fn ensure_rebuild_state_table(conn: &Connection) -> Result<()> {
    if !rebuild_state_table_exists(conn)? {
        conn.query(&format!(
            "CREATE NODE TABLE {REBUILD_STATE_TABLE} (artifact STRING, original STRING, phase STRING, PRIMARY KEY (artifact))"
        ))?;
    }
    Ok(())
}

/// Record a scratch or backup table explicitly when it is created. Recovery
/// drops only names in this ledger, never names that merely look like artifacts.
fn record_rebuild_artifact(
    conn: &Connection,
    artifact: &str,
    original: &str,
    phase: &str,
) -> Result<()> {
    ensure_rebuild_state_table(conn)?;
    conn.query(&format!(
        "MERGE (a:{REBUILD_STATE_TABLE} {{artifact: '{}'}}) ON CREATE SET a.original = '{}', a.phase = '{}' ON MATCH SET a.original = '{}', a.phase = '{}'",
        escape_ladybug_string(artifact),
        escape_ladybug_string(original),
        escape_ladybug_string(phase),
        escape_ladybug_string(original),
        escape_ladybug_string(phase),
    ))?;
    Ok(())
}

/// Resume or roll back an interrupted rebuild before a fresh `Memory` table
/// can be created. Without this, a crash between renames leaves the original
/// table aside and the next open silently starts an empty store.
pub(in crate::store::ladybug) fn recover_interrupted_rebuild(conn: &Connection) -> Result<()> {
    if !rebuild_state_table_exists(conn)? {
        return Ok(());
    }
    clear_rebuild_artifacts(conn)
}

/// Restore/drop only the tables this ledger says the rebuild created.
///
/// Recovery is migration-wide, never per table: the node swap and every
/// relationship swap either all happened (the `__swap_commit__` sentinel says
/// `committed`) or none of them may stand. A half-swapped store would keep
/// rebuilt `Memory` rows behind edges that still describe the legacy rows, so
/// an uncommitted ledger is rolled back as one unit — every swapped-in table
/// dropped first, then every backup restored nodes-before-relationships.
fn clear_rebuild_artifacts(conn: &Connection) -> Result<()> {
    if !rebuild_state_table_exists(conn)? {
        return Ok(());
    }
    let mut artifacts: Vec<(String, String, String)> = Vec::new();
    for row in conn.query(&format!(
        "MATCH (a:{REBUILD_STATE_TABLE}) RETURN a.artifact, a.original, a.phase"
    ))? {
        let row = row.row_result()?;
        // A row the ledger cannot read is a refusal, never a silent skip: the
        // skipped artifact would survive as an orphan while every ledger row is
        // deleted below, and the names are interpolated into destructive DDL.
        let (
            Some(lbug::Value::String(artifact)),
            Some(lbug::Value::String(original)),
            Some(lbug::Value::String(phase)),
        ) = (row.first(), row.get(1), row.get(2))
        else {
            anyhow::bail!(
                "malformed rebuild ledger row in {REBUILD_STATE_TABLE}: expected string \
                 artifact/original/phase, got ({:?}, {:?}, {:?}); no artifact was dropped or renamed",
                row.first(),
                row.get(1),
                row.get(2)
            );
        };
        validate_rebuild_ledger_row(artifact, original, phase)?;
        artifacts.push((artifact.clone(), original.clone(), phase.clone()));
    }
    // One catalog snapshot is the authority for both existence and table kind.
    // `table_info` is node-oriented and cannot describe a relationship backup,
    // so a rel backup must not be declared absent because of the wrong probe.
    let mut present = catalog_tables(conn)?;
    let committed = artifacts
        .iter()
        .any(|(artifact, _, phase)| artifact == REBUILD_COMMIT_SENTINEL && phase == "committed");
    // The sentinel is a ledger phase, not a physical table; never drop or
    // rename a catalog entry by that name.
    let physical: Vec<&(String, String, String)> = artifacts
        .iter()
        .filter(|(artifact, _, _)| artifact != REBUILD_COMMIT_SENTINEL)
        .collect();
    fn retire_present(
        conn: &Connection,
        present: &HashMap<String, bool>,
        artifact: &str,
    ) -> Result<()> {
        if present.contains_key(artifact) {
            retire_artifact(conn, artifact)?;
        }
        Ok(())
    }

    if committed {
        // Every replacement was renamed and validated before the sentinel was
        // written. The swapped-in tables are the truth; backups and leftover
        // scratch tables are disposable. Relationships go first so no foreign
        // key dangles while their node table is dropped.
        for is_rel in [true, false] {
            for (artifact, _, phase) in &physical {
                if matches!(phase.as_str(), "backup" | "scratch")
                    && present.get(artifact) == Some(&is_rel)
                {
                    retire_present(conn, &present, artifact)?;
                    present.remove(artifact);
                }
            }
        }
        conn.query(&format!("MATCH (a:{REBUILD_STATE_TABLE}) DETACH DELETE a"))?;
        return Ok(());
    }

    // Uncommitted: full migration-wide rollback.
    // 1. Scratch relationship tables were never part of the store.
    for (artifact, _, phase) in &physical {
        if phase == "scratch" && present.get(artifact) == Some(&true) {
            retire_present(conn, &present, artifact)?;
            present.remove(artifact);
        }
    }
    // 2. A rebuilt relationship table that already took the real name must go
    // before its backup is restored; otherwise the two would coexist and the
    // legacy edges would be replaced by the very rows being rolled back.
    for (artifact, original, phase) in &physical {
        if phase == "backup"
            && present.get(artifact) == Some(&true)
            && present.get(original) == Some(&true)
        {
            retire_present(conn, &present, original)?;
            present.remove(original);
        }
    }
    // 3. Same for a rebuilt `Memory` table that already took the real name.
    for (artifact, original, phase) in &physical {
        if phase == "backup"
            && present.get(artifact) == Some(&false)
            && present.get(original) == Some(&false)
        {
            retire_present(conn, &present, original)?;
            present.remove(original);
        }
    }
    // 4. Scratch node tables were never part of the store.
    for (artifact, _, phase) in &physical {
        if phase == "scratch" && present.get(artifact) == Some(&false) {
            retire_present(conn, &present, artifact)?;
            present.remove(artifact);
        }
    }
    // 5. Restore the node backups first, so relationships can bind to them.
    for (artifact, original, phase) in &physical {
        if phase == "backup" && present.get(artifact) == Some(&false) {
            conn.query(&format!("ALTER TABLE {artifact} RENAME TO {original}"))?;
            present.remove(artifact);
            present.insert(original.clone(), false);
        }
    }
    // 6. Then restore the relationship backups.
    for (artifact, original, phase) in &physical {
        if phase == "backup" && present.get(artifact) == Some(&true) {
            conn.query(&format!("ALTER TABLE {artifact} RENAME TO {original}"))?;
            present.remove(artifact);
            present.insert(original.clone(), true);
        }
    }
    // 7. The ledger has served its purpose for this migration-wide decision.
    conn.query(&format!("MATCH (a:{REBUILD_STATE_TABLE}) DETACH DELETE a"))?;
    Ok(())
}

/// A stable primary key derived from the row's own namespace and content, not
/// from its scan position. Rebuilding an id-less legacy table twice produces
/// the same ids, and an identical row in two namespaces never collides.
pub(in crate::store::ladybug) fn derived_legacy_id(
    namespace: &str,
    content: &str,
    metadata: &str,
    occurrence: usize,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"legacy-primary-key\0");
    hasher.update(namespace.as_bytes());
    hasher.update(b"\0");
    hasher.update(content.as_bytes());
    hasher.update(b"\0");
    hasher.update(metadata.as_bytes());
    if occurrence > 0 {
        hasher.update(b"\0");
        hasher.update(occurrence.to_string().as_bytes());
    }
    format!("derived-{}", &hex::encode(hasher.finalize())[..16])
}

fn migration_node_count(conn: &Connection, table: &str) -> Result<usize> {
    let mut rows = conn.query(&format!("MATCH (n:{table}) RETURN count(n)"))?;
    Ok(rows
        .next()
        .map(|row| row.row_result())
        .transpose()?
        .and_then(|row| match row.first() {
            Some(lbug::Value::Int64(count)) => Some(*count as usize),
            _ => None,
        })
        .unwrap_or(0))
}

fn migration_rel_count(conn: &Connection, table: &str) -> Result<usize> {
    let mut rows = conn.query(&format!("MATCH ()-[r:{table}]->() RETURN count(r)"))?;
    Ok(rows
        .next()
        .map(|row| row.row_result())
        .transpose()?
        .and_then(|row| match row.first() {
            Some(lbug::Value::Int64(count)) => Some(*count as usize),
            _ => None,
        })
        .unwrap_or(0))
}

/// Rename log with a reverse-order rollback. Engine DDL is auto-commit, so a
/// mid-swap error must undo every rename already applied before the source can
/// be declared lost.
struct RenameLog(Vec<(String, String)>);

impl RenameLog {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn apply(&mut self, conn: &Connection, from: &str, to: &str) -> Result<()> {
        conn.query(&format!("ALTER TABLE {from} RENAME TO {to}"))?;
        self.0.push((from.to_string(), to.to_string()));
        Ok(())
    }

    fn rollback(&mut self, conn: &Connection) {
        for (from, to) in self.0.drain(..).rev() {
            if let Err(error) = conn.query(&format!("ALTER TABLE {to} RENAME TO {from}")) {
                tracing::warn!("rollback rename {to} -> {from} failed: {error}");
            }
        }
    }
}

/// One endpoint of an edge the rebuild copies into a scratch relationship
/// table. A `Memory` endpoint carries the row's new id in the rebuilt table;
/// an endpoint on any other node table is bound by that table's own primary
/// key, which the rebuild never touches.
enum RebuildEndpoint {
    /// The new id of a rebuilt `Memory` row.
    Memory(String),
    /// A row of an untouched node table, bound by its own primary key.
    Keyed {
        table: String,
        key: String,
        literal: String,
    },
}

impl RebuildEndpoint {
    /// The MATCH node pattern that binds this endpoint while the scratch
    /// edges are copied: `(a:Memory__rebuild408 {id: '...'})` or
    /// `(b:Task {task_id: 'T-101'})`.
    fn pattern(&self, tag: &str) -> String {
        match self {
            RebuildEndpoint::Memory(id) => format!(
                "({tag}:{REBUILD_NODE_TABLE} {{id: '{}'}})",
                escape_ladybug_string(id)
            ),
            RebuildEndpoint::Keyed {
                table,
                key,
                literal,
            } => {
                format!("({tag}:{table} {{{key}: {literal}}})")
            }
        }
    }
}

/// Edges to copy for one relationship table: both endpoints and the
/// property values carried on each edge.
type RebuildEdges = Vec<(
    RebuildEndpoint,
    RebuildEndpoint,
    Vec<(String, Option<String>)>,
)>;

/// Declared endpoint connections of a relationship table:
/// `((source table, destination table), (source primary key, destination primary key))`.
type RelTableConnections = Vec<((String, String), (String, String))>;

/// One relationship table the rebuild recreates: its declared endpoint
/// connections with `Memory` rewritten to the scratch node table, its
/// property declarations, and the edges to copy.
struct RebuildRelTable {
    table: String,
    connections: Vec<(String, String)>,
    declarations: String,
    edges: RebuildEdges,
}

/// The declared endpoint connections of a relationship table, straight from
/// the engine catalog: `((source table, destination table), (source primary
/// key, destination primary key))` per connection. A rel table can declare
/// several connections, and they are the only authority on which node tables
/// its rows bind — guessing `Memory` endpoints for a table that declares
/// others is how relationship rows get lost.
fn rel_table_connections(conn: &Connection, table: &str) -> Result<RelTableConnections> {
    let mut connections = Vec::new();
    for row in conn.query(&format!("CALL show_connection('{table}') RETURN *"))? {
        let row = row.row_result()?;
        let (
            Some(lbug::Value::String(source)),
            Some(lbug::Value::String(destination)),
            Some(lbug::Value::String(source_key)),
            Some(lbug::Value::String(destination_key)),
        ) = (row.first(), row.get(1), row.get(2), row.get(3))
        else {
            anyhow::bail!(
                "relationship table {table} reported a connection the rebuild \
                 cannot read; refusing the rebuild with the store untouched"
            );
        };
        connections.push((
            (source.clone(), destination.clone()),
            (source_key.clone(), destination_key.clone()),
        ));
    }
    Ok(connections)
}

/// Copy a legacy `Memory` table whose key is not solely `id` into a scratch
/// table keyed by `id`. Every node and edge is copied and counted before the
/// source tables are touched; the swap uses renames with a rollback log, so a
/// failure anywhere leaves the original data and topology available.
///
/// Relationship tables keep the endpoint kinds they were declared with.
/// Tables that never touch `Memory` are left completely untouched, and a
/// table mixing `Memory` with other endpoints is recreated with every
/// connection — the `Memory` side rebound to the rebuilt row, the other
/// side still bound by its own primary key. Anything the rebuild cannot
/// read or represent is refused loudly while the store is still untouched.
pub(in crate::store::ladybug) fn rebuild_memory_table_with_id_key(conn: &Connection) -> Result<()> {
    clear_rebuild_artifacts(conn)?;
    let source_columns = migration_column_specs(conn)?;
    let source_has_id = source_columns.iter().any(|(name, _)| name == "id");
    let mut columns = source_columns.clone();
    let id_index = if source_has_id {
        columns
            .iter()
            .position(|(name, _)| name == "id")
            .expect("source id column survives into the rebuilt schema")
    } else {
        // The id is synthesized from the source rows, so it is not a source
        // property and must not appear in the RETURN projection below.
        columns.insert(0, ("id".to_string(), "STRING".to_string()));
        0
    };
    for required in ["namespace", "metadata"] {
        if !columns.iter().any(|(name, _)| name == required) {
            columns.push((required.to_string(), "STRING".to_string()));
        }
    }
    let names: Vec<String> = columns.iter().map(|(name, _)| name.clone()).collect();
    let field_index = |name: &str| columns.iter().position(|(column, _)| column == name);
    // Project only properties that exist in the source. The synthesized id and
    // any newly added required columns have no source value to read; the former
    // is derived from namespace/content/metadata after the rows are collected.
    let projection: Vec<(String, usize)> = source_columns
        .iter()
        .map(|(name, _)| {
            let target = columns
                .iter()
                .position(|(column, _)| column == name)
                .expect("every source column survives into the rebuilt schema");
            (name.clone(), target)
        })
        .collect();
    let return_list = projection
        .iter()
        .map(|(name, _)| format!("m.{name}"))
        .collect::<Vec<_>>()
        .join(", ");
    let source_id_position = if source_has_id {
        projection.iter().position(|(name, _)| name == "id")
    } else {
        None
    };
    let mut stored: Vec<(Option<String>, Vec<Option<String>>)> = Vec::new();
    for row in conn.query(&format!("MATCH (m:Memory) RETURN {return_list}"))? {
        let row = row.row_result()?;
        let legacy_id =
            source_id_position.and_then(|position| migration_value_string(row.get(position)));
        let mut literals = vec![None; columns.len()];
        for (position, (_, target)) in projection.iter().enumerate() {
            literals[*target] = migration_literal(row.get(position));
        }
        stored.push((legacy_id, literals));
    }
    // A derived id must not depend on the engine's scan order.
    stored.sort_by(|left, right| left.1.cmp(&right.1));

    let mut source_map: HashMap<String, String> = HashMap::new();
    let mut used: HashSet<String> = HashSet::new();
    for (legacy_id, literals) in stored.iter_mut() {
        // Key the row by its source-owned values only. Synthesized id and
        // newly added namespace/metadata have no source counterpart and must
        // not take part in the key used by the edge scan.
        let source_values: Vec<Option<String>> = projection
            .iter()
            .map(|(_, target)| literals[*target].clone())
            .collect();
        let row_key = migration_row_key(&source_values);
        let raw = |name: &str| {
            field_index(name)
                .and_then(|index| literals.get(index))
                .and_then(|value| value.as_deref())
                .unwrap_or("")
        };
        let candidate = legacy_id.as_deref().unwrap_or_default();
        let base = if candidate.is_empty() {
            derived_legacy_id(raw("namespace"), raw("content"), raw("metadata"), 0)
        } else {
            candidate.to_string()
        };
        let mut new_id = base.clone();
        let mut occurrence = 1usize;
        while used.contains(&new_id) {
            new_id = if candidate.is_empty() {
                derived_legacy_id(
                    raw("namespace"),
                    raw("content"),
                    raw("metadata"),
                    occurrence,
                )
            } else {
                format!("{base}-copy{occurrence}")
            };
            occurrence += 1;
        }
        used.insert(new_id.clone());
        source_map.insert(row_key, new_id.clone());
        literals[id_index] = Some(format!("'{}'", escape_ladybug_string(&new_id)));
    }

    let width = source_columns.len();
    let mut relationships: Vec<RebuildRelTable> = Vec::new();
    let mut rel_tables: Vec<String> = Vec::new();
    for row in conn.query("CALL show_tables() RETURN *")? {
        let row = row.row_result()?;
        let Some(lbug::Value::String(name)) = row.get(1) else {
            continue;
        };
        let kind = match row.get(2) {
            Some(lbug::Value::String(kind)) => kind.to_ascii_lowercase(),
            _ => String::new(),
        };
        if kind.contains("rel") {
            rel_tables.push(name.clone());
        }
    }
    for table in &rel_tables {
        let connections = rel_table_connections(conn, table)?;
        if connections.is_empty() {
            anyhow::bail!(
                "relationship table {table} exposes no endpoint connections; \
                 refusing the rebuild with the store untouched"
            );
        }
        if !connections
            .iter()
            .any(|((source, destination), _)| source == "Memory" || destination == "Memory")
        {
            // No row of this table binds a Memory node, so nothing in it is
            // affected by the node-table swap. It must stay exactly as the
            // older binary left it: recreating it with Memory endpoints (or
            // renaming the original aside) would destroy its rows.
            tracing::info!(
                "relationship table {table} has no Memory endpoint; \
                 the rebuild leaves the table untouched"
            );
            continue;
        }
        let mut properties: Vec<(String, String)> = Vec::new();
        for row in conn.query(&format!("CALL table_info('{table}') RETURN *"))? {
            let row = row.row_result()?;
            let Some(lbug::Value::String(name)) = row.get(1) else {
                continue;
            };
            let ty = match row.get(2) {
                Some(lbug::Value::String(ty)) => ty.clone(),
                _ => "STRING".to_string(),
            };
            properties.push((name.clone(), ty));
        }
        let selects = properties
            .iter()
            .map(|(name, _)| format!("r.{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        let select = if selects.is_empty() {
            String::new()
        } else {
            format!(", {selects}")
        };
        let mut edges = Vec::new();
        for ((source, destination), (source_key, destination_key)) in &connections {
            // Scan each connection with the labels it actually declares: a
            // Memory endpoint is identified through every source property
            // (ids may be absent, NULL, or duplicated), an endpoint on
            // another node table through that table's own primary key.
            let source_is_memory = source == "Memory";
            let destination_is_memory = destination == "Memory";
            let source_projection = if source_is_memory {
                source_columns
                    .iter()
                    .map(|(name, _)| format!("a.{name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                format!("a.{source_key}")
            };
            let destination_projection = if destination_is_memory {
                source_columns
                    .iter()
                    .map(|(name, _)| format!("b.{name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                format!("b.{destination_key}")
            };
            let endpoint_query = format!("{source_projection}, {destination_projection}{select}");
            let source_width = if source_is_memory { width } else { 1 };
            let destination_width = if destination_is_memory { width } else { 1 };
            for row in conn.query(&format!(
                "MATCH (a:{source})-[r:{table}]->(b:{destination}) RETURN {endpoint_query}"
            ))? {
                let row = row.row_result()?;
                let from = if source_is_memory {
                    let values: Vec<Option<String>> = (0..source_width)
                        .map(|offset| migration_literal(row.get(offset)))
                        .collect();
                    RebuildEndpoint::Memory(
                        source_map
                            .get(&migration_row_key(&values))
                            .cloned()
                            .unwrap_or_else(|| {
                                migration_value_string(row.first()).unwrap_or_default()
                            }),
                    )
                } else {
                    RebuildEndpoint::Keyed {
                        table: source.clone(),
                        key: source_key.clone(),
                        literal: match migration_literal(row.first()) {
                            Some(literal) => literal,
                            None => anyhow::bail!(
                                "endpoint {source} of relationship table {table} has no \
                                 readable primary key; refusing the rebuild with the store \
                                 untouched"
                            ),
                        },
                    }
                };
                let to = if destination_is_memory {
                    let values: Vec<Option<String>> = (source_width
                        ..source_width + destination_width)
                        .map(|offset| migration_literal(row.get(offset)))
                        .collect();
                    RebuildEndpoint::Memory(
                        source_map
                            .get(&migration_row_key(&values))
                            .cloned()
                            .unwrap_or_else(|| {
                                migration_value_string(row.get(source_width)).unwrap_or_default()
                            }),
                    )
                } else {
                    RebuildEndpoint::Keyed {
                        table: destination.clone(),
                        key: destination_key.clone(),
                        literal: match migration_literal(row.get(source_width)) {
                            Some(literal) => literal,
                            None => anyhow::bail!(
                                "endpoint {destination} of relationship table {table} has no \
                                 readable primary key; refusing the rebuild with the store \
                                 untouched"
                            ),
                        },
                    }
                };
                let values = properties
                    .iter()
                    .enumerate()
                    .map(|(offset, (name, _))| {
                        (
                            name.clone(),
                            migration_literal(row.get(source_width + destination_width + offset)),
                        )
                    })
                    .collect();
                edges.push((from, to, values));
            }
        }
        let declarations = properties
            .iter()
            .map(|(name, ty)| format!("{name} {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        let scratch_connections = connections
            .iter()
            .map(|((source, destination), _)| {
                (
                    if source == "Memory" {
                        REBUILD_NODE_TABLE.to_string()
                    } else {
                        source.clone()
                    },
                    if destination == "Memory" {
                        REBUILD_NODE_TABLE.to_string()
                    } else {
                        destination.clone()
                    },
                )
            })
            .collect();
        relationships.push(RebuildRelTable {
            table: table.clone(),
            connections: scratch_connections,
            declarations,
            edges,
        });
    }

    // Build the replacement under scratch names. Nothing here can affect the
    // source tables: a failure simply leaves the legacy store as it was.
    let ddl = format!(
        "CREATE NODE TABLE {REBUILD_NODE_TABLE} ({}, PRIMARY KEY (id))",
        columns
            .iter()
            .map(|(name, ty)| format!("{name} {ty}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    // Every scratch name is preflighted BEFORE the ledger claims it: recording a
    // pre-existing user table as scratch would make recovery drop it (#M4).
    let mut scratch_names = vec![REBUILD_NODE_TABLE.to_string()];
    scratch_names.extend(
        relationships
            .iter()
            .map(|rel| rebuild_rel_table(&rel.table)),
    );
    ensure_artifact_names_free(conn, scratch_names, "scratch")?;
    // Record the scratch names BEFORE the engine creates them: a crash between
    // the DDL and its ledger row would leave an unowned artifact behind, and
    // recovery can safely skip a recorded name that was never created (#5).
    record_rebuild_artifact(conn, REBUILD_NODE_TABLE, "Memory", "scratch")?;
    conn.query(&ddl)?;

    for (_, literals) in &stored {
        let assignments = names
            .iter()
            .zip(literals.iter())
            .filter_map(|(name, value)| value.as_ref().map(|value| format!("{name}: {value}")))
            .collect::<Vec<_>>()
            .join(", ");
        conn.query(&format!("CREATE (:{REBUILD_NODE_TABLE} {{{assignments}}})"))?;
    }
    for rel in &relationships {
        // The scratch group keeps every declared connection, with `Memory`
        // rewritten to the scratch node table; the rename swap restores the
        // original endpoint names with it.
        let connections = rel
            .connections
            .iter()
            .map(|(source, destination)| format!("FROM {source} TO {destination}"))
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if rel.declarations.is_empty() {
            String::new()
        } else {
            format!(", {}", rel.declarations)
        };
        let scratch = rebuild_rel_table(&rel.table);
        record_rebuild_artifact(conn, &scratch, &rel.table, "scratch")?;
        conn.query(&format!(
            "CREATE REL TABLE {scratch} ({connections}{suffix})"
        ))?;
        for (from, to, values) in &rel.edges {
            let from_pattern = from.pattern("a");
            let to_pattern = to.pattern("b");
            let assignments = values
                .iter()
                .filter_map(|(name, value)| value.as_ref().map(|value| format!("{name}: {value}")))
                .collect::<Vec<_>>()
                .join(", ");
            let props = if assignments.is_empty() {
                String::new()
            } else {
                format!(" {{{assignments}}}")
            };
            conn.query(&format!(
                "MATCH {from_pattern}, {to_pattern} CREATE (a)-[:{scratch}{props}]->(b)"
            ))?;
        }
    }

    // Validate the complete replacement before touching the source.
    let source_rows = stored.len();
    let rebuilt_rows = migration_node_count(conn, REBUILD_NODE_TABLE)?;
    if rebuilt_rows != source_rows {
        anyhow::bail!(
            "legacy rebuild copied {rebuilt_rows} of {source_rows} rows; original table left intact"
        );
    }
    for rel in &relationships {
        let copied = migration_rel_count(conn, &rebuild_rel_table(&rel.table))?;
        if copied != rel.edges.len() {
            anyhow::bail!(
                "legacy rebuild copied {copied} of {} {} edges; original tables left intact",
                rel.edges.len(),
                rel.table
            );
        }
    }

    // Rename swap: originals are renamed aside (never dropped first), then the
    // validated scratch tables take their names. Any error undoes every rename.
    // The ledger is written BEFORE the first rename: a crash inside the swap
    // must leave enough evidence for recovery to roll the whole migration back
    // (absent `committed`) or to finish the cleanup (sentinel present).
    let mut renames = RenameLog::new();
    let swap = (|| -> Result<()> {
        // Every backup name is preflighted before the ledger claims it: a
        // user-owned `Memory__legacy408`/`<rel>__legacy408` would otherwise be
        // renamed aside and later dropped or swapped over the real table (#M4).
        let mut backup_names = vec![LEGACY_NODE_TABLE.to_string()];
        backup_names.extend(relationships.iter().map(|rel| legacy_rel_table(&rel.table)));
        ensure_artifact_names_free(conn, backup_names, "backup")?;
        record_rebuild_artifact(conn, REBUILD_COMMIT_SENTINEL, "Memory", "swapping")?;
        record_rebuild_artifact(conn, LEGACY_NODE_TABLE, "Memory", "backup")?;
        for rel in &relationships {
            record_rebuild_artifact(conn, &legacy_rel_table(&rel.table), &rel.table, "backup")?;
        }
        renames.apply(conn, "Memory", LEGACY_NODE_TABLE)?;
        for rel in &relationships {
            renames.apply(conn, &rel.table, &legacy_rel_table(&rel.table))?;
        }
        renames.apply(conn, REBUILD_NODE_TABLE, "Memory")?;
        for rel in &relationships {
            renames.apply(conn, &rebuild_rel_table(&rel.table), &rel.table)?;
        }
        if fault_injected!(RebuildAfterSwap) {
            anyhow::bail!("injected fault: the rebuild swap fails after its renames");
        }
        if migration_node_count(conn, "Memory")? != source_rows {
            anyhow::bail!("post-swap node count differs from the legacy source");
        }
        for rel in &relationships {
            if migration_rel_count(conn, &rel.table)? != rel.edges.len() {
                anyhow::bail!(
                    "post-swap {} edge count differs from the legacy source",
                    rel.table
                );
            }
        }
        // Every replacement is swapped in and validated: from here recovery
        // must keep these tables and only discard the backups.
        record_rebuild_artifact(conn, REBUILD_COMMIT_SENTINEL, "Memory", "committed")?;
        Ok(())
    })();
    if let Err(error) = swap {
        renames.rollback(conn);
        return Err(error);
    }

    // Backups are retired once the swapped-in tables pass validation. A
    // failure here leaves harmless archived catalogs, not a broken store.
    for rel in &relationships {
        let backup = legacy_rel_table(&rel.table);
        if let Err(error) = retire_artifact(conn, &backup) {
            tracing::warn!("legacy backup relationship table {backup} still present: {error}");
        }
    }
    if let Err(error) = retire_artifact(conn, LEGACY_NODE_TABLE) {
        tracing::warn!("legacy backup node table still present: {error}");
    }
    conn.query(&format!("MATCH (a:{REBUILD_STATE_TABLE}) DETACH DELETE a"))?;
    Ok(())
}
