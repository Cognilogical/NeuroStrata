use super::*;
use crate::store::ontology_catalog::{
    namespace_projection_scope, ontology_projection_document, ONTOLOGY_MEMORY_TYPE,
};
use serde_json::json;
use tempfile::TempDir;

pub(in crate::store::ladybug::tests) const OWL: &str = "http://www.w3.org/2002/07/owl#";

pub(in crate::store::ladybug::tests) async fn test_store() -> (TempDir, LadybugStore) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open database");
    store.init("probe").await.expect("create schema");
    (dir, store)
}

pub(in crate::store::ladybug::tests) fn ontology_payload(
    ttl: &str,
    metadata: Value,
) -> MemoryPayload {
    MemoryPayload {
        content: ttl.to_string(),
        user_id: "owner".to_string(),
        memory_type: ONTOLOGY_MEMORY_TYPE.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

pub(in crate::store::ladybug::tests) fn ontology_metadata(iri: &str, imports: &[&str]) -> Value {
    json!({
        "ontology": {
            "format": "turtle",
            "schema_role": "ontology",
            "ontology_iri": iri,
            "imports": imports,
        }
    })
}

pub(in crate::store::ladybug::tests) async fn seed_row(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
) {
    let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '', location: '', location_lines: '', metadata: '{}'}})",
            escape_ladybug_string(id),
            escape_ladybug_string(namespace),
            escape_ladybug_string(&payload.content),
            escape_ladybug_string(&payload.user_id),
            escape_ladybug_string(&payload.memory_type),
            escape_ladybug_string(&payload.metadata.to_string()),
        );
    store
        .with_conn(move |conn| {
            conn.query(&query)?;
            Ok(())
        })
        .await
        .expect("seed ontology row");
}

pub(in crate::store::ladybug::tests) async fn project_ontology(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
) {
    project_ontology_as(store, namespace, id, payload, false).await
}

/// Project an ontology row into the catalog, optionally registering the
/// graph inactive: the entry keeps its graph and triples but must stop
/// satisfying imports.
pub(in crate::store::ladybug::tests) async fn project_ontology_as(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
    inactive: bool,
) {
    let (graph, document, metadata) = ontology_projection_document(namespace, id, payload)
        .expect("valid ontology source")
        .expect("ontology row");
    let scope = namespace_projection_scope(namespace).expect("scope");
    let mut options = ontology_projection_options(&metadata);
    options.inactive = inactive;
    let role = ontology_projection_role(&metadata);
    let graph_iri = graph.graph_iri().to_string();
    let db = store.db.clone();
    let path = store.local_path.clone();
    store
        .with_conn(move |conn| {
            let catalog = ontobug::Catalog::from_database_uninitialized(db, &path);
            catalog
                .ensure_table_on(conn)
                .map_err(|error| anyhow::anyhow!(error))?;
            conn.query("BEGIN TRANSACTION")?;
            let projected = (|| -> ontobug::Result<()> {
                let named = NamedNode::new(&graph_iri)?;
                catalog.add_on(
                    conn,
                    ontobug::AddOnRequest {
                        role,
                        graph: GraphNameRef::NamedNode(named.as_ref()),
                        document: document.as_slice(),
                        format: ontobug::oxigraph::io::RdfFormat::Turtle,
                        options: &options,
                        scope: &scope,
                    },
                )?;
                Ok(())
            })();
            finish_write_tx(conn, projected.map_err(|error| anyhow::anyhow!(error)))
        })
        .await
        .expect("project ontology graph");
}

pub(in crate::store::ladybug::tests) async fn project_registry(
    store: &LadybugStore,
    namespace: &str,
    document: &[u8],
) {
    let graph = ManagedOntologyGraphId::registry(namespace).expect("registry graph");
    let graph_iri = graph.graph_iri().to_string();
    let scope = namespace_projection_scope(namespace).expect("scope");
    let document = document.to_vec();
    let db = store.db.clone();
    let path = store.local_path.clone();
    store
        .with_conn(move |conn| {
            let catalog = ontobug::Catalog::from_database_uninitialized(db, &path);
            catalog
                .ensure_table_on(conn)
                .map_err(|error| anyhow::anyhow!(error))?;
            conn.query("BEGIN TRANSACTION")?;
            let projected = (|| -> ontobug::Result<()> {
                let named = NamedNode::new(&graph_iri)?;
                catalog.add_on(
                    conn,
                    ontobug::AddOnRequest {
                        role: ontobug::SchemaRole::Shacl,
                        graph: GraphNameRef::NamedNode(named.as_ref()),
                        document: document.as_slice(),
                        format: ontobug::oxigraph::io::RdfFormat::Turtle,
                        options: &ontobug::AddOptions::default(),
                        scope: &scope,
                    },
                )?;
                Ok(())
            })();
            finish_write_tx(conn, projected.map_err(|error| anyhow::anyhow!(error)))
        })
        .await
        .expect("project registry graph");
}

