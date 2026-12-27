use super::*;
use crate::store::ladybug::tests::common::{
    count_memory, insert_row, memory_ddl, open, query_count, rel_table_ddl, row_location,
    row_payload, seed, DIMS,
};

pub(in crate::store::ladybug::tests) fn memory_ddl_without_namespace() -> String {
    format!(
            "CREATE NODE TABLE Memory (id STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{DIMS}], name STRING, PRIMARY KEY(id))"
        )
}

/// A seeded row carrying explicit `content`, so a test can tell two rows
/// with different ids apart after a write.
pub(in crate::store::ladybug::tests) fn insert_row_with_content(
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

pub(in crate::store::ladybug::tests) fn insert_row_as(
    id: &str,
    namespace: Option<&str>,
    metadata: &str,
    user_id: &str,
) -> String {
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

pub(in crate::store::ladybug::tests) async fn edge_count(store: &LadybugStore) -> i64 {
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

pub(in crate::store::ladybug::tests) async fn table_exists(
    store: &LadybugStore,
    table: &'static str,
) -> bool {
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
pub(in crate::store::ladybug::tests) async fn alias_migration_state(
    store: &LadybugStore,
) -> Option<String> {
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
pub(in crate::store::ladybug::tests) async fn namespace_recovery_state(
    store: &LadybugStore,
) -> Option<String> {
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
pub(in crate::store::ladybug::tests) async fn namespace_recovery_payload(
    store: &LadybugStore,
) -> Option<String> {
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
pub(in crate::store::ladybug::tests) async fn namespace_recovery_chunk_rows(
    store: &LadybugStore,
) -> Vec<(usize, String)> {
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
pub(in crate::store::ladybug::tests) async fn rel_endpoints(
    store: &LadybugStore,
    table: &str,
) -> Vec<(String, String)> {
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

pub(in crate::store::ladybug::tests) fn rel_ddl_named(table: &str, from: &str, to: &str) -> String {
    format!("CREATE REL TABLE {table} (FROM {from} TO {to}, source STRING)")
}

pub(in crate::store::ladybug::tests) fn insert_row_into(
    table: &str,
    id: &str,
    namespace: Option<&str>,
    metadata: &str,
) -> String {
    insert_row(id, namespace, metadata).replace("(:Memory", &format!("(:{table}"))
}

pub(in crate::store::ladybug::tests) fn rebuild_state_ddl() -> &'static str {
    "CREATE NODE TABLE RebuildState408 (artifact STRING, original STRING, phase STRING, PRIMARY KEY (artifact))"
}

pub(in crate::store::ladybug::tests) fn rebuild_state_row(
    artifact: &str,
    original: &str,
    phase: &str,
) -> String {
    format!(
        "CREATE (:RebuildState408 {{artifact: '{}', original: '{}', phase: '{}'}})",
        escape_ladybug_string(artifact),
        escape_ladybug_string(original),
        escape_ladybug_string(phase)
    )
}

/// How many rebuild-ledger rows name `artifact`. A ledger that does not
/// exist at all has no such row: that is the expected #M4 outcome for a
/// collision refused before the first ledger write.
pub(in crate::store::ladybug::tests) async fn rebuild_ledger_rows(
    store: &LadybugStore,
    artifact: &str,
) -> i64 {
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

/// A list-of-lists property, each inner list flattened to its string cells
/// with `None` for a NULL entry (recommended #3).
pub(in crate::store::ladybug::tests) async fn stored_nested(
    store: &LadybugStore,
    query: String,
) -> Vec<Vec<Option<String>>> {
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

pub(in crate::store::ladybug::tests) async fn stored_list(
    store: &LadybugStore,
    query: String,
) -> Vec<Option<String>> {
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

pub(in crate::store::ladybug::tests) async fn edge_endpoints(
    store: &LadybugStore,
    table: &str,
) -> Vec<(String, String)> {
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

/// `#M4`: a user-owned artifact name must be refused BEFORE the ledger
/// claims it, and must survive a second open too — for every scratch and
/// backup name the rebuild would record.
pub(in crate::store::ladybug::tests) async fn assert_artifact_collision_survives_two_opens(
    artifact: &str,
    relationship: bool,
) {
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

pub(in crate::store::ladybug::tests) fn edge_statement(
    table: &str,
    from: &str,
    to: &str,
    source: &str,
) -> String {
    format!(
            "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) CREATE (a)-[:{table} {{source: '{}'}}]->(b)",
            escape_ladybug_string(from),
            escape_ladybug_string(to),
            escape_ladybug_string(source),
        )
}

pub(in crate::store::ladybug::tests) async fn outgoing_edge_count(
    store: &LadybugStore,
    table: &str,
    id: &str,
) -> i64 {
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

/// The single owned, `complete` sentinel the alias ledger must hold after a
/// successful pass (`#16`).
pub(in crate::store::ladybug::tests) async fn assert_single_owned_complete_ledger(
    store: &LadybugStore,
) {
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
pub(in crate::store::ladybug::tests) async fn assert_interrupted_alias_ledger_init_leaves_nothing(
    store: &LadybugStore,
) {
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
pub(in crate::store::ladybug::tests) async fn assert_qualified_write_updates_bare_row(
    store: &LadybugStore,
) {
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

/// The columns `CALL table_info('{table}')` reports, as `(name, type,
/// primary key flag)` in catalog order.
pub(in crate::store::ladybug::tests) async fn schema_columns(
    store: &LadybugStore,
    table: &str,
) -> Vec<(String, String, bool)> {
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

pub(in crate::store::ladybug::tests) fn expected_fresh_memory_schema() -> Vec<(String, String, bool)>
{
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

pub(in crate::store::ladybug::tests) fn expected_rebuilt_memory_schema(
) -> Vec<(String, String, bool)> {
    let mut schema = expected_fresh_memory_schema();
    schema.push(("name".to_string(), "STRING".to_string(), false));
    schema
}

pub(in crate::store::ladybug::tests) fn expected_rel_table_schema() -> Vec<(String, String, bool)> {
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

pub(in crate::store::ladybug::tests) async fn assert_fresh_store_schema(store: &LadybugStore) {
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
