use super::*;
use serde_json::json;
use std::path::Path;

const DIMS: usize = 4;

fn seed_config() -> SystemConfig {
    SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true)
}

/// Create the legacy database exactly as an older binary would have left
/// it: raw DDL, raw rows, no store-open migration involved.
fn seed(path: &Path, ddl: &str, statements: &[&str]) {
    let db = Database::new(path, seed_config()).expect("seed database opens");
    let conn = Connection::new(&db).expect("seed connection opens");
    conn.query(ddl).expect("seed schema");
    for statement in statements {
        conn.query(statement).expect("seed statement");
    }
    drop(conn);
    drop(db);
}

fn memory_ddl(primary_key: &str) -> String {
    format!(
            "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{DIMS}], name STRING, PRIMARY KEY({primary_key}))"
        )
}

fn memory_ddl_without_namespace() -> String {
    format!(
            "CREATE NODE TABLE Memory (id STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{DIMS}], name STRING, PRIMARY KEY(id))"
        )
}

fn rel_table_ddl() -> &'static str {
    "CREATE REL TABLE RELATES_TO (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)"
}

/// The `location` an older binary would have written for `id` in
/// `namespace`: the bare logical path for a namespaced row and the id
/// itself for a `NULL`-namespace row. This mirrors `ingest.rs`, where a
/// qualified id carries a bare location (`alpha::src/main.rs` has location
/// `src/main.rs`); the distinction is what lets identity classification
/// (`#11`) tell a qualified row from a bare path that begins with `ns::`.
fn row_location(id: &str, namespace: Option<&str>) -> String {
    namespace
        .map(|ns| logical_path_in_namespace(id, ns).to_string())
        .unwrap_or_else(|| id.to_string())
}

fn insert_row_with_location(
    id: &str,
    namespace: Option<&str>,
    metadata: &str,
    location: &str,
) -> String {
    let namespace = namespace
        .map(|ns| format!(", namespace: '{}'", escape_ladybug_string(ns)))
        .unwrap_or_default();
    format!(
            "CREATE (:Memory {{id: '{}'{namespace}, content: 'content-{}', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: '{}', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-{}'}})",
            escape_ladybug_string(id),
            escape_ladybug_string(id),
            escape_ladybug_string(location),
            escape_ladybug_string(metadata),
            escape_ladybug_string(id),
        )
}

fn insert_row(id: &str, namespace: Option<&str>, metadata: &str) -> String {
    insert_row_with_location(id, namespace, metadata, &row_location(id, namespace))
}

/// A seeded row carrying explicit `content`, so a test can tell two rows
/// with different ids apart after a write.
fn insert_row_with_content(
    id: &str,
    namespace: Option<&str>,
    location: &str,
    content: &str,
) -> String {
    let namespace = namespace
        .map(|ns| format!(", namespace: '{}'", escape_ladybug_string(ns)))
        .unwrap_or_default();
    format!(
            "CREATE (:Memory {{id: '{}'{namespace}, content: '{}', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: '{}', location_lines: '', metadata: '{{}}', embedding: [0.0,0.0,0.0,0.0], name: 'n-{}'}})",
            escape_ladybug_string(id),
            escape_ladybug_string(content),
            escape_ladybug_string(location),
            escape_ladybug_string(id),
        )
}

fn insert_row_as(id: &str, namespace: Option<&str>, metadata: &str, user_id: &str) -> String {
    let location = row_location(id, namespace);
    let namespace = namespace
        .map(|ns| format!(", namespace: '{}'", escape_ladybug_string(ns)))
        .unwrap_or_default();
    format!(
            "CREATE (:Memory {{id: '{}'{namespace}, content: 'content-{}', user_id: '{}', memory_type: 'file', agent_name: 'unknown', location: '{}', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-{}'}})",
            escape_ladybug_string(id),
            escape_ladybug_string(id),
            escape_ladybug_string(user_id),
            escape_ladybug_string(&location),
            escape_ladybug_string(metadata),
            escape_ladybug_string(id),
        )
}

/// Seed a pre-existing bare legacy row after the store is already open.
/// `upsert` is a current-binary write and must never manufacture a legacy
/// fixture: the row here is exactly what an older binary left behind.
async fn seed_legacy_row(store: &LadybugStore, id: &str, namespace: &str) {
    // A bare legacy row is written straight into the engine, exactly as an
    // older binary left it: no embedding or name column, and the id stays
    // unqualified inside its namespace.
    let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: 'content-{}', user_id: 'auto-ingestor', memory_type: 'file', agent_name: '', location: '', location_lines: '', metadata: '{{}}'}})",
            escape_ladybug_string(id),
            escape_ladybug_string(namespace),
            escape_ladybug_string(id),
        );
    store
        .with_conn(move |conn| {
            conn.query(&query)?;
            Ok(())
        })
        .await
        .expect("seed the legacy row");
}

fn open(path: &Path) -> LadybugStore {
    LadybugStore::for_testing(path, DIMS).expect("legacy store opens")
}
async fn count_memory(store: &LadybugStore, predicate: &str) -> i64 {
    let query = format!("MATCH (m:Memory) WHERE {predicate} RETURN count(m)");
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::Int64(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1))
        })
        .await
        .expect("count query")
}

async fn stored_namespace(store: &LadybugStore, id: &str) -> Option<String> {
    let id = id.to_string();
    store
        .with_conn(move |conn| {
            let query = format!(
                "MATCH (m:Memory) WHERE m.id = '{}' RETURN m.namespace",
                escape_ladybug_string(&id)
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(ns)) => Some(ns.clone()),
                    _ => None,
                }))
        })
        .await
        .expect("namespace query")
}

async fn stored_metadata(store: &LadybugStore, id: &str) -> Option<String> {
    let id = id.to_string();
    store
        .with_conn(move |conn| {
            let query = format!(
                "MATCH (m:Memory) WHERE m.id = '{}' RETURN m.metadata",
                escape_ladybug_string(&id)
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(metadata)) => Some(metadata.clone()),
                    _ => None,
                }))
        })
        .await
        .expect("metadata query")
}

async fn edge_count(store: &LadybugStore) -> i64 {
    store
        .with_conn(move |conn| {
            let mut rows = conn.query("MATCH ()-[r:RELATES_TO]->() RETURN count(r)")?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::Int64(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1))
        })
        .await
        .expect("edge count query")
}

async fn alias_count(store: &LadybugStore) -> i64 {
    store
        .with_conn(|conn| {
            let mut rows = conn.query("MATCH (a:LegacyIdAlias) RETURN count(a)")?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::Int64(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1))
        })
        .await
        .expect("alias count query")
}

async fn alias_target(store: &LadybugStore, canonical_id: &str) -> Option<String> {
    let canonical_id = canonical_id.to_string();
    store
        .with_conn(move |conn| {
            let query = format!(
                "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) RETURN a.id",
                escape_ladybug_string(&canonical_id)
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(id)) => Some(id.clone()),
                    _ => None,
                }))
        })
        .await
        .expect("alias query")
}

async fn table_exists(store: &LadybugStore, table: &'static str) -> bool {
    store
        .with_conn(move |conn| {
            Ok(conn
                .query(&format!("CALL table_info('{table}') RETURN *"))
                .is_ok())
        })
        .await
        .expect("table_info query")
}

/// The durable state the alias leg recorded for itself (`#17`).
async fn alias_migration_state(store: &LadybugStore) -> Option<String> {
    store
        .with_conn(|conn| {
            let query = format!(
                "MATCH (s:{} {{id: '{}'}}) RETURN s.state LIMIT 1",
                ALIAS_MIGRATION_STATE_TABLE,
                escape_ladybug_string(ALIAS_MIGRATION_SENTINEL_ID)
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(state)) => Some(state.clone()),
                    _ => None,
                }))
        })
        .await
        .expect("alias migration state query")
}

/// The durable eligibility state the NULL-namespace leg recorded for itself
/// (PR #485 review, `PRRT_kwDOSGVZFM69QU8y`).
async fn namespace_recovery_state(store: &LadybugStore) -> Option<String> {
    store
        .with_conn(|conn| {
            let query = format!(
                "MATCH (s:{} {{id: '{}'}}) RETURN s.state LIMIT 1",
                NAMESPACE_RECOVERY_STATE_TABLE,
                escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(state)) => Some(state.clone()),
                    _ => None,
                }))
        })
        .await
        .expect("namespace recovery state query")
}

/// The eligibility evidence the NULL-namespace leg recorded for itself.
async fn namespace_recovery_payload(store: &LadybugStore) -> Option<String> {
    store
        .with_conn(|conn| {
            let query = format!(
                "MATCH (s:{} {{id: '{}'}}) RETURN s.payload LIMIT 1",
                NAMESPACE_RECOVERY_STATE_TABLE,
                escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(payload)) => Some(payload.clone()),
                    _ => None,
                }))
        })
        .await
        .expect("namespace recovery payload query")
}

/// The chunk rows the NULL-namespace ledger holds, sorted by their parsed
/// index, as `(index, payload)`.
async fn namespace_recovery_chunk_rows(store: &LadybugStore) -> Vec<(usize, String)> {
    store
        .with_conn(|conn| {
            let query = format!(
                "MATCH (s:{}) WHERE s.id <> '{}' RETURN s.id, s.payload",
                NAMESPACE_RECOVERY_STATE_TABLE,
                escape_ladybug_string(NAMESPACE_RECOVERY_SENTINEL_ID)
            );
            let mut chunks: Vec<(usize, String)> = Vec::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                let id = migration_value_string(row.first()).unwrap_or_default();
                let payload = migration_value_string(row.get(1)).unwrap_or_default();
                chunks.push((
                    namespace_recovery_chunk_index(&id).expect("a ledger chunk row id"),
                    payload,
                ));
            }
            chunks.sort_by_key(|(index, _)| *index);
            Ok(chunks)
        })
        .await
        .expect("namespace recovery chunk query")
}

/// The declared endpoint kinds of a relationship table, as the engine
/// catalog reports them: one `(source, destination)` pair per connection.
async fn rel_endpoints(store: &LadybugStore, table: &str) -> Vec<(String, String)> {
    let table = table.to_string();
    store
        .with_conn(move |conn| {
            let rows = conn.query(&format!("CALL show_connection('{table}') RETURN *"))?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                if let (Some(lbug::Value::String(source)), Some(lbug::Value::String(destination))) =
                    (row.first(), row.get(1))
                {
                    out.push((source.clone(), destination.clone()));
                }
            }
            Ok(out)
        })
        .await
        .expect("show_connection query")
}

fn row_payload(content: &str) -> MemoryPayload {
    MemoryPayload {
        content: content.to_string(),
        user_id: "auto-ingestor".to_string(),
        memory_type: "file".to_string(),
        agent_name: Some("unknown".to_string()),
        location: "src/main.rs".to_string(),
        location_lines: String::new(),
        metadata: json!({}),
    }
}

#[test]
fn the_primary_key_decision_reads_the_id_flag() {
    let keyed_on_id = vec![
        ColumnInfo {
            name: "id".to_string(),
            is_primary_key: true,
        },
        ColumnInfo {
            name: "namespace".to_string(),
            is_primary_key: false,
        },
    ];
    assert!(!needs_primary_key_rebuild(&keyed_on_id));
    assert!(needs_primary_key_rebuild(&[
        ColumnInfo {
            name: "id".to_string(),
            is_primary_key: false,
        },
        ColumnInfo {
            name: "name".to_string(),
            is_primary_key: true,
        },
    ]));
    assert!(needs_primary_key_rebuild(&[ColumnInfo {
        name: "name".to_string(),
        is_primary_key: true,
    }]));
    assert!(needs_primary_key_rebuild(&[
        ColumnInfo {
            name: "id".to_string(),
            is_primary_key: true,
        },
        ColumnInfo {
            name: "name".to_string(),
            is_primary_key: true,
        },
    ]));
}

#[tokio::test]
async fn a_legacy_row_without_namespace_is_recovered_from_its_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "legacy-file",
            None,
            r#"{"namespace":"alpha","kept":"yes"}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("a legacy store opens");

    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert!(!report.pk_rebuilt);
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 0);
    assert_eq!(report.skipped_reason, None);

    let (_, payload) = store
        .get("alpha", "legacy-file")
        .await
        .expect("row lookup")
        .expect("row recovered into the metadata namespace");
    assert_eq!(payload.metadata["namespace"], json!("alpha"));
    assert_eq!(payload.metadata["kept"], json!("yes"));
}

#[tokio::test]
async fn a_row_with_no_recoverable_namespace_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, r#"{"kept":1}"#)],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("quarantine never blocks open");

    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 1);

    assert_eq!(
        stored_namespace(&store, "orphan-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    let (_, payload) = store
        .get_quarantined("orphan-row")
        .await
        .expect("quarantined row lookup")
        .expect("quarantined row still exists");
    assert_eq!(payload.metadata["kept"], json!(1));
    assert_eq!(
        payload.metadata["quarantine"]["reason"],
        json!("unrecoverable_namespace")
    );
}

#[tokio::test]
async fn neither_null_namespace_recovery_nor_quarantine_blocks_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("recoverable", None, r#"{"namespace":"beta"}"#),
            &insert_row("orphan-row", None, "{}"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("open completes");
    let report = store.last_migration_report().expect("migration report");
    // Issue #408: the metadata-named row is restored to `beta`; only the
    // row with no recoverable namespace is quarantined.
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 1);
    assert_eq!(report.skipped_reason, None);

    assert_eq!(count_memory(&store, "m.namespace IS NOT NULL").await, 2);
    assert_eq!(count_memory(&store, "m.namespace = 'beta'").await, 1);
    assert_eq!(
        count_memory(&store, &format!("m.namespace = '{QUARANTINE_NAMESPACE}'")).await,
        1
    );
}

#[tokio::test]
async fn a_legacy_primary_key_table_is_rebuilt_keyed_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("name"),
        &[&insert_row("legacy-file", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("the store opens");
    let report = store.last_migration_report().expect("migration report");
    assert!(report.pk_rebuilt, "the legacy key was rebuilt");
    assert_eq!(report.skipped_reason, None);
    drop(store);

    let db = Database::new(&db, seed_config()).expect("reopen the rebuilt store");
    let conn = Connection::new(&db).expect("connection");
    let mut pk_columns = Vec::new();
    for row in conn
        .query("CALL table_info('Memory') RETURN *")
        .expect("table_info")
    {
        let row = row.row_result().expect("table_info row");
        let name = match row.get(1) {
            Some(lbug::Value::String(name)) => name.clone(),
            _ => continue,
        };
        let is_pk = matches!(row.get(4), Some(lbug::Value::Bool(true)));
        if is_pk {
            pk_columns.push(name);
        }
    }
    assert_eq!(pk_columns, vec!["id".to_string()]);
    let mut count = conn
        .query("MATCH (m:Memory) RETURN count(m)")
        .expect("count");
    let row_count = count
        .next()
        .map(|row| row.row_result())
        .transpose()
        .expect("count row")
        .and_then(|row| match row.first() {
            Some(lbug::Value::Int64(n)) => Some(*n),
            _ => None,
        });
    assert_eq!(row_count, Some(1));
}

/// The rebuild must preserve relationship topology. Scratch tables are
/// built and counted before the rename swap, so edges survive and no
/// migration scratch catalog is left behind.
#[tokio::test]
async fn a_legacy_primary_key_rebuild_preserves_edges() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl("name"),
            &[
                rel_table_ddl(),
                &insert_row("src/main.rs", Some("alpha"), "{}"),
                &insert_row("src/lib.rs", Some("alpha"), "{}"),
                "MATCH (a:Memory {id: 'src/main.rs'}), (b:Memory {id: 'src/lib.rs'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)",
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert!(report.pk_rebuilt, "the legacy key was rebuilt");
    assert_eq!(report.skipped_reason, None);
    assert_eq!(count_memory(&store, "true").await, 2);
    assert_eq!(edge_count(&store).await, 1, "edges survive the swap");
}

/// A relationship whose endpoints are not `Memory` nodes must survive the
/// legacy primary-key rebuild untouched. Recreating every relationship
/// table with `Memory` endpoints (or scanning it with `Memory` labels)
/// made such rows disappear and could stop the open outright; the
/// endpoint kinds an older binary declared are part of the store's data.
#[tokio::test]
async fn a_legacy_primary_key_rebuild_preserves_non_memory_relationships() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl("name"),
            &[
                "CREATE NODE TABLE Task (task_id STRING, title STRING, PRIMARY KEY (task_id))",
                "CREATE REL TABLE TaskDependsOn (FROM Task TO Task, reason STRING)",
                &insert_row("src/main.rs", Some("alpha"), "{}"),
                "CREATE (:Task {task_id: 'T-101', title: 'first'})",
                "CREATE (:Task {task_id: 'T-102', title: 'second'})",
                "MATCH (a:Task {task_id: 'T-101'}), (b:Task {task_id: 'T-102'}) CREATE (a)-[:TaskDependsOn {reason: 'blocks'}]->(b)",
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert!(report.pk_rebuilt, "the legacy key was rebuilt");
    assert_eq!(report.skipped_reason, None);

    let edges: Vec<(String, String, String)> = store
        .with_conn(|conn| {
            let rows = conn.query(
                "MATCH (a:Task)-[r:TaskDependsOn]->(b:Task) RETURN a.task_id, b.task_id, r.reason",
            )?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                if let (
                    Some(lbug::Value::String(from)),
                    Some(lbug::Value::String(to)),
                    Some(lbug::Value::String(reason)),
                ) = (row.first(), row.get(1), row.get(2))
                {
                    out.push((from.clone(), to.clone(), reason.clone()));
                }
            }
            Ok(out)
        })
        .await
        .expect("task dependency query");
    assert_eq!(
        edges,
        vec![(
            "T-101".to_string(),
            "T-102".to_string(),
            "blocks".to_string()
        )],
        "the Task -> Task row survives with its endpoints and properties"
    );
    assert_eq!(
        rel_endpoints(&store, "TaskDependsOn").await,
        vec![("Task".to_string(), "Task".to_string())],
        "the declared endpoint kinds are not rewritten to Memory"
    );
}

/// A relationship with a `Memory` endpoint and a non-`Memory` endpoint
/// must survive the rebuild in both orientations: the Memory side rebinds
/// to the rebuilt row's id, the other endpoint keeps its own primary
/// key, and the relationship's properties stay attached.
#[tokio::test]
async fn a_legacy_primary_key_rebuild_preserves_mixed_memory_relationships() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl("name"),
            &[
                "CREATE NODE TABLE Task (task_id STRING, title STRING, PRIMARY KEY (task_id))",
                "CREATE REL TABLE TaskMention (FROM Memory TO Task, FROM Task TO Memory, source STRING)",
                &insert_row("src/main.rs", Some("alpha"), "{}"),
                "CREATE (:Task {task_id: 'T-101', title: 'first'})",
                "MATCH (a:Memory {name: 'n-src/main.rs'}), (b:Task {task_id: 'T-101'}) CREATE (a)-[:TaskMention {source: 'alpha'}]->(b)",
                "MATCH (a:Task {task_id: 'T-101'}), (b:Memory {name: 'n-src/main.rs'}) CREATE (a)-[:TaskMention {source: 'beta'}]->(b)",
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert!(report.pk_rebuilt, "the legacy key was rebuilt");
    assert_eq!(report.skipped_reason, None);

    let memory_first: Vec<(String, String, String)> = store
        .with_conn(|conn| {
            let rows = conn.query(
                "MATCH (a:Memory)-[r:TaskMention]->(b:Task) RETURN a.id, b.task_id, r.source",
            )?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                if let (
                    Some(lbug::Value::String(id)),
                    Some(lbug::Value::String(task)),
                    Some(lbug::Value::String(source)),
                ) = (row.first(), row.get(1), row.get(2))
                {
                    out.push((id.clone(), task.clone(), source.clone()));
                }
            }
            Ok(out)
        })
        .await
        .expect("memory-to-task query");
    assert_eq!(
        memory_first,
        vec![(
            "src/main.rs".to_string(),
            "T-101".to_string(),
            "alpha".to_string()
        )],
        "the Memory -> Task row rebinds to the rebuilt Memory row"
    );

    let task_first: Vec<(String, String, String)> = store
        .with_conn(|conn| {
            let rows = conn.query(
                "MATCH (a:Task)-[r:TaskMention]->(b:Memory) RETURN a.task_id, b.id, r.source",
            )?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                if let (
                    Some(lbug::Value::String(task)),
                    Some(lbug::Value::String(id)),
                    Some(lbug::Value::String(source)),
                ) = (row.first(), row.get(1), row.get(2))
                {
                    out.push((task.clone(), id.clone(), source.clone()));
                }
            }
            Ok(out)
        })
        .await
        .expect("task-to-memory query");
    assert_eq!(
        task_first,
        vec![(
            "T-101".to_string(),
            "src/main.rs".to_string(),
            "beta".to_string()
        )],
        "the Task -> Memory row rebinds to the rebuilt Memory row"
    );

    let mut endpoints = rel_endpoints(&store, "TaskMention").await;
    endpoints.sort();
    assert_eq!(
        endpoints,
        vec![
            ("Memory".to_string(), "Task".to_string()),
            ("Task".to_string(), "Memory".to_string()),
        ],
        "both declared orientations survive the rebuild"
    );
}

#[test]
fn a_derived_legacy_id_is_stable_and_namespace_scoped() {
    let a = derived_legacy_id("alpha", "content", "metadata", 0);
    let b = derived_legacy_id("alpha", "content", "metadata", 0);
    let other = derived_legacy_id("beta", "content", "metadata", 0);
    let next = derived_legacy_id("alpha", "content", "metadata", 1);
    assert_eq!(
        a, b,
        "the derived id is deterministic, not scan-order based"
    );
    assert_ne!(a, other, "namespace is part of the identity");
    assert_ne!(a, next, "duplicate occurrences get distinct ids");
    assert!(a.starts_with("derived-"));
}

/// A legacy table with no `id` property at all: the synthetic id must be
/// derived after reading only the properties the source actually has.
#[tokio::test]
async fn a_legacy_table_without_an_id_column_gets_derived_ids() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let ddl = format!(
            "CREATE NODE TABLE Memory (namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{DIMS}], name STRING, PRIMARY KEY(name))"
        );
    let legacy_row = |name: &str| {
        format!(
                "CREATE (:Memory {{namespace: 'alpha', content: 'content-{name}', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/main.rs', location_lines: '', metadata: 'legacy-meta', embedding: [0.0,0.0,0.0,0.0], name: '{name}'}})"
            )
    };
    seed(&db, &ddl, &[&legacy_row("first"), &legacy_row("second")]);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert!(report.pk_rebuilt, "the id-less table was rebuilt");
    assert_eq!(report.skipped_reason, None);
    assert_eq!(count_memory(&store, "true").await, 2);

    let ids: Vec<String> = store
        .with_conn(|conn| {
            let mut ids = Vec::new();
            for row in conn.query("MATCH (m:Memory) RETURN m.id")? {
                let row = row.row_result()?;
                if let Some(lbug::Value::String(id)) = row.first() {
                    ids.push(id.clone());
                }
            }
            Ok(ids)
        })
        .await
        .expect("id query");
    assert_eq!(ids.len(), 2);
    assert!(
        ids.iter().all(|id| id.starts_with("derived-")),
        "ids are derived from the source rows: {ids:?}"
    );
    assert_ne!(ids[0], ids[1], "distinct content yields distinct ids");
}

/// Identity is structural, not provenance-based: a legacy bare row written
/// by an older binary with a different user_id still owns its qualified
/// identity and must be aliased. Qualified/current rows are never aliased.
#[tokio::test]
async fn a_legacy_bare_row_with_an_older_user_id_is_aliased() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_as("src/main.rs", Some("alpha"), "{}", "older-binary"),
            &insert_row_as("alpha::src/lib.rs", Some("alpha"), "{}", "older-binary"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.aliases_recorded, 1);
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "the older bare row owns its qualified identity"
    );
    assert!(
        alias_target(&store, "alpha::src/lib.rs").await.is_none(),
        "a qualified row is already current and is not aliased"
    );
}

#[tokio::test]
async fn a_legacy_bare_id_is_found_by_identity_after_migration_not_duplicated() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                rel_table_ddl(),
                &insert_row("src/main.rs", Some("alpha"), "{}"),
                &insert_row("src/lib.rs", Some("alpha"), "{}"),
                "MATCH (a:Memory {id: 'src/main.rs'}), (b:Memory {id: 'src/lib.rs'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)",
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.aliases_recorded, 2);
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("re-ingesting the qualified id updates the legacy row");

    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the qualified id must not create a duplicate row"
    );
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("legacy row lookup")
        .expect("the legacy row is updated in place");
    assert_eq!(payload.content, "updated");
    let (_, aliased) = store
        .get("alpha", "alpha::7::src/main.rs")
        .await
        .expect("qualified lookup")
        .expect("the qualified id finds the aliased bare row");
    assert_eq!(
        aliased.content, "updated",
        "the aliased row is the one the qualified upsert wrote"
    );
    assert_eq!(edge_count(&store).await, 1, "edges survive the migration");
}

#[tokio::test]
async fn migration_is_skipped_on_an_unverified_recovery_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    store
        .init("alpha")
        .await
        .expect("recovery open still opens");

    let report = store.last_migration_report().expect("migration report");
    assert!(!report.run);
    assert_eq!(report.skipped_reason.as_deref(), Some("unverified_open"));
    assert_eq!(stored_namespace(&store, "orphan-row").await, None);
    assert!(!table_exists(&store, "LegacyIdAlias").await);
}

#[tokio::test]
async fn a_missing_namespace_column_is_added_and_a_scoped_id_recovers_its_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl_without_namespace(),
            &["CREATE (:Memory {id: 'gamma::3::src/lib.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/lib.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})"],
        );

    let store = open(&db);
    store.init("gamma").await.expect("open adds the column");

    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(
        stored_namespace(&store, "gamma::3::src/lib.rs")
            .await
            .as_deref(),
        Some("gamma")
    );
}

#[tokio::test]
async fn a_unique_qualified_match_recovers_a_bare_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/lib.rs", None, "{}"),
            &insert_row("delta::9::src/lib.rs", Some("delta"), "{}"),
        ],
    );

    let store = open(&db);
    store.init("delta").await.expect("unique match recovers");

    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        stored_namespace(&store, "src/lib.rs").await.as_deref(),
        Some("delta")
    );
}

#[tokio::test]
async fn migration_is_idempotent_across_two_opens() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("recoverable", None, r#"{"namespace":"alpha"}"#),
            &insert_row("alpha::9::recoverable", Some("alpha"), "{}"),
            &insert_row("bare-id", Some("alpha"), "{}"),
        ],
    );

    let first = open(&db);
    first.init("alpha").await.expect("first open migrates");
    let first_report = first.last_migration_report().expect("first report");
    assert_eq!(first_report.null_namespace_recovered, 1);
    assert_eq!(first_report.aliases_recorded, 1);
    drop(first);

    let second = open(&db);
    second
        .init("alpha")
        .await
        .expect("second open re-runs safely");
    let second_report = second.last_migration_report().expect("second report");
    assert!(second_report.run);
    assert_eq!(second_report.null_namespace_recovered, 0);
    assert_eq!(second_report.quarantined, 0);
    assert_eq!(second_report.aliases_recorded, 0);
    assert_eq!(second_report.skipped_reason, None);
    assert_eq!(count_memory(&second, "m.namespace IS NOT NULL").await, 3);
    assert_eq!(count_memory(&second, "m.namespace = 'alpha'").await, 3);
}