pub(in crate::store::ladybug::tests) async fn graph_state(
    store: &LadybugStore,
    namespace: &str,
    graph_iri: &str,
) -> (bool, usize) {
    let scope = namespace_projection_scope(namespace).expect("scope");
    let graph_iri = graph_iri.to_string();
    let db = store.db.clone();
    let path = store.local_path.clone();
    store
        .with_conn(move |conn| {
            if !table_exists_checked(conn, "SchemaEntry")? {
                return Ok((false, 0));
            }
            let catalog = ontobug::Catalog::from_database_uninitialized(db, &path);
            let token = format!("<{graph_iri}>");
            let registered = catalog
                .list_on(conn)?
                .iter()
                .any(|entry| entry.graph.to_string() == token);
            let triples = catalog.read_triples_on(conn, &token, &scope)?.len();
            Ok((registered, triples))
        })
        .await
        .expect("read graph state")
}

pub(in crate::store::ladybug::tests) fn ordinary_payload(memory_type: &str) -> MemoryPayload {
    MemoryPayload {
        content: "ordinary content".to_string(),
        user_id: "owner".to_string(),
        memory_type: memory_type.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    }
}

/// `(sha256, sourceKind, sourceId, projectorVersion)` of the SchemaEntry
/// registered for `graph_iri`, or `None` when the graph is not registered.
pub(in crate::store::ladybug::tests) async fn schema_entry(
    store: &LadybugStore,
    graph_iri: &str,
) -> Option<(String, String, String, String)> {
    let graph = graph_iri.to_string();
    store
            .with_conn(move |conn| {
                let mut rows = conn.query(&format!(
                    "MATCH (e:SchemaEntry) WHERE e.graph = '{}' RETURN e.sha256, e.sourceKind, e.sourceId, e.projectorVersion LIMIT 1",
                    escape_ladybug_string(&graph)
                ))?;
                Ok(rows
                    .next()
                    .map(|row| row.row_result())
                    .transpose()?
                    .map(|row| {
                        (
                            format!("{}", row[0]),
                            format!("{}", row[1]),
                            format!("{}", row[2]),
                            format!("{}", row[3]),
                        )
                    }))
            })
            .await
            .expect("read the schema entry")
}

/// Ids of projected content rows of `table` in one managed graph.
pub(in crate::store::ladybug::tests) async fn projected_ids(
    store: &LadybugStore,
    table: &'static str,
    graph_iri: &str,
) -> Vec<String> {
    let graph = graph_iri.to_string();
    store
        .with_conn(move |conn| {
            let rows = conn.query(&format!(
                "MATCH (n:{table}) WHERE n.graph = '{}' RETURN n.id ORDER BY n.id",
                escape_ladybug_string(&graph)
            ))?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                out.push(format!("{}", row[0]));
            }
            Ok(out)
        })
        .await
        .expect("read the projected rows")
}

pub(in crate::store::ladybug::tests) fn action_batch(
    writes: Vec<(&str, MemoryPayload)>,
) -> crate::rdf::action::ActionWriteSet {
    crate::rdf::action::ActionWriteSet {
        expected_heads: Vec::new(),
        writes: writes
            .into_iter()
            .map(|(id, payload)| crate::rdf::action::StagedMemoryWrite {
                id: id.to_string(),
                // A zero vector keeps the batch metadata-only: these tests
                // exercise projection, not embedding identity.
                vector: vec![0.0; 4],
                payload,
            })
            .collect(),
        edge_deltas: Vec::new(),
    }
}

pub(in crate::store::ladybug::tests) fn plain_payload(content: &str) -> MemoryPayload {
    MemoryPayload {
        content: content.to_string(),
        user_id: "owner".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    }
}

