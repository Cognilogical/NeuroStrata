use super::*;
use crate::store::ladybug::tests::common::{
    count_memory, insert_row, memory_ddl, open, rel_table_ddl, seed, seed_config, DIMS,
};
use crate::store::ladybug::tests::migration::support::{edge_count, rel_endpoints, table_exists};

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