/// Fix 1 (`#408`): a staged generation's upsert keeps its generation-scoped
/// id even when the logical path was written by an older binary as a bare
/// id. Rewriting it to the live bare row would let `abort_generation` leave
/// the mutation behind, so the staged row must be its own row.
#[tokio::test]
async fn a_staged_generation_upsert_leaves_the_legacy_bare_row_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "the migration records the legacy row's canonical identity"
    );

    let generation = store.begin_generation("alpha", "docs").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("staged write"),
        )
        .await
        .expect("a staged upsert lands");

    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a staged write must not mutate the live legacy bare row"
    );
    assert!(
        store
            .get("alpha", &staged_id)
            .await
            .expect("staged lookup")
            .is_some(),
        "the staged row keeps its generation-scoped id"
    );

    store
        .abort_generation("alpha", "docs", generation)
        .await
        .expect("abort discards the staged generation");
    assert!(
        store
            .get("alpha", &staged_id)
            .await
            .expect("post-abort lookup")
            .is_none(),
        "abort removes the staged row"
    );
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup after abort")
        .expect("the legacy row survives the abort");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "the live bare row is untouched by the whole staged cycle"
    );
}

/// Fix 2 (`#451`): a `begin_generation` that lands after the pre-turn alias
/// resolution must not let that stale alias divert a staged write onto the
/// live bare row. The writer turn re-reads the marker and pins the scoped
/// id.
#[tokio::test]
async fn a_staging_marker_appearing_after_alias_resolution_keeps_the_scoped_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "the pre-turn lookup resolves the legacy alias"
    );

    let generation = 1;
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    let _faults = FaultGuard::arm(
        &store,
        &[fault_injection::Fault::StagingMarkerAfterAliasMatch],
    );
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("staged after race"),
        )
        .await
        .expect("the writer turn sees the fresh marker");

    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a marker that appeared after the alias lookup must not let the write"
    );
    let (_, staged) = store
        .get("alpha", &staged_id)
        .await
        .expect("staged lookup")
        .expect("the staged row keeps its scoped id");
    assert_eq!(staged.content, "staged after race");
}

/// Fix 2 (`#451`): a publication that repoints the alias after the caller
/// already read the old mapping must not send the write to the archived
/// bare row. The writer turn re-reads the alias and targets the new row.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_publication_repointing_the_alias_mid_upsert_writes_to_the_new_target() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "docs").await.unwrap();
    let scoped_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert(
            "alpha",
            &scoped_id,
            vec![0.0; DIMS],
            row_payload("published"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", "docs", generation)
        .await
        .unwrap();
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some(scoped_id.as_str()),
        "the publication repoints the alias at its own row"
    );

    // Simulate the racing upsert having already read the pre-publication
    // mapping (bare -> row) before its writer turn began.
    store
        .legacy_aliases
        .write()
        .unwrap()
        .insert("alpha::src/main.rs".to_string(), "src/main.rs".to_string());
    store.legacy_alias_epoch_loaded.store(
        store
            .legacy_alias_epoch
            .load(std::sync::atomic::Ordering::Acquire),
        std::sync::atomic::Ordering::Release,
    );
    store
        .legacy_aliases_loaded
        .store(true, std::sync::atomic::Ordering::Release);

    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("after race"),
        )
        .await
        .expect("the write turn re-reads the repointed alias");
    let (_, published) = store
        .get("alpha", &scoped_id)
        .await
        .expect("published row lookup")
        .expect("the published row is the new target");
    assert_eq!(
        published.content, "after race",
        "the write must land on the repointed target, not the stale one"
    );
    assert_eq!(
        count_memory(&store, "m.id = 'src/main.rs' AND m.namespace = 'alpha'").await,
        0,
        "the archived bare row is not recreated in the live namespace"
    );
}

/// Fix 2 (`#451`): the finalized write id gets one authoritative ownership
/// check. An alias that points at another namespace's row must be refused
/// at write time even though neither the raw nor canonical spelling exists
/// here.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_foreign_owned_alias_target_is_refused_at_write_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(dir.path().join("legacy.lbug"), DIMS).unwrap();
    store.init("alpha").await.unwrap();
    // The foreign row is written straight into the engine after the store
    // opened: a current-binary `upsert` refuses this spelling, and the
    // post-init schema has no `embedding`/`name` columns for it.
    seed_legacy_row(&store, "src/x.rs", "beta").await;
    store
            .with_conn(move |conn| {
                // `init` only creates this table on the legacy-migration path
                // (`migrate_legacy_store`), which a fresh store skips when it
                // creates `Memory` itself, so the fixture owns the DDL here.
                conn.query(
                    "CREATE NODE TABLE LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))",
                )?;
                conn.query(
                    "CREATE (:LegacyIdAlias {id: 'src/x.rs', namespace: 'alpha', canonical_id: 'alpha::src/x.rs'})",
                )?;
                Ok(())
            })
            .await
            .unwrap();
    store.invalidate_legacy_aliases();

    let error = store
        .upsert(
            "alpha",
            "alpha::src/x.rs",
            vec![0.0; DIMS],
            row_payload("foreign target"),
        )
        .await
        .expect_err("an alias into another namespace must be refused");
    assert!(
        error.to_string().contains("belongs to namespace 'beta'"),
        "unexpected error: {error}"
    );
    assert!(
        store
            .get("alpha", "alpha::src/x.rs")
            .await
            .unwrap()
            .is_none(),
        "a refused write must land nothing in this namespace"
    );
    let (_, beta) = store
        .get("beta", "src/x.rs")
        .await
        .unwrap()
        .expect("the foreign row is untouched");
    assert_eq!(beta.content, "content-src/x.rs");
}

/// A legacy identity bridge follows the generation that owns the path
/// now: gen 1 archives the bare row and repoints the qualified id at
/// itself, and a gen 2 re-ingest of the same path must repoint the
/// bridge again — never leave it frozen on a superseded generation.
#[tokio::test]
async fn a_superseded_legacy_id_repoints_to_each_new_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "the migration records the legacy row's canonical identity"
    );

    let first = store.begin_generation("alpha", "docs").await.unwrap();
    let first_id = crate::parser::ingest::generation_scoped_id("alpha", first, "src/main.rs");
    store
        .upsert("alpha", &first_id, vec![0.0; DIMS], row_payload("gen one"))
        .await
        .expect("stage gen 1");
    store
        .publish_generation("alpha", "docs", first)
        .await
        .expect("publish gen 1");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some(first_id.as_str()),
        "the bridge follows the generation that archived the bare row"
    );
    let (_, via_alias) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read")
        .expect("gen 1 row found through the bridge");
    assert_eq!(via_alias.content, "gen one");

    let second = store.begin_generation("alpha", "docs").await.unwrap();
    let second_id = crate::parser::ingest::generation_scoped_id("alpha", second, "src/main.rs");
    store
        .upsert("alpha", &second_id, vec![0.0; DIMS], row_payload("gen two"))
        .await
        .expect("stage gen 2");
    store
        .publish_generation("alpha", "docs", second)
        .await
        .expect("publish gen 2");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some(second_id.as_str()),
        "each new generation repoints the legacy bridge at its own row"
    );
    let (_, via_alias) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read")
        .expect("gen 2 row found through the bridge");
    assert_eq!(via_alias.content, "gen two");
}

/// A publication in a store no legacy bare row ever touched must not
/// fabricate an identity bridge: the staged row's own scoped id is the
/// identity, and a path-level alias would redirect live-generation reads
/// and foreign-surface writes onto it.
#[tokio::test]
async fn a_modern_publication_records_no_alias_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fresh.lbug");
    seed(&db, &memory_ddl("id"), &[]);

    let store = open(&db);
    store.init("alpha").await.expect("store opens");
    let generation = store.begin_generation("alpha", "docs").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("fresh write"),
        )
        .await
        .expect("stage the row");
    store
        .publish_generation("alpha", "docs", generation)
        .await
        .expect("publish");

    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await,
        None,
        "no legacy bare row existed, so no bridge is fabricated for the path"
    );
    let evidence_id = staged_id.clone();
    let fabricated_evidence = store
        .with_conn(move |conn| quarantined_superseded_row_exists(conn, generation, &evidence_id))
        .await
        .expect("quarantine evidence query");
    assert!(
        !fabricated_evidence,
        "a staged row with no legacy bare predecessor leaves no quarantine evidence"
    );
    assert!(
        store
            .get("alpha", &staged_id)
            .await
            .expect("staged lookup")
            .is_some(),
        "the row keeps its own generation-scoped identity"
    );
}

/// Fix 2 (`#408`): a transient alias-table read failure must not be cached
/// as an empty map. The next upsert retries the load and resolves the
/// legacy row instead of creating a duplicate.
#[tokio::test]
async fn a_transient_alias_load_failure_is_retried_on_the_next_upsert() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::SeqCst);

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("first attempt"),
        )
        .await
        .expect_err("a failed alias load must fail closed on the write");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "the failed load must not resolve the alias"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        1,
        "a failed load must not create a duplicate row"
    );

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("retried"),
        )
        .await
        .expect("the retry loads the alias");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup after retry")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "retried",
        "the retried load resolves the write onto the legacy row"
    );
}

/// Fix 3 (`#408`): when a scoped/canonical counterpart already owns the
/// identity, recording the bare row as its alias would divert a later
/// qualified re-ingest away from the scoped row. The alias is skipped.
#[tokio::test]
async fn a_scoped_counterpart_suppresses_the_legacy_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", Some("alpha"), "{}"),
            &insert_row("alpha::src/main.rs", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "the scoped counterpart already owns the canonical identity"
    );

    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("scoped update"),
        )
        .await
        .expect("the qualified upsert lands");

    let (_, scoped) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("scoped lookup")
        .expect("the scoped row exists");
    assert_eq!(scoped.content, "scoped update");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the bare row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "the bare row is not the alias target"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the qualified re-ingest updates the scoped row, no duplicate"
    );
}

/// Ambiguity quarantine (`#408`): a bare id whose only namespace evidence
/// is two different namespaces cannot be assigned to either, so it is
/// quarantined instead of guessed into one of them.
#[tokio::test]
async fn a_bare_id_matching_two_namespaces_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", None, "{}"),
            &insert_row("alpha::5::src/main.rs", Some("alpha"), "{}"),
            &insert_row("beta::5::src/main.rs", Some("beta"), "{}"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("an ambiguous bare id never blocks the open");

    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 1);
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .get(QUARANTINE_NAMESPACE, "src/main.rs")
            .await
            .expect("ordinary quarantine lookup is refused")
            .is_none(),
        "quarantine is reserved from ordinary reads"
    );
    assert!(
        store
            .get_quarantined("src/main.rs")
            .await
            .expect("recovery lookup")
            .is_some(),
        "the ambiguous row is still reachable through the recovery path"
    );
}

/// A metadata claim that contradicts trusted structural ownership must not
/// expose the row under the tenant it names.
#[tokio::test]
async fn a_conflicting_metadata_claim_is_quarantined_not_exposed_to_another_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::7::src/main.rs",
            None,
            r#"{"namespace":"beta"}"#,
            "src/main.rs",
        )],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 1);

    assert_eq!(
        stored_namespace(&store, "alpha::7::src/main.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(store
        .get("beta", "alpha::7::src/main.rs")
        .await
        .expect("beta lookup")
        .is_none());
    assert!(store
        .get_quarantined("alpha::7::src/main.rs")
        .await
        .expect("recovery lookup")
        .is_some());
}

/// Foreign-mesh provenance makes the row sovereign: recovery may not
/// rewrite its namespace or quarantine it.
#[tokio::test]
async fn a_protected_null_namespace_row_is_never_rewritten_or_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "imported-row",
            None,
            r#"{"namespace":"beta","mesh":{"origin":"foreign"}}"#,
        )],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 0);
    assert_eq!(stored_namespace(&store, "imported-row").await, None);
    assert_eq!(
        count_memory(&store, &format!("m.namespace = '{QUARANTINE_NAMESPACE}'")).await,
        0
    );
}

/// A protected NULL-namespace row whose scoped id corroborates the owner
/// named in metadata is recovered, but its metadata is left byte-identical.
#[tokio::test]
async fn a_protected_null_namespace_row_with_corroborated_owner_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let metadata = r#"{"namespace":"beta","mesh":{"origin":"foreign"},"kept":"yes"}"#;
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "beta::7::imported-row",
            None,
            metadata,
            "imported-row",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        stored_namespace(&store, "beta::7::imported-row")
            .await
            .as_deref(),
        Some("beta")
    );
    assert_eq!(
        stored_metadata(&store, "beta::7::imported-row")
            .await
            .as_deref(),
        Some(metadata),
        "recovery changes only the namespace, never protected metadata"
    );
}

/// A protected row whose structural owner contradicts its metadata claim
/// is left exactly where the older binary put it, not moved into either
/// tenant and not quarantined.
#[tokio::test]
async fn a_protected_null_namespace_row_with_conflicting_owner_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let metadata = r#"{"namespace":"beta","mesh":{"origin":"foreign"}}"#;
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::7::imported-row",
            None,
            metadata,
            "imported-row",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        stored_namespace(&store, "alpha::7::imported-row").await,
        None
    );
    assert_eq!(
        stored_metadata(&store, "alpha::7::imported-row")
            .await
            .as_deref(),
        Some(metadata)
    );
}

/// A crash between the two auto-committed renames must not make the store
/// look empty on the next open.
#[tokio::test]
async fn an_interrupted_primary_key_rebuild_is_resumed_on_the_next_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_ddl = memory_ddl("name").replace("TABLE Memory ", "TABLE Memory__legacy408 ");
    let ledger_ddl = "CREATE NODE TABLE RebuildState408 (artifact STRING, original STRING, phase STRING, PRIMARY KEY (artifact))";
    let scratch = "CREATE (:RebuildState408 {artifact: 'Memory__rebuild408', original: 'Memory', phase: 'scratch'})";
    let backup = "CREATE (:RebuildState408 {artifact: 'Memory__legacy408', original: 'Memory', phase: 'backup'})";
    let legacy_row =
        insert_row("legacy-file", Some("alpha"), "{}").replace("(:Memory", "(:Memory__legacy408");
    seed(
        &db,
        &legacy_ddl,
        &[ledger_ddl, scratch, backup, &legacy_row],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("interrupted rebuild recovers");
    let report = store.last_migration_report().expect("migration report");
    assert!(report.pk_rebuilt);
    assert_eq!(count_memory(&store, "true").await, 1);
    assert!(store
        .get("alpha", "legacy-file")
        .await
        .expect("recovered lookup")
        .is_some());
}

/// Cleanup now follows the migration ledger, never a name suffix.
#[tokio::test]
async fn a_user_table_with_a_rebuild_suffix_survives_a_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("name"),
        &[
            "CREATE NODE TABLE UserNotes__rebuild408 (id STRING, note STRING, PRIMARY KEY (id))",
            &insert_row("legacy-file", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(store.last_migration_report().expect("report").pk_rebuilt);
    assert!(
        table_exists(&store, "UserNotes__rebuild408").await,
        "a user-owned table is never dropped because of its name"
    );
}

/// Duplicate legacy ids must not collapse two distinct endpoints into one
/// rebuilt node.
#[tokio::test]
async fn duplicate_legacy_ids_map_each_row_to_its_own_edge_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let first = "CREATE (:Memory {id: 'dup', namespace: 'alpha', content: 'first', user_id: 'u', memory_type: 'file', agent_name: 'x', location: 'a', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'first'})";
    let second = "CREATE (:Memory {id: 'dup', namespace: 'alpha', content: 'second', user_id: 'u', memory_type: 'file', agent_name: 'x', location: 'b', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'second'})";
    seed(
            &db,
            &memory_ddl("name"),
            &[
                rel_table_ddl(),
                first,
                second,
                "MATCH (a:Memory {name: 'first'}), (b:Memory {name: 'second'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)",
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(edge_count(&store).await, 1);
    let endpoints: Vec<(String, String)> = store
        .with_conn(|conn| {
            let rows =
                conn.query("MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory) RETURN a.id, b.id")?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                if let (Some(lbug::Value::String(a)), Some(lbug::Value::String(b))) =
                    (row.first(), row.get(1))
                {
                    out.push((a.clone(), b.clone()));
                }
            }
            Ok(out)
        })
        .await
        .expect("endpoint query");
    assert_eq!(endpoints.len(), 1);
    assert_ne!(
        endpoints[0].0, endpoints[0].1,
        "each source row keeps its id"
    );
}

/// A protected canonical row keeps its identity but is never an alias
/// target; the bare row must not be aliased onto it either.
#[tokio::test]
async fn a_protected_canonical_row_suppresses_the_bare_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", Some("alpha"), "{}"),
            &insert_row(
                "alpha::src/main.rs",
                Some("alpha"),
                r#"{"mesh":{"origin":"foreign"}}"#,
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "the protected canonical row suppresses the alias"
    );
}

#[test]
fn row_is_protected_distinguishes_external_origin_from_local_annotations() {
    assert!(row_is_protected(Some(r#"{"mesh":{"origin":"foreign"}}"#)));
    assert!(row_is_protected(Some(
        r#"{"mesh":{"origin":"mesh-import"}}"#
    )));
    assert!(!row_is_protected(Some(r#"{"mesh":{"conflict":true}}"#)));
    assert!(!row_is_protected(Some(r#"{"mesh":{"update_id":"u-1"}}"#)));
    assert!(row_is_protected(Some(r#"{"eligibility":"private"}"#)));
    assert!(row_is_protected(Some("not-json")));
}

/// A protected bare legacy row is aliased so qualified reads find it, but
/// the writer turn refuses to overwrite it through that identity.
#[tokio::test]
async fn a_protected_bare_legacy_row_is_aliased_for_reads_but_not_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "src/main.rs",
            Some("alpha"),
            r#"{"mesh":{"origin":"foreign"},"kept":"yes"}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
    let (_, before) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read")
        .expect("protected legacy row found through its alias");
    assert_eq!(before.content, "content-src/main.rs");

    let error = store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("overwrite"),
        )
        .await
        .expect_err("a protected alias target must not be overwritten");
    assert!(error.to_string().contains("protected"), "{error}");
    let (_, after) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read after refusal")
        .expect("row remains");
    assert_eq!(after.content, before.content);
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        1,
        "a refused re-ingest must not create a duplicate"
    );
}

/// Direct stewardship by the exact stored id remains allowed; only an
/// alias that would redirect a different requested id is refused.
#[tokio::test]
async fn a_protected_legacy_row_can_be_stewarded_by_its_exact_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "src/main.rs",
            Some("alpha"),
            r#"{"eligibility":"private"}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .upsert(
            "alpha",
            "src/main.rs",
            vec![0.0; DIMS],
            row_payload("stewarded"),
        )
        .await
        .expect("the owner may update the exact protected row");
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("direct read")
        .expect("row remains");
    assert_eq!(payload.content, "stewarded");
}

/// The read alias never authorizes deletion of sovereign content.
#[tokio::test]
async fn a_protected_bare_legacy_row_cannot_be_deleted_through_its_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "src/main.rs",
            Some("alpha"),
            r#"{"mesh":{"origin":"foreign"}}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let error = store
        .delete("alpha", "alpha::src/main.rs")
        .await
        .expect_err("a protected alias target must not be deleted");
    assert!(error.to_string().contains("protected"), "{error}");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha")
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
}

#[tokio::test]
async fn a_qualified_delete_removes_the_aliased_legacy_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(alias_target(&store, "alpha::src/main.rs").await.is_some());
    store
        .delete("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified delete resolves the alias");
    assert_eq!(count_memory(&store, "true").await, 0);
}

/// A differently-cased owned prefix is the same owner; the delete resolves
/// the alias through the canonical spelling, not the raw one.
#[tokio::test]
async fn a_case_variant_qualified_delete_removes_the_aliased_legacy_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
    store
        .delete("alpha", "ALPHA::src/main.rs")
        .await
        .expect("the canonical spelling resolves the alias");
    assert_eq!(count_memory(&store, "true").await, 0);
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "delete retires the alias that pointed at the removed row"
    );
}

/// The canonical-spelling delete must still refuse a protected alias
/// target: a case-variant request is not license to overwrite sovereignty.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_case_variant_qualified_delete_refuses_a_protected_alias_target() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "src/main.rs",
            Some("alpha"),
            r#"{"mesh":{"origin":"foreign"}}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let error = store
        .delete("alpha", "ALPHA::src/main.rs")
        .await
        .expect_err("a protected alias target must not be deleted");
    assert!(error.to_string().contains("protected"), "{error}");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha")
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
}

/// A foreign prefix is refused before alias resolution: a same-path bare
/// row in this namespace must never be deleted through another's id.
#[tokio::test]
async fn a_foreign_prefixed_delete_is_refused_before_alias_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let error = store
        .delete("alpha", "beta::src/main.rs")
        .await
        .expect_err("a foreign-prefixed delete must state the ownership rule");
    assert!(error.to_string().starts_with("ERROR [ID]"), "{error}");
    assert!(error.to_string().contains("names namespace"), "{error}");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the bare row the foreign id resembles is untouched"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "the refused delete leaves the alias in place"
    );
}

/// A stale alias whose target row is gone must not recreate a deleted bare
/// legacy row. The writer turn retires the alias and writes the canonical
/// identity instead.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_deleted_legacy_row_is_not_resurrected_through_a_stale_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .delete("alpha", "alpha::src/main.rs")
        .await
        .expect("the qualified delete removes the legacy row");
    assert_eq!(count_memory(&store, "true").await, 0);
    // Recreate the mapping exactly as a crash between the row delete and
    // the alias cleanup would leave it.
    store
            .with_conn(|conn| {
                conn.query(
                    "CREATE (:LegacyIdAlias {id: 'src/main.rs', namespace: 'alpha', canonical_id: 'alpha::src/main.rs'})",
                )?;
                Ok(())
            })
            .await
            .unwrap();
    store.invalidate_legacy_aliases();

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("re-ingested"),
        )
        .await
        .expect("the stale alias is ignored rather than resurrecting the row");
    assert!(
        store.get("alpha", "src/main.rs").await.unwrap().is_none(),
        "the deleted bare row must not be recreated"
    );
    let (_, payload) = store
        .get("alpha", "alpha::7::src/main.rs")
        .await
        .unwrap()
        .expect("the write lands under the canonical identity");
    assert_eq!(payload.content, "re-ingested");
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "the stale alias is retired by the writer turn"
    );
}

#[tokio::test]
async fn get_many_returns_the_requested_id_for_an_aliased_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let requested = "alpha::src/main.rs".to_string();
    let rows = store
        .get_many(&["alpha"], std::slice::from_ref(&requested))
        .await
        .expect("get_many");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, requested);
}

#[tokio::test]
async fn quarantined_rows_are_invisible_to_ordinary_list_search_and_export() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("quarantine never blocks open");
    assert_eq!(store.last_migration_report().unwrap().quarantined, 1);

    assert!(store
        .list(QUARANTINE_NAMESPACE, None, None)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .search(QUARANTINE_NAMESPACE, vec![0.0; DIMS], 10, false, false)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .get_many(&[QUARANTINE_NAMESPACE], &["orphan-row".to_string()])
        .await
        .unwrap()
        .is_empty());
    let graph = store
        .export_graph(false, true, &std::collections::HashMap::new(), None)
        .await
        .expect("export");
    assert!(
        !graph.to_string().contains("orphan-row"),
        "quarantined rows never enter an ordinary graph export"
    );
}

/// An expired marker is not an in-flight generation: its scoped write must
/// be rejected instead of falling through to the live legacy row.
#[tokio::test]
async fn an_expired_staging_marker_rejects_a_generation_scoped_write() {
    let dir = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(dir.path().join("staging.lbug"), DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    let id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/a.rs");
    let aged = chrono::Utc::now().timestamp() - STAGING_TTL_SECS - 60;
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (s:StagingGeneration) WHERE s.generation = {generation} SET s.created_at = {aged}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    let error = store
        .upsert("alpha", &id, vec![0.0; DIMS], row_payload("too late"))
        .await
        .expect_err("an expired staging marker rejects the write");
    assert!(
        error.to_string().contains("expired"),
        "unexpected error: {error}"
    );
}

// ---------------------------------------------------------------------
// PR #456 Wave 1 regression tests (#1, #2, #3, #4, #5, #10, #13).
// ---------------------------------------------------------------------

fn rel_ddl_named(table: &str, from: &str, to: &str) -> String {
    format!("CREATE REL TABLE {table} (FROM {from} TO {to}, source STRING)")
}

fn insert_row_into(table: &str, id: &str, namespace: Option<&str>, metadata: &str) -> String {
    insert_row(id, namespace, metadata).replace("(:Memory", &format!("(:{table}"))
}

fn rebuild_state_ddl() -> &'static str {
    "CREATE NODE TABLE RebuildState408 (artifact STRING, original STRING, phase STRING, PRIMARY KEY (artifact))"
}

fn rebuild_state_row(artifact: &str, original: &str, phase: &str) -> String {
    format!(
        "CREATE (:RebuildState408 {{artifact: '{}', original: '{}', phase: '{}'}})",
        escape_ladybug_string(artifact),
        escape_ladybug_string(original),
        escape_ladybug_string(phase)
    )
}

async fn query_count(store: &LadybugStore, query: String) -> i64 {
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::Int64(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1))
        })
        .await
        .expect("count query")
}

/// How many rebuild-ledger rows name `artifact`. A ledger that does not
/// exist at all has no such row: that is the expected #M4 outcome for a
/// collision refused before the first ledger write.
async fn rebuild_ledger_rows(store: &LadybugStore, artifact: &str) -> i64 {
    let artifact = artifact.to_string();
    store
        .with_conn(move |conn| {
            let query = format!(
                "MATCH (a:{REBUILD_STATE_TABLE}) WHERE a.artifact = '{}' RETURN count(a)",
                escape_ladybug_string(&artifact)
            );
            match conn.query(&query) {
                Ok(mut rows) => Ok(rows
                    .next()
                    .map(|row| row.row_result())
                    .transpose()?
                    .and_then(|row| match row.first() {
                        Some(lbug::Value::Int64(n)) => Some(*n),
                        _ => None,
                    })
                    .unwrap_or(-1)),
                Err(error)
                    if error.to_string().to_lowercase().contains("does not exist")
                        || error.to_string().to_lowercase().contains("not found") =>
                {
                    Ok(0)
                }
                Err(error) => Err(error.into()),
            }
        })
        .await
        .expect("ledger query")
}

async fn stored_int(store: &LadybugStore, query: String, column: usize) -> Option<i64> {
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| format!("{}", row[column]).parse::<i64>().ok()))
        })
        .await
        .expect("scalar query")
}

async fn stored_string(store: &LadybugStore, query: String) -> Option<String> {
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(value)) => Some(value.clone()),
                    _ => None,
                }))
        })
        .await
        .expect("string query")
}

/// A list-of-lists property, each inner list flattened to its string cells
/// with `None` for a NULL entry (recommended #3).
async fn stored_nested(store: &LadybugStore, query: String) -> Vec<Vec<Option<String>>> {
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
                return Ok(Vec::new());
            };
            let outer = match row.first() {
                Some(lbug::Value::List(_, values)) | Some(lbug::Value::Array(_, values)) => {
                    values.clone()
                }
                _ => Vec::new(),
            };
            Ok(outer
                .iter()
                .map(|value| match value {
                    lbug::Value::List(_, inner) | lbug::Value::Array(_, inner) => inner
                        .iter()
                        .map(|cell| match cell {
                            lbug::Value::Null(_) => None,
                            lbug::Value::String(text) => Some(text.clone()),
                            other => Some(format!("{other}")),
                        })
                        .collect(),
                    _ => Vec::new(),
                })
                .collect())
        })
        .await
        .expect("nested query")
}

