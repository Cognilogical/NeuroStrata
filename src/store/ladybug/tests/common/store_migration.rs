use super::*;
use serde_json::json;
use std::path::Path;

pub(in crate::store::ladybug::tests) const DIMS: usize = 4;

pub(in crate::store::ladybug::tests) fn seed_config() -> SystemConfig {
    SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true)
}

/// Create the legacy database exactly as an older binary would have left
/// it: raw DDL, raw rows, no store-open migration involved.
pub(in crate::store::ladybug::tests) fn seed(path: &Path, ddl: &str, statements: &[&str]) {
    let db = Database::new(path, seed_config()).expect("seed database opens");
    let conn = Connection::new(&db).expect("seed connection opens");
    conn.query(ddl).expect("seed schema");
    for statement in statements {
        conn.query(statement).expect("seed statement");
    }
    drop(conn);
    drop(db);
}

pub(in crate::store::ladybug::tests) fn memory_ddl(primary_key: &str) -> String {
    format!(
            "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{DIMS}], name STRING, PRIMARY KEY({primary_key}))"
        )
}

pub(in crate::store::ladybug::tests) fn rel_table_ddl() -> &'static str {
    "CREATE REL TABLE RELATES_TO (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)"
}

/// The `location` an older binary would have written for `id` in
/// `namespace`: the bare logical path for a namespaced row and the id
/// itself for a `NULL`-namespace row. This mirrors `ingest.rs`, where a
/// qualified id carries a bare location (`alpha::src/main.rs` has location
/// `src/main.rs`); the distinction is what lets identity classification
/// (`#11`) tell a qualified row from a bare path that begins with `ns::`.
pub(in crate::store::ladybug::tests) fn row_location(id: &str, namespace: Option<&str>) -> String {
    namespace
        .map(|ns| logical_path_in_namespace(id, ns).to_string())
        .unwrap_or_else(|| id.to_string())
}

pub(in crate::store::ladybug::tests) fn insert_row_with_location(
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

pub(in crate::store::ladybug::tests) fn insert_row(
    id: &str,
    namespace: Option<&str>,
    metadata: &str,
) -> String {
    insert_row_with_location(id, namespace, metadata, &row_location(id, namespace))
}

/// Seed a pre-existing bare legacy row after the store is already open.
/// `upsert` is a current-binary write and must never manufacture a legacy
/// fixture: the row here is exactly what an older binary left behind.
pub(in crate::store::ladybug::tests) async fn seed_legacy_row(
    store: &LadybugStore,
    id: &str,
    namespace: &str,
) {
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

pub(in crate::store::ladybug::tests) fn open(path: &Path) -> LadybugStore {
    LadybugStore::for_testing(path, DIMS).expect("legacy store opens")
}

pub(in crate::store::ladybug::tests) async fn count_memory(
    store: &LadybugStore,
    predicate: &str,
) -> i64 {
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

pub(in crate::store::ladybug::tests) async fn stored_namespace(
    store: &LadybugStore,
    id: &str,
) -> Option<String> {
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

pub(in crate::store::ladybug::tests) async fn stored_metadata(
    store: &LadybugStore,
    id: &str,
) -> Option<String> {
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

pub(in crate::store::ladybug::tests) async fn alias_target(
    store: &LadybugStore,
    canonical_id: &str,
) -> Option<String> {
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

pub(in crate::store::ladybug::tests) fn row_payload(content: &str) -> MemoryPayload {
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

pub(in crate::store::ladybug::tests) async fn query_count(
    store: &LadybugStore,
    query: String,
) -> i64 {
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

pub(in crate::store::ladybug::tests) async fn stored_int(
    store: &LadybugStore,
    query: String,
    column: usize,
) -> Option<i64> {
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

pub(in crate::store::ladybug::tests) async fn stored_string(
    store: &LadybugStore,
    query: String,
) -> Option<String> {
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

/// A store with generation 1 published (`src/c.rs` aliased to it), a fresh
/// legacy bare row at `src/b.rs`, and generation 2 staged with a row for
/// each path: exactly the state a failing second publication starts from.
pub(in crate::store::ladybug::tests) struct PublicationFixture {
    pub(in crate::store::ladybug::tests) store: LadybugStore,
    pub(in crate::store::ladybug::tests) pointer: String,
    pub(in crate::store::ladybug::tests) first: u64,
    pub(in crate::store::ladybug::tests) first_c: String,
    pub(in crate::store::ladybug::tests) second: u64,
    pub(in crate::store::ladybug::tests) second_row: String,
    pub(in crate::store::ladybug::tests) bare_metadata: Option<String>,
}

pub(in crate::store::ladybug::tests) async fn publication_fixture(db: &Path) -> PublicationFixture {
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
    pub(in crate::store::ladybug::tests) async fn pointer_value(
        &self,
        column: &str,
    ) -> Option<i64> {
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

    pub(in crate::store::ladybug::tests) async fn marker_phase(&self) -> Option<String> {
        stored_string(
            &self.store,
            format!(
                "MATCH (p:{PUBLICATION_STATE_TABLE} {{id: '{}'}}) RETURN p.phase",
                escape_ladybug_string(&publication_marker_id("alpha", "source-a", self.second))
            ),
        )
        .await
    }

    pub(in crate::store::ladybug::tests) async fn marker_count(&self) -> i64 {
        query_count(
            &self.store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)"),
        )
        .await
    }

    pub(in crate::store::ladybug::tests) async fn generation_row_count(
        &self,
        generation: u64,
    ) -> i64 {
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
pub(in crate::store::ladybug::tests) struct FaultGuard {
    pub(in crate::store::ladybug::tests) key: usize,
}

impl FaultGuard {
    pub(in crate::store::ladybug::tests) fn arm(
        store: &LadybugStore,
        faults: &[fault_injection::Fault],
    ) -> Self {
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
