use super::*;
use crate::store::ladybug::tests::common::{
    insert_row, memory_ddl, open, rel_table_ddl, seed, seed_config, FaultGuard, DIMS,
};
use crate::store::ladybug::tests::migration::support::{
    assert_fresh_store_schema, expected_rebuilt_memory_schema, expected_rel_table_schema,
    rel_endpoints, schema_columns, stored_list, stored_nested,
};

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
            let rows = conn.query(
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

/// M3b-3: a swap that fails after its renames is undone by
/// `RenameLog::rollback`. The raw database is read before any reopen, whose
/// recovery would otherwise hide a missing rollback.
#[tokio::test]
async fn a_failed_rebuild_swap_restores_the_original_tables() {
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

    let store = open(&db);
    let faults = FaultGuard::arm(&store, &[fault_injection::Fault::RebuildAfterSwap]);
    store
        .init("alpha")
        .await
        .expect_err("the injected swap failure fails the open");
    drop(faults);
    drop(store);

    let raw = Database::new(&db, seed_config()).expect("raw reopen");
    let conn = Connection::new(&raw).expect("connection");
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
        "the original composite-key table is back under its name"
    );
    assert!(
        conn.query("CALL table_info('RELATES_TO') RETURN *").is_ok(),
        "the original relationship table is back under its name"
    );
    for backup in [
        LEGACY_NODE_TABLE.to_string(),
        legacy_rel_table("RELATES_TO"),
    ] {
        assert!(
            conn.query(&format!("CALL table_info('{backup}') RETURN *"))
                .is_err(),
            "no backup name is left behind: {backup}"
        );
    }
}