async fn stored_list(store: &LadybugStore, query: String) -> Vec<Option<String>> {
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
                return Ok(Vec::new());
            };
            let values = match row.first() {
                Some(lbug::Value::List(_, values)) | Some(lbug::Value::Array(_, values)) => {
                    values.clone()
                }
                _ => Vec::new(),
            };
            Ok(values
                .iter()
                .map(|value| match value {
                    lbug::Value::Null(_) => None,
                    lbug::Value::String(text) => Some(text.clone()),
                    other => Some(format!("{other}")),
                })
                .collect())
        })
        .await
        .expect("list query")
}

async fn edge_endpoints(store: &LadybugStore, table: &str) -> Vec<(String, String)> {
    let table = table.to_string();
    store
        .with_conn(move |conn| {
            let rows = conn.query(&format!(
                "MATCH (a:Memory)-[r:{table}]->(b:Memory) RETURN a.id, b.id"
            ))?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                if let (Some(lbug::Value::String(a)), Some(lbug::Value::String(b))) =
                    (row.first(), row.get(1))
                {
                    out.push((a.clone(), b.clone()));
                }
            }
            Ok(out)
        })
        .await
        .expect("endpoint query")
}

/// #2: an unverified recovery open must refuse a store whose ledger shows
/// an interrupted rebuild instead of creating a fresh `Memory` table.
#[tokio::test]
async fn an_unverified_open_refuses_a_pending_rebuild_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &rebuild_state_row("Memory__legacy408", "Memory", "backup"),
        ],
    );

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unverified open refuses a pending rebuild");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert_eq!(
        report.skipped_reason.as_deref(),
        Some("primary_key: interrupted rebuild requires a verified open before access")
    );
    assert!(
        !table_exists(&store, "Memory").await,
        "an unverified open must never create a fresh Memory table over an interrupted swap"
    );
}

/// #3(a): a crash after the node swap but before the relationship swap
/// must roll back both sides together, preserving the legacy topology.
#[tokio::test]
async fn an_interrupted_swap_rolls_back_nodes_and_edges_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_ddl = memory_ddl("name").replace("TABLE Memory ", "TABLE Memory__legacy408 ");
    let rebuilt_rel = rel_ddl_named("RELATES_TO", "Memory", "Memory");
    let rebuild_rel = rel_ddl_named("RELATES_TO__rebuild408", "Memory", "Memory");
    let legacy_rel = rel_ddl_named(
        "RELATES_TO__legacy408",
        "Memory__legacy408",
        "Memory__legacy408",
    );
    let rebuilt_edge = "MATCH (a:Memory {id: 'a'}), (b:Memory {id: 'b'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)";
    let scratch_edge = "MATCH (a:Memory {id: 'a'}), (b:Memory {id: 'b'}) CREATE (a)-[:RELATES_TO__rebuild408 {source: 'alpha'}]->(b)";
    let legacy_edge = "MATCH (a:Memory__legacy408 {id: 'x'}), (b:Memory__legacy408 {id: 'y'}) CREATE (a)-[:RELATES_TO__legacy408 {source: 'alpha'}]->(b)";
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &rebuilt_rel,
            &insert_row("a", Some("alpha"), "{}"),
            &insert_row("b", Some("alpha"), "{}"),
            rebuilt_edge,
            &rebuild_rel,
            scratch_edge,
            &legacy_ddl,
            &legacy_rel,
            &insert_row_into("Memory__legacy408", "x", Some("alpha"), "{}"),
            &insert_row_into("Memory__legacy408", "y", Some("alpha"), "{}"),
            legacy_edge,
            rebuild_state_ddl(),
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &rebuild_state_row("Memory__legacy408", "Memory", "backup"),
            &rebuild_state_row("RELATES_TO__rebuild408", "RELATES_TO", "scratch"),
            &rebuild_state_row("RELATES_TO__legacy408", "RELATES_TO", "backup"),
            &rebuild_state_row("__swap_commit__", "Memory", "swapping"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("interrupted swap recovers");

    assert_eq!(count_memory(&store, "true").await, 2);
    let mut ids = edge_endpoints(&store, "RELATES_TO").await;
    ids.sort();
    assert_eq!(
        ids,
        vec![("x".to_string(), "y".to_string())],
        "the rebuilt nodes and mismatched edges must both be rolled back"
    );
    assert_eq!(edge_count(&store).await, 1);
    assert!(!table_exists(&store, "Memory__legacy408").await);
    assert!(!table_exists(&store, "RELATES_TO__legacy408").await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0,
        "recovery clears the ledger it acted on"
    );
}

/// #3(b): a committed swap (sentinel present) is never rolled back; the
/// remaining backups are dropped and the rebuilt tables keep serving.
#[tokio::test]
async fn a_committed_swap_drops_backups_without_rolling_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_ddl = memory_ddl("name").replace("TABLE Memory ", "TABLE Memory__legacy408 ");
    let legacy_rel = rel_ddl_named(
        "RELATES_TO__legacy408",
        "Memory__legacy408",
        "Memory__legacy408",
    );
    seed(
            &db,
            &memory_ddl("id"),
            &[
                &rel_ddl_named("RELATES_TO", "Memory", "Memory"),
                &insert_row("a", Some("alpha"), "{}"),
                &insert_row("b", Some("alpha"), "{}"),
                "MATCH (a:Memory {id: 'a'}), (b:Memory {id: 'b'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)",
                &legacy_ddl,
                &legacy_rel,
                &insert_row_into("Memory__legacy408", "x", Some("alpha"), "{}"),
                rebuild_state_ddl(),
                &rebuild_state_row("Memory__legacy408", "Memory", "backup"),
                &rebuild_state_row("RELATES_TO__legacy408", "RELATES_TO", "backup"),
                &rebuild_state_row("__swap_commit__", "Memory", "committed"),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("committed swap recovers");

    assert_eq!(count_memory(&store, "true").await, 2);
    assert_eq!(edge_count(&store).await, 1);
    assert_eq!(
        edge_endpoints(&store, "RELATES_TO").await,
        vec![("a".to_string(), "b".to_string())],
        "a committed swap keeps the rebuilt topology"
    );
    assert!(!table_exists(&store, "Memory__legacy408").await);
    assert!(!table_exists(&store, "RELATES_TO__legacy408").await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0
    );
}

/// #5: a ledger row whose table was never created cannot block recovery,
/// and a recorded scratch table is dropped with its ledger row.
#[tokio::test]
async fn a_recorded_scratch_without_a_table_recovers_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &rebuild_state_row("RELATES_TO__rebuild408", "RELATES_TO", "scratch"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("a missing scratch table never blocks the open");
    assert!(
        table_exists(&store, "Memory").await,
        "the open creates the store it was going to create anyway"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0
    );
}

/// #5: a recorded scratch table that does exist is removed with its row.
#[tokio::test]
async fn a_recorded_scratch_table_is_removed_with_its_ledger_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            "CREATE NODE TABLE Memory__rebuild408 (id STRING, note STRING, PRIMARY KEY (id))",
            "CREATE (:Memory__rebuild408 {id: 'stray', note: 'left behind'})",
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("a recorded scratch table is cleaned up");
    assert!(!table_exists(&store, "Memory__rebuild408").await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0
    );
}

/// #4: NULL entries inside list/array properties survive the copy with
/// their positions and length intact.
#[tokio::test]
async fn null_list_entries_survive_the_primary_key_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let ddl = format!(
            "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{DIMS}], name STRING, tags STRING[], PRIMARY KEY(name))"
        );
    let row = |id: &str, name: &str, tags: &str| {
        format!(
                "CREATE (:Memory {{id: '{}', namespace: 'alpha', content: 'c', user_id: 'u', memory_type: 'file', agent_name: 'x', location: 'a', location_lines: '', metadata: '{{}}', embedding: [0.0,0.0,0.0,0.0], name: '{}', tags: {}}})",
                escape_ladybug_string(id),
                escape_ladybug_string(name),
                tags
            )
    };
    seed(
            &db,
            &ddl,
            &[
                "CREATE REL TABLE RELATES_TO (FROM Memory TO Memory, source STRING, tags STRING[])",
                &row("a", "n-a", "['keep', NULL, 'tail']"),
                &row("b", "n-b", "['only']"),
                "MATCH (a:Memory {name: 'n-a'}), (b:Memory {name: 'n-b'}) CREATE (a)-[:RELATES_TO {source: 'alpha', tags: ['edge', NULL]}]->(b)",
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");

    let tags = stored_list(
        &store,
        "MATCH (m:Memory {id: 'a'}) RETURN m.tags".to_string(),
    )
    .await;
    assert_eq!(
        tags,
        vec![Some("keep".to_string()), None, Some("tail".to_string())],
        "a NULL entry keeps its position and the list keeps its length"
    );
    let edge_tags = stored_list(
        &store,
        "MATCH ()-[r:RELATES_TO]->() RETURN r.tags".to_string(),
    )
    .await;
    assert_eq!(
        edge_tags,
        vec![Some("edge".to_string()), None],
        "relationship list properties preserve NULL entries too"
    );
}

/// #13: a rebuild failure keeps the typed refusal and the report that
/// explains it.
#[tokio::test]
async fn a_rebuild_failure_reports_a_typed_primary_key_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("name"),
        &[
            "CREATE NODE TABLE Memory__rebuild408 (id STRING, note STRING, PRIMARY KEY (id))",
            &insert_row("legacy-file", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    let error = store
        .init("alpha")
        .await
        .expect_err("the scratch-name collision refuses the rebuild");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .starts_with("primary_key:"),
        "unexpected report: {report:?}"
    );
}

/// #10: replaying a stale publication marker must never roll the pointer
/// back from a newer active generation.
#[tokio::test]
async fn a_stale_publication_marker_never_rolls_back_a_newer_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();

    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();

    seed_legacy_row(&store, "src/keep.rs", "alpha").await;
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/keep.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second keep"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, second)
        .await
        .unwrap();
    assert_eq!(
        alias_target(&store, "alpha::src/keep.rs").await.as_deref(),
        Some(second_row.as_str())
    );

    let marker = publication_marker_id("alpha", source, first);
    let staging = format!(
        "{}::{}",
        crate::parser::ingest::generation_key("alpha", source),
        first
    );
    let seed_conn = marker.clone();
    let staging_seed = staging.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "CREATE (:{PUBLICATION_STATE_TABLE} {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {first}, phase: 'reconciling'}})",
                    escape_ladybug_string(&seed_conn)
                ))?;
                conn.query(&format!(
                    "CREATE (:StagingGeneration {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {first}, base_generation: 0, created_at: {}}})",
                    escape_ladybug_string(&staging_seed),
                    chrono::Utc::now().timestamp()
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();

    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source))
            ),
            0
        )
        .await,
        Some(second as i64),
        "the newer generation stays active"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/keep.rs").await.as_deref(),
        Some(second_row.as_str()),
        "the newer generation's alias is untouched"
    );
    assert_eq!(
        query_count(
            &store,
            format!(
                "MATCH (p:{PUBLICATION_STATE_TABLE} {{id: '{}'}}) RETURN count(p)",
                escape_ladybug_string(&marker)
            )
        )
        .await,
        0,
        "the stale marker is removed"
    );
    assert_eq!(
        query_count(
            &store,
            format!(
                "MATCH (s:StagingGeneration {{id: '{}'}}) RETURN count(s)",
                escape_ladybug_string(&staging)
            )
        )
        .await,
        0,
        "the stale staging row is removed"
    );
}

/// #1: a publication whose reconciliation fails after the pointer flip
/// restores the previous generation, its rows, and the bare row it
/// quarantined.
#[tokio::test]
async fn a_failed_publication_restores_the_previous_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();

    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    // `src/c.rs` gets a legacy alias from the first publication, so the
    // failed second publication has an existing alias to restore.
    let first_c = crate::parser::ingest::generation_scoped_id("alpha", first, "src/c.rs");
    seed_legacy_row(&store, "src/c.rs", "alpha").await;
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    store
        .upsert(
            "alpha",
            &first_c,
            vec![0.0; DIMS],
            row_payload("first generation c"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    assert_eq!(
        alias_target(&store, "alpha::src/c.rs").await.as_deref(),
        Some(first_c.as_str())
    );

    // A legacy bare row the next publication will archive and alias.
    seed_legacy_row(&store, "src/b.rs", "alpha").await;
    let bare_metadata = stored_metadata(&store, "src/b.rs")
        .await
        .expect("the bare row keeps its enrichment metadata");
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    let second_c = crate::parser::ingest::generation_scoped_id("alpha", second, "src/c.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    store
        .upsert(
            "alpha",
            &second_c,
            vec![0.0; DIMS],
            row_payload("second generation c"),
        )
        .await
        .unwrap();

    // Break the final reconciliation statement so the publication fails
    // after the pointer flip and after the bare row was quarantined.
    store
        .with_conn(|conn| {
            conn.query("DROP TABLE StagingGeneration")?;
            Ok(())
        })
        .await
        .unwrap();

    let error = store
        .publish_generation("alpha", source, second)
        .await
        .expect_err("reconciliation cannot finish without its staging table");
    assert!(
        !error.to_string().is_empty(),
        "the original error is returned: {error}"
    );

    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64),
        "the failed publication rolls the pointer back"
    );
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.previous_generation"),
            0
        )
        .await,
        Some(0),
        "the rollback restores the pre-flip previous generation"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await,
        None,
        "an alias created by the failed publication is removed"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/c.rs").await.as_deref(),
        Some(first_c.as_str()),
        "an alias the failed publication repointed is restored"
    );
    assert_eq!(
        stored_namespace(&store, "src/b.rs").await.as_deref(),
        Some("alpha"),
        "the quarantined bare row is restored to its namespace"
    );
    assert_eq!(
        stored_metadata(&store, "src/b.rs").await,
        Some(bare_metadata),
        "the quarantined bare row keeps its metadata"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0,
        "the publication marker is cleared"
    );

    // The previous generation is still the readable one after a reopen.
    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64)
    );
    let (_, payload) = store
        .get("alpha", &first_row)
        .await
        .expect("previous generation lookup")
        .expect("the previous generation stays readable");
    assert_eq!(payload.content, "first generation");
    assert_eq!(
        alias_target(&store, "alpha::src/c.rs").await.as_deref(),
        Some(first_c.as_str()),
        "the repair survives the reopen"
    );

    // Abort after a flip restores the recorded previous generation rather
    // than hardcoding zero.
    let version_before_abort = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the pointer carries a stamp");
    let abort_pointer = pointer.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{abort_pointer}'}}) SET g.active_generation = 3, g.previous_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    store.abort_generation("alpha", source, 3).await.unwrap();
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64),
        "abort restores COALESCE(previous_generation, 0)"
    );
    let version_after_abort = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the restored pointer carries a stamp");
    assert_eq!(
            version_after_abort,
            version_before_abort + 1,
            "the abort restore bumps the publication stamp exactly once, so a bracket pinned before it cannot match an A→B→A flip back to the same generation number"
        );
}

// ---------------------------------------------------------------------
// PR #456 Wave 2 remediation (`#M1`–`#M5`, recommended #1/#3/#4).
// ---------------------------------------------------------------------

/// A store with generation 1 published (`src/c.rs` aliased to it), a fresh
/// legacy bare row at `src/b.rs`, and generation 2 staged with a row for
/// each path: exactly the state a failing second publication starts from.
struct PublicationFixture {
    store: LadybugStore,
    pointer: String,
    first: u64,
    first_c: String,
    second: u64,
    second_row: String,
    bare_metadata: Option<String>,
}

async fn publication_fixture(db: &Path) -> PublicationFixture {
    let store = LadybugStore::for_testing(db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    let first_c = crate::parser::ingest::generation_scoped_id("alpha", first, "src/c.rs");
    seed_legacy_row(&store, "src/c.rs", "alpha").await;
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    store
        .upsert(
            "alpha",
            &first_c,
            vec![0.0; DIMS],
            row_payload("first generation c"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    seed_legacy_row(&store, "src/b.rs", "alpha").await;
    let bare_metadata = stored_metadata(&store, "src/b.rs").await;
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    let second_c = crate::parser::ingest::generation_scoped_id("alpha", second, "src/c.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    store
        .upsert(
            "alpha",
            &second_c,
            vec![0.0; DIMS],
            row_payload("second generation c"),
        )
        .await
        .unwrap();
    PublicationFixture {
        pointer: escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source)),
        store,
        first,
        first_c,
        second,
        second_row,
        bare_metadata,
    }
}

impl PublicationFixture {
    async fn pointer_value(&self, column: &str) -> Option<i64> {
        stored_int(
            &self.store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.{column}",
                self.pointer
            ),
            0,
        )
        .await
    }

    async fn marker_phase(&self) -> Option<String> {
        stored_string(
            &self.store,
            format!(
                "MATCH (p:{PUBLICATION_STATE_TABLE} {{id: '{}'}}) RETURN p.phase",
                escape_ladybug_string(&publication_marker_id("alpha", "source-a", self.second))
            ),
        )
        .await
    }

    async fn marker_count(&self) -> i64 {
        query_count(
            &self.store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)"),
        )
        .await
    }

    async fn generation_row_count(&self, generation: u64) -> i64 {
        let prefix = crate::parser::ingest::generation_scoped_id("alpha", generation, "");
        query_count(
                &self.store,
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = 'alpha' AND m.id STARTS WITH '{}' RETURN count(m)",
                    escape_ladybug_string(&prefix)
                ),
            )
            .await
    }
}

/// RAII fault plan for one store's engine work. Dropping the guard disarms
/// the plan, so a panicking assertion can never leave a stale plan behind
/// for a later store allocation.
struct FaultGuard {
    key: usize,
}

impl FaultGuard {
    fn arm(store: &LadybugStore, faults: &[fault_injection::Fault]) -> Self {
        let key = store.test_fault_key();
        fault_injection::arm(key, faults);
        Self { key }
    }
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        fault_injection::disarm(self.key);
    }
}

/// `#M1`: a marker-clear failure AFTER the atomic rollback commit leaves the
/// pointer and aliases on the previous generation and a `rolled_back`
/// marker; the reopen only cleans that marker up and never reconciles or
/// advances the failed generation (Iceman F1).
#[tokio::test]
async fn a_marker_clear_failure_after_a_rolled_back_publication_recovers_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let version_before = fixture
        .pointer_value("publication_version")
        .await
        .expect("the published pointer carries a stamp");
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::MarkerClearAfterRollback,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the marker cannot be cleared");
    assert!(
        error.to_string().contains("marker could not be cleared"),
        "unexpected error: {error}"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.first as i64),
        "the atomic rollback commit restores the previous generation"
    );
    assert_eq!(fixture.pointer_value("previous_generation").await, Some(0));
    let version_after = fixture
        .pointer_value("publication_version")
        .await
        .expect("the restored pointer carries a stamp");
    assert!(
        version_after > version_before,
        "the rollback restore bumps the publication stamp: {version_before} -> {version_after}"
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("rolled_back"),
        "the durable rollback phase survives the failed clear"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "an alias created by the failed publication is removed"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/c.rs")
            .await
            .as_deref(),
        Some(fixture.first_c.as_str()),
        "the previous generation's alias is restored"
    );
    assert_eq!(
        stored_namespace(&fixture.store, "src/b.rs")
            .await
            .as_deref(),
        Some("alpha"),
        "the quarantined bare row is restored"
    );
    assert_eq!(
        stored_metadata(&fixture.store, "src/b.rs").await,
        fixture.bare_metadata
    );

    drop(_faults);
    let second = fixture.second;
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("a rolled_back marker only cleans up");
    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                fixture.pointer
            ),
            0
        )
        .await,
        Some(fixture.first as i64),
        "recovery never advances to the rolled-back generation"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await,
        None,
        "the rolled-back generation is never reconciled"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0,
        "the rolled_back marker is cleared on reopen"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (s:StagingGeneration) WHERE s.generation = {second} RETURN count(s)")
        )
        .await,
        0,
        "the rolled-back generation's staging row is discarded"
    );
}

/// `#M1`: when the atomic rollback commit fails, the pointer stays on the
/// failed generation and the `reconciling` marker survives so `abort` must
/// refuse and startup recovery completes the publication forward.
#[tokio::test]
async fn an_atomic_rollback_commit_failure_leaves_recovery_to_finish_forward() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::AtomicRollbackCommit,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the rollback commit cannot be persisted");
    assert!(
        error.to_string().contains("rolled_back phase"),
        "the error carries both failures: {error}"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "a failed rollback commit leaves the pointer on the failed generation"
    );
    assert_eq!(
        fixture.pointer_value("previous_generation").await,
        Some(fixture.first as i64)
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the reconciling marker is retained for recovery"
    );

    let abort = fixture
        .store
        .abort_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("a publication marker refuses the abort");
    assert!(
        abort.to_string().contains("publication marker"),
        "unexpected abort error: {abort}"
    );
    assert_eq!(
        fixture.generation_row_count(fixture.second).await,
        2,
        "the refused abort deletes no generation rows"
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the refused abort leaves the marker untouched"
    );

    drop(_faults);
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery finishes the publication");
    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                fixture.pointer
            ),
            0
        )
        .await,
        Some(fixture.second as i64),
        "forward recovery activates the interrupted generation"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str()),
        "forward recovery repoints the legacy identity"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0
    );
}

/// `#M1`: a journal rollback failure never restores the pointer and never
/// clears the marker; `abort` refuses and recovery repairs forward.
#[tokio::test]
async fn a_journal_rollback_failure_leaves_recovery_to_finish_forward() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::JournalRollback,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the journal cannot be rolled back");
    assert!(
        error.to_string().contains("publication rollback failed"),
        "the error carries both failures: {error}"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "an incomplete journal rollback never restores the pointer"
    );
    assert_eq!(
        fixture.pointer_value("previous_generation").await,
        Some(fixture.first as i64)
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the reconciling marker is retained for recovery"
    );
    let abort = fixture
        .store
        .abort_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("a publication marker refuses the abort");
    assert!(
        abort.to_string().contains("publication marker"),
        "unexpected abort error: {abort}"
    );
    assert_eq!(
        fixture.generation_row_count(fixture.second).await,
        2,
        "the refused abort deletes no generation rows"
    );

    drop(_faults);
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery finishes the publication");
    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                fixture.pointer
            ),
            0
        )
        .await,
        Some(fixture.second as i64)
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str())
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0
    );
}

/// A recovery that ADVANCES the pointer past an interrupted publication
/// bumps the row-pinned publication stamp. The crash is simulated as a
/// marker left in `reconciling` while the durable pointer still names the
/// old generation (the flip was lost): recovery finishes forward, and a
/// bracket pinned before it must not match afterwards.
#[tokio::test]
async fn recovery_advance_bumps_the_publication_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::JournalRollback,
        ],
    );
    fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the reconciliation and the journal rollback fail");
    drop(_faults);
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "the failed publication left its flip behind"
    );
    // Simulate the crash that lost the durable flip: the marker still says
    // reconciling, but the old generation is the one active on disk.
    let pointer = fixture.pointer.clone();
    let first = fixture.first;
    fixture
            .store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.active_generation = {first}, g.previous_generation = 0"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let version_before = fixture
        .pointer_value("publication_version")
        .await
        .expect("the pointer carries a stamp");

    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery finishes the publication");
    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                fixture.pointer
            ),
            0
        )
        .await,
        Some(fixture.second as i64),
        "recovery advances the pointer to the interrupted generation"
    );
    let version_after = stored_int(
        &store,
        format!(
            "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.publication_version",
            fixture.pointer
        ),
        0,
    )
    .await
    .expect("the recovered pointer carries a stamp");
    assert!(
        version_after > version_before,
        "the recovery advance bumps the publication stamp: {version_before} -> {version_after}"
    );
}

/// The claim is scoped to the IngestGeneration pointer: a recovery that
/// only RECONCILES leftovers (the flip is already durable) moves the
/// legacy alias and quarantines bare rows, but not the snapshot pointer,
/// so the stamp stays put. Without this evidence the claim "every pointer
/// move bumps the stamp" could only be read as covering reconcile too.
#[tokio::test]
async fn recovery_reconcile_without_a_pointer_move_keeps_the_publication_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::JournalRollback,
        ],
    );
    fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the reconciliation and the journal rollback fail");
    drop(_faults);
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "the flip is durable: recovery will reconcile, not advance"
    );
    let version_before = fixture
        .pointer_value("publication_version")
        .await
        .expect("the pointer carries a stamp");

    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery reconciles the interrupted publication");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str()),
        "the reconcile leg really ran and repointed the legacy alias"
    );
    let version_after = stored_int(
        &store,
        format!(
            "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.publication_version",
            fixture.pointer
        ),
        0,
    )
    .await
    .expect("the reconciled pointer carries a stamp");
    assert_eq!(
        version_after, version_before,
        "no snapshot pointer move, no stamp bump: the claim is scoped to IngestGeneration"
    );
}

/// `#M1`: a selective bare-row rollback failure with a SUCCESSFUL alias
/// delete leaves a heterogeneous partial state — the bare row stays in
/// `__neurostrata_migration_quarantine_408_b76e9591` while the alias this
/// publication created is gone. Startup recovery must rebuild that alias
/// from the quarantined row's
/// `superseded_by_generation` record instead of fabricating nothing.
#[tokio::test]
async fn a_selective_bare_row_rollback_failure_still_recovers_the_alias_forward() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    // `src/b.rs` is a genuine legacy bare row created after the first
    // publication, so the second publication creates its alias from
    // scratch instead of repointing an existing one.
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "the fixture starts without an alias for the legacy bare row"
    );

    let faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::JournalBareRowRollback,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the bare-row restore fails");
    assert!(
        error.to_string().contains("publication rollback failed"),
        "the error aggregates both failures: {error}"
    );
    assert_eq!(
        stored_namespace(&fixture.store, "src/b.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "the bare row is still quarantined: its restore failed"
    );
    let archived = stored_metadata(&fixture.store, "src/b.rs")
        .await
        .expect("the quarantined row keeps its metadata");
    let archived: Value = serde_json::from_str(&archived).expect("quarantine metadata JSON");
    assert_eq!(
        archived
            .get("superseded_by_generation")
            .and_then(Value::as_u64),
        Some(fixture.second),
        "the quarantine record names the superseding generation"
    );
    assert_eq!(
        archived
            .get("quarantine")
            .and_then(|quarantine| quarantine.get("scoped_id"))
            .and_then(Value::as_str),
        Some(fixture.second_row.as_str()),
        "the quarantine record names the scoped row that superseded it"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "the new alias delete succeeded: the heterogeneous partial state exists"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "the failed rollback leaves the pointer on the failed generation"
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the reconciling marker survives for forward recovery"
    );
    let abort = fixture
        .store
        .abort_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("a publication marker refuses the abort");
    assert!(
        abort.to_string().contains("publication marker"),
        "unexpected abort error: {abort}"
    );
    assert_eq!(
        fixture.generation_row_count(fixture.second).await,
        2,
        "the refused abort deletes no generation rows"
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the refused abort leaves the marker untouched"
    );

    drop(faults);
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery reconstructs the bridge from the quarantine record");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str()),
        "forward recovery rebuilds the legacy alias"
    );
    let (_, payload) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .unwrap()
        .expect("the qualified identity resolves to the active generation");
    assert_eq!(
        payload.content, "second generation",
        "the alias reaches the active generation's content"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0,
        "recovery clears the publication marker"
    );
    assert_eq!(
        query_count(
            &store,
            format!(
                "MATCH (s:StagingGeneration) WHERE s.generation = {} RETURN count(s)",
                fixture.second
            )
        )
        .await,
        0,
        "recovery clears the staging row"
    );

    let identity = format!(
        "MATCH (m:Memory) WHERE m.id = 'src/b.rs' OR m.id = '{}' RETURN count(m)",
        escape_ladybug_string(&fixture.second_row)
    );
    let before = query_count(&store, identity.clone()).await;
    assert_eq!(
        before, 2,
        "only the quarantined bare row and the scoped row carry the identity"
    );
    store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("rewritten through the alias"),
        )
        .await
        .unwrap();
    let (_, payload) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .unwrap()
        .expect("the aliased row is still readable");
    assert_eq!(payload.content, "rewritten through the alias");
    assert_eq!(
        query_count(&store, identity).await,
        before,
        "a qualified write resolves onto the existing row, creating no duplicate"
    );
}