pub(in crate::store::ladybug::tests) struct ScenarioEmbedder(pub(crate) usize);

#[async_trait]
impl crate::traits::Embedder for ScenarioEmbedder {
    async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
        Ok(vec![0.1; self.0])
    }
    fn dimensions(&self) -> usize {
        self.0
    }
}

pub(in crate::store::ladybug::tests) fn ontology_row_metadata(
    valid_from: i64,
    schema_role: Option<&str>,
) -> Value {
    let mut metadata = json!({
        "ontology": {
            "format": "turtle",
            "ontology_iri": "https://example.org/onto/refresh",
        },
        "valid_from": valid_from,
    });
    if let Some(role) = schema_role {
        metadata["ontology"]["schema_role"] = json!(role);
    }
    metadata
}

pub(in crate::store::ladybug::tests) fn rule_shape(
    shape_iri: &str,
    path: &str,
    message: &str,
) -> String {
    format!(
        "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{shape_iri}> a sh:NodeShape ;\n\
                 sh:targetClass <https://neurostrata.org/vocab#Rule> ;\n\
                 sh:property [ sh:path <{path}> ; sh:minCount 1 ; sh:message \"{message}\" ] .\n"
    )
}

pub(in crate::store::ladybug::tests) async fn seed_registry_row(
    store: &LadybugStore,
    shacl: &str,
    vocabulary: Value,
) {
    let mut metadata = crate::registry::registry_metadata(&[]);
    metadata["vocabulary"] = vocabulary;
    metadata["shacl_shapes"] = json!(shacl);
    let payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "owner".to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    seed_row(
        store,
        "probe",
        &crate::registry::registry_row_id("probe"),
        &payload,
    )
    .await;
}