/// `#M1`: abort restores the pointer BEFORE deleting rows, so a pointer
/// restoration failure aborts the whole operation with the rows intact.
#[tokio::test]
async fn abort_restores_the_pointer_before_deleting_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    let setup_pointer = pointer.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{setup_pointer}'}}) SET g.active_generation = {second}, g.previous_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::AbortPointerRestore]);
    let error = store
        .abort_generation("alpha", source, second)
        .await
        .expect_err("the pointer cannot be restored");
    assert!(
        error.to_string().contains("injected pointer restore"),
        "unexpected error: {error}"
    );
    let prefix = crate::parser::ingest::generation_scoped_id("alpha", second, "");
    assert_eq!(
            query_count(
                &store,
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = 'alpha' AND m.id STARTS WITH '{}' RETURN count(m)",
                    escape_ladybug_string(&prefix)
                )
            )
            .await,
            1,
            "no row is deleted before the pointer restore succeeds"
        );
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(second as i64)
    );
    drop(_faults);
}

/// A successful abort that RESTORES the pointer to the previously active
/// generation is a pointer move, so it must bump the row-pinned publication
/// stamp. Paired with `recovery_reconcile_without_a_pointer_move_keeps_the_publication_version`,
/// this discriminates "every pointer move bumps" from "only publish bumps":
/// the reconcile leg moves no pointer and keeps the stamp, this one moves it.
#[tokio::test]
async fn abort_pointer_restore_bumps_the_publication_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    // Simulate the failed-publication flip: the pointer names the aborted
    // generation and remembers the one it replaced.
    let setup_pointer = pointer.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{setup_pointer}'}}) SET g.active_generation = {second}, g.previous_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let version_before = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the pointer carries a stamp");

    store
        .abort_generation("alpha", source, second)
        .await
        .expect("the abort restores the pointer");

    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64),
        "the abort restored the previously active generation"
    );
    let version_after = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the restored pointer carries a stamp");
    assert_eq!(
            version_after,
            version_before + 1,
            "a pointer-restoring abort is a pointer move and bumps the stamp exactly once: {version_before} -> {version_after}"
        );
}

/// The row-pinned snapshot fails closed on a corrupt publication stamp: a
/// missing or nonpositive version must error, never read as zero (zero
/// would disable the A→B→A check). The schema migration explicitly
/// backfills legacy rows to 1, so an old store is readable rather than
/// permanently corrupt.
#[tokio::test]
async fn active_generation_snapshot_fails_closed_on_a_corrupt_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let mut store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));

    let healthy = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].1, first);
    assert!(healthy[0].2 > 0, "a published pointer carries a stamp");

    for corrupt in ["NULL", "0"] {
        let pointer = pointer.clone();
        store
                .with_conn(move |conn| {
                    conn.query(&format!(
                        "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.publication_version = {corrupt}"
                    ))?;
                    Ok(())
                })
                .await
                .unwrap();
        let error = store
            .active_generation_snapshot("alpha")
            .await
            .expect_err("a corrupt stamp must fail the bracket, not read as zero");
        assert!(
            error.to_string().contains("publication_version"),
            "the error names the corrupt column: {error}"
        );
    }

    // A legacy row (NULL stamp) or a corrupt one (0) becomes readable again
    // after the explicit migration backfill: the reader fails closed on
    // both, so both must be repaired, not only NULL.
    for corrupt in ["NULL", "0"] {
        let pointer = pointer.clone();
        store
                .with_conn(move |conn| {
                    conn.query(&format!(
                        "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.publication_version = {corrupt}"
                    ))?;
                    Ok(())
                })
                .await
                .unwrap();
        drop(store);
        store = LadybugStore::for_testing(&db, DIMS).unwrap();
        store.init("alpha").await.unwrap();
        assert_eq!(
            store.active_generation_snapshot("alpha").await.unwrap(),
            vec![(source.to_string(), first, 1)],
            "the migration backfills a legacy {corrupt} stamp to the first version"
        );
    }
}

/// A corrupt active generation fails the bracket instead of being hidden
/// by the query's old `active_generation > 0` filter. Exactly zero stays
/// an explicit "no active pointer", which is not corruption.
#[tokio::test]
async fn active_generation_snapshot_fails_closed_on_a_corrupt_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    let healthy = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].1, first);

    for corrupt in ["NULL", "-3"] {
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.active_generation = {corrupt}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        let error = store
            .active_generation_snapshot("alpha")
            .await
            .expect_err("a corrupt generation must fail the bracket, not be filtered out");
        assert!(
            error.to_string().contains("active_generation"),
            "the error names the corrupt column: {error}"
        );

        // Restore and prove the snapshot recovers end-to-end, not just in
        // the scalar helper: the corrupt row is repaired, not stuck.
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.active_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            store.active_generation_snapshot("alpha").await.unwrap(),
            healthy,
            "restoring the generation makes the snapshot healthy again ({corrupt})"
        );
    }

    let pointer = pointer.clone();
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.active_generation = 0"
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        store
            .active_generation_snapshot("alpha")
            .await
            .unwrap()
            .is_empty(),
        "zero is an explicit no-active-pointer answer, not corruption"
    );
}

/// The generation parser fails closed on every non-integer shape, including
/// the ones the engine will not store in an INT64 column: a non-numeric
/// string and a value wider than i64 (overflow). A default of zero would
/// disable the ABA check.
#[test]
fn snapshot_generation_rejects_non_numeric_and_overflowing_values() {
    assert_eq!(
        snapshot_generation_of(&lbug::Value::Int64(3), "ns").unwrap(),
        3
    );
    assert!(
        snapshot_generation_of(&lbug::Value::String("abc".into()), "ns").is_err(),
        "a non-numeric generation is unreadable, not zero"
    );
    assert!(
        snapshot_generation_of(&lbug::Value::Int128(i64::MAX as i128 + 1), "ns").is_err(),
        "an overflowing generation is unreadable, not truncated"
    );
    assert!(
        snapshot_generation_of(&lbug::Value::Null(lbug::LogicalType::Any), "ns").is_err(),
        "a typed NULL generation is unreadable, not zero"
    );
}

/// A positive generation with a missing source key is corrupt, not a
/// no-pointer row: fail closed and name the source_key.
#[tokio::test]
async fn active_generation_snapshot_fails_closed_on_missing_source_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));

    let healthy = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].0, source);
    assert_eq!(healthy[0].1, first);
    // NULL exercises the typed check; '' is how a NULL formats. A source
    // literally named "null"/"Null" is legitimate and is pinned below.
    for corrupt in ["NULL", "''"] {
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.source_key = {corrupt}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        let error = store
            .active_generation_snapshot("alpha")
            .await
            .expect_err("a positive generation with a missing source_key must fail closed");
        assert!(
            error.to_string().contains("missing source_key"),
            "the error names the corrupt column for {corrupt}: {error}"
        );

        // Restore and prove the snapshot is healthy again, not stuck.
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.source_key = 'source-a'"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            store.active_generation_snapshot("alpha").await.unwrap(),
            healthy,
            "restoring the source_key makes the snapshot healthy again ({corrupt})"
        );
    }

    // Only a typed NULL or an empty key is missing. A source literally
    // named "Null" is a legitimate name; denying it would be a production
    // behaviour change caused by matching on spelling instead of type.
    let p = pointer.clone();
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.source_key = 'Null'"
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    let named = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(named.len(), 1);
    assert_eq!(
        named[0].0, "Null",
        "a source named Null is legitimate, not a missing key"
    );
}

/// A corrupt source is never silently dropped from a mixed snapshot: with
/// one healthy pointer and one corrupt one, the whole snapshot errors and
/// names the bad source. Skipping it would hide a source from the bracket
/// and let the doctor classify against an incomplete generation set.
#[tokio::test]
async fn active_generation_snapshot_never_skips_a_corrupt_source() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    for source in ["source-a", "source-b"] {
        let generation = store.begin_generation("alpha", source).await.unwrap();
        store
            .publish_generation("alpha", source, generation)
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .active_generation_snapshot("alpha")
            .await
            .unwrap()
            .len(),
        2,
        "both sources are pinned before the corruption"
    );
    let corrupt_pointer =
        escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", "source-b"));
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{corrupt_pointer}'}}) SET g.publication_version = 0"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let error = store
        .active_generation_snapshot("alpha")
        .await
        .expect_err("a corrupt source fails the whole snapshot");
    let message = error.to_string();
    assert!(
        message.contains("source-b") && message.contains("publication_version"),
        "the error names the corrupt source and column: {message}"
    );
}

/// `#M1`: a `rolled_back` marker whose generation is still active violates
/// the atomic rollback invariant, so the open fails closed instead of
/// silently clearing the marker.
#[tokio::test]
async fn a_rolled_back_marker_over_the_active_generation_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let marker = publication_marker_id("alpha", source, first);
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "CREATE (:{PUBLICATION_STATE_TABLE} {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {first}, phase: 'rolled_back'}})",
                    escape_ladybug_string(&marker)
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    let error = store
        .init("alpha")
        .await
        .expect_err("the invariant violation fails closed");
    assert!(
        error.to_string().contains("rolled_back"),
        "unexpected error: {error}"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        1,
        "the marker is retained, never silently cleared"
    );
}

/// Recommended #1: the journal restores a NULL metadata property as NULL,
/// never as an empty string, when a publication rolls back.
#[tokio::test]
async fn a_publication_rollback_restores_a_null_bare_metadata_as_null() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    // A legacy bare row that carries no metadata property at all.
    store
            .with_conn(|conn| {
                conn.query(&format!(
                    "CREATE (:Memory {{id: 'src/n.rs', namespace: 'alpha', content: 'legacy', user_id: 'u', memory_type: 'file', agent_name: 'x', location: 'src/n.rs', location_lines: '', embedding: [{}]}})",
                    ["0.0"; DIMS].join(",")
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    assert_eq!(
        stored_metadata(&store, "src/n.rs").await,
        None,
        "the fixture starts with a NULL metadata property"
    );
    let staged = crate::parser::ingest::generation_scoped_id("alpha", first, "src/n.rs");
    store
        .upsert("alpha", &staged, vec![0.0; DIMS], row_payload("staged"))
        .await
        .unwrap();
    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::PublicationReconcile]);
    store
        .publish_generation("alpha", source, first)
        .await
        .expect_err("the reconciliation fails");
    drop(_faults);
    assert_eq!(
        stored_namespace(&store, "src/n.rs").await.as_deref(),
        Some("alpha"),
        "the quarantined bare row is restored"
    );
    assert_eq!(
        stored_metadata(&store, "src/n.rs").await,
        None,
        "a NULL metadata property is restored as NULL, not an empty string"
    );
}

/// `#M2`: a real snapshot-query error propagates through the production
/// `?` before a PRE-EXISTING alias is repointed. The fault corrupts the
/// query only when an alias already exists, so the failure lands on the
/// alias this test asserts about — and an `.ok()` regression would read
/// the error as "no alias" and delete it instead.
#[tokio::test]
async fn an_alias_snapshot_read_failure_never_repoints_the_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(&fixture.store, &[fault_injection::Fault::AliasSnapshotRead]);
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the alias snapshot query fails");
    let message = error.to_string();
    assert!(
        message.contains("could not read the previous legacy alias"),
        "unexpected error: {error}"
    );
    assert!(
        message.to_lowercase().contains("does not exist")
            || message.to_lowercase().contains("not found")
            || message.contains("NonExistentSnapshotTable408"),
        "the failure must be the engine's own query error: {error}"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/c.rs")
            .await
            .as_deref(),
        Some(fixture.first_c.as_str()),
        "the pre-existing alias is untouched"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.first as i64),
        "the failed publication rolls the pointer back"
    );
    assert_eq!(fixture.marker_count().await, 0);
    // The rollback still removes what the attempt created before the
    // failing snapshot read.
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "an alias created earlier in the same attempt is deleted"
    );
    assert_eq!(
        stored_namespace(&fixture.store, "src/b.rs")
            .await
            .as_deref(),
        Some("alpha"),
        "the quarantined bare row is restored"
    );
    assert_eq!(
        stored_metadata(&fixture.store, "src/b.rs").await,
        fixture.bare_metadata
    );
}

/// `#M3`: an unverified open with an unreadable rebuild ledger refuses with
/// the typed error and report instead of creating a fresh `Memory`.
#[tokio::test]
async fn an_unverified_open_refuses_an_unreadable_rebuild_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        "CREATE NODE TABLE RebuildState408 (note STRING, PRIMARY KEY(note))",
        &[],
    );
    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unreadable ledger fails closed");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .starts_with("primary_key:"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "Memory").await,
        "an unreadable ledger must never permit fresh Memory DDL"
    );
}

/// `#M3`: a non-not-found catalog probe error fails closed in both the
/// verified and the unverified init path, and creates no `Memory` table.
#[tokio::test]
async fn a_failing_rebuild_ledger_probe_refuses_both_open_paths() {
    for unverified in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.lbug");
        seed(
            &db,
            "CREATE NODE TABLE Anchor (id STRING, PRIMARY KEY(id))",
            &[],
        );
        let store = open(&db);
        let store = if unverified {
            store.with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch)
        } else {
            store
        };
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::RebuildLedgerProbe]);
        let error = store
            .init("alpha")
            .await
            .expect_err("a real probe error fails closed");
        assert!(
            error
                .downcast_ref::<LegacyPrimaryKeyMigrationError>()
                .is_some(),
            "unverified={unverified}: {error}"
        );
        let report = store.last_migration_report().expect("migration report");
        assert!(report.run);
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .starts_with("primary_key:"),
            "unverified={unverified}: {report:?}"
        );
        assert!(
            !table_exists(&store, "Memory").await,
            "unverified={unverified}: a probe error must not permit Memory DDL"
        );
        drop(_faults);
    }
}

/// `#M4`: a user-owned artifact name must be refused BEFORE the ledger
/// claims it, and must survive a second open too — for every scratch and
/// backup name the rebuild would record.
async fn assert_artifact_collision_survives_two_opens(artifact: &str, relationship: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let mut statements: Vec<String> = vec![
            rel_table_ddl().to_string(),
            insert_row("a", Some("alpha"), "{}"),
            insert_row("b", Some("alpha"), "{}"),
            "MATCH (a:Memory {id: 'a'}), (b:Memory {id: 'b'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)"
                .to_string(),
        ];
    if relationship {
        statements.push(format!(
            "CREATE REL TABLE {artifact} (FROM Memory TO Memory, note STRING)"
        ));
        statements.push(format!(
                "MATCH (a:Memory {{id: 'a'}}), (b:Memory {{id: 'b'}}) CREATE (a)-[:{artifact} {{note: 'keep'}}]->(b)"
            ));
    } else {
        statements.push(format!(
            "CREATE NODE TABLE {artifact} (id STRING, note STRING, PRIMARY KEY(id))"
        ));
        statements.push(format!("CREATE (:{artifact} {{id: 'user', note: 'keep'}})"));
    }
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("name"), &refs);

    for open_index in 0..2 {
        let store = open(&db);
        let error = store
            .init("alpha")
            .await
            .expect_err("the artifact name collision refuses the rebuild");
        assert!(
            error
                .downcast_ref::<LegacyPrimaryKeyMigrationError>()
                .is_some(),
            "open {open_index} of {artifact}: {error}"
        );
        let report = store.last_migration_report().expect("migration report");
        assert!(report.run);
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .starts_with("primary_key:"),
            "open {open_index} of {artifact}: {report:?}"
        );
        let user_rows = if relationship {
            query_count(
                &store,
                format!("MATCH ()-[r:{artifact}]->() RETURN count(r)"),
            )
            .await
        } else {
            query_count(&store, format!("MATCH (n:{artifact}) RETURN count(n)")).await
        };
        assert_eq!(
            user_rows, 1,
            "open {open_index} of {artifact}: the user table and its rows survive"
        );
        assert_eq!(
            count_memory(&store, "true").await,
            2,
            "open {open_index} of {artifact}: the original Memory rows survive"
        );
        assert_eq!(
            edge_count(&store).await,
            1,
            "open {open_index} of {artifact}: the original relationship survives"
        );
        assert_eq!(
            rebuild_ledger_rows(&store, artifact).await,
            0,
            "open {open_index} of {artifact}: no ledger row claims the user table"
        );
        drop(store);
    }
}

#[tokio::test]
async fn a_scratch_node_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("Memory__rebuild408", false).await;
}

#[tokio::test]
async fn a_scratch_relationship_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("RELATES_TO__rebuild408", true).await;
}

#[tokio::test]
async fn a_backup_node_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("Memory__legacy408", false).await;
}

#[tokio::test]
async fn a_backup_relationship_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("RELATES_TO__legacy408", true).await;
}

/// `#M5`: a ledger row whose `phase` is unreadable refuses the open and
/// performs no DDL, retaining both the ledger and the physical tables.
#[tokio::test]
async fn an_unreadable_rebuild_ledger_phase_refuses_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            "CREATE (:RebuildState408 {artifact: 'Memory__rebuild408', original: 'Memory'})",
            "CREATE NODE TABLE Memory__rebuild408 (id STRING, note STRING, PRIMARY KEY(id))",
            "CREATE (:Memory__rebuild408 {id: 'user', note: 'keep'})",
        ],
    );
    let store = open(&db);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unreadable ledger row refuses the open");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .starts_with("primary_key:"),
        "unexpected report: {report:?}"
    );
    assert!(
        table_exists(&store, "Memory__rebuild408").await,
        "a malformed ledger row must not authorize a DROP"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory__rebuild408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "the physical table keeps its rows"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "the unreadable ledger row is never deleted"
    );
    assert!(
        !table_exists(&store, "Memory").await,
        "the refusal happens before any Memory DDL"
    );
}

/// `#M5`: an unsafe identifier in the ledger is refused before any
/// destructive DDL; nothing is dropped, renamed, or forgotten.
#[tokio::test]
async fn an_unsafe_rebuild_ledger_identifier_refuses_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            rebuild_state_ddl(),
            &[
                "CREATE (:RebuildState408 {artifact: 'Memory; DROP TABLE Victim', original: 'Memory', phase: 'scratch'})",
                "CREATE NODE TABLE Victim (id STRING, note STRING, PRIMARY KEY(id))",
                "CREATE (:Victim {id: 'keep', note: 'keep'})",
                "CREATE NODE TABLE Memory__rebuild408 (id STRING, note STRING, PRIMARY KEY(id))",
                "CREATE (:Memory__rebuild408 {id: 'user', note: 'keep'})",
            ],
        );
    let store = open(&db);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unsafe ledger identifier refuses the open");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .starts_with("primary_key:"),
        "unexpected report: {report:?}"
    );
    assert_eq!(
        query_count(&store, "MATCH (a:Victim) RETURN count(a)".to_string()).await,
        1,
        "the ledger cannot redirect a DROP at another table"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory__rebuild408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "no ALTER/DROP runs before the ledger is validated"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "the invalid ledger row is retained"
    );
    assert!(!table_exists(&store, "Memory").await);
}

/// Recommended #3: fixed-width `FLOAT[4]` NULL entries and nested list NULLs
/// survive the primary-key rebuild exactly.
#[tokio::test]
async fn fixed_width_and_nested_list_nulls_survive_the_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let ddl = format!(
            "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{DIMS}], name STRING, matrix STRING[][], PRIMARY KEY(name))"
        );
    seed(
            &db,
            &ddl,
            &[
                "CREATE (:Memory {id: 'a', namespace: 'alpha', content: 'c', user_id: 'u', memory_type: 'file', agent_name: 'x', location: 'a', location_lines: '', metadata: '{}', embedding: [1.0, NULL, 3.0, 4.0], name: 'n-a', matrix: [['x', NULL], ['y']]})",
                "CREATE (:Memory {id: 'b', namespace: 'alpha', content: 'c2', user_id: 'u', memory_type: 'file', agent_name: 'x', location: 'b', location_lines: '', metadata: '{}', embedding: [5.0, 6.0, 7.0, 8.0], name: 'n-b', matrix: [['z']]})",
            ],
        );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");

    let embedding = stored_list(
        &store,
        "MATCH (m:Memory {id: 'a'}) RETURN m.embedding".to_string(),
    )
    .await;
    assert_eq!(
        embedding.len(),
        DIMS,
        "a fixed-width array keeps every position"
    );
    assert_eq!(embedding[1], None, "the NULL entry keeps its position");
    assert!(
        embedding[0].is_some() && embedding[2].is_some() && embedding[3].is_some(),
        "the non-NULL entries survive: {embedding:?}"
    );
    let matrix = stored_nested(
        &store,
        "MATCH (m:Memory {id: 'a'}) RETURN m.matrix".to_string(),
    )
    .await;
    assert_eq!(
        matrix,
        vec![
            vec![Some("x".to_string()), None],
            vec![Some("y".to_string())],
        ],
        "nested lists keep their shape and NULL entries"
    );
}

/// Recommended #3: multiple pending markers for one source replay in
/// ascending generation order, so each builds on the one before it.
#[tokio::test]
async fn multiple_pending_markers_replay_in_ascending_generation_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    // Both publications are pending, and neither staging row has been
    // cleared: recovery must replay them oldest first.
    let markers: Vec<String> = [first, second]
        .iter()
        .map(|generation| publication_marker_id("alpha", source, *generation))
        .collect();
    store
            .with_conn(move |conn| {
                ensure_publication_state(conn)?;
                for (index, marker) in markers.iter().enumerate() {
                    let generation = [first, second][index];
                    conn.query(&format!(
                        "CREATE (:{PUBLICATION_STATE_TABLE} {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {generation}, phase: 'reconciling'}})",
                        escape_ladybug_string(marker)
                    ))?;
                }
                Ok(())
            })
            .await
            .unwrap();

    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(second as i64),
        "the newest pending generation ends up active"
    );
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.previous_generation"),
            0
        )
        .await,
        Some(first as i64),
        "the previous pointer proves the markers replayed oldest first"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:StagingGeneration) RETURN count(s)".to_string()
        )
        .await,
        0
    );
}

// PR #456 follow-up: quarantine isolation, alias freshness, non-destructive
// rebuilds, and generation-scoped write identity.

#[tokio::test]
async fn quarantined_rows_cannot_be_deleted_through_the_ordinary_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let predicate = format!("m.namespace = '{QUARANTINE_NAMESPACE}'");
    assert_eq!(count_memory(&store, &predicate).await, 1);
    assert!(
        store
            .delete(QUARANTINE_NAMESPACE, "orphan-row")
            .await
            .is_err(),
        "an ordinary delete must not reach a recovery-only row"
    );
    assert_eq!(count_memory(&store, &predicate).await, 1);
}

#[tokio::test]
async fn quarantine_is_hidden_from_ordinary_export_and_edge_reads() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let (docs, edges) = store
        .export_wasm_snapshot(QUARANTINE_NAMESPACE, false)
        .await
        .expect("export path stays callable");
    assert!(docs.is_empty() && edges.is_empty());
    assert!(store
        .list_edges(QUARANTINE_NAMESPACE)
        .await
        .expect("edge path stays callable")
        .is_empty());
}

#[tokio::test]
async fn a_tenant_named_like_the_old_quarantine_literal_keeps_its_rows() {
    const LEGACY_TENANT: &str = "_quarantine";
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("tenant-row", Some(LEGACY_TENANT), "{}")],
    );
    let store = open(&db);
    store.init(LEGACY_TENANT).await.expect("legacy store opens");
    let (_, payload) = store
        .get(LEGACY_TENANT, "tenant-row")
        .await
        .expect("ordinary lookup")
        .expect("pre-existing tenant data survives the upgrade");
    assert_eq!(payload.content, "content-tenant-row");
}

#[tokio::test]
async fn a_pre_init_upsert_finds_a_metadata_named_null_namespace_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("legacy-file", None, r#"{"namespace":"alpha"}"#)],
    );
    let store = open(&db);
    store
        .upsert(
            "alpha",
            "alpha::legacy-file",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("a write before init resolves the legacy row");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
}

#[tokio::test]
async fn conflicting_metadata_cannot_expose_a_row_to_another_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("legacy-file", None, r#"{"namespace":"beta"}"#),
            &insert_row("alpha::legacy-file", Some("alpha"), "{}"),
        ],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(count_memory(&store, "m.namespace = 'beta'").await, 0);
    let predicate = format!("m.namespace = '{QUARANTINE_NAMESPACE}'");
    assert_eq!(count_memory(&store, &predicate).await, 1);
}

#[tokio::test]
async fn rebuild_retires_its_backup_instead_of_dropping_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("name"),
        &[&insert_row("legacy-file", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(store.last_migration_report().expect("report").pk_rebuilt);
    let archived = store
        .with_conn(|conn| {
            let mut names = Vec::new();
            for row in conn.query("CALL show_tables() RETURN *")? {
                let row = row.row_result()?;
                if let Some(lbug::Value::String(name)) = row.get(1) {
                    names.push(name.clone());
                }
            }
            Ok(names)
        })
        .await
        .expect("catalog read");
    assert!(
        archived
            .iter()
            .any(|name| name.starts_with(&format!("{LEGACY_NODE_TABLE}__archived408_"))),
        "the backup stays in the catalog under an archived name: {archived:?}"
    );
}

#[tokio::test]
async fn an_aborted_scoped_id_never_rewrites_the_live_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store
        .begin_generation("alpha", "src")
        .await
        .expect("generation begins");
    store
        .abort_generation("alpha", "src", generation)
        .await
        .expect("generation aborts");
    let stale = format!("alpha::{generation}::src/main.rs");
    store
        .upsert("alpha", &stale, vec![0.0; DIMS], row_payload("stale"))
        .await
        .expect("the stale retry is isolated");
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("live lookup")
        .expect("live row exists");
    assert_eq!(payload.content, "content-src/main.rs");
}

#[tokio::test]
async fn a_bare_id_starting_with_its_namespace_keeps_its_identity() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("alpha::src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("re-ingest the qualified identity");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
    let (_, payload) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified lookup")
        .expect("the legacy row owns its qualified identity");
    assert_eq!(payload.content, "updated");
}

/// A publication on another database must not invalidate this store's
/// cached alias map: the publication epoch is keyed per database path, not
/// shared process-wide.
#[tokio::test]
async fn an_alias_epoch_bump_on_another_database_does_not_invalidate_this_cache() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store.load_legacy_aliases().await.expect("cache the alias");
    assert!(store
        .legacy_aliases_loaded
        .load(std::sync::atomic::Ordering::Acquire));

    let other_dir = tempfile::tempdir().unwrap();
    let other = open(&other_dir.path().join("other.lbug"));
    other.invalidate_legacy_aliases();

    // A reload would hit the injected failure; a cache hit resolves.
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::src/main.rs")
            .await
            .expect("the other database's publication leaves this cache valid")
            .as_deref(),
        Some("src/main.rs")
    );
}

/// A failed alias lookup is not a read miss: with a direct hit the read
/// still answers (and says the lookup failed), and without one the
/// original error chain survives to the caller.
#[tokio::test]
async fn a_failed_alias_lookup_keeps_its_error_and_only_forgives_a_direct_hit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("alias-read.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("the store opens");
    // Force the alias map to reload, and that reload to fail.
    store.invalidate_legacy_aliases();
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("a direct hit is not turned into an error")
        .expect("the direct row exists");
    assert_eq!(payload.content, "content-src/main.rs");

    // Nothing answers the read: the alias failure is the error, with its
    // cause still attached.
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let error = store
        .get("alpha", "alpha::no/such.rs")
        .await
        .expect_err("a miss plus an alias failure is an error");
    let chain = format!("{error:#}");
    assert!(
        chain.contains("legacy alias lookup failed during read"),
        "{chain}"
    );
    assert!(
        chain.contains("legacy id alias load failed (injected transient failure)"),
        "the source error is preserved: {chain}"
    );
}

/// A corrupt active-generation pointer is an error, never an empty set:
/// skipping it would silently mark a live generation as superseded.
#[test]
fn a_corrupt_active_generation_pointer_fails_closed() {
    assert_eq!(
        active_generation_pointer_of(&lbug::Value::Int64(7), "ns").expect("a real pointer"),
        7
    );
    assert_eq!(
        active_generation_pointer_of(&lbug::Value::Int64(0), "ns").expect("no pointer"),
        0
    );
    for corrupt in [
        lbug::Value::String("not-a-number".to_string()),
        lbug::Value::Null(lbug::LogicalType::Any),
    ] {
        let error = active_generation_pointer_of(&corrupt, "ns")
            .expect_err("a corrupt pointer is an error");
        assert!(
            format!("{error:#}").contains("unreadable active_generation"),
            "{error:#}"
        );
    }
}

/// A non-numeric embedding cell is corruption: the reader refuses it
/// instead of returning a silently shorter vector.
#[test]
fn a_non_numeric_embedding_cell_is_an_error_not_a_truncated_vector() {
    let good = lbug::Value::Array(
        lbug::LogicalType::Any,
        vec![lbug::Value::Float(1.0), lbug::Value::Double(2.0)],
    );
    assert_eq!(
        vector_from_value(&good).expect("numeric cells"),
        vec![1.0f32, 2.0]
    );
    let corrupt = lbug::Value::Array(
        lbug::LogicalType::Any,
        vec![lbug::Value::Float(1.0), lbug::Value::Int64(2)],
    );
    assert!(vector_from_value(&corrupt).is_err());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_cached_alias_is_revalidated_after_another_handle_publishes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .load_legacy_aliases()
        .await
        .expect("cache the pre-publication alias");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
    // The engine forbids two `Database` handles in one process, so model
    // the other handle's publication by repointing the stored alias and
    // bumping the per-database epoch exactly as that handle would.
    store
        .with_conn(|conn| {
            conn.query(
                "MATCH (a:LegacyIdAlias {canonical_id: 'alpha::src/main.rs'}) \
                     SET a.id = 'alpha::9::src/main.rs'",
            )?;
            Ok(())
        })
        .await
        .expect("alias repointed");
    store
        .legacy_alias_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::src/main.rs")
            .await
            .expect("revalidated lookup")
            .as_deref(),
        Some("alpha::9::src/main.rs")
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_alias_load_racing_a_publication_is_not_installed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .legacy_alias_load_race
        .store(1, std::sync::atomic::Ordering::Relaxed);
    store
        .load_legacy_aliases()
        .await
        .expect("the read itself succeeds");
    assert!(
        !store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "a map that raced a publication stays unloaded"
    );
}

/// A load that races a publication on a handle which already cached an
/// alias map must discard that map and mark the cache unloaded. Leaving
/// `loaded == true` beside the pre-race map would serve the stale target on
/// the next lookup.
#[tokio::test]
async fn an_alias_load_racing_a_publication_clears_an_already_loaded_cache() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .load_legacy_aliases()
        .await
        .expect("cache the pre-publication alias");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );

    // The other handle's publication repoints the stored alias; this
    // handle's in-flight load reads the new map but loses the race to
    // install it.
    store
        .with_conn(|conn| {
            conn.query(
                "MATCH (a:LegacyIdAlias {canonical_id: 'alpha::src/main.rs'}) \
                     SET a.id = 'alpha::9::src/main.rs'",
            )?;
            Ok(())
        })
        .await
        .expect("alias repointed");
    store
        .legacy_alias_load_race
        .store(1, std::sync::atomic::Ordering::Relaxed);
    store
        .load_legacy_aliases()
        .await
        .expect("the read itself succeeds");
    assert!(
        !store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "a raced load must not leave the pre-race map marked current"
    );
    assert!(
        store
            .legacy_aliases
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty(),
        "the pre-race map is discarded"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("alpha::9::src/main.rs"),
        "the next lookup re-reads the repointed target"
    );
}

/// Finding 1 (#590): legacy alias migration must run under the migration
/// write budget, not the 250ms read turn budget used by `with_conn`.
/// PR #741 P2: recovery + alias refresh must run in ONE writer turn so a
/// concurrent upsert cannot observe recovered namespaces with stale aliases.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn load_legacy_aliases_runs_migration_under_migration_write_budget() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#),
            // One row per migration branch: an unproven row is quarantined,
            // and a protected import keeps its NULL namespace and metadata.
            &insert_row("orphan-legacy", None, "{}"),
            &insert_row(
                "protected-legacy",
                None,
                r#"{"mesh":{"origin":"foreign"},"kept":"yes"}"#,
            ),
        ],
    );
    let store = open(&db);
    assert_eq!(
        store
            .migration_write_deadline_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );

    let epoch_before = store
        .legacy_alias_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    store
        .load_legacy_aliases()
        .await
        .expect("lazy alias load should migrate under migration budget");
    if !store
        .legacy_aliases_loaded
        .load(std::sync::atomic::Ordering::Acquire)
    {
        // A publication on this database bumped its alias epoch while this
        // load was in flight, so it refused to publish a map that may be
        // stale. The migration work already ran; reload to publish.
        //
        // Assert the cause before retrying: an unloaded cache after a
        // successful load is only excusable as a publication race, and a
        // blind retry would hide any other failure behind a second load.
        assert_ne!(
                store
                    .legacy_alias_epoch
                    .load(std::sync::atomic::Ordering::Acquire),
                epoch_before,
                "an unloaded cache after a successful load must be an epoch bump, not an arbitrary failure"
            );
        store
            .load_legacy_aliases()
            .await
            .expect("retry alias load after concurrent epoch bump");
    }

    assert_eq!(
            store
                .migration_write_deadline_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "null-namespace recovery and alias refresh must run in one write_with_deadline_migration turn"
        );
    assert!(
        store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "alias map is published after migration"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "recovered row must be present in published alias map"
    );
    assert_eq!(
        count_memory(
            &store,
            &format!(
                "m.id = 'orphan-legacy' AND m.namespace = '{}'",
                QUARANTINE_NAMESPACE
            )
        )
        .await,
        1,
        "an unproven legacy row is quarantined, not left unowned"
    );
    assert_eq!(
        count_memory(&store, "m.id = 'protected-legacy' AND m.namespace IS NULL").await,
        1,
        "a protected import is never quarantined or given a namespace"
    );
    assert_eq!(
        alias_target(&store, "protected-legacy").await,
        None,
        "a protected row is not aliased without corroboration"
    );
}

/// F0583 owner decision: one-turn migration is accepted, so the writer
/// turn is held through BOTH heavy legs (NULL-namespace recovery and alias
/// refresh). Seed many rows so both legs do real work, assert the single
/// migration turn and both legs' effects, and record the measured hold of
/// that writer turn.
#[tokio::test]
async fn one_turn_migration_holds_writer_turn_for_both_heavy_legs() {
    const ROWS: usize = 250;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements: Vec<String> = (0..ROWS)
        .map(|index| {
            insert_row(
                &format!("legacy/file-{index:03}.rs"),
                None,
                r#"{"namespace":"alpha"}"#,
            )
        })
        .collect();
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);
    let store = open(&db);

    let started = std::time::Instant::now();
    store
        .load_legacy_aliases()
        .await
        .expect("both migration legs run in one writer turn");
    let elapsed = started.elapsed();

    assert_eq!(
        store
            .migration_write_deadline_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "recovery and alias refresh share one migration writer turn"
    );
    assert!(
        store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "alias map is published after the combined migration turn"
    );

    // Both heavy legs took effect: every row recovered its namespace and
    // every bare row gained a qualified alias.
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        ROWS as i64,
        "namespace recovery leg must recover every seeded legacy row"
    );
    assert_eq!(
        alias_count(&store).await,
        ROWS as i64,
        "alias refresh leg must record an alias for every recovered row"
    );
    assert_eq!(
        alias_target(&store, "alpha::legacy/file-000.rs")
            .await
            .as_deref(),
        Some("legacy/file-000.rs")
    );
    assert_eq!(
        alias_target(&store, "alpha::legacy/file-249.rs")
            .await
            .as_deref(),
        Some("legacy/file-249.rs")
    );

    // Measure the actual writer-turn hold recorded when the single
    // migration turn released.
    let holds = store
        .turn_holder
        .released_holds
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let migration_holds: Vec<std::time::Duration> = holds
        .iter()
        .filter(|(what, _)| what == "migrate_legacy_aliases_and_namespaces")
        .map(|(_, held)| *held)
        .collect();
    assert_eq!(
        migration_holds.len(),
        1,
        "the one-turn migration must hold the writer turn exactly once: {holds:?}"
    );
    let held = migration_holds[0];
    assert!(
        held > std::time::Duration::ZERO,
        "the measured writer-turn hold must be positive; elapsed={elapsed:?}"
    );
    assert!(
        held <= elapsed,
        "the turn hold cannot exceed the whole migration call: held={held:?}, elapsed={elapsed:?}"
    );
    eprintln!(
            "F0583 measured one-turn migration writer hold: {held:?} for {ROWS} heavy rows (whole call {elapsed:?})"
        );
}

/// Finding 2 (#590): a writer queued behind a held turn must report busy
/// within the short queue-wait bound, not the full migration budget.
#[tokio::test]
async fn migration_write_queue_wait_times_out_promptly_while_turn_held() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("busy.lbug");
    let store = open(&db);
    store.init("ns").await.expect("init store");

    let _held = store.write_lock.clone().lock_owned().await;
    let start = std::time::Instant::now();
    let err = store
        .write_with_deadline_migration("held migration", |_conn| Ok(()))
        .await
        .expect_err("queued migration must report busy while turn is held");
    let elapsed = start.elapsed();

    assert!(
        is_store_busy(&err),
        "expected store-busy error, got: {err:#}"
    );
    // The wait bound is 250 ms. Assert it actually waited (not an instant
    // refusal) and stayed near the bound rather than stretching to the
    // migration budget: a 1 s ceiling leaves scheduling margin without
    // accepting an 8x drift. The raised-env variant cannot run in-process
    // because the budget is read once per process; its value is covered by
    // `write_queue_wait_parses_every_shape`.
    assert!(
        elapsed >= std::time::Duration::from_millis(200),
        "the writer must really wait for the held turn; elapsed={elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "queue wait must be the short bound, not migration budget; elapsed={elapsed:?}"
    );

    drop(_held);
    store
        .write_with_deadline_migration("after release", |_conn| Ok(()))
        .await
        .expect("migration write should succeed after holder releases");
}

/// F0568 owner decision: the short queue-wait bound is global for every
/// admitted write, independent of that write's execution budget. A
/// long-budget ordinary write queued behind a held turn reports store-busy
/// at the queue-wait bound, not after its 30 s execution budget.
#[tokio::test]
async fn long_budget_admitted_write_queue_wait_uses_the_global_bound() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("busy.lbug");
    let store = open(&db);
    store.init("ns").await.expect("init store");

    let held = store.write_lock.clone().lock_owned().await;
    let start = std::time::Instant::now();
    let err = store
        .write_with_deadline_admitted(
            "long-budget held write",
            None,
            false,
            std::time::Duration::from_secs(30),
            std::panic::Location::caller(),
            |_conn| Ok(()),
        )
        .await
        .expect_err("queued long-budget write must report busy while turn is held");
    let elapsed = start.elapsed();

    assert!(
        is_store_busy(&err),
        "expected store-busy error, got: {err:#}"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(200),
        "the writer must really wait for the held turn; elapsed={elapsed:?}"
    );
    assert!(
            elapsed < std::time::Duration::from_secs(1),
            "queue wait must stay near the global 250ms bound, not the 30s execution budget; elapsed={elapsed:?}"
        );

    drop(held);
    store
        .write_with_deadline_admitted(
            "after release",
            None,
            false,
            std::time::Duration::from_secs(30),
            std::panic::Location::caller(),
            |_conn| Ok(()),
        )
        .await
        .expect("long-budget write should succeed after holder releases");
}

/// Finding 2 (#741 P2): queue wait must not consume the execution budget.
/// Execution deadline starts after turn acquisition.
#[tokio::test]
async fn queued_write_execution_budget_starts_after_turn_acquired() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("busy.lbug");
    let store = open(&db);
    store.init("ns").await.expect("init store");

    let held = store.write_lock.clone().lock_owned().await;
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;
        drop(held);
    });

    // Budget is 500ms. Old code anchored the deadline before the 180ms
    // queue wait, leaving ~320ms for execution, so a 400ms statement times
    // out. New code starts the execution deadline after acquiring the
    // turn, so 100ms of the full 500ms budget remains spare. The queue
    // wait stays well under its own 250ms bound.
    let start = std::time::Instant::now();
    store
        .write_with_deadline_admitted(
            "post-queue write",
            None,
            false,
            std::time::Duration::from_millis(500),
            std::panic::Location::caller(),
            |_conn| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                Ok(())
            },
        )
        .await
        .expect("execution budget must be fresh after queue wait");
    let elapsed = start.elapsed();
    releaser.await.expect("releaser");

    assert!(
        elapsed >= std::time::Duration::from_millis(580),
        "test must actually wait in queue then execute: {elapsed:?}"
    );
}

// =====================================================================
// PR #456 Wave 2 regression tests (#19, #7, #8, #6, #12, #17, #9, #11).
// =====================================================================

fn edge_statement(table: &str, from: &str, to: &str, source: &str) -> String {
    format!(
            "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) CREATE (a)-[:{table} {{source: '{}'}}]->(b)",
            escape_ladybug_string(from),
            escape_ladybug_string(to),
            escape_ladybug_string(source),
        )
}

async fn outgoing_edge_count(store: &LadybugStore, table: &str, id: &str) -> i64 {
    let table = table.to_string();
    let id = id.to_string();
    store
        .with_conn(move |conn| {
            let query = format!(
                "MATCH (a:Memory {{id: '{}'}})-[r:{}]->() RETURN count(r)",
                escape_ladybug_string(&id),
                table
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::Int64(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1))
        })
        .await
        .expect("edge count query")
}

async fn generation_closed(store: &LadybugStore, namespace: &str, generation: u64) -> bool {
    let namespace = namespace.to_string();
    store
        .with_conn(move |conn| generation_is_closed(conn, &namespace, generation))
        .await
        .expect("generation check")
}

fn generation_table_ddl() -> &'static str {
    "CREATE NODE TABLE IngestGeneration (id STRING, namespace STRING, source_key STRING, active_generation INT64, counter INT64, PRIMARY KEY (id))"
}

/// `#19`: the reserved namespace must not be a legal tenant name (so no
/// caller can ever address it), and a pre-existing tenant literally named
/// `_quarantine` must keep every row and every read path.
#[tokio::test]
async fn a_legacy_tenant_named_quarantine_keeps_its_rows_and_read_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let tenant_row = "CREATE (:Memory {id: 'tenant-row', namespace: '_quarantine', content: 'tenant content', user_id: 'tenant-user', memory_type: 'fact', agent_name: 'unknown', location: 'notes.md', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-tenant'})".to_string();
    let orphan = insert_row("orphan-row", None, "{}");
    let statements = [tenant_row, orphan];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");

    assert!(
        reject_quarantine_namespace(QUARANTINE_NAMESPACE, "a test").is_err(),
        "store mutation guards refuse the reserved quarantine namespace"
    );

    // The legacy `_quarantine` tenant is an ordinary tenant, untouched.
    assert!(store
        .get("_quarantine", "tenant-row")
        .await
        .expect("tenant lookup")
        .is_some());
    assert_eq!(
        store.list("_quarantine", None, None).await.unwrap().len(),
        1
    );
    let hits = store
        .search("_quarantine", vec![0.0; DIMS], 10, false, false)
        .await
        .expect("tenant search");
    assert!(
        hits.iter().any(|hit| hit.id == "tenant-row"),
        "a pre-existing `_quarantine` tenant stays searchable"
    );
    assert!(store
        .list_namespaces()
        .await
        .unwrap()
        .contains(&"_quarantine".to_string()));
    let graph = store
        .export_graph(false, true, &std::collections::HashMap::new(), None)
        .await
        .expect("export");
    assert!(graph.to_string().contains("tenant-row"));
    store
        .upsert(
            "_quarantine",
            "tenant-row-2",
            vec![0.0; DIMS],
            row_payload("tenant write"),
        )
        .await
        .expect("an ordinary tenant named `_quarantine` accepts writes");

    // The orphan moved to the real reserved namespace, hidden from every
    // ordinary surface and reachable only through recovery.
    assert_eq!(
        stored_namespace(&store, "orphan-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(store
        .list(QUARANTINE_NAMESPACE, None, None)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .get(QUARANTINE_NAMESPACE, "orphan-row")
        .await
        .unwrap()
        .is_none());
    assert!(store
        .get_quarantined("orphan-row")
        .await
        .expect("recovery lookup")
        .is_some());
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.quarantined, 1);
    assert_eq!(report.null_namespace_recovered, 0);
}

/// `#7`: every mutator refuses the reserved namespace and a refusal leaves
/// the quarantined row and its edges exactly as they were.
#[tokio::test]
async fn quarantine_mutators_are_refused_and_preserve_rows_and_edges() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let orphan = insert_row_with_location("orphan", None, "{}", "src/orphan.rs");
    let tenant = insert_row("alpha-file", Some("alpha"), "{}");
    let edge = edge_statement("RELATES_TO", "orphan", "alpha-file", "alpha");
    let statements = [rel_table_ddl().to_string(), orphan, tenant, edge];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(outgoing_edge_count(&store, "RELATES_TO", "orphan").await, 1);

    let error = store
        .delete(QUARANTINE_NAMESPACE, "orphan")
        .await
        .expect_err("delete must refuse the reserved namespace");
    assert!(
        error.to_string().contains("reserved for store migration"),
        "{error}"
    );
    assert!(store.get_quarantined("orphan").await.unwrap().is_some());
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "orphan").await,
        1,
        "a refused delete keeps the row's edges"
    );

    assert!(store
        .relocate("orphan", QUARANTINE_NAMESPACE, "alpha")
        .await
        .is_err());
    assert!(store
        .relocate("orphan", "alpha", QUARANTINE_NAMESPACE)
        .await
        .is_err());
    assert!(store.clear_ingested(QUARANTINE_NAMESPACE).await.is_err());
    assert!(store
        .increment_metadata_counter(QUARANTINE_NAMESPACE, "orphan", "hits")
        .await
        .is_err());
    assert!(store
        .increment_access_count(QUARANTINE_NAMESPACE, "orphan")
        .await
        .is_err());
    assert!(store
        .begin_generation(QUARANTINE_NAMESPACE, "source-a")
        .await
        .is_err());
    assert!(store
        .publish_generation(QUARANTINE_NAMESPACE, "source-a", 1)
        .await
        .is_err());
    assert!(store
        .abort_generation(QUARANTINE_NAMESPACE, "source-a", 1)
        .await
        .is_err());
    assert!(store
        .reconcile_declared_edges(QUARANTINE_NAMESPACE, "orphan", "RELATES_TO", &[])
        .await
        .is_err());
    assert!(store
        .rebind_declared_edges(QUARANTINE_NAMESPACE, "orphan", "RELATES_TO", &[], &[])
        .await
        .is_err());
    assert!(store
        .relink_edges(QUARANTINE_NAMESPACE, "source-a")
        .await
        .is_err());
    assert!(store
        .prune_generations(QUARANTINE_NAMESPACE, 2)
        .await
        .is_err());
    assert!(store
        .delete_generation(QUARANTINE_NAMESPACE, 1)
        .await
        .is_err());
    assert!(store
        .repair_namespace_hygiene(QUARANTINE_NAMESPACE)
        .await
        .is_err());

    let action_error = store
        .commit_action_batch(
            QUARANTINE_NAMESPACE,
            crate::rdf::action::ActionWriteSet {
                expected_heads: Vec::new(),
                writes: Vec::new(),
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a kinetic action batch must refuse the reserved namespace");
    assert!(matches!(
        action_error,
        crate::rdf::action::ActionError::Storage(_)
    ));

    // The refused mutators changed nothing.
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(outgoing_edge_count(&store, "RELATES_TO", "orphan").await, 1);
}

/// `#7`: a quarantined row is not an exact edge target, so an ordinary
/// upsert cannot bind a new tenant edge onto it.
#[tokio::test]
async fn a_quarantined_row_is_not_an_exact_edge_target() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let quarantined = insert_row_with_location(
        "beta::orphan-exact",
        None,
        r#"{"namespace":"alpha"}"#,
        "orphan-exact",
    );
    let tenant = insert_row("alpha-file", Some("alpha"), "{}");
    // Positive control: the same declaration path must still bind a live
    // tenant target, so the assertions below cannot pass vacuously.
    let live_target = insert_row("alpha::live-target", Some("alpha"), "{}");
    let statements = [
        rel_table_ddl().to_string(),
        quarantined,
        tenant,
        live_target,
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "beta::orphan-exact")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );

    let mut payload = row_payload("declares a quarantined target");
    payload.metadata = json!({ "related_to": ["beta::orphan-exact", "alpha::live-target"] });
    store
        .upsert("alpha", "alpha-declarer", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands without binding the edge");
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-declarer").await,
        1,
        "the live target binds and the quarantined target does not"
    );
    assert!(
        store
            .has_edge(
                "alpha",
                "alpha-declarer",
                "RELATES_TO",
                "alpha::live-target"
            )
            .await
            .expect("edge lookup"),
        "the positive-control target gains the edge"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory {id: 'beta::orphan-exact'}) RETURN count(r)"
                    .to_string()
            )
            .await,
            0,
            "no ordinary edge may bind onto a quarantined row"
        );
}

/// `#7`: an *unqualified* declaration is not exempt from the quarantine
/// boundary. Mention canonicalization does not know the quarantined row, so
/// the target stays a bare id; the resolver and the edge statement must
/// still refuse it (a global exact-id MATCH would otherwise bind it).
#[tokio::test]
async fn an_unqualified_declaration_never_binds_an_edge_to_a_quarantined_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("orphan", None, "{}"),
        // Positive control: an ordinary bare target in the same namespace
        // resolves on the very same unqualified path.
        insert_row("live-bare", Some("alpha"), "{}"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );

    let mut payload = row_payload("declares a quarantined bare target");
    payload.metadata = json!({ "related_to": ["orphan", "live-bare"] });
    store
        .upsert("alpha", "alpha-doc", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands without binding the edge");
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-doc").await,
        1,
        "only the live bare target binds"
    );
    assert!(
        store
            .has_edge("alpha", "alpha-doc", "RELATES_TO", "live-bare")
            .await
            .expect("edge lookup"),
        "the positive-control target gains the edge"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) RETURN count(r)"
                .to_string()
        )
        .await,
        0,
        "the quarantined row gains no incoming edge"
    );
}

/// `#7`/`#14`: replaying a retained declaration (and the exact-mode vault
/// path) must recreate a live edge while never materializing an edge whose
/// endpoint is quarantined. Neither declarer has any edge before the
/// replay, so a disabled replay cannot pass on an earlier upsert's work.
/// Provenance is only stamped for a binding the replay actually created.
#[tokio::test]
async fn relink_edges_never_replays_an_edge_onto_a_quarantined_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // Seed only the quarantined row and the relationship table. The live
    // positive-control target is created *after* both declarers, so neither
    // upsert can materialize an edge.
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("orphan", None, "{}"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );

    // Declarers must be non-ingested rules/facts so `relink_edges` treats
    // them as live declarations rather than an un-published ingested file.
    let mut payload = row_payload("declares a quarantined bare target");
    payload.user_id = "agent".to_string();
    payload.memory_type = "rule".to_string();
    payload.metadata = json!({ "related_to": ["orphan", "alpha::live-target"] });
    store
        .upsert("alpha", "alpha-doc", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands");

    let mut vault_payload = row_payload("declares a quarantined exact target");
    vault_payload.user_id = "agent".to_string();
    vault_payload.memory_type = "rule".to_string();
    vault_payload.metadata = json!({
        "exact_edge_targets": true,
        "vault_source": true,
        "_ns_trusted_vault_import": true,
        "related_to": ["orphan", "alpha::live-target"],
    });
    // Vault-owned seed: only the trusted importer keeps its stamps
    // past the store boundary.
    vault_payload.agent_name = Some(VAULT_IMPORTER_AGENT.to_string());
    store
        .upsert("alpha", "alpha-vault", vec![0.0; DIMS], vault_payload)
        .await
        .expect("the exact-mode upsert lands");

    // The live target appears only now. An upsert never runs the replay, so
    // both declarations are still unresolved at this point.
    store
        .upsert(
            "alpha",
            "alpha::live-target",
            vec![0.0; DIMS],
            row_payload("live target"),
        )
        .await
        .expect("the live target lands");

    for declarer in ["alpha-doc", "alpha-vault"] {
        assert_eq!(
            outgoing_edge_count(&store, "RELATES_TO", declarer).await,
            0,
            "{declarer} has no edge before the replay, so the later assertions are not vacuous"
        );
    }

    store
        .relink_edges("alpha", "source-a")
        .await
        .expect("the replay runs");

    for declarer in ["alpha-doc", "alpha-vault"] {
        assert_eq!(
            outgoing_edge_count(&store, "RELATES_TO", declarer).await,
            1,
            "{declarer} binds only the live target, never the quarantined row"
        );
        assert!(
            store
                .has_edge("alpha", declarer, "RELATES_TO", "alpha::live-target")
                .await
                .expect("edge lookup"),
            "{declarer} gains the live target from the replay"
        );
        assert!(
            !store
                .has_edge("alpha", declarer, "RELATES_TO", "orphan")
                .await
                .expect("edge lookup"),
            "the replay never binds the quarantined row"
        );
        let metadata = stored_metadata(&store, declarer)
            .await
            .expect("declarer metadata");
        let metadata: serde_json::Value =
            serde_json::from_str(&metadata).expect("declarer metadata is JSON");
        if declarer == "alpha-vault" {
            let sources = metadata
                .get("edge_sources")
                .and_then(|sources| sources.as_array())
                .expect("declarer edge_sources");
            let resolved_targets: Vec<&str> = sources
                .iter()
                .filter_map(|entry| entry.get("resolved_target").and_then(|t| t.as_str()))
                .collect();
            assert!(
                resolved_targets.contains(&"alpha::live-target"),
                "{declarer} provenance cites the live target: {resolved_targets:?}"
            );
            assert!(
                !resolved_targets.contains(&"orphan"),
                "no edge_sources entry may claim a binding that never materialized"
            );
        } else {
            assert!(
                metadata.get("edge_sources").is_none(),
                "ordinary declarer {declarer} must not gain edge_sources: {metadata:?}"
            );
        }
    }
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) RETURN count(r)"
                .to_string()
        )
        .await,
        0
    );
}