pub(in crate::store::ladybug::tests) fn graph_entries(
    reply: &Value,
) -> Vec<(String, String, String)> {
    reply["graphs"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|entry| {
                    (
                        entry["graph_iri"].as_str().unwrap_or_default().to_string(),
                        entry["sourceKind"].as_str().unwrap_or_default().to_string(),
                        entry["sourceId"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(in crate::store::ladybug::tests) fn drift_findings(
    reply: &Value,
) -> Vec<(String, String, String)> {
    reply["drift"]
        .as_array()
        .map(|findings| {
            findings
                .iter()
                .map(|finding| {
                    (
                        finding["graph_iri"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        finding["sourceId"].as_str().unwrap_or_default().to_string(),
                        finding["drift"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Every authoritative row's stored fields, ordered by id: reconcile may
/// rewrite derived catalog state, never a source row.
///
/// The column list comes from `table_info('Memory')` rather than a fixed
/// list: every column is part of the row's bytes/state (embedding, and any
/// timestamp, revision or migration column added later), so a snapshot
/// that named only some of them could not see a mutation of the rest.
pub(in crate::store::ladybug::tests) async fn authoritative_rows(
    store: &LadybugStore,
    namespace: &str,
) -> Vec<String> {
    let namespace = namespace.to_string();
    store
        .with_conn(move |conn| {
            let columns: Vec<String> = conn
                .query("CALL table_info('Memory') RETURN *")?
                .filter_map(|row| match row.row_result() {
                    Ok(row) => match row.get(1) {
                        Some(lbug::Value::String(name)) => Some(Ok(name.clone())),
                        _ => None,
                    },
                    Err(error) => Some(Err(error)),
                })
                .collect::<Result<Vec<String>>>()?;
            let projection = columns
                .iter()
                .map(|column| format!("m.{column}"))
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN {projection} ORDER BY m.id",
                escape_ladybug_string(&namespace)
            );
            let mut rows = Vec::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                let fields: Vec<String> = columns
                    .iter()
                    .enumerate()
                    .map(|(index, column)| {
                        format!("{column}={}", catalog_column_value(&row, index))
                    })
                    .collect();
                rows.push(fields.join("\u{1f}"));
            }
            Ok(rows)
        })
        .await
        .expect("read authoritative rows")
}

/// Delete one managed graph's derived registration, triples and content
/// projection, leaving every authoritative row untouched.
pub(in crate::store::ladybug::tests) async fn drop_projection(
    store: &LadybugStore,
    namespace: &str,
    graph: &ManagedOntologyGraphId,
) {
    let scope = namespace_projection_scope(namespace).expect("scope");
    let graph_iri = graph.graph_iri().to_string();
    let db = store.db.clone();
    let path = store.local_path.clone();
    store
        .with_conn(move |conn| {
            let catalog = ontobug::Catalog::from_database_uninitialized(db, &path);
            let named = NamedNode::new(&graph_iri)?;
            catalog.drop_graph_on(conn, GraphNameRef::NamedNode(named.as_ref()), &scope)?;
            Ok(())
        })
        .await
        .expect("drop the derived projection");
}

/// `(sha256, sourceKind, sourceId, projectorVersion)` of the one stored
/// entry for `graph_iri`.
pub(in crate::store::ladybug::tests) async fn schema_entry_fields(
    store: &LadybugStore,
    graph_iri: &str,
) -> Option<(String, String, String, String)> {
    let graph_iri = graph_iri.to_string();
    store
        .with_conn(move |conn| {
            if !table_exists_checked(conn, "SchemaEntry")? {
                return Ok(None);
            }
            let query = format!(
                "MATCH (e:SchemaEntry) WHERE e.graph = '{}' RETURN e.sha256, e.sourceKind, \
                     e.sourceId, e.projectorVersion",
                escape_ladybug_string(&graph_iri)
            );
            let mut rows = conn.query(&query)?;
            let Some(row) = rows.next().map(|row| row.row_result()).transpose()? else {
                return Ok(None);
            };
            Ok(Some((
                catalog_column_value(&row, 0),
                catalog_column_value(&row, 1),
                catalog_column_value(&row, 2),
                catalog_column_value(&row, 3),
            )))
        })
        .await
        .expect("read schema entry")
}

/// Stored `SchemaEntry` graphs starting with `prefix`, in graph order.
pub(in crate::store::ladybug::tests) async fn registered_graphs_with_prefix(
    store: &LadybugStore,
    prefix: &str,
) -> Vec<String> {
    let prefix = prefix.to_string();
    store
            .with_conn(move |conn| {
                if !table_exists_checked(conn, "SchemaEntry")? {
                    return Ok(Vec::new());
                }
                let query = format!(
                    "MATCH (e:SchemaEntry) WHERE e.graph STARTS WITH '{}' RETURN e.graph ORDER BY e.graph",
                    escape_ladybug_string(&prefix)
                );
                let mut graphs = Vec::new();
                for row in conn.query(&query)? {
                    let row = row.row_result()?;
                    graphs.push(catalog_column_value(&row, 0));
                }
                Ok(graphs)
            })
            .await
            .expect("read registered graphs")
}

/// The cached store-state classification as a comparable string.
pub(in crate::store::ladybug::tests) fn store_state_fingerprint(store: &LadybugStore) -> String {
    match store.cached_store_state() {
        CachedStoreState::Recorded(recorded) => format!("recorded:{}", recorded.has_data),
        CachedStoreState::LockedUnknown => "locked-unknown".to_string(),
        CachedStoreState::FreshUnrecorded => "fresh-unrecorded".to_string(),
        CachedStoreState::Unparseable(reason) => format!("unparseable:{reason}"),
    }
}

/// Overwrite one stored row's metadata directly: the reconcile loader must
/// decide from the stored row, not from what a write path once accepted.
pub(in crate::store::ladybug::tests) async fn set_row_metadata(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
    metadata: &Value,
) {
    let namespace = namespace.to_string();
    let id = id.to_string();
    let metadata = metadata.to_string();
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' SET m.metadata = '{}'",
                escape_ladybug_string(&id),
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&metadata)
            ))?;
            Ok(())
        })
        .await
        .expect("update stored metadata");
}

pub(in crate::store::ladybug::tests) async fn stored_row_count(
    store: &LadybugStore,
    namespace: &str,
) -> i64 {
    let namespace = namespace.to_string();
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN count(*)",
                escape_ladybug_string(&namespace)
            ))?;
            let row = rows
                .next()
                .expect("count query returns one row")
                .row_result()?;
            Ok(catalog_column_value(&row, 0)
                .parse::<i64>()
                .expect("count is an integer"))
        })
        .await
        .expect("count stored rows")
}

pub(in crate::store::ladybug::tests) struct FaultGuard {
    pub(in crate::store::ladybug::tests) key: usize,
}