/// `#8`: no ordinary graph, export, file-form, generation or lexical read
/// path may return or index a quarantined row or edge — including a
/// quarantined row whose id still begins with a tenant prefix.
#[tokio::test]
async fn quarantined_rows_never_leak_through_read_export_or_lexical_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let orphan_a = insert_row_with_location("orphan-a", None, "{}", "src/main.rs");
    let orphan_b = insert_row_with_location(
        "alpha::7::orphan-b",
        None,
        r#"{"namespace":"beta"}"#,
        "src/orphan.rs",
    );
    // A non-structural tenant row so the lexical rebuild has exactly one
    // indexable document (`file` rows are deliberately not indexed).
    let tenant = "CREATE (:Memory {id: 'alpha-file', namespace: 'alpha', content: 'content-alpha-file', user_id: 'auto-ingestor', memory_type: 'fact', agent_name: 'unknown', location: 'src/main.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-alpha-file'})".to_string();
    // An unrecoverable `NULL`-namespace row whose type is just as
    // indexable as the tenant's: `fact` is not a structural type, so the
    // only reason the whole-store rebuild leaves it out is the quarantine
    // guard. Without it the `indexed == 1` assertion below would pass
    // vacuously on the structural-type skip alone.
    let orphan_fact = "CREATE (:Memory {id: 'orphan-fact', content: 'orphan fact secret needle', user_id: 'auto-ingestor', memory_type: 'fact', agent_name: 'unknown', location: 'src/orphan-fact.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-orphan-fact'})".to_string();
    let statements = [
        rel_table_ddl().to_string(),
        orphan_a,
        orphan_b,
        orphan_fact,
        tenant,
        edge_statement("RELATES_TO", "orphan-a", "alpha-file", "alpha"),
        edge_statement("RELATES_TO", "orphan-a", "alpha::7::orphan-b", "alpha"),
        edge_statement("RELATES_TO", "alpha-file", "alpha::7::orphan-b", "alpha"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan-a").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "alpha::7::orphan-b")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "orphan-fact").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "an unrecoverable NULL-namespace `fact` row is quarantined"
    );

    // Direct traversal of the reserved namespace is empty.
    let direct = store
        .related(crate::traits::RelatedRequest {
            namespace: QUARANTINE_NAMESPACE,
            seed: "orphan-a",
            relations: &[],
            direction: crate::graph_read::related::Direction::Both,
            max_hops: 2,
            memory_types: &[],
            limit: 50,
            cursor: None,
            cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy::new(true, vec![]),
        })
        .await
        .expect("direct quarantine traversal");
    assert!(direct.nodes.is_empty() && direct.edges.is_empty());

    // `#8`: the public graph-read API refuses the recovery namespace even
    // for an edge that exists in the database between two quarantined rows.
    assert!(!store
        .has_edge(
            QUARANTINE_NAMESPACE,
            "orphan-a",
            "RELATES_TO",
            "alpha::7::orphan-b",
        )
        .await
        .expect("quarantine has_edge"));

    // Cross-namespace traversal from a tenant must not walk into it, even
    // though `alpha::7::orphan-b` still carries the `alpha` prefix.
    let cross = store
        .related(crate::traits::RelatedRequest {
            namespace: "alpha",
            seed: "alpha-file",
            relations: &[],
            direction: crate::graph_read::related::Direction::Both,
            max_hops: 2,
            memory_types: &[],
            limit: 50,
            cursor: None,
            cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy::new(true, vec![]),
        })
        .await
        .expect("cross-namespace traversal");
    let leaked_nodes: Vec<&str> = cross
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .filter(|id| id.contains("orphan"))
        .collect();
    assert!(
        leaked_nodes.is_empty(),
        "cross-namespace traversal leaked: {leaked_nodes:?}"
    );

    assert!(store
        .memories_for_file_forms(
            QUARANTINE_NAMESPACE,
            None,
            &["src/main.rs".to_string()],
            None,
            false,
            &[],
            &[],
            10,
        )
        .await
        .expect("file forms")
        .hits
        .is_empty());
    assert!(store
        .list_edges(QUARANTINE_NAMESPACE)
        .await
        .unwrap()
        .is_empty());
    let (docs, edges) = store
        .export_wasm_snapshot(QUARANTINE_NAMESPACE, true)
        .await
        .expect("quarantine snapshot");
    assert!(docs.is_empty() && edges.is_empty());

    let (related_memories, ast_summary) = store
        .ast_neighborhood_for_file(QUARANTINE_NAMESPACE, None, "src/main.rs", &[])
        .await
        .expect("quarantine AST neighborhood");
    assert!(related_memories.is_empty());
    assert_eq!(ast_summary["blast_radius_count"], json!(0));
    assert_eq!(ast_summary["symbols"], json!([]));
    assert_eq!(ast_summary["callers"], json!([]));
    assert_eq!(ast_summary["callees"], json!([]));
    assert_eq!(ast_summary["imports"], json!([]));
    assert_eq!(ast_summary["importers"], json!([]));
    assert_eq!(ast_summary["truncated"], json!(false));
    assert_eq!(ast_summary["truncated_collections"], json!([]));
    assert_eq!(ast_summary["related_memories_truncated"], json!(false));

    assert!(store
        .resolve_canonical_file_seed_id(QUARANTINE_NAMESPACE, &["src/main.rs".to_string()])
        .await
        .unwrap()
        .is_none());
    assert!(store
        .nearest_by_raw_distance(
            QUARANTINE_NAMESPACE,
            vec![0.0; DIMS],
            crate::traits::RawDistanceQuery {
                limit: 5,
                scope: crate::traits::DedupCandidateScope::Domain,
            },
        )
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .find_active_exact_content(
            QUARANTINE_NAMESPACE,
            "content-orphan-a",
            crate::traits::DedupCandidateScope::Domain,
        )
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .dangling_edges(QUARANTINE_NAMESPACE)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .project_namespace_rdf(QUARANTINE_NAMESPACE, crate::rdf::Tier::Domain, 0)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .rebuild_lexical_index(Some(QUARANTINE_NAMESPACE))
            .await
            .unwrap(),
        0
    );

    // A whole-store rebuild indexes every reachable tenant row and no
    // quarantine row: one ordinary row is seeded here, and the quarantined
    // `fact` row is just as indexable, so `1` (not `2`) proves the guard.
    let (indexed, version) = store
        .rebuild_tantivy_lexical(None)
        .await
        .expect("whole-store lexical rebuild");
    assert_eq!(
        indexed, 1,
        "only the ordinary tenant row is indexed; the quarantined `fact` row is not"
    );
    assert!(!version.is_empty());
    assert_eq!(
        store
            .active_generations_public(QUARANTINE_NAMESPACE)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .generation_nodes(QUARANTINE_NAMESPACE, 1)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .generation_summary(QUARANTINE_NAMESPACE, 1)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .active_generation(QUARANTINE_NAMESPACE, "source-a")
            .await
            .unwrap(),
        0
    );

    // `export_wasm_snapshot` for a tenant never carries quarantined ids.
    let (tenant_docs, tenant_edges) = store
        .export_wasm_snapshot("alpha", true)
        .await
        .expect("tenant snapshot");
    assert!(tenant_docs.iter().all(|doc| !doc.id.contains("orphan")));
    assert!(tenant_edges
        .iter()
        .all(|edge| !edge.source.contains("orphan") && !edge.target.contains("orphan")));

    // Recovery still reaches the quarantined rows.
    assert!(store.get_quarantined("orphan-a").await.unwrap().is_some());
    assert!(store
        .get_quarantined("alpha::7::orphan-b")
        .await
        .unwrap()
        .is_some());
    assert!(
        store
            .get_quarantined("orphan-fact")
            .await
            .unwrap()
            .is_some(),
        "the quarantined `fact` row is still recoverable"
    );
}

/// `#6`: a `begin_generation` that lands after the pre-turn alias lookup
/// must not redirect the write onto the live legacy row. The fresh staging
/// marker keeps the generation-scoped `requested_id`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_staging_marker_keeps_the_generation_scoped_requested_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("aliasrace"), "{}")],
    );

    let store = std::sync::Arc::new(open(&db));
    store.init("aliasrace").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "aliasrace::src/main.rs")
            .await
            .as_deref(),
        Some("src/main.rs")
    );

    let guard = alias_race_hook::arm("aliasrace");
    let writer = {
        let store = std::sync::Arc::clone(&store);
        tokio::spawn(async move {
            store
                .upsert(
                    "aliasrace",
                    "aliasrace::1::src/main.rs",
                    vec![0.0; DIMS],
                    row_payload("staged write"),
                )
                .await
        })
    };
    alias_race_hook::wait_until_arrived();

    let generation = store
        .begin_generation("aliasrace", "source-a")
        .await
        .expect("generation begins after the alias lookup");
    assert_eq!(generation, 1);
    drop(guard);

    tokio::time::timeout(std::time::Duration::from_secs(60), writer)
        .await
        .expect("the paused upsert resumes")
        .expect("writer task")
        .expect("the staged upsert lands");

    let (_, staged) = store
        .get("aliasrace", "aliasrace::1::src/main.rs")
        .await
        .expect("staged lookup")
        .expect("the staged row exists");
    assert_eq!(staged.content, "staged write");
    let (_, bare) = store
        .get("aliasrace", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a fresh marker must keep the write on its scoped id"
    );
    assert_eq!(count_memory(&store, "m.namespace = 'aliasrace'").await, 2);

    store
        .abort_generation("aliasrace", "source-a", generation)
        .await
        .expect("the generation aborts");
    assert!(store
        .get("aliasrace", "aliasrace::1::src/main.rs")
        .await
        .expect("staged lookup after abort")
        .is_none());
    let (_, bare) = store
        .get("aliasrace", "src/main.rs")
        .await
        .expect("bare lookup after abort")
        .expect("the legacy row survives the abort");
    assert_eq!(bare.content, "content-src/main.rs");
}

/// `#12`: an aborted generation remains durably closed, so a retried scoped
/// write never falls through the legacy alias.
#[tokio::test]
async fn an_aborted_generation_is_closed_for_a_retried_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert("alpha", &staged_id, vec![0.0; DIMS], row_payload("staged"))
        .await
        .expect("the staged write lands");
    store
        .abort_generation("alpha", "source-a", generation)
        .await
        .expect("the generation aborts");
    assert!(generation_closed(&store, "alpha", generation).await);

    store
        .upsert("alpha", &staged_id, vec![0.0; DIMS], row_payload("retried"))
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "an aborted generation must not mutate the live bare row"
    );
}

/// `#12`: a source-keyed pointer row alone proves the generation was
/// allocated, even without the namespace counter row.
#[tokio::test]
async fn a_source_keyed_only_pointer_marks_the_generation_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let source_row = "CREATE (:IngestGeneration {id: 'alpha::source-a', namespace: 'alpha', source_key: 'source-a', active_generation: 0, counter: 1})".to_string();
    let memory_ddl_string = memory_ddl("id");
    let legacy_row = insert_row("src/main.rs", Some("alpha"), "{}");
    let statements = vec![
        memory_ddl_string.as_str(),
        legacy_row.as_str(),
        source_row.as_str(),
    ];
    seed(&db, generation_table_ddl(), &statements);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(generation_closed(&store, "alpha", 1).await);
    assert!(!generation_closed(&store, "alpha", 2).await);

    store
        .upsert(
            "alpha",
            "alpha::1::src/main.rs",
            vec![0.0; DIMS],
            row_payload("retried"),
        )
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a closed generation must not overwrite the bare row"
    );
}

/// `#12`: the allocation high-water mark is recorded BEFORE the staging
/// marker and the staged rows are deleted. A counter failure therefore
/// leaves the marker (and the rows) intact — a fresh marker keeps a retried
/// scoped write on its own id — and a successful recording makes
/// `generation_is_closed` durable even if a later delete fails.
#[tokio::test]
async fn an_abort_counter_failure_keeps_the_staging_marker_and_protects_live_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    // Model a generation whose only allocation evidence is the marker and
    // the source pointer (allocated by an older binary): no namespace
    // counter row proves it.
    store
        .with_conn(|conn| {
            conn.query("MATCH (g:IngestGeneration) WHERE g.id = 'alpha' DELETE g")?;
            Ok(())
        })
        .await
        .expect("the namespace counter row is removed");
    assert!(
        !generation_closed(&store, "alpha", generation).await,
        "without allocation evidence the generation reads as open"
    );

    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert("alpha", &staged_id, vec![0.0; DIMS], row_payload("staged"))
        .await
        .expect("the staged write lands");

    let faults = FaultGuard::arm(&store, &[fault_injection::Fault::AbortCounterRecord]);
    let error = store
        .abort_generation("alpha", "source-a", generation)
        .await
        .expect_err("the counter cannot be recorded");
    assert!(
        error
            .to_string()
            .contains("injected counter record failure"),
        "unexpected error: {error}"
    );

    let marker = store
        .with_conn(move |conn| staging_marker_state(conn, "alpha", generation))
        .await
        .expect("marker state");
    assert!(
        matches!(marker, StagingMarkerState::Fresh),
        "the staging marker must survive a failed counter record"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:StagingGeneration) RETURN count(s)".to_string()
        )
        .await,
        1
    );
    let staged_prefix = escape_ladybug_string(&crate::parser::ingest::generation_scoped_id(
        "alpha", generation, "",
    ));
    assert_eq!(
            query_count(
                &store,
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = 'alpha' AND m.id STARTS WITH '{staged_prefix}' RETURN count(m)"
                )
            )
            .await,
            1,
            "the staged row is still present"
        );

    // The fresh marker keeps the retried write on its scoped id, so the
    // live bare row is untouched even though the generation looks open.
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("retried while the abort is incomplete"),
        )
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a failed abort must not expose the live bare row"
    );

    drop(faults);
    store
        .abort_generation("alpha", "source-a", generation)
        .await
        .expect("the abort completes once recording works");
    assert!(generation_closed(&store, "alpha", generation).await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:StagingGeneration) RETURN count(s)".to_string()
        )
        .await,
        0,
        "the successful abort removes the marker"
    );

    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("retried after abort"),
        )
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a closed generation must not mutate the live bare row"
    );
}

/// `#12`: multi-source pointers keep the live generation open and the
/// aborted one closed.
#[tokio::test]
async fn a_multi_source_store_closes_only_the_aborted_generation() {
    let dir = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(dir.path().join("multi.lbug"), DIMS).unwrap();
    store.init("alpha").await.unwrap();

    let first = store.begin_generation("alpha", "source-a").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("source a"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", "source-a", first)
        .await
        .unwrap();

    let second = store.begin_generation("alpha", "source-b").await.unwrap();
    assert_eq!(second, first + 1);
    store
        .abort_generation("alpha", "source-b", second)
        .await
        .unwrap();

    assert!(!generation_closed(&store, "alpha", first).await);
    assert!(generation_closed(&store, "alpha", second).await);
    assert!(!generation_closed(&store, "alpha", second + 1).await);
}

/// `#12`: a store with no `IngestGeneration` table has never begun a
/// generation, so nothing is closed.
#[tokio::test]
async fn a_missing_generation_table_reads_as_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    assert!(!generation_closed(&store, "alpha", 1).await);
    assert!(!generation_closed(&store, "alpha", 0).await);
}

/// `#17`: a verified pre-init write recovers eligible NULL namespaces
/// before aliasing, so the qualified write updates the legacy row in place.
#[tokio::test]
async fn a_pre_init_write_recovers_null_namespaces_before_aliasing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db);
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("pre-init write"),
        )
        .await
        .expect("the pre-init write lands");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the NULL namespace is recovered before the alias is used"
    );
    assert_eq!(count_memory(&store, "true").await, 1);
    let (_, row) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("lookup")
        .expect("the row exists");
    assert_eq!(row.content, "pre-init write");

    store.init("alpha").await.expect("the later init migrates");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 0);
    assert_eq!(count_memory(&store, "true").await, 1, "no duplicate row");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
}

/// `#17`: an existing (empty or stale) alias table must not suppress NULL
/// recovery. A pre-init write still recovers the bare row before aliasing,
/// so the qualified write updates it in place instead of duplicating it.
#[tokio::test]
async fn an_existing_alias_table_still_recovers_pending_null_rows_before_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // The alias table already exists — exactly what a partially completed
    // migration leaves behind — but holds no entry for the bare row.
    let alias_table = "CREATE NODE TABLE LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))";
    seed(
        &db,
        alias_table,
        &[
            &memory_ddl("id"),
            &insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("the pre-init write lands");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the pending NULL row is recovered even though the alias table exists"
    );
    assert_eq!(count_memory(&store, "true").await, 1, "no duplicate row");
    let (_, row) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("lookup")
        .expect("the recovered row exists");
    assert_eq!(row.content, "updated");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );

    store.init("alpha").await.expect("the later init migrates");
    assert_eq!(
        count_memory(&store, "true").await,
        1,
        "the later init keeps the single recovered row"
    );
}

/// `#17`: a failed namespace recovery during `init` does not record
/// aliases, so the store cannot present an alias table beside recoverable
/// NULL rows. The open stays non-blocking, and the next write retries and
/// recovers before writing.
#[tokio::test]
async fn a_failed_init_namespace_recovery_skips_alias_creation_and_recovers_before_next_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::NullNamespaceRecovery]);
        store
            .init("alpha")
            .await
            .expect("a failed namespace recovery never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        assert!(
            !table_exists(&store, "LegacyIdAlias").await,
            "a failed namespace recovery must not record aliases"
        );
    }

    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("recovered on write"),
        )
        .await
        .expect("the post-init write retries recovery");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the next write recovers the NULL row before aliasing"
    );
    assert_eq!(count_memory(&store, "true").await, 1, "no duplicate row");
    let (_, row) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("lookup")
        .expect("the recovered row exists");
    assert_eq!(row.content, "recovered on write");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
}

/// `#17`: a failure partway through alias recording leaves a real but
/// incomplete `LegacyIdAlias` table. The open reports it and stays
/// non-blocking, but the partial table must never be trusted: a qualified
/// write while it is still incomplete fails closed, and once the fault is
/// gone the same write records the missing alias and updates in place.
#[tokio::test]
async fn a_mid_alias_recording_failure_fails_closed_and_recovers_before_next_qualified_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // Two bare rows in one tenant and zero NULL namespaces: the alias leg
    // is the only thing that can keep a qualified write from duplicating
    // the second row.
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", Some("alpha"), "{}"),
            &insert_row("src/b.rs", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    let guard = FaultGuard::arm(
        &store,
        &[fault_injection::Fault::AliasRecordingAfterFirstInsert],
    );
    store
        .init("alpha")
        .await
        .expect("a partial alias pass never blocks the open");
    let report = store.last_migration_report().expect("migration report");
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        table_exists(&store, "LegacyIdAlias").await,
        "the table exists but is incomplete"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/a.rs").await.as_deref(),
        Some("src/a.rs"),
        "the first alias landed before the injected failure"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await,
        None,
        "the second alias never landed"
    );

    // Still incomplete: a qualified write must fail closed rather than
    // create the duplicate the missing alias would hide.
    let error = store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("must not duplicate"),
        )
        .await
        .expect_err("an incomplete alias table must fail the write closed");
    assert!(
        format!("{error}").contains("alias recording failed"),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the refused write created no duplicate"
    );

    drop(guard);

    store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("recovered on write"),
        )
        .await
        .expect("the post-recovery write lands");
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the recovered write updates the bare row in place"
    );
    let (_, row) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .expect("lookup")
        .expect("the row exists");
    assert_eq!(row.content, "recovered on write");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some("src/b.rs")
    );
    assert_eq!(
        alias_migration_state(&store).await.as_deref(),
        Some("complete"),
        "the reconciled pass records durable completion"
    );
}

/// `#17`: the `schema_ready` fast path retries a migration leg that failed
/// on the first open, so the partial alias table is reconciled before any
/// qualified write can read it.
#[tokio::test]
async fn schema_ready_fast_path_retries_after_alias_recording_failed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", Some("alpha"), "{}"),
            &insert_row("src/b.rs", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::AliasRecordingAfterFirstInsert],
        );
        store
            .init("alpha")
            .await
            .expect("a partial alias pass never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("alias_recording_failed"),
            "unexpected report: {report:?}"
        );
        assert!(
            store
                .schema_ready
                .load(std::sync::atomic::Ordering::Acquire),
            "the failed leg does not block the schema"
        );
    }

    store.init("alpha").await.expect("the fast path retries");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(
        report.skipped_reason, None,
        "the retried open completes every leg"
    );
    assert_eq!(report.aliases_recorded, 1, "only the missing alias is new");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some("src/b.rs")
    );

    store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("updated in place"),
        )
        .await
        .expect("the qualified write updates the reconciled row");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 2);
    let (_, row) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .expect("lookup")
        .expect("the row exists");
    assert_eq!(row.content, "updated in place");
}

/// `#17`: a pre-init write refuses a legacy primary key (or a pending
/// rebuild) instead of building aliases from a half-migrated catalog.
#[tokio::test]
async fn a_pre_init_write_refuses_a_legacy_primary_key_without_init() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("name"),
        &[&insert_row("legacy-file", Some("alpha"), "{}")],
    );
    let store = open(&db);
    let error = store
        .upsert(
            "alpha",
            "alpha::legacy-file",
            vec![0.0; DIMS],
            row_payload("must refuse"),
        )
        .await
        .expect_err("a legacy primary key refuses the lazy alias load");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("pending.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rebuild_state_ddl(),
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &insert_row("legacy-file", Some("alpha"), "{}"),
        ],
    );
    let store = open(&db);
    let error = store
        .upsert(
            "alpha",
            "alpha::legacy-file",
            vec![0.0; DIMS],
            row_payload("must refuse"),
        )
        .await
        .expect_err("a pending rebuild refuses the lazy alias load");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
}

/// `#17`, `#8`, `#15`: an unverified recovery open never mutates persistent
/// state from its unauthenticated view, and a qualified write that would
/// depend on a migration it did not run fails closed.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_unverified_pre_init_open_does_not_mutate_aliases_or_null_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    store
        .load_legacy_aliases()
        .await
        .expect("the lazy load answers empty");
    assert!(!table_exists(&store, "LegacyIdAlias").await);
    assert_eq!(stored_namespace(&store, "src/main.rs").await, None);

    // A qualified write must not migrate the unauthenticated view, and it
    // must not create a duplicate beside the unmigrated NULL row either.
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("unverified"),
        )
        .await
        .expect_err("unverified write must refuse pending legacy migration");
    assert_eq!(
        count_memory(&store, "true").await,
        1,
        "the refused write left exactly the seeded row"
    );
    assert!(!table_exists(&store, "LegacyIdAlias").await);
    assert_eq!(stored_namespace(&store, "src/main.rs").await, None);
}

/// `#8`/`#15`: an interrupted alias migration leaves `LegacyIdAlias` partial
/// and the ledger `in_progress`. A later unverified recovery open must refuse
/// to publish that partial map and must fail a qualified write closed instead
/// of duplicating the row the missing alias would hide.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_unverified_open_refuses_incomplete_alias_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", Some("alpha"), "{}"),
            &insert_row("src/b.rs", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::AliasRecordingAfterFirstInsert],
        );
        store
            .init("alpha")
            .await
            .expect("a partial alias pass never blocks the open");
    }
    assert_eq!(
        alias_migration_state(&store).await.as_deref(),
        Some("in_progress"),
        "the interrupted pass left the ledger unfinished"
    );
    drop(store);

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    let error = store
        .load_legacy_aliases()
        .await
        .expect_err("an unverified open must refuse a partial alias map");
    assert!(
        format!("{error}").contains("incomplete"),
        "unexpected error: {error:?}"
    );

    let error = store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("must not duplicate"),
        )
        .await
        .expect_err("an incomplete alias ledger must fail the write closed");
    assert!(
        format!("{error}").contains("incomplete"),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the refused write created no duplicate"
    );
}

/// `#9`: a forged `metadata.namespace` in a multi-tenant store is
/// quarantined, never exposed under the tenant it names.
#[tokio::test]
async fn a_forged_metadata_namespace_is_quarantined_on_a_multi_tenant_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("victim-row", Some("victim"), "{}"),
            &insert_row("attacker-row", Some("attacker"), "{}"),
            &insert_row("forged-row", None, r#"{"namespace":"victim"}"#),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "forged-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(store
        .get("victim", "forged-row")
        .await
        .expect("victim lookup")
        .is_none());
    assert!(store
        .get_quarantined("forged-row")
        .await
        .expect("recovery lookup")
        .is_some());
}

/// `#9`: two sibling tenants are ambiguity, even when the metadata claim
/// names one of them.
#[tokio::test]
async fn ambiguous_siblings_quarantine_even_a_matching_claim() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", None, r#"{"namespace":"beta"}"#),
            &insert_row("alpha::5::src/main.rs", Some("alpha"), "{}"),
            &insert_row("beta::5::src/main.rs", Some("beta"), "{}"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(store
        .get("beta", "src/main.rs")
        .await
        .expect("beta lookup")
        .is_none());
}

/// `#9`: a two-segment namespace prefix is structural evidence, so a
/// conflicting metadata claim is quarantined rather than trusted.
#[tokio::test]
async fn a_two_segment_prefix_does_not_authenticate_a_conflicting_claim() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("alpha-tenant", Some("alpha"), "{}"),
            &insert_row_with_location(
                "alpha::src/main.rs",
                None,
                r#"{"namespace":"beta"}"#,
                "src/main.rs",
            ),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "alpha::src/main.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(store
        .get("beta", "alpha::src/main.rs")
        .await
        .expect("beta lookup")
        .is_none());
}

/// `#9`: pass 1 recovers a scoped row first; pass 2 then sees it as
/// structural evidence and quarantines the conflicting bare claim. The
/// store is a genuine pre-namespace-column one, which is the only reason
/// pass 1 may recover the scoped id without an independent edge.
#[tokio::test]
async fn pass_one_recovers_before_pass_two_quarantines_the_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl_without_namespace(),
            &[
                "CREATE (:Memory {id: 'alpha::7::src/a.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/a.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
                "CREATE (:Memory {id: 'src/a.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/a.rs', location_lines: '', metadata: '{\"namespace\":\"beta\"}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
            ],
        );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 1);

    assert_eq!(
        stored_namespace(&store, "alpha::7::src/a.rs")
            .await
            .as_deref(),
        Some("alpha")
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
}

/// `#9`: a tenant recovered in pass 1 is durable evidence that this is not
/// a pristine pre-namespace-column store, so an *unrelated* bare row's
/// uncorroborated metadata claim is quarantined in pass 2. The old flag was
/// snapshotted before pass 1 and stayed `false`, exposing `beta`.
#[tokio::test]
async fn pass_one_recovery_blocks_unrelated_forged_metadata_in_pass_two() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl_without_namespace(),
            &[
                "CREATE (:Memory {id: 'alpha::7::src/a.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/a.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
                "CREATE (:Memory {id: 'forged-row', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'forged-row', location_lines: '', metadata: '{\"namespace\":\"beta\"}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
            ],
        );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 1);
    assert_eq!(
        stored_namespace(&store, "alpha::7::src/a.rs")
            .await
            .as_deref(),
        Some("alpha"),
        "pass 1 recovers the generation-scoped row"
    );
    assert_eq!(
        stored_namespace(&store, "forged-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "a tenant exists now, so the unrelated claim is not exposed"
    );
    assert!(store
        .get("beta", "forged-row")
        .await
        .expect("beta lookup")
        .is_none());
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): recovery's pristine evidence is
/// destroyed by its own first write, so an interrupted pass used to read
/// "not pristine" on retry and quarantine the metadata-only rows an
/// uninterrupted pass recovers. Two unrelated bare rows that both name
/// `alpha` recover cleanly uninterrupted; this is the interrupted variant,
/// on the genuine pre-namespace-column store the exception exists for. The
/// eligibility is persisted before the first column or row mutation, the
/// open stays non-blocking and reports the retry, and the retry finishes
/// with zero quarantine.
#[tokio::test]
async fn an_interrupted_recovery_keeps_metadata_eligibility_for_the_original_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl_without_namespace(),
        &[
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
            &insert_row("src/b.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryAfterFirstRowMutation],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        // The injected crash landed after exactly one row moved.
        assert_eq!(
            count_memory(&store, "m.namespace = 'alpha'").await,
            1,
            "the interrupted pass recovers exactly one row"
        );
        assert_eq!(count_memory(&store, "m.namespace IS NULL").await, 1);
        assert_eq!(
            namespace_recovery_state(&store).await.as_deref(),
            Some("in_progress"),
            "the interrupted pass leaves its eligibility durable"
        );
        assert!(
            namespace_recovery_payload(&store)
                .await
                .as_deref()
                .unwrap_or_default()
                .contains(r#""has_namespace_column":false"#),
            "the ledger keeps the pre-column store's original shape"
        );
        assert!(
            !table_exists(&store, "LegacyIdAlias").await,
            "a failed namespace leg records no aliases"
        );
    }

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 1,
        "the retry recovers the remaining original row: {report:?}"
    );
    assert_eq!(
        report.quarantined, 0,
        "restored eligibility quarantines nothing: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some("alpha")
    );
    assert_eq!(
        stored_namespace(&store, "src/b.rs").await.as_deref(),
        Some("alpha"),
        "the second metadata-only row is recovered, not quarantined"
    );
    assert_eq!(count_memory(&store, "m.namespace IS NULL").await, 0);
    assert_eq!(
        count_memory(&store, &format!("m.namespace = '{QUARANTINE_NAMESPACE}'")).await,
        0
    );
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete"),
        "the finished pass spends its eligibility"
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the restored eligibility covers
/// only the rows that were pending when it was captured. A NULL row inserted
/// between the interrupted pass and its retry has no structural evidence, so
/// it must be quarantined rather than inherit the interrupted pristine
/// verdict.
#[tokio::test]
async fn a_null_row_inserted_between_recovery_attempts_does_not_inherit_the_exception() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
            &insert_row("src/b.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryAfterFirstRowMutation],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        assert_eq!(
            namespace_recovery_state(&store).await.as_deref(),
            Some("in_progress")
        );
    }

    // A row that appears after the interruption, claiming the same tenant
    // with nothing structural behind the claim.
    let inserted = insert_row("src/c.rs", None, r#"{"namespace":"alpha"}"#);
    store
        .with_conn(move |conn| {
            conn.query(&inserted)?;
            Ok(())
        })
        .await
        .expect("the late NULL row lands");

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 1,
        "only the original pending row is left to recover: {report:?}"
    );
    assert_eq!(
        report.quarantined, 1,
        "the late row gets no inherited exception: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/b.rs").await.as_deref(),
        Some("alpha"),
        "the original metadata-only row is still recovered"
    );
    assert_eq!(
        stored_namespace(&store, "src/c.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "a row that appeared after the interruption is not covered"
    );
    assert!(store
        .get("alpha", "src/c.rs")
        .await
        .expect("alpha lookup")
        .is_none());
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the eligibility ledger is only
/// read or written when it proves it belongs to this migration. A table that
/// collides on the name is left untouched and the recovery leg fails closed
/// instead of retrying on evidence it cannot trust.
#[tokio::test]
async fn a_foreign_namespace_recovery_ledger_is_refused_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#);
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyNamespaceRecoveryState (id STRING, payload STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyNamespaceRecoveryState {id: '__legacy_namespace_recovery__', payload: 'user-data'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("namespace_recovery_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("incompatible schema"),
        "unexpected report: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await,
        None,
        "the refused pass mutates no row"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (s:LegacyNamespaceRecoveryState {id: '__legacy_namespace_recovery__'}) WHERE s.payload = 'user-data' RETURN count(s)"
                    .to_string()
            )
            .await,
            1,
            "the user-owned table is untouched"
        );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU9h`): a crash after the final row
/// mutation but before the ledger settles leaves `in_progress` beside a
/// fully recovered store. The retry sees no pending row, so it must still
/// settle that ledger instead of returning early and leaving the store
/// permanently retryable.
#[tokio::test]
async fn an_interrupted_recovery_after_its_final_mutation_is_settled_by_the_next_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryBeforeComplete],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        // Every row is already recovered; only the ledger is unfinished.
        assert_eq!(
            stored_namespace(&store, "src/a.rs").await.as_deref(),
            Some("alpha")
        );
        assert_eq!(count_memory(&store, "m.namespace IS NULL").await, 0);
        assert_eq!(
            namespace_recovery_state(&store).await.as_deref(),
            Some("in_progress"),
            "the crash lands between the last mutation and the settlement"
        );
    }

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 0,
        "the retry recovers nothing: the work was already done: {report:?}"
    );
    assert_eq!(report.quarantined, 0, "unexpected report: {report:?}");
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete"),
        "an empty-pending retry settles the stranded ledger"
    );
    assert!(
        namespace_recovery_chunk_rows(&store).await.is_empty(),
        "settling the ledger drops its chunk rows"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some("alpha")
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): only an `in_progress` ledger is
/// consulted. A completed pass spends its eligibility, so a `NULL` row that
/// appears afterwards gets the ordinary structural rules instead of
/// inheriting the pristine verdict.
#[tokio::test]
async fn a_complete_ledger_is_ignored_and_a_later_null_row_does_not_inherit_eligibility() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
            &insert_row("src/b.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("the first open recovers");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 2);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete")
    );

    let inserted = insert_row("src/c.rs", None, r#"{"namespace":"alpha"}"#);
    store
        .with_conn(move |conn| {
            conn.query(&inserted)?;
            Ok(())
        })
        .await
        .expect("the late NULL row lands");

    drop(store);
    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("the reopened store completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 0,
        "no restored eligibility exists to apply: {report:?}"
    );
    assert_eq!(
        report.quarantined, 1,
        "the late row gets the ordinary rules: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/c.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some("alpha")
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): malformed persisted evidence
/// must fail the leg closed through the real reader, not only through its
/// payload parser. The rows stay untouched and the report names the reason.
#[tokio::test]
async fn a_malformed_in_progress_payload_fails_closed_through_the_recovery_leg() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = ["CREATE NODE TABLE LegacyNamespaceRecoveryState (id STRING, state STRING, owner STRING, payload STRING, PRIMARY KEY (id))".to_string(),
            format!(
                "CREATE (:LegacyNamespaceRecoveryState {{id: '{NAMESPACE_RECOVERY_SENTINEL_ID}', state: 'in_progress', owner: '{NAMESPACE_RECOVERY_OWNER_TOKEN}', payload: 'not-json'}})"
            ),
            insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)];
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &statement_refs);

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(reason.contains("namespace_recovery_failed"), "{report:?}");
    assert!(
        reason.contains("unreadable namespace recovery payload"),
        "{report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await,
        None,
        "the refused pass mutates no row"
    );
    assert_eq!(
            query_count(
                &store,
                format!(
                    "MATCH (s:LegacyNamespaceRecoveryState {{id: '{NAMESPACE_RECOVERY_SENTINEL_ID}'}}) WHERE s.payload = 'not-json' RETURN count(s)"
                )
            )
            .await,
            1,
            "the unreadable ledger is left as it was"
        );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): ownership is proven per row, not
/// just at the sentinel. A forged owner or an extra row under the ledger name
/// refuses the leg and leaves the table exactly as found.
#[tokio::test]
async fn a_forged_owner_or_extra_ledger_row_is_refused_and_left_untouched() {
    let forged_schema =
            "CREATE NODE TABLE LegacyNamespaceRecoveryState (id STRING, state STRING, owner STRING, payload STRING, PRIMARY KEY (id))"
                .to_string();
    // Subcase A: the sentinel's owner token is not this migration's.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("forged-owner.lbug");
    let statements = [forged_schema.clone(),
            "CREATE (:LegacyNamespaceRecoveryState {id: '__legacy_namespace_recovery__', state: 'in_progress', owner: 'someone-else', payload: '{}'})".to_string(),
            insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)];
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &statement_refs);
    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("namespace_recovery_failed"),
        "unexpected report: {report:?}"
    );
    assert_eq!(stored_namespace(&store, "src/a.rs").await, None);
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyNamespaceRecoveryState) WHERE s.owner = 'someone-else' RETURN count(s)"
                .to_string()
        )
        .await,
        1,
        "the forged ledger is untouched"
    );
    drop(store);

    // Subcase B: a correct sentinel plus a row this migration never writes.
    let db = dir.path().join("extra-row.lbug");
    let statements = [forged_schema,
            format!(
                "CREATE (:LegacyNamespaceRecoveryState {{id: '{NAMESPACE_RECOVERY_SENTINEL_ID}', state: 'in_progress', owner: '{NAMESPACE_RECOVERY_OWNER_TOKEN}', payload: '{{\"has_namespace_column\":true,\"pristine_legacy_store\":true,\"saw_scoped_row\":false}}'}})"
            ),
            format!(
                "CREATE (:LegacyNamespaceRecoveryState {{id: 'user-extra', state: 'in_progress', owner: '{NAMESPACE_RECOVERY_OWNER_TOKEN}', payload: '[\"src/a.rs\"]'}})"
            ),
            insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)];
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &statement_refs);
    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("namespace_recovery_failed"),
        "unexpected report: {report:?}"
    );
    assert_eq!(stored_namespace(&store, "src/a.rs").await, None);
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyNamespaceRecoveryState) RETURN count(s)".to_string()
        )
        .await,
        2,
        "both foreign rows are untouched"
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the pass-1 evidence a retry
/// restores is what the interrupted pass actually decided from. A pending
/// generation-scoped row makes the store non-pristine for the
/// uncorroborated-metadata path; recomputing that on retry (where the scoped
/// row is already namespace'd) would recover a metadata-only row that the
/// uninterrupted pass quarantines.
#[tokio::test]
async fn a_pass_one_retry_keeps_the_scoped_and_precolumn_evidence_it_restored() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl_without_namespace(),
        &[
            &insert_row_with_location("alpha::7::src/evil.rs", None, "{}", "src/evil.rs"),
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryAfterFirstRowMutation],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        assert_eq!(
            stored_namespace(&store, "alpha::7::src/evil.rs")
                .await
                .as_deref(),
            Some("alpha"),
            "pass 1 recovers the scoped row before the injected crash"
        );
        let payload = namespace_recovery_payload(&store).await.unwrap_or_default();
        assert!(
            payload.contains(r#""saw_scoped_row":true"#),
            "the scoped-row evidence is durable: {payload}"
        );
        assert!(
            payload.contains(r#""has_namespace_column":false"#),
            "the pre-column store shape is durable: {payload}"
        );
        assert!(
            payload.contains(r#""pristine_legacy_store":true"#),
            "the pristine verdict is durable: {payload}"
        );
    }

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 0,
        "the restored scoped-row evidence blocks the metadata-only recovery: {report:?}"
    );
    assert_eq!(
        report.quarantined, 1,
        "the metadata-only row is quarantined as on an uninterrupted pass: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete")
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the sentinel payload carries
/// only the three verdicts, and the pending ids travel in bounded chunks, so
/// no statement is asked to hold the whole pending set.
#[test]
fn namespace_recovery_payload_and_chunks_round_trip() {
    let evidence = NamespaceRecoveryEvidence {
        has_namespace_column: false,
        pristine_legacy_store: true,
        saw_scoped_row: false,
        eligible_ids: ["b".to_string(), "a".to_string()].into_iter().collect(),
    };
    let payload = evidence.to_payload();
    assert_eq!(
        NamespaceRecoveryHeader::from_payload(&payload),
        Some(NamespaceRecoveryHeader {
            has_namespace_column: false,
            pristine_legacy_store: true,
            saw_scoped_row: false,
        })
    );
    assert!(
        !payload.contains("eligible_ids") && !payload.contains("\"a\""),
        "the sentinel carries no id payload: {payload}"
    );
    let chunks = namespace_recovery_chunk_payloads(&evidence.eligible_ids);
    assert_eq!(chunks, vec![r#"["a","b"]"#.to_string()]);
    // A payload that lost a field, or carries the wrong type, is refused
    // rather than half-restored.
    assert_eq!(
        NamespaceRecoveryHeader::from_payload(r#"{"pristine_legacy_store":true}"#),
        None
    );
    assert_eq!(
        NamespaceRecoveryHeader::from_payload(
            r#"{"has_namespace_column":false,"pristine_legacy_store":true,"saw_scoped_row":"no"}"#
        ),
        None
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): chunking is what bounds the
/// persisted eligibility. Thousands of long ids must produce many chunks,
/// none of them near the engine's statement bound, and lose nothing.
#[test]
fn namespace_recovery_chunks_bound_thousands_of_long_ids() {
    let ids: BTreeSet<String> = (0..4000)
        .map(|index| format!("src/{:0>8}/{}.rs", index, "x".repeat(200)))
        .collect();
    let chunks = namespace_recovery_chunk_payloads(&ids);
    assert!(
        chunks.len() > 100,
        "4000 long ids must span many chunks, got {}",
        chunks.len()
    );
    for chunk in &chunks {
        let literal = escape_ladybug_string(chunk);
        assert!(
            literal.len() <= NAMESPACE_RECOVERY_CHUNK_MAX_BYTES,
            "a chunk payload literal must stay bounded, got {} bytes",
            literal.len()
        );
        let parsed: Vec<String> = serde_json::from_str(chunk).expect("a JSON id array");
        assert!(!parsed.is_empty(), "no empty chunk is written");
    }
    let restored: BTreeSet<String> = chunks
        .iter()
        .flat_map(|chunk| serde_json::from_str::<Vec<String>>(chunk).expect("id array"))
        .collect();
    assert_eq!(restored, ids, "chunking loses no id and invents none");
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the bounded chunks have to work
/// through a real store, not just in memory. A pristine legacy store with
/// thousands of long pending ids is interrupted after its first mutation;
/// the ledger must hold the ids in many bounded rows and the retry must
/// recover every original row with zero quarantine.
#[tokio::test]
async fn an_interrupted_recovery_chunks_thousands_of_long_ids_and_still_completes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let ids: Vec<String> = (0..2000)
        .map(|index| format!("src/{:0>8}/{}.rs", index, "x".repeat(180)))
        .collect();
    let statements: Vec<String> = ids
        .iter()
        .map(|id| insert_row(id, None, r#"{"namespace":"alpha"}"#))
        .collect();
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl_without_namespace(), &statement_refs);

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryAfterFirstRowMutation],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
    }
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("in_progress")
    );
    let chunks = namespace_recovery_chunk_rows(&store).await;
    assert!(
        chunks.len() > 20,
        "the pending set must be spread over many bounded rows, got {}",
        chunks.len()
    );
    let mut ledger_ids: BTreeSet<String> = BTreeSet::new();
    for (position, (index, payload)) in chunks.iter().enumerate() {
        assert_eq!(*index, position, "the chunk sequence is contiguous");
        assert!(
            escape_ladybug_string(payload).len() <= NAMESPACE_RECOVERY_CHUNK_MAX_BYTES,
            "chunk {index} exceeds the statement bound"
        );
        ledger_ids.extend(serde_json::from_str::<Vec<String>>(payload).expect("id array"));
    }
    assert_eq!(
        ledger_ids,
        ids.iter().cloned().collect::<BTreeSet<_>>(),
        "the ledger holds every original id and nothing else"
    );

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered,
        ids.len() - 1,
        "the retry recovers every remaining original row: {report:?}"
    );
    assert_eq!(
        report.quarantined, 0,
        "restored eligibility quarantines nothing: {report:?}"
    );
    assert_eq!(count_memory(&store, "m.namespace IS NULL").await, 0);
    assert_eq!(
        count_memory(&store, &format!("m.namespace = '{QUARANTINE_NAMESPACE}'")).await,
        0
    );
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete"),
        "the finished pass spends its eligibility"
    );
    assert!(
        namespace_recovery_chunk_rows(&store).await.is_empty(),
        "a complete ledger drops its chunk rows"
    );
}

/// `#3`: a syntactically valid forged scoped id must not recover a tenant by
/// itself. Pass 1 requires independent structural evidence (an incident edge
/// or a unique qualified sibling); a forged `victim::<gen>::<path>` row with
/// neither is quarantined even when a `victim` tenant and a matching forged
/// metadata claim exist.
#[tokio::test]
async fn pass_one_quarantines_forged_valid_scoped_id_without_corroboration() {
    // Subcase A: a real multi-tenant store, so the pristine exception can
    // never apply.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("victim-row", Some("victim"), "{}"),
        insert_row("attacker-row", Some("attacker"), "{}"),
        // A well-formed scoped id and no evidence at all.
        insert_row_with_location("victim::7::secret", None, "{}", "secret"),
        // A well-formed scoped id and a matching metadata claim, but still
        // no independent evidence.
        insert_row_with_location(
            "victim::8::forged-meta",
            None,
            r#"{"namespace":"victim"}"#,
            "forged-meta",
        ),
        // The positive control: an incident edge pins this row to `victim`.
        insert_row_with_location("victim::9::real.rs", None, "{}", "real.rs"),
        "MATCH (a:Memory {id: 'victim::9::real.rs'}), (b:Memory {id: 'victim-row'}) \
             CREATE (a)-[:RELATES_TO {source: 'victim', valid_to: 0}]->(b)"
            .to_string(),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store
        .init("attacker")
        .await
        .expect("migration never blocks open");
    for forged in ["victim::7::secret", "victim::8::forged-meta"] {
        assert_eq!(
            stored_namespace(&store, forged).await.as_deref(),
            Some(QUARANTINE_NAMESPACE),
            "{forged} has no corroboration and must be quarantined"
        );
        assert!(
            store
                .get("victim", forged)
                .await
                .expect("victim lookup")
                .is_none(),
            "{forged} must never surface under the victim tenant"
        );
    }
    assert_eq!(
        stored_namespace(&store, "victim::9::real.rs")
            .await
            .as_deref(),
        Some("victim"),
        "the edge-corroborated row recovers, so the quarantines are not vacuous"
    );

    // Subcase B: a single-row store that already has a namespace column is
    // not the pristine fixture either, so an uncorroborated forged scoped id
    // is quarantined rather than exposed to the tenant it names.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "victim::7::secret",
            None,
            "{}",
            "secret",
        )],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "victim::7::secret")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(store
        .get("victim", "victim::7::secret")
        .await
        .expect("victim lookup")
        .is_none());
}

/// `#9`: a store that already holds only quarantined rows is not a pristine
/// pre-namespace-column store either — the quarantine namespace is a
/// non-NULL namespace written by a modern binary.
#[tokio::test]
async fn a_quarantine_only_store_rejects_uncorroborated_metadata_claims() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("prior-orphan", Some(QUARANTINE_NAMESPACE), "{}"),
            &insert_row("forged-row", None, r#"{"namespace":"beta"}"#),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "prior-orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "forged-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "quarantined rows are durable evidence of a modern store"
    );
    assert!(store
        .get("beta", "forged-row")
        .await
        .expect("beta lookup")
        .is_none());
}

/// `#9`: an edge already incident on another tenant contradicts a
/// metadata claim, so the row is quarantined; without the edge the same
/// row is recovered.
#[tokio::test]
async fn an_incident_edge_to_another_tenant_blocks_metadata_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("beta-tenant", Some("beta"), "{}"),
        insert_row_with_location("alpha::5::src/c.rs", Some("alpha"), "{}", "src/c.rs"),
        insert_row_with_location("src/c.rs", None, r#"{"namespace":"alpha"}"#, "src/c.rs"),
        edge_statement("RELATES_TO", "src/c.rs", "beta-tenant", "beta"),
        insert_row_with_location("alpha::5::src/d.rs", Some("alpha"), "{}", "src/d.rs"),
        insert_row_with_location("src/d.rs", None, r#"{"namespace":"alpha"}"#, "src/d.rs"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "src/c.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "an edge to another tenant contradicts the claim"
    );
    assert_eq!(
        stored_namespace(&store, "src/d.rs").await.as_deref(),
        Some("alpha"),
        "the corroborated sibling with no conflicting edge is recovered"
    );
}

/// `#11`: a legacy bare path that begins with `"alpha::"` is aliased onto
/// its doubled qualified id and updated/read through both spellings.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_bare_prefixed_identity_is_updated_through_the_qualified_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::foo",
            Some("alpha"),
            "{}",
            "alpha::foo",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::alpha::foo").await.as_deref(),
        Some("alpha::foo")
    );

    store
        .upsert(
            "alpha",
            "alpha::alpha::foo",
            vec![0.0; DIMS],
            row_payload("qualified update"),
        )
        .await
        .expect("the qualified write lands");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
    let (_, by_qualified) = store
        .get("alpha", "alpha::alpha::foo")
        .await
        .expect("qualified lookup")
        .expect("the row resolves through the alias");
    assert_eq!(by_qualified.content, "qualified update");
    let (_, by_bare) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare lookup")
        .expect("the row keeps its stored id");
    assert_eq!(by_bare.content, "qualified update");
}

/// `#11`: publishing a generation-scoped copy archives the bare prefixed
/// row and repoints the doubled identity at the published row.
#[tokio::test]
async fn publishing_archives_a_bare_prefixed_row_and_repoints_its_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::foo",
            Some("alpha"),
            "{}",
            "alpha::foo",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    store
        .upsert(
            "alpha",
            "alpha::1::alpha::foo",
            vec![0.0; DIMS],
            row_payload("published"),
        )
        .await
        .expect("the staged write lands");
    store
        .publish_generation("alpha", "source-a", generation)
        .await
        .expect("the generation publishes");

    assert_eq!(
        alias_target(&store, "alpha::alpha::foo").await.as_deref(),
        Some("alpha::1::alpha::foo")
    );
    assert!(
        store
            .get_quarantined("alpha::foo")
            .await
            .expect("recovery lookup")
            .is_some(),
        "the superseded bare row is archived into quarantine"
    );
    assert!(store
        .get("alpha", "alpha::1::alpha::foo")
        .await
        .expect("published lookup")
        .is_some());
}

/// `#11`: a bare `foo` and a bare `alpha::foo` coexist without either
/// being aliased onto the other.
#[tokio::test]
async fn coexisting_bare_paths_do_not_cross_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("foo", Some("alpha"), "{}"),
            &insert_row_with_location("alpha::foo", Some("alpha"), "{}", "alpha::foo"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::foo").await.is_none(),
        "the exact qualified id is already owned by a live row"
    );
    assert_eq!(
        alias_target(&store, "alpha::alpha::foo").await.as_deref(),
        Some("alpha::foo")
    );
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 2);
}

/// `#11`: a location-less bare row whose id begins with `"alpha::"` is
/// updated in place by a qualified re-ingest, and reads agree.
#[tokio::test]
async fn a_locationless_prefixed_bare_row_is_updated_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::bar",
            Some("alpha"),
            "{}",
            "",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .upsert(
            "alpha",
            "alpha::alpha::bar",
            vec![0.0; DIMS],
            row_payload("re-ingested"),
        )
        .await
        .expect("the qualified re-ingest lands");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
    let (_, by_qualified) = store
        .get("alpha", "alpha::alpha::bar")
        .await
        .expect("qualified read")
        .expect("the read path resolves the same row");
    assert_eq!(by_qualified.content, "re-ingested");
    let (_, by_bare) = store
        .get("alpha", "alpha::bar")
        .await
        .expect("bare read")
        .expect("the row keeps its stored id");
    assert_eq!(by_bare.content, "re-ingested");
}

/// `#11`: a symbol row under a legacy bare path that begins with
/// `"alpha::"` carries the *prefix* as its location
/// (`id = "alpha::foo#fn_bar"`, `location = "alpha::foo"`), so a qualified
/// re-ingest lands on it instead of adding a duplicate, and the write turn
/// records the durable bridge for the reads that follow.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_symbol_under_a_prefixed_bare_path_is_updated_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_location("alpha::foo", Some("alpha"), "{}", "alpha::foo"),
            &insert_row_with_location("alpha::foo#fn_bar", Some("alpha"), "{}", "alpha::foo"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    // Retire the migration alias so only the writer-turn fallback can
    // identify the row, exactly as for a bare path an older binary wrote
    // after `init` last built the alias table.
    let retire = format!(
        "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) DELETE a",
        escape_ladybug_string("alpha::alpha::foo#fn_bar")
    );
    store
        .with_conn(move |conn| {
            conn.query(&retire)?;
            Ok(())
        })
        .await
        .expect("migration alias retired");
    store.invalidate_legacy_aliases();
    assert!(alias_target(&store, "alpha::alpha::foo#fn_bar")
        .await
        .is_none());

    store
        .upsert(
            "alpha",
            "alpha::alpha::foo#fn_bar",
            vec![0.0; DIMS],
            row_payload("symbol update"),
        )
        .await
        .expect("the qualified symbol write lands");
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the write lands on the existing symbol row, not a duplicate"
    );
    let (_, by_qualified) = store
        .get("alpha", "alpha::alpha::foo#fn_bar")
        .await
        .expect("qualified read")
        .expect("the bridge resolves the same row");
    assert_eq!(by_qualified.content, "symbol update");
    let (_, by_stored) = store
        .get("alpha", "alpha::foo#fn_bar")
        .await
        .expect("stored-id read")
        .expect("the row keeps its stored id");
    assert_eq!(by_stored.content, "symbol update");
    assert_eq!(
        alias_target(&store, "alpha::alpha::foo#fn_bar")
            .await
            .as_deref(),
        Some("alpha::foo#fn_bar"),
        "the upsert turn records the durable bridge"
    );
}

/// `#11`: resolving a prefixed bare row in order to delete it must not
/// record a `LegacyIdAlias`; the alias would outlive the row it names and
/// every later qualified read would chase a missing id.
#[tokio::test]
async fn deleting_a_prefixed_bare_row_leaves_no_alias_behind() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::bar",
            Some("alpha"),
            "{}",
            "",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    // A location-less prefixed path is not aliased by migration, so the
    // delete itself has to resolve the stored row through the fallback.
    assert!(alias_target(&store, "alpha::alpha::bar").await.is_none());

    store
        .delete("alpha", "alpha::alpha::bar")
        .await
        .expect("the qualified delete resolves and removes the stored row");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 0);
    assert!(
        alias_target(&store, "alpha::alpha::bar").await.is_none(),
        "a delete must not persist an alias to the row it removed"
    );
}

/// `#11`: a bare `alpha::foo` coexists with the canonical row
/// `alpha::alpha::foo`. Migration suppresses the bare alias because the
/// canonical identity already has a live owner, so the prefixed fallback
/// must not divert a qualified read, write, or delete onto the bare row;
/// doing so would overwrite the bare row and leave the canonical row stale.
#[tokio::test]
async fn prefixed_bare_fallback_preserves_coexisting_canonical_owner_on_upsert_read_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_content("alpha::foo", Some("alpha"), "alpha::foo", "bare-content"),
            &insert_row_with_content(
                "alpha::alpha::foo",
                Some("alpha"),
                "alpha::foo",
                "canonical-content",
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::alpha::foo").await.is_none(),
        "the canonical owner suppresses the bare alias"
    );
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::alpha::foo")
            .await
            .expect("alias resolution"),
        None,
        "the fallback must not claim the bare row the canonical owner supersedes"
    );

    let (_, canonical) = store
        .get("alpha", "alpha::alpha::foo")
        .await
        .expect("canonical read")
        .expect("the canonical row is the qualified identity");
    assert_eq!(canonical.content, "canonical-content");

    store
        .upsert(
            "alpha",
            "alpha::alpha::foo",
            vec![0.0; DIMS],
            row_payload("updated-canonical"),
        )
        .await
        .expect("the canonical write lands");
    let (_, updated) = store
        .get("alpha", "alpha::alpha::foo")
        .await
        .expect("canonical read after update")
        .expect("the canonical row still resolves");
    assert_eq!(updated.content, "updated-canonical");
    let (_, bare) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare read after update")
        .expect("the bare row is left in place");
    assert_eq!(
        bare.content, "bare-content",
        "the canonical write must not overwrite the coexisting bare row"
    );

    store
        .delete("alpha", "alpha::alpha::foo")
        .await
        .expect("the qualified delete removes the canonical row");
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        1,
        "only the canonical row is removed"
    );
    let (_, remaining) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare read after delete")
        .expect("the bare row survives the canonical delete");
    assert_eq!(remaining.content, "bare-content");
}

/// `#11`: a bare `alpha::foo` coexists with the generation-scoped owner
/// `alpha::7::alpha::foo` of the same canonical identity. Migration
/// suppresses the bare alias here too, so the fallback must not divert a
/// scoped write onto the bare row.
#[tokio::test]
async fn prefixed_bare_fallback_preserves_coexisting_scoped_owner() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_content("alpha::foo", Some("alpha"), "alpha::foo", "bare-content"),
            &insert_row_with_content(
                "alpha::7::alpha::foo",
                Some("alpha"),
                "alpha::foo",
                "scoped-content",
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::alpha::foo")
            .await
            .expect("alias resolution"),
        None,
        "the scoped owner suppresses the bare alias for the canonical id"
    );
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::7::alpha::foo")
            .await
            .expect("scoped alias resolution"),
        None,
        "the scoped request names its own live row, never the bare fallback"
    );

    store
        .upsert(
            "alpha",
            "alpha::7::alpha::foo",
            vec![0.0; DIMS],
            row_payload("updated-scoped"),
        )
        .await
        .expect("the scoped write lands");
    let (_, scoped) = store
        .get("alpha", "alpha::7::alpha::foo")
        .await
        .expect("scoped read after update")
        .expect("the scoped row still resolves");
    assert_eq!(scoped.content, "updated-scoped");
    let (_, bare) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare read after update")
        .expect("the bare row is left in place");
    assert_eq!(
        bare.content, "bare-content",
        "the scoped write must not overwrite the coexisting bare row"
    );
}

/// `#2`: a protected row whose namespace is still `NULL` still owns its id.
/// The in-turn collision check must treat a `NULL` namespace as a foreign
/// owner instead of silently relocating that row into the writing tenant.
#[tokio::test]
async fn upsert_refuses_a_null_namespace_row_that_owns_the_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "shared-id",
            None,
            r#"{"eligibility":"private"}"#,
            "shared-id",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "shared-id").await,
        None,
        "a protected import keeps its NULL namespace"
    );

    let error = store
        .upsert(
            "alpha",
            "shared-id",
            vec![0.0; DIMS],
            row_payload("must not relocate"),
        )
        .await
        .expect_err("a NULL-namespace row is a cross-namespace collision");
    assert!(
        format!("{error}").contains("cross-namespace id collision"),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        stored_namespace(&store, "shared-id").await,
        None,
        "the refused write left the namespace untouched"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (m:Memory {id: 'shared-id'}) WHERE m.content = 'content-shared-id' RETURN count(m)"
                    .to_string()
            )
            .await,
            1,
            "the refused write left the row's content untouched"
        );
}

/// `#3`: Pass 1 recovers a generation-scoped `NULL`-namespace row only when
/// the scoped namespace can actually name a tenant. An invalid scoped
/// namespace (`bad/ns::7::...`) or the reserved quarantine namespace must be
/// quarantined (or left untouched when protected), never assigned.
#[tokio::test]
async fn pass_one_never_recovers_an_invalid_or_reserved_scoped_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let reserved = format!("{QUARANTINE_NAMESPACE}::7::src/b.rs");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_location("bad/ns::7::src/a.rs", None, "{}", "src/a.rs"),
            &insert_row_with_location(&reserved, None, "{}", "src/b.rs"),
            &insert_row_with_location(
                "bad/ns::7::src/c.rs",
                None,
                r#"{"eligibility":"private"}"#,
                "src/c.rs",
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        split_scoped_id("bad/ns::7::src/a.rs")
            .expect("the id is generation-scoped")
            .0,
        "bad/ns"
    );
    assert_eq!(
        split_scoped_id(&reserved)
            .expect("the id is generation-scoped")
            .0,
        QUARANTINE_NAMESPACE
    );
    assert_eq!(
        stored_namespace(&store, "bad/ns::7::src/a.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "a slash-bearing scoped namespace is never assigned"
    );
    assert_eq!(
        stored_namespace(&store, &reserved).await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "the reserved scoped namespace is never assigned"
    );
    assert_eq!(
        stored_namespace(&store, "bad/ns::7::src/c.rs").await,
        None,
        "a protected import with an invalid claim is left untouched"
    );
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 2);
}

/// `#4`: the incident-edge `table_info` probe decides whether `r.source` is
/// read. A probe failure must abort recovery, not silently omit that
/// evidence and recover a row with a conflicting edge `source` into the
/// wrong tenant.
#[tokio::test]
async fn an_incident_edge_probe_failure_aborts_namespace_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rel_table_ddl(),
            &insert_row("alpha-node", Some("alpha"), "{}"),
            &insert_row_with_location("alpha::7::src/main.rs", None, "{}", "src/main.rs"),
            "MATCH (a:Memory {id: 'alpha::7::src/main.rs'}), (b:Memory {id: 'alpha-node'}) \
                 CREATE (a)-[:RELATES_TO {source: 'beta'}]->(b)",
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::EdgeTableInfoProbe]);
        store.init("alpha").await.expect("the open never blocks");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        assert_eq!(
            stored_namespace(&store, "alpha::7::src/main.rs").await,
            None,
            "the failed probe must not recover the row"
        );
    }

    // With the probe healthy, the conflicting edge `source` is read and the
    // row is quarantined instead of recovered.
    store.init("alpha").await.expect("the retry runs");
    assert_eq!(
        stored_namespace(&store, "alpha::7::src/main.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "the conflicting edge source quarantines the row"
    );
}

/// `#5`: a table named like the alias ledger but owned by someone else (or
/// written by an incompatible schema) must never be read as the ledger or
/// overwritten by the migration.
#[tokio::test]
async fn an_incompatible_alias_ledger_schema_is_refused_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, payload STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyAliasMigrationState {id: '__legacy_alias_migration__', payload: 'user-data'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        reason.contains("incompatible schema"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (s:LegacyAliasMigrationState {id: '__legacy_alias_migration__'}) WHERE s.payload = 'user-data' RETURN count(s)"
                    .to_string()
            )
            .await,
            1,
            "the user-owned ledger row is untouched"
        );
}

/// `#5`: an *exact-schema* user table is still not migration-owned. The
/// ledger only overwrites a table it can prove it wrote — exact columns plus
/// a single sentinel row carrying the migration owner token and a legal
/// state. A user sentinel with its own state/owner, or a legacy 2-column
/// sentinel, must be refused and left byte-for-byte untouched.
#[tokio::test]
async fn an_exact_schema_user_owned_alias_ledger_sentinel_is_refused_and_left_untouched() {
    // Subcase A: exactly the 3-column migration schema, but the sentinel
    // row belongs to a user service.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, state STRING, owner STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyAliasMigrationState {id: '__legacy_alias_migration__', state: 'user-state', owner: 'user-service'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (s:LegacyAliasMigrationState) WHERE s.state = 'user-state' AND s.owner = 'user-service' RETURN count(s)"
                    .to_string()
            )
            .await,
            1,
            "the user-owned sentinel keeps its own state and owner"
        );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyAliasMigrationState) RETURN count(s)".to_string()
        )
        .await,
        1,
        "no migration row was merged into the user table"
    );

    // Subcase B: the pre-ownership 2-column ledger shape is also foreign
    // now — a user table cannot be adopted by schema coincidence.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, state STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyAliasMigrationState {id: '__legacy_alias_migration__', state: 'user-state'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyAliasMigrationState) WHERE s.state = 'user-state' RETURN count(s)"
                .to_string()
        )
        .await,
        1,
        "the 2-column user sentinel is untouched"
    );
}

/// The single owned, `complete` sentinel the alias ledger must hold after a
/// successful pass (`#16`).
async fn assert_single_owned_complete_ledger(store: &LadybugStore) {
    let sentinel = escape_ladybug_string(ALIAS_MIGRATION_SENTINEL_ID);
    let owner = escape_ladybug_string(ALIAS_MIGRATION_OWNER_TOKEN);
    assert_eq!(
        query_count(
            store,
            format!(
                "MATCH (s:{ALIAS_MIGRATION_STATE_TABLE}) WHERE s.id = '{sentinel}' \
                     AND s.state = 'complete' AND s.owner = '{owner}' RETURN count(s)"
            ),
        )
        .await,
        1,
        "the ledger holds exactly one owned complete sentinel"
    );
    assert_eq!(
        query_count(
            store,
            format!("MATCH (s:{ALIAS_MIGRATION_STATE_TABLE}) RETURN count(s)"),
        )
        .await,
        1,
        "the ledger holds no other rows"
    );
}

/// An interrupted first ledger initialization must leave neither a ledger
/// nor an alias table, and must still report the failed leg (`#16`).
async fn assert_interrupted_alias_ledger_init_leaves_nothing(store: &LadybugStore) {
    let report = store.last_migration_report().expect("migration report");
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(store, ALIAS_MIGRATION_STATE_TABLE).await,
        "an interrupted staging pass publishes no ledger"
    );
    assert!(
        !table_exists(store, "LegacyIdAlias").await,
        "the failed leg never creates the alias table"
    );
}

/// A qualified write over the recovered alias updates the legacy bare row in
/// place rather than inserting a duplicate (`#16`).
async fn assert_qualified_write_updates_bare_row(store: &LadybugStore) {
    store
        .upsert(
            "alpha",
            "alpha::src/a.rs",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("the qualified write lands through the recovered alias");
    assert_eq!(
        count_memory(store, "m.namespace = 'alpha'").await,
        1,
        "the qualified write created no duplicate"
    );
    let (_, row) = store
        .get("alpha", "alpha::src/a.rs")
        .await
        .expect("lookup")
        .expect("the bare row still exists");
    assert_eq!(row.content, "updated", "the bare row was updated in place");
}

/// `#16`: engine DDL is auto-commit, so initializing the alias ledger with a
/// bare `CREATE` could leave an empty, unowned table under the ledger name if
/// the open died before its sentinel row — and every later retry would then
/// refuse that table, blocking the alias leg forever. Initialization is
/// staged instead: create a scratch table, commit the sentinel row there, and
/// publish it with one atomic rename. An interrupt before the sentinel or
/// before the rename must leave no ledger at all, the retry must complete
/// with one owned sentinel, and the recovered alias must still let a
/// qualified write update the legacy bare row in place.
#[tokio::test]
async fn an_interrupted_alias_ledger_initialization_recovers_cleanly_on_retry() {
    // Subcase A: the failure lands after the scratch `CREATE NODE TABLE` and
    // before the sentinel row is inserted.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(&db, &memory_ddl("id"), &[legacy_row.as_str()]);

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::AliasLedgerInitBeforeSentinel],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted ledger stage never blocks the open");
        assert_interrupted_alias_ledger_init_leaves_nothing(&store).await;
    }

    store.init("alpha").await.expect("the retry stages again");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(
        report.skipped_reason, None,
        "the retried open completes every leg"
    );
    assert!(
        report.aliases_recorded >= 1,
        "the retry records the missing alias: {report:?}"
    );
    assert_single_owned_complete_ledger(&store).await;
    assert_qualified_write_updates_bare_row(&store).await;

    // Subcase B: the failure lands after the sentinel row is committed to
    // the staging table and before the publish rename.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(&db, &memory_ddl("id"), &[legacy_row.as_str()]);

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::AliasLedgerPublishRename]);
        store
            .init("alpha")
            .await
            .expect("an unpublished ledger stage never blocks the open");
        assert_interrupted_alias_ledger_init_leaves_nothing(&store).await;
    }

    store.init("alpha").await.expect("the retry stages again");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(
        report.skipped_reason, None,
        "the retried open completes every leg"
    );
    assert!(
        report.aliases_recorded >= 1,
        "the retry records the missing alias: {report:?}"
    );
    assert_single_owned_complete_ledger(&store).await;
    assert_qualified_write_updates_bare_row(&store).await;

    // Subcase C: a pre-existing, empty 3-column table under the ledger name
    // is still a foreign table — staged creation is only for a name the
    // catalog does not already own, so the open refuses it untouched.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, state STRING, owner STRING, PRIMARY KEY (id))",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        reason.contains("incompatible schema"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (s:{ALIAS_MIGRATION_STATE_TABLE}) RETURN count(s)"),
        )
        .await,
        0,
        "the pre-existing empty table is left untouched"
    );
}

/// `#7`: tenant edge cleanup must never strip an edge whose target is a
/// quarantined row. The recovery-only relationship stays intact while the
/// ordinary cleanup paths still run.
#[tokio::test]
async fn tenant_edge_cleanup_never_strips_edges_to_quarantined_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // The `upsert` edge models a modern settled edge (`valid_to: 0`), so
    // the legacy provenance backfill skips it. The `mention-detector` edge
    // models a pre-provenance edge (`valid_to` NULL) whose pre-existing
    // extractor must survive the backfill.
    let upsert_edge = "MATCH (a:Memory {id: 'alpha-doc'}), (b:Memory {id: 'orphan'}) \
                           CREATE (a)-[:RELATES_TO {source: 'alpha', valid_from: 0, valid_to: 0, generation: 0, extractor: 'upsert'}]->(b)";
    let mention_edge = "MATCH (a:Memory {id: 'alpha-doc'}), (b:Memory {id: 'orphan'}) \
                            CREATE (a)-[:RELATES_TO {source: 'alpha', extractor: 'mention-detector'}]->(b)";
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rel_table_ddl(),
            &insert_row("alpha-doc", Some("alpha"), "{}"),
            &insert_row("orphan", Some(QUARANTINE_NAMESPACE), "{}"),
            upsert_edge,
            mention_edge,
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-doc").await,
        2,
        "both recovery edges are seeded"
    );

    store
        .reconcile_declared_edges("alpha", "alpha-doc", "RELATES_TO", &[])
        .await
        .expect("declared-edge reconciliation runs");
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory {id: 'alpha-doc'})-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) \
                 WHERE r.extractor = 'upsert' RETURN count(r)"
                .to_string()
        )
        .await,
        1,
        "declared-edge cleanup must not strip the quarantined target's edge"
    );

    // A re-upsert with no mentions clears stale mention edges only for
    // ordinary targets, never the quarantined one.
    let mut payload = row_payload("no mentions");
    payload.user_id = "agent".to_string();
    store
        .upsert("alpha", "alpha-doc", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands");
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory {id: 'alpha-doc'})-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) \
                 WHERE r.extractor = 'mention-detector' RETURN count(r)"
                .to_string()
        )
        .await,
        1,
        "mention cleanup must not strip the quarantined target's edge"
    );
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-doc").await,
        2,
        "both edges survive the tenant cleanup passes"
    );
}

/// `#487`: on a legacy store whose memories carry unscoped ids and no
/// published generation, `relink_edges` must not delete a pre-existing
/// mention-detector edge or scrub `metadata.mentions` — there is no active
/// symbol index to rediscover against.
#[tokio::test]
async fn relink_edges_preserves_mention_edges_on_a_legacy_unscoped_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy-mention.lbug");
    let mention_edge = "MATCH (a:Memory {id: 'doc'}), (b:Memory {id: 'symbol'}) \
                            CREATE (a)-[:RELATES_TO {source: 'alpha', extractor: 'mention-detector'}]->(b)";
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rel_table_ddl(),
            &insert_row("doc", Some("alpha"), r#"{"mentions": ["symbol"]}"#),
            &insert_row("symbol", Some("alpha"), "{}"),
            mention_edge,
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");

    let created = store
        .relink_edges("alpha", "src")
        .await
        .expect("relink on a legacy store");
    assert_eq!(created, 0, "no active generation means no edge work");

    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory {id: 'doc'})-[r:RELATES_TO]->(b:Memory {id: 'symbol'}) \
                 WHERE r.extractor = 'mention-detector' RETURN count(r)"
                .to_string()
        )
        .await,
        1,
        "the pre-existing mention-detector edge survives relink"
    );
    let (_vector, payload) = store
        .get("alpha", "doc")
        .await
        .expect("read the doc")
        .expect("the doc row exists");
    assert_eq!(
        payload.metadata.get("mentions"),
        Some(&serde_json::json!(["symbol"])),
        "metadata.mentions survives relink verbatim"
    );
}

/// The columns `CALL table_info('{table}')` reports, as `(name, type,
/// primary key flag)` in catalog order.
async fn schema_columns(store: &LadybugStore, table: &str) -> Vec<(String, String, bool)> {
    let table = table.to_string();
    store
        .with_conn(move |conn| {
            let mut columns = Vec::new();
            for row in conn.query(&format!("CALL table_info('{table}') RETURN *"))? {
                let row = row.row_result()?;
                let Some(lbug::Value::String(name)) = row.get(1) else {
                    continue;
                };
                let ty = match row.get(2) {
                    Some(lbug::Value::String(ty)) => ty.clone(),
                    _ => String::new(),
                };
                let is_primary_key = matches!(row.get(4), Some(lbug::Value::Bool(true)));
                columns.push((name.clone(), ty, is_primary_key));
            }
            Ok(columns)
        })
        .await
        .expect("table_info columns")
}

fn expected_fresh_memory_schema() -> Vec<(String, String, bool)> {
    vec![
        ("id".to_string(), "STRING".to_string(), true),
        ("namespace".to_string(), "STRING".to_string(), false),
        ("content".to_string(), "STRING".to_string(), false),
        ("user_id".to_string(), "STRING".to_string(), false),
        ("memory_type".to_string(), "STRING".to_string(), false),
        ("agent_name".to_string(), "STRING".to_string(), false),
        ("location".to_string(), "STRING".to_string(), false),
        ("location_lines".to_string(), "STRING".to_string(), false),
        ("metadata".to_string(), "STRING".to_string(), false),
        ("embedding".to_string(), format!("FLOAT[{DIMS}]"), false),
    ]
}

fn expected_rebuilt_memory_schema() -> Vec<(String, String, bool)> {
    let mut schema = expected_fresh_memory_schema();
    schema.push(("name".to_string(), "STRING".to_string(), false));
    schema
}

fn expected_rel_table_schema() -> Vec<(String, String, bool)> {
    [
        ("source", "STRING"),
        ("valid_from", "INT64"),
        ("valid_to", "INT64"),
        ("generation", "INT64"),
        ("extractor", "STRING"),
        ("confidence", "DOUBLE"),
        ("evidence_id", "STRING"),
        ("origin", "STRING"),
    ]
    .into_iter()
    .map(|(name, ty)| (name.to_string(), ty.to_string(), false))
    .collect()
}

async fn assert_fresh_store_schema(store: &LadybugStore) {
    assert_eq!(
        schema_columns(store, "Memory").await,
        expected_fresh_memory_schema(),
        "the Memory table columns match memory_table_ddl"
    );
    for table in [
        "RELATES_TO",
        "CONTAINS",
        "GOVERNS",
        "EXTRACTED_FROM",
        "DEPENDS_ON",
    ] {
        assert_eq!(
            schema_columns(store, table).await,
            expected_rel_table_schema(),
            "{table} columns match memory_table_ddl"
        );
        assert_eq!(
            rel_endpoints(store, table).await,
            vec![("Memory".to_string(), "Memory".to_string())],
            "{table} keeps its Memory -> Memory connection"
        );
    }
}

/// M3b-1: the production `memory_table_ddl` schema is read back from the
/// engine on a fresh store and after a reopen. A changed, added or removed
/// Memory or relationship column fails this before the DDL can move.
#[tokio::test]
async fn fresh_store_schema_matches_memory_table_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("schema.lbug");
    let store = open(&db);
    store.init("alpha").await.expect("fresh store opens");
    assert_fresh_store_schema(&store).await;
    drop(store);

    let reopened = open(&db);
    reopened.init("alpha").await.expect("store reopens");
    assert_fresh_store_schema(&reopened).await;
}

/// M3b-3: the rebuilt Memory schema, copied row fields and copied relationship
/// schema/properties are all read back from the engine. A rebuild SQL
/// statement that changes a column, omits a projected field or drops an edge
/// property fails this.
#[tokio::test]
async fn a_primary_key_rebuild_preserves_the_schema_rows_and_edge_properties() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let edge_ddl = "CREATE REL TABLE RELATES_TO (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)";
    let row_a = "CREATE (:Memory {id: 'legacy-a', namespace: 'alpha', content: 'content-a', user_id: 'user-a', memory_type: 'note', agent_name: 'agent-a', location: 'src/a.rs', location_lines: '10-12', metadata: '{\"tag\":\"a\"}', embedding: [1.0, 2.0, 3.0, 4.0], name: 'n-a'})";
    let row_b = "CREATE (:Memory {id: 'legacy-b', namespace: 'beta', content: 'content-b', user_id: 'user-b', memory_type: 'file', agent_name: 'agent-b', location: 'src/b.rs', location_lines: '20-24', metadata: '{\"tag\":\"b\"}', embedding: [5.0, 6.0, 7.0, 8.0], name: 'n-b'})";
    let edge = "MATCH (a:Memory {name: 'n-a'}), (b:Memory {name: 'n-b'}) CREATE (a)-[:RELATES_TO {source: 'alpha', valid_from: 11, valid_to: 22, generation: 3, extractor: 'mention', confidence: 0.5, evidence_id: 'ev-1', origin: 'local'}]->(b)";
    seed(&db, &memory_ddl("name"), &[edge_ddl, row_a, row_b, edge]);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert!(report.pk_rebuilt, "the legacy primary key was rebuilt");
    assert_eq!(
        schema_columns(&store, "Memory").await,
        expected_rebuilt_memory_schema(),
        "the rebuilt Memory schema keeps every source column and keys on id"
    );
    assert_eq!(
        schema_columns(&store, "RELATES_TO").await,
        expected_rel_table_schema(),
        "the rebuilt relationship table keeps every source property"
    );
    assert_eq!(
        rel_endpoints(&store, "RELATES_TO").await,
        vec![("Memory".to_string(), "Memory".to_string())],
        "the rebuilt relationship connection still links Memory to Memory"
    );

    let rows = store
        .with_conn(|conn| {
            let mut rows = conn.query(
                "MATCH (m:Memory) RETURN m.id, m.namespace, m.content, m.user_id, \
                 m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata, \
                 m.name ORDER BY m.id",
            )?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                let mut cells = Vec::new();
                for index in 0..10 {
                    cells.push(match row.get(index) {
                        Some(lbug::Value::String(text)) => text.clone(),
                        Some(other) => format!("{other}"),
                        None => String::new(),
                    });
                }
                out.push(cells);
            }
            Ok(out)
        })
        .await
        .expect("rebuilt rows query");
    assert_eq!(
        rows,
        vec![
            vec![
                "legacy-a".to_string(),
                "alpha".to_string(),
                "content-a".to_string(),
                "user-a".to_string(),
                "note".to_string(),
                "agent-a".to_string(),
                "src/a.rs".to_string(),
                "10-12".to_string(),
                "{\"tag\":\"a\"}".to_string(),
                "n-a".to_string(),
            ],
            vec![
                "legacy-b".to_string(),
                "beta".to_string(),
                "content-b".to_string(),
                "user-b".to_string(),
                "file".to_string(),
                "agent-b".to_string(),
                "src/b.rs".to_string(),
                "20-24".to_string(),
                "{\"tag\":\"b\"}".to_string(),
                "n-b".to_string(),
            ],
        ],
        "every source row field survives the rebuild copy"
    );

    let edge = store
        .with_conn(|conn| {
            let mut rows = conn.query(
                "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory) RETURN a.id, b.id, \
                 r.source, r.valid_from, r.valid_to, r.generation, r.extractor, \
                 r.confidence, r.evidence_id, r.origin",
            )?;
            let row = rows.next().expect("copied edge row").row_result()?;
            let text = |index: usize| match row.get(index) {
                Some(lbug::Value::String(value)) => value.clone(),
                Some(other) => format!("{other}"),
                None => String::new(),
            };
            let int = |index: usize| match row.get(index) {
                Some(lbug::Value::Int64(value)) => Some(*value),
                _ => None,
            };
            let confidence = match row.get(7) {
                Some(lbug::Value::Double(value)) => Some(*value),
                Some(lbug::Value::Float(value)) => Some(f64::from(*value)),
                Some(lbug::Value::Int64(value)) => Some(*value as f64),
                _ => None,
            };
            Ok((
                text(0),
                text(1),
                text(2),
                int(3),
                int(4),
                int(5),
                text(6),
                confidence,
                text(8),
                text(9),
            ))
        })
        .await
        .expect("copied edge query");
    assert_eq!(
        edge,
        (
            "legacy-a".to_string(),
            "legacy-b".to_string(),
            "alpha".to_string(),
            Some(11),
            Some(22),
            Some(3),
            "mention".to_string(),
            Some(0.5),
            "ev-1".to_string(),
            "local".to_string(),
        ),
        "every edge endpoint, property and provenance value survives the rebuild copy"
    );
}

/// M3b-3: `RenameLog::rollback` runs the reverse-order rename statements, so a
/// failed swap restores the original tables and rows.
#[test]
fn rename_log_rollback_restores_every_applied_rename() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("name"),
        &[
            rel_table_ddl(),
            &insert_row("src/main.rs", Some("alpha"), "{}"),
        ],
    );
    let raw = Database::new(&db, seed_config()).expect("raw reopen");
    let conn = Connection::new(&raw).expect("connection");
    let mut renames = RenameLog::new();
    renames
        .apply(&conn, "Memory", LEGACY_NODE_TABLE)
        .expect("rename the Memory table aside");
    renames
        .apply(&conn, "RELATES_TO", &legacy_rel_table("RELATES_TO"))
        .expect("rename the relationship table aside");
    assert!(
        conn.query("CALL table_info('Memory') RETURN *").is_err(),
        "precondition: Memory is renamed aside"
    );

    renames.rollback(&conn);

    assert!(
        conn.query("CALL table_info('Memory') RETURN *").is_ok(),
        "rollback restores the original Memory table name"
    );
    assert!(
        conn.query("CALL table_info('RELATES_TO') RETURN *").is_ok(),
        "rollback restores the original relationship table name"
    );
    assert!(
        conn.query(&format!("CALL table_info('{LEGACY_NODE_TABLE}') RETURN *"))
            .is_err(),
        "rollback removes the Memory backup name"
    );
    assert!(
        conn.query(&format!(
            "CALL table_info('{}') RETURN *",
            legacy_rel_table("RELATES_TO")
        ))
        .is_err(),
        "rollback removes the relationship backup name"
    );
    let mut pk_columns = Vec::new();
    for row in conn
        .query("CALL table_info('Memory') RETURN *")
        .expect("restored Memory catalog")
    {
        let row = row.row_result().expect("table_info row");
        if matches!(row.get(4), Some(lbug::Value::Bool(true))) {
            if let Some(lbug::Value::String(name)) = row.get(1) {
                pk_columns.push(name.clone());
            }
        }
    }
    assert_eq!(
        pk_columns,
        vec!["name".to_string()],
        "rollback preserves the original composite-key schema"
    );
    let mut rows = conn
        .query("MATCH (m:Memory) RETURN count(m)")
        .expect("restored row count query");
    let count = rows
        .next()
        .map(|row| row.row_result())
        .transpose()
        .expect("row count result")
        .and_then(|row| match row.first() {
            Some(lbug::Value::Int64(count)) => Some(*count),
            _ => None,
        });
    assert_eq!(count, Some(1), "the legacy row survives the rollback");
}
