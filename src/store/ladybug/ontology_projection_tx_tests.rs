use super::*;
use crate::store::ontology_catalog::{
    managed_source_graphs, namespace_projection_scope, ontology_projection_document,
    ONTOLOGY_MEMORY_TYPE,
};
use serde_json::json;
use tempfile::TempDir;

const OWL: &str = "http://www.w3.org/2002/07/owl#";

async fn test_store() -> (TempDir, LadybugStore) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open database");
    store.init("probe").await.expect("create schema");
    (dir, store)
}

fn ontology_payload(ttl: &str, metadata: Value) -> MemoryPayload {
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

fn ontology_metadata(iri: &str, imports: &[&str]) -> Value {
    json!({
        "ontology": {
            "format": "turtle",
            "schema_role": "ontology",
            "ontology_iri": iri,
            "imports": imports,
        }
    })
}

async fn seed_row(store: &LadybugStore, namespace: &str, id: &str, payload: &MemoryPayload) {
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

async fn project_ontology(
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
async fn project_ontology_as(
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

async fn project_registry(store: &LadybugStore, namespace: &str, document: &[u8]) {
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

async fn graph_state(store: &LadybugStore, namespace: &str, graph_iri: &str) -> (bool, usize) {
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

#[test]
fn finish_write_tx_reports_a_failed_rollback_instead_of_ignoring_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
    let conn = Connection::new(&store.db).expect("connection");
    // No transaction is open, so the engine refuses ROLLBACK: that refusal
    // must reach the caller, chained behind the primary failure.
    let error = finish_write_tx::<()>(&conn, Err(anyhow::anyhow!("projection failed")))
        .expect_err("the primary error is returned");
    let display = error.to_string();
    assert!(display.contains("projection failed"), "{display}");
    assert!(display.contains("rollback also failed"), "{display}");
    let chain = format!("{error:#}");
    assert!(chain.contains("projection failed"), "{chain}");
    assert!(chain.contains("rollback also failed"), "{chain}");
}

#[test]
fn rollback_or_report_action_preserves_the_primary_variant() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
    let conn = Connection::new(&store.db).expect("connection");
    // No transaction is open, so the engine refuses ROLLBACK: that refusal
    // is appended to the Storage message, never dropped.
    let reported = rollback_or_report_action(
        &conn,
        crate::rdf::action::ActionError::Storage("primary action failure".to_string()),
    );
    match reported {
        crate::rdf::action::ActionError::Storage(message) => {
            assert!(message.contains("primary action failure"), "{message}");
            assert!(message.contains("rollback also failed"), "{message}");
        }
        other => panic!("Storage must stay Storage, got {other:?}"),
    }
    // A variant without a string payload keeps its identity: the rollback
    // failure is reported through the log, never folded into the primary.
    let preserved = rollback_or_report_action(
        &conn,
        crate::rdf::action::ActionError::PermissionDenied("not yours".to_string()),
    );
    assert!(matches!(
        preserved,
        crate::rdf::action::ActionError::PermissionDenied(ref message) if message == "not yours"
    ));
    // With an open transaction the rollback succeeds and the primary error
    // is returned untouched.
    conn.query("BEGIN TRANSACTION").expect("begin");
    let unchanged = rollback_or_report_action(
        &conn,
        crate::rdf::action::ActionError::Storage("primary".to_string()),
    );
    match unchanged {
        crate::rdf::action::ActionError::Storage(message) => assert_eq!(message, "primary"),
        other => panic!("expected the untouched Storage variant, got {other:?}"),
    }
}

#[test]
fn with_ontobug_catalog_on_conn_runs_inside_existing_write_transaction() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
    let _ = store.dirty.take();
    let conn = Connection::new(&store.db).expect("connection");
    let catalog =
        ontobug::Catalog::from_database_uninitialized(store.db.clone(), &store.local_path);
    catalog.ensure_table_on(&conn).expect("schema");
    let scope = namespace_projection_scope("probe").expect("scope");
    let graph_iri = ManagedOntologyGraphId::registry("probe")
        .expect("registry graph")
        .graph_iri()
        .to_string();

    conn.query("BEGIN TRANSACTION").expect("begin");
    LadybugStore::with_ontobug_catalog_on_conn(
        &store.ontobug_catalog_on_conn(),
        &conn,
        &scope,
        |catalog, conn, scope| {
            let named = NamedNode::new(&graph_iri)?;
            catalog.add_on(
                conn,
                ontobug::AddOnRequest {
                    role: ontobug::SchemaRole::Shacl,
                    graph: GraphNameRef::NamedNode(named.as_ref()),
                    document:
                        b"<http://example.org/Shape> a <http://www.w3.org/ns/shacl#NodeShape> .",
                    format: ontobug::oxigraph::io::RdfFormat::Turtle,
                    options: &ontobug::AddOptions::default(),
                    scope,
                },
            )?;
            Ok(())
        },
    )
    .expect("catalog work on the caller's connection");
    conn.query("ROLLBACK").expect("rollback");

    assert!(
        catalog.list_on(&conn).expect("read entries").is_empty(),
        "the caller's rollback must remove the catalog write: a second connection would escape it"
    );
    assert!(
        store.dirty.is_set(),
        "catalog work marks the store dirty even when it ends in an error"
    );
}

#[tokio::test]
async fn delete_rolls_back_row_when_projection_drop_fails() {
    let (_dir, store) = test_store().await;
    let id = "probe::onto-a";
    let ontology = "http://example.org/onto/a";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{ontology}> a owl:Ontology .\n");
    let payload = ontology_payload(&ttl, ontology_metadata(ontology, &[]));
    seed_row(&store, "probe", id, &payload).await;
    project_ontology(&store, "probe", id, &payload).await;
    let graph = ManagedOntologyGraphId::memory("probe", id).expect("graph id");
    let before = graph_state(&store, "probe", graph.graph_iri()).await;
    assert!(before.0 && before.1 > 0, "projection seeded: {before:?}");

    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::OntologyProjectionDrop]);
    let error = store
        .delete("probe", id)
        .await
        .expect_err("the injected projection drop fails the delete");

    assert!(
        error
            .to_string()
            .contains("injected ontology projection drop"),
        "{error}"
    );
    assert!(
        store.get("probe", id).await.expect("read row").is_some(),
        "the row delete must roll back with the failed projection drop"
    );
    assert_eq!(
        graph_state(&store, "probe", graph.graph_iri()).await,
        before,
        "the source projection must be restored by the rollback"
    );
}

#[tokio::test]
async fn relocate_rolls_back_move_when_projection_sync_fails() {
    let (_dir, store) = test_store().await;
    let id = "onto-a";
    let ontology = "http://example.org/onto/a";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{ontology}> a owl:Ontology .\n");
    let payload = ontology_payload(&ttl, ontology_metadata(ontology, &[]));
    seed_row(&store, "probe", id, &payload).await;
    project_ontology(&store, "probe", id, &payload).await;
    let source_graph = ManagedOntologyGraphId::memory("probe", id).expect("source graph");
    let destination_graph = ManagedOntologyGraphId::memory("other", id).expect("dest graph");
    let source_before = graph_state(&store, "probe", source_graph.graph_iri()).await;
    let destination_before = graph_state(&store, "other", destination_graph.graph_iri()).await;
    assert!(source_before.0 && source_before.1 > 0);
    assert_eq!(destination_before, (false, 0));

    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::OntologyProjectionSync]);
    let error = store
        .relocate(id, "probe", "other")
        .await
        .expect_err("the injected projection sync fails the relocate");

    assert!(
        error
            .to_string()
            .contains("injected ontology projection sync"),
        "{error}"
    );
    assert!(
        store.get("probe", id).await.expect("read source").is_some(),
        "the row must remain in the source namespace"
    );
    assert!(
        store.get("other", id).await.expect("read dest").is_none(),
        "the row must not appear in the destination namespace"
    );
    assert_eq!(
        graph_state(&store, "probe", source_graph.graph_iri()).await,
        source_before,
        "the source projection must be restored"
    );
    assert_eq!(
        graph_state(&store, "other", destination_graph.graph_iri()).await,
        destination_before,
        "the destination projection must be rolled back"
    );
}

#[tokio::test]
async fn imported_ontology_delete_or_relocate_is_refused_without_mutation() {
    let (_dir, store) = test_store().await;
    let a_id = "onto-a";
    let b_id = "onto-b";
    let a_iri = "http://example.org/onto/a";
    let b_iri = "http://example.org/onto/b";
    let a_ttl = format!("@prefix owl: <{OWL}> .\n<{a_iri}> a owl:Ontology .\n");
    let b_ttl =
        format!("@prefix owl: <{OWL}> .\n<{b_iri}> a owl:Ontology ; owl:imports <{a_iri}> .\n");
    let a_payload = ontology_payload(&a_ttl, ontology_metadata(a_iri, &[]));
    let b_payload = ontology_payload(&b_ttl, ontology_metadata(b_iri, &[a_iri]));
    seed_row(&store, "probe", a_id, &a_payload).await;
    seed_row(&store, "probe", b_id, &b_payload).await;
    project_ontology(&store, "probe", a_id, &a_payload).await;
    project_ontology(&store, "probe", b_id, &b_payload).await;
    let a_graph = ManagedOntologyGraphId::memory("probe", a_id).expect("a graph");
    let b_graph = ManagedOntologyGraphId::memory("probe", b_id).expect("b graph");
    let a_before = graph_state(&store, "probe", a_graph.graph_iri()).await;
    let b_before = graph_state(&store, "probe", b_graph.graph_iri()).await;
    let destination = ManagedOntologyGraphId::memory("other", a_id).expect("dest graph");

    let delete_error = store
        .delete("probe", a_id)
        .await
        .expect_err("a still-imported ontology cannot be deleted");
    assert!(
        delete_error.to_string().contains("still imported"),
        "{delete_error}"
    );
    assert!(
        store.get("probe", a_id).await.expect("read a").is_some(),
        "the refused delete leaves the source row"
    );
    assert_eq!(
        graph_state(&store, "probe", a_graph.graph_iri()).await,
        a_before
    );
    assert_eq!(
        graph_state(&store, "probe", b_graph.graph_iri()).await,
        b_before
    );

    let relocate_error = store
        .relocate(a_id, "probe", "other")
        .await
        .expect_err("a still-imported ontology cannot be relocated");
    assert!(
        relocate_error.to_string().contains("still imported"),
        "{relocate_error}"
    );
    assert!(
        store.get("probe", a_id).await.expect("read a").is_some(),
        "the refused relocate leaves the source row"
    );
    assert!(store.get("other", a_id).await.expect("read dest").is_none());
    assert_eq!(
        graph_state(&store, "probe", a_graph.graph_iri()).await,
        a_before
    );
    assert_eq!(
        graph_state(&store, "probe", b_graph.graph_iri()).await,
        b_before
    );
    assert_eq!(
        graph_state(&store, "other", destination.graph_iri()).await,
        (false, 0),
        "the refused relocate adds no destination projection"
    );
}

#[tokio::test]
async fn registry_row_imported_by_an_ontology_delete_or_relocate_is_refused_without_mutation() {
    let (_dir, store) = test_store().await;
    let registry_id = crate::registry::registry_row_id("probe");
    let registry_graph = ManagedOntologyGraphId::registry("probe").expect("registry graph");
    let registry_ttl = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    let mut registry_metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    registry_metadata["shacl_shapes"] = json!(registry_ttl);
    let registry_payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "owner".to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: registry_metadata,
    };
    seed_row(&store, "probe", &registry_id, &registry_payload).await;
    project_registry(&store, "probe", registry_ttl.as_bytes()).await;

    let importer_id = "onto-b";
    let importer_iri = "http://example.org/onto/b";
    let imported = registry_graph.graph_iri().to_string();
    let importer_ttl = format!(
        "@prefix owl: <{OWL}> .\n<{importer_iri}> a owl:Ontology ; owl:imports <{imported}> .\n"
    );
    let importer_payload =
        ontology_payload(&importer_ttl, ontology_metadata(importer_iri, &[&imported]));
    seed_row(&store, "probe", importer_id, &importer_payload).await;
    project_ontology(&store, "probe", importer_id, &importer_payload).await;
    let importer_graph =
        ManagedOntologyGraphId::memory("probe", importer_id).expect("importer graph");
    let registry_before = graph_state(&store, "probe", registry_graph.graph_iri()).await;
    let importer_before = graph_state(&store, "probe", importer_graph.graph_iri()).await;

    let delete_error = store
        .delete("probe", &registry_id)
        .await
        .expect_err("a still-imported registry row cannot be deleted");
    assert!(
        delete_error.to_string().contains("still imported"),
        "{delete_error}"
    );
    assert!(
        store
            .get("probe", &registry_id)
            .await
            .expect("read registry")
            .is_some(),
        "the refused delete leaves the registry row"
    );
    assert_eq!(
        graph_state(&store, "probe", registry_graph.graph_iri()).await,
        registry_before
    );
    assert_eq!(
        graph_state(&store, "probe", importer_graph.graph_iri()).await,
        importer_before
    );

    let relocate_error = store
        .relocate(&registry_id, "probe", "other")
        .await
        .expect_err("a still-imported registry row cannot be relocated");
    assert!(
        relocate_error.to_string().contains("still imported"),
        "{relocate_error}"
    );
    assert!(
        store
            .get("probe", &registry_id)
            .await
            .expect("read registry")
            .is_some(),
        "the refused relocate leaves the registry row in its namespace"
    );
    assert!(store
        .get("other", &registry_id)
        .await
        .expect("read dest")
        .is_none());
    assert_eq!(
        graph_state(&store, "probe", registry_graph.graph_iri()).await,
        registry_before
    );
    assert_eq!(
        graph_state(&store, "probe", importer_graph.graph_iri()).await,
        importer_before
    );
    let destination = ManagedOntologyGraphId::registry("other").expect("dest registry graph");
    assert_eq!(
        graph_state(&store, "other", destination.graph_iri()).await,
        (false, 0),
        "the refused relocate adds no destination projection"
    );
}

#[tokio::test]
async fn registry_projection_stamps_the_actual_row_id_as_source_id() {
    let (_dir, store) = test_store().await;
    // A registry row id is not always the namespace-derived formula (a
    // relocated or externally seeded registry row): provenance follows the
    // row, not the formula.
    let id = "probe::custom-registry";
    assert_ne!(id, crate::registry::registry_row_id("probe"));
    let ttl = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/shape> a sh:NodeShape .\n";
    let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    metadata["shacl_shapes"] = json!(ttl);
    let mut payload = ordinary_payload("fact");
    payload.metadata = metadata;
    store
        .upsert("probe", id, vec![], payload)
        .await
        .expect("upsert the registry row");
    let graph = ManagedOntologyGraphId::registry("probe").expect("registry graph");
    let entry = schema_entry(&store, graph.graph_iri())
        .await
        .expect("the registry graph has a SchemaEntry");
    assert_eq!(
        entry.2, id,
        "sourceId is the stored row id, never the namespace formula"
    );
}

#[tokio::test]
async fn relocated_registry_projection_keeps_the_moved_row_id_as_source_id() {
    let (_dir, store) = test_store().await;
    let id = crate::registry::registry_row_id("probe");
    let ttl = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/shape> a sh:NodeShape .\n";
    let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    metadata["shacl_shapes"] = json!(ttl);
    let mut payload = ordinary_payload("fact");
    payload.metadata = metadata;
    store
        .upsert("probe", &id, vec![], payload)
        .await
        .expect("upsert the registry row");
    assert_eq!(
        store
            .relocate(&id, "probe", "other")
            .await
            .expect("relocate the registry row"),
        RelocateOutcome::Moved
    );
    let destination = ManagedOntologyGraphId::registry("other").expect("dest registry graph");
    let entry = schema_entry(&store, destination.graph_iri())
        .await
        .expect("the destination registry graph has a SchemaEntry");
    assert_eq!(
        entry.2, id,
        "the moved row keeps its id; the destination graph must not claim the destination formula"
    );
    assert_ne!(entry.2, crate::registry::registry_row_id("other"));
}

#[tokio::test]
async fn upsert_revalidates_the_managed_payload_against_the_final_alias_id() {
    let (_dir, store) = test_store().await;
    let registry_id = crate::registry::registry_row_id("probe");
    // Seed the registry row so the alias below is honored, not retired. No
    // `eligibility: private`, so the legacy-alias protection does not
    // refuse the alias before the id is resolved.
    let valid = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/shape> a sh:NodeShape .\n";
    let mut seed = ordinary_payload("fact");
    seed.metadata = json!({"domain_registry": {"domains": []}, "shacl_shapes": valid});
    store
        .upsert("probe", &registry_id, vec![], seed)
        .await
        .expect("seed the registry row");
    // A legacy alias rewrites the caller's spelling to the registry id.
    let alias_target = registry_id.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MERGE (a:LegacyIdAlias {{canonical_id: 'probe::alias-request'}}) SET a.id = '{}', a.namespace = 'probe'",
                    escape_ladybug_string(&alias_target)
                ))?;
                Ok(())
            })
            .await
            .expect("record the alias");
    // Legacy canonical content is registry identity only at the canonical id,
    // so this payload is managed only if alias resolution feeds `final_id`.
    let mut payload = ordinary_payload("fact");
    payload.content = crate::registry::registry_content("probe");
    payload.metadata = json!({"shacl_shapes": "not turtle @@@"});
    let error = store
        .upsert("probe", "alias-request", vec![], payload)
        .await
        .expect_err("the final id is the registry row: its managed payload must validate");
    assert!(
        error.to_string().contains("INVALID_ONTOLOGY_SYNTAX"),
        "the final-id validation reports the catalog error, not a projection-time parse: {error}"
    );
}

#[test]
fn managed_source_graphs_tracks_registry_namespace_and_ontology_id() {
    let registry = crate::registry::registry_row_id("probe");
    let registry_payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "system".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: crate::registry::registry_metadata(&["auth".to_string()]),
    };
    let registry_graphs =
        managed_source_graphs("probe", &registry, &registry_payload).expect("registry graphs");
    assert_eq!(
        registry_graphs,
        vec![ManagedOntologyGraphId::registry("probe").expect("registry graph")]
    );
    assert_eq!(
        registry_graphs[0].source_id(),
        registry,
        "the source identity is the actual row id"
    );
    let ontology_payload = MemoryPayload {
        content: "x".to_string(),
        user_id: "u".to_string(),
        memory_type: "ontology".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    assert_eq!(
        managed_source_graphs("probe", "probe::onto", &ontology_payload).expect("ontology graphs"),
        vec![ManagedOntologyGraphId::memory("probe", "probe::onto").expect("memory graph")]
    );
    let ordinary = MemoryPayload {
        content: "x".to_string(),
        user_id: "u".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    assert!(managed_source_graphs("probe", "probe::fact", &ordinary)
        .expect("ordinary row")
        .is_empty());
    let mut marked_relocated = ordinary.clone();
    marked_relocated.metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    assert_eq!(
        managed_source_graphs("probe", "probe::fact", &marked_relocated)
            .expect("registry metadata"),
        vec![ManagedOntologyGraphId::registry("probe").expect("registry graph")],
        "registry metadata names the registry graph even under another id"
    );
}

fn ordinary_payload(memory_type: &str) -> MemoryPayload {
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
async fn schema_entry(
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
async fn projected_ids(store: &LadybugStore, table: &'static str, graph_iri: &str) -> Vec<String> {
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

#[tokio::test]
async fn upsert_ontology_memory_projects_schema_entry_and_graph() {
    let (_dir, store) = test_store().await;
    let id = "probe::onto-a";
    let iri = "http://example.org/onto/a";
    let ttl = format!(
        "@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n<http://example.org/A> a owl:Class .\n"
    );
    let payload = ontology_payload(&ttl, ontology_metadata(iri, &[]));
    store
        .upsert("probe", id, vec![], payload)
        .await
        .expect("upsert the ontology row");
    let graph = ManagedOntologyGraphId::memory("probe", id).expect("memory graph");

    let (registered, triples) = graph_state(&store, "probe", graph.graph_iri()).await;
    assert!(registered, "the managed graph is registered");
    assert_eq!(
        triples,
        crate::store::ontology_catalog::parse_ontology_source(ttl.as_bytes())
            .expect("valid Turtle")
            .len(),
        "every source triple is projected"
    );
    let entry = schema_entry(&store, graph.graph_iri())
        .await
        .expect("the managed graph has a SchemaEntry");
    assert_eq!(
        entry.0,
        crate::store::ontology_catalog::sha256_hex(ttl.as_bytes()),
        "SchemaEntry.sha256 records the source document"
    );
    assert_eq!(entry.1, "ontology_memory", "sourceKind");
    assert_eq!(
        entry.2, id,
        "sourceId is the stored effective memory id, never the graph hash"
    );
    assert_eq!(entry.3, ontobug::ladybug::PROJECTOR_VERSION);
    assert!(
        !projected_ids(&store, "OntologyClass", graph.graph_iri())
            .await
            .is_empty(),
        "the class is projected as a content node"
    );
}

#[tokio::test]
async fn upsert_ontology_memory_replaces_projection_on_changed_sha256() {
    let (_dir, store) = test_store().await;
    let id = "probe::onto-a";
    let iri = "http://example.org/onto/a";
    let first = format!(
            "@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n<http://example.org/First> a owl:Class .\n"
        );
    let second = format!(
            "@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n<http://example.org/Second> a owl:Class .\n"
        );
    store
        .upsert(
            "probe",
            id,
            vec![],
            ontology_payload(&first, ontology_metadata(iri, &[])),
        )
        .await
        .expect("first ontology upsert");
    let graph = ManagedOntologyGraphId::memory("probe", id).expect("memory graph");
    let first_classes = projected_ids(&store, "OntologyClass", graph.graph_iri()).await;
    assert_eq!(first_classes.len(), 1, "{first_classes:?}");

    store
        .upsert(
            "probe",
            id,
            vec![],
            ontology_payload(&second, ontology_metadata(iri, &[])),
        )
        .await
        .expect("replacing ontology upsert");

    let second_classes = projected_ids(&store, "OntologyClass", graph.graph_iri()).await;
    assert_eq!(
        second_classes.len(),
        1,
        "the replaced graph keeps no stale projected rows: {second_classes:?}"
    );
    assert_ne!(first_classes, second_classes, "the projection changed");
    let entry = schema_entry(&store, graph.graph_iri())
        .await
        .expect("schema entry after replace");
    assert_eq!(
        entry.0,
        crate::store::ontology_catalog::sha256_hex(second.as_bytes()),
        "SchemaEntry.sha256 tracks the replaced source"
    );
    let (_, triples) = graph_state(&store, "probe", graph.graph_iri()).await;
    assert_eq!(
        triples,
        crate::store::ontology_catalog::parse_ontology_source(second.as_bytes())
            .expect("valid Turtle")
            .len(),
        "the graph holds exactly the replaced document"
    );
}

#[tokio::test]
async fn upsert_rejects_malformed_ontology_ttl_without_mutating_source_or_projection() {
    let (_dir, store) = test_store().await;
    let id = "probe::onto-a";
    let iri = "http://example.org/onto/a";
    let valid = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    store
        .upsert(
            "probe",
            id,
            vec![],
            ontology_payload(&valid, ontology_metadata(iri, &[])),
        )
        .await
        .expect("seed the valid ontology row");
    let graph = ManagedOntologyGraphId::memory("probe", id).expect("memory graph");
    let before = graph_state(&store, "probe", graph.graph_iri()).await;
    let entry_before = schema_entry(&store, graph.graph_iri()).await;
    assert!(before.0 && entry_before.is_some());

    let error = store
        .upsert(
            "probe",
            id,
            vec![],
            ontology_payload("not turtle @@@", ontology_metadata(iri, &[])),
        )
        .await
        .expect_err("malformed ontology Turtle is refused");
    assert!(
        error.to_string().contains("INVALID_ONTOLOGY_SYNTAX"),
        "{error}"
    );
    assert_eq!(
        store
            .get("probe", id)
            .await
            .expect("read the source row")
            .expect("the row still exists")
            .1
            .content,
        valid,
        "the stored source is unchanged"
    );
    assert_eq!(
        graph_state(&store, "probe", graph.graph_iri()).await,
        before,
        "the stored projection is unchanged"
    );
    assert_eq!(
        schema_entry(&store, graph.graph_iri()).await,
        entry_before,
        "the SchemaEntry is unchanged"
    );
}

#[tokio::test]
async fn upsert_rolls_back_when_projection_fails_after_row_write() {
    let (_dir, store) = test_store().await;
    let id = "probe::onto-a";
    let iri = "http://example.org/onto/a";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    let graph = ManagedOntologyGraphId::memory("probe", id).expect("memory graph");

    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::OntologyProjectionSync]);
    let error = store
        .upsert(
            "probe",
            id,
            vec![],
            ontology_payload(&ttl, ontology_metadata(iri, &[])),
        )
        .await
        .expect_err("the injected projection failure fails the upsert");
    assert!(
        error
            .to_string()
            .contains("injected ontology projection sync"),
        "{error}"
    );
    assert!(
        store
            .get("probe", id)
            .await
            .expect("read the row")
            .is_none(),
        "the source row rolls back with the failed projection"
    );
    assert_eq!(
        graph_state(&store, "probe", graph.graph_iri()).await,
        (false, 0),
        "no partial projection survives the rollback"
    );
}

#[tokio::test]
async fn write_machine_record_refuses_ontology_rows() {
    let (_dir, store) = test_store().await;
    let id = "probe::onto-a";
    let iri = "http://example.org/onto/a";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    let payload = ontology_payload(&ttl, ontology_metadata(iri, &[]));

    let append = store
        .append_record("probe", id, vec![], payload.clone())
        .await
        .expect_err("append_record refuses an ontology row");
    assert!(append.to_string().contains("use upsert"), "{append}");
    let put = store
        .put_record("probe", id, vec![], payload)
        .await
        .expect_err("put_record refuses an ontology row");
    assert!(put.to_string().contains("use upsert"), "{put}");
    assert!(
        store
            .get("probe", id)
            .await
            .expect("read the row")
            .is_none(),
        "a refused machine record writes nothing"
    );
}

#[tokio::test]
async fn retype_into_or_out_of_ontology_updates_projection_by_post_image() {
    let (_dir, store) = test_store().await;
    let id = "probe::row";
    let iri = "http://example.org/onto/a";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    let graph = ManagedOntologyGraphId::memory("probe", id).expect("memory graph");

    store
        .upsert("probe", id, vec![], ordinary_payload("fact"))
        .await
        .expect("seed an ordinary row");
    assert_eq!(
        graph_state(&store, "probe", graph.graph_iri()).await,
        (false, 0)
    );

    store
        .upsert(
            "probe",
            id,
            vec![],
            ontology_payload(&ttl, ontology_metadata(iri, &[])),
        )
        .await
        .expect("retype into ontology");
    assert!(
        graph_state(&store, "probe", graph.graph_iri()).await.0,
        "the post-image projects the graph"
    );

    store
        .upsert("probe", id, vec![], ordinary_payload("fact"))
        .await
        .expect("retype out of ontology");
    assert_eq!(
        graph_state(&store, "probe", graph.graph_iri()).await,
        (false, 0),
        "the post-image drops the graph"
    );
    assert_eq!(
        store
            .get("probe", id)
            .await
            .expect("read the row")
            .expect("the row exists")
            .1
            .memory_type,
        "fact"
    );
}

#[tokio::test]
async fn append_record_and_put_record_refuse_ontology_rows_and_targets() {
    let (_dir, store) = test_store().await;
    let id = "probe::onto-a";
    let iri = "http://example.org/onto/a";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    store
        .upsert(
            "probe",
            id,
            vec![],
            ontology_payload(&ttl, ontology_metadata(iri, &[])),
        )
        .await
        .expect("seed the ontology row");

    for error in [
        store
            .append_record("probe", id, vec![], ordinary_payload("fact"))
            .await
            .expect_err("append refuses an existing ontology target"),
        store
            .put_record("probe", id, vec![], ordinary_payload("fact"))
            .await
            .expect_err("put refuses an existing ontology target"),
    ] {
        assert!(error.to_string().contains("use upsert"), "{error}");
    }
    assert_eq!(
        store
            .get("probe", id)
            .await
            .expect("read the row")
            .expect("the row exists")
            .1
            .memory_type,
        "ontology",
        "a refused retype leaves the ontology row untouched"
    );

    // Control: an ordinary row still flows through both surfaces.
    let plain = "probe::plain";
    store
        .append_record("probe", plain, vec![], ordinary_payload("fact"))
        .await
        .expect("append an ordinary row");
    store
        .put_record("probe", plain, vec![], ordinary_payload("fact"))
        .await
        .expect("put an ordinary row");
}

#[tokio::test]
async fn machine_record_refuses_unreadable_target_metadata_instead_of_defaulting() {
    let (_dir, store) = test_store().await;
    let id = "probe::corrupt-metadata";
    store
        .append_record("probe", id, vec![], ordinary_payload("fact"))
        .await
        .expect("seed an ordinary row");
    store
        .with_conn(|conn| {
            conn.query(&format!(
                "MATCH (m:Memory {{id: '{}'}}) SET m.metadata = 'not json'",
                escape_ladybug_string(id)
            ))?;
            Ok(())
        })
        .await
        .expect("corrupt the stored metadata");
    let error = store
        .append_record("probe", id, vec![], ordinary_payload("fact"))
        .await
        .expect_err("unreadable metadata is refused, never read as empty");
    assert!(error.to_string().contains("unreadable metadata"), "{error}");
}

#[tokio::test]
async fn machine_record_refuses_a_cross_namespace_managed_target() {
    let (_dir, store) = test_store().await;
    // Ids are globally unique: a managed row in another namespace must get
    // the actionable upsert refusal, not a raw primary-key violation.
    let ontology_id = "shared-ontology-id";
    let iri = "http://example.org/onto/shared";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    store
        .upsert(
            "probe",
            ontology_id,
            vec![],
            ontology_payload(&ttl, ontology_metadata(iri, &[])),
        )
        .await
        .expect("seed the ontology row");
    let registry_id = "shared-registry-id";
    let mut registry_payload = ordinary_payload("fact");
    registry_payload.metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    store
        .upsert("probe", registry_id, vec![], registry_payload)
        .await
        .expect("seed the registry row");
    for (id, kind) in [(ontology_id, "ontology"), (registry_id, "registry")] {
        for error in [
            store
                .append_record("other", id, vec![], ordinary_payload("fact"))
                .await
                .expect_err("append refuses a cross-namespace managed target"),
            store
                .put_record("other", id, vec![], ordinary_payload("fact"))
                .await
                .expect_err("put refuses a cross-namespace managed target"),
        ] {
            let message = error.to_string();
            assert!(message.contains("use upsert"), "{message}");
            assert!(
                message.contains(kind) && message.contains("namespace 'probe'"),
                "the refusal names the managed kind and its real namespace: {message}"
            );
        }
    }
    // Ordinary cross-namespace collisions keep their existing handling.
    store
        .append_record("probe", "ordinary-shared", vec![], ordinary_payload("fact"))
        .await
        .expect("seed an ordinary row");
    assert!(
        store
            .append_record("other", "ordinary-shared", vec![], ordinary_payload("fact"))
            .await
            .is_err(),
        "an ordinary cross-namespace collision still errors"
    );
}

#[tokio::test]
async fn ontology_projection_refuses_store_internal_namespaces() {
    // Every reserved form: the canonical quarantine constant, the legacy
    // literal the spec names, and the shared embedded storage scope.
    // General legacy rows of a tenant named `_quarantine` stay readable
    // elsewhere; projection refuses all of them.
    for reserved in [
        QUARANTINE_NAMESPACE,
        "_quarantine",
        crate::store::ontology_catalog::EMBEDDED_NAMESPACE,
    ] {
        let error = namespace_projection_scope(reserved)
            .expect_err("a store-internal namespace is not a projection namespace");
        assert_eq!(error.code, "QUARANTINE_NAMESPACE_REFUSED");
        assert!(
            ManagedOntologyGraphId::registry(reserved).is_err(),
            "a reserved registry graph is refused"
        );
        assert!(
            ManagedOntologyGraphId::memory(reserved, "row").is_err(),
            "a reserved memory graph is refused"
        );
        let reserved_payload = MemoryPayload {
            content: crate::registry::registry_content(reserved),
            user_id: "u".to_string(),
            memory_type: "context".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        assert!(
            managed_source_graphs(
                reserved,
                &crate::registry::registry_row_id(reserved),
                &reserved_payload,
            )
            .is_err(),
            "the managed-source detector refuses the reserved namespace"
        );
    }
}

fn action_batch(writes: Vec<(&str, MemoryPayload)>) -> crate::rdf::action::ActionWriteSet {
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

fn plain_payload(content: &str) -> MemoryPayload {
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

#[tokio::test]
async fn commit_action_batch_projects_ontology_rows_once_before_commit() {
    let (_dir, store) = test_store().await;
    let ns = "batch-project-once";
    store.init(ns).await.expect("init");
    let iri = "http://example.org/onto/batch-a";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    managed_projection_probe::reset(ns);

    store
        .commit_action_batch(
            ns,
            action_batch(vec![
                (
                    "onto-a",
                    ontology_payload(&ttl, ontology_metadata(iri, &[])),
                ),
                ("plain-a", plain_payload("ordinary row")),
            ]),
        )
        .await
        .expect("the batch commits its ontology row and its ordinary row together");

    let effective = "onto-a";
    assert!(
        store
            .get(ns, effective)
            .await
            .expect("read ontology row")
            .is_some(),
        "the ontology row is committed"
    );
    assert!(
        store
            .get(ns, "plain-a")
            .await
            .expect("read plain row")
            .is_some(),
        "the ordinary row is committed"
    );
    let graph = ManagedOntologyGraphId::memory(ns, effective).expect("graph id");
    let (registered, triples) = graph_state(&store, ns, graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "the ontology graph is projected: registered={registered} triples={triples}"
    );
    assert_eq!(
        managed_projection_probe::count_for_namespace(ns),
        1,
        "one projection pass for the whole batch"
    );
}

#[tokio::test]
async fn commit_action_batch_rolls_back_all_writes_when_projection_fails() {
    let (_dir, store) = test_store().await;
    let ns = "batch-rollback-ns";
    store.init(ns).await.expect("init");
    let iri = "http://example.org/onto/batch-rb";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::OntologyProjectionSync]);

    let error = store
        .commit_action_batch(
            ns,
            action_batch(vec![
                (
                    "onto-rb",
                    ontology_payload(&ttl, ontology_metadata(iri, &[])),
                ),
                (
                    "plain-rb",
                    plain_payload("must roll back with the projection"),
                ),
            ]),
        )
        .await
        .expect_err("the injected projection failure must fail the batch");

    assert!(
        error
            .to_string()
            .contains("injected ontology projection sync"),
        "{error}"
    );
    assert!(
        store
            .get(ns, "onto-rb")
            .await
            .expect("read ontology row")
            .is_none(),
        "the ontology row rolls back with the failed projection"
    );
    assert!(
        store
            .get(ns, "plain-rb")
            .await
            .expect("read plain row")
            .is_none(),
        "the ordinary row rolls back with the failed projection"
    );
    let graph = ManagedOntologyGraphId::memory(ns, "onto-rb").expect("graph id");
    assert_eq!(
        graph_state(&store, ns, graph.graph_iri()).await,
        (false, 0),
        "no partial projection survives the rollback"
    );
}

#[tokio::test]
async fn commit_action_batch_orders_intra_batch_ontology_import_dependencies() {
    let (_dir, store) = test_store().await;
    let ns = "batch-topo-ns";
    store.init(ns).await.expect("init");
    let a_iri = "http://example.org/onto/topo-a";
    let b_iri = "http://example.org/onto/topo-b";
    let b_ttl = format!("@prefix owl: <{OWL}> .\n<{b_iri}> a owl:Ontology .\n");
    let a_ttl =
        format!("@prefix owl: <{OWL}> .\n<{a_iri}> a owl:Ontology ; owl:imports <{b_iri}> .\n");
    managed_projection_probe::reset(ns);

    store
        .commit_action_batch(
            ns,
            action_batch(vec![
                // A is listed first on purpose: only dependency order succeeds.
                (
                    "onto-a",
                    ontology_payload(&a_ttl, ontology_metadata(a_iri, &[b_iri])),
                ),
                (
                    "onto-b",
                    ontology_payload(&b_ttl, ontology_metadata(b_iri, &[])),
                ),
            ]),
        )
        .await
        .expect("the importer is projected after the graph it imports");

    let a_graph = ManagedOntologyGraphId::memory(ns, "onto-a").expect("a graph");
    let b_graph = ManagedOntologyGraphId::memory(ns, "onto-b").expect("b graph");
    assert_eq!(
        managed_projection_probe::order_for_namespace(ns),
        vec![
            b_graph.graph_iri().to_string(),
            a_graph.graph_iri().to_string()
        ],
        "the imported graph is projected before its importer"
    );
    assert!(graph_state(&store, ns, a_graph.graph_iri()).await.0);
    assert!(graph_state(&store, ns, b_graph.graph_iri()).await.0);

    // An import cycle fails closed and rolls the whole batch back.
    let c_iri = "http://example.org/onto/topo-c";
    let d_iri = "http://example.org/onto/topo-d";
    let c_ttl =
        format!("@prefix owl: <{OWL}> .\n<{c_iri}> a owl:Ontology ; owl:imports <{d_iri}> .\n");
    let d_ttl =
        format!("@prefix owl: <{OWL}> .\n<{d_iri}> a owl:Ontology ; owl:imports <{c_iri}> .\n");
    let cycle_error = store
        .commit_action_batch(
            ns,
            action_batch(vec![
                (
                    "onto-c",
                    ontology_payload(&c_ttl, ontology_metadata(c_iri, &[d_iri])),
                ),
                (
                    "onto-d",
                    ontology_payload(&d_ttl, ontology_metadata(d_iri, &[c_iri])),
                ),
            ]),
        )
        .await
        .expect_err("an import cycle fails closed");
    assert!(cycle_error.to_string().contains("cycle"), "{cycle_error}");
    assert!(
        store.get(ns, "onto-c").await.expect("read c").is_none(),
        "a cycle writes nothing"
    );
    assert!(
        store.get(ns, "onto-d").await.expect("read d").is_none(),
        "a cycle writes nothing"
    );

    // A dependency neither registered nor in the batch fails closed.
    let e_iri = "http://example.org/onto/topo-e";
    let missing_iri = "http://example.org/onto/topo-missing";
    let e_ttl = format!(
        "@prefix owl: <{OWL}> .\n<{e_iri}> a owl:Ontology ; owl:imports <{missing_iri}> .\n"
    );
    let missing_error = store
        .commit_action_batch(
            ns,
            action_batch(vec![(
                "onto-e",
                ontology_payload(&e_ttl, ontology_metadata(e_iri, &[missing_iri])),
            )]),
        )
        .await
        .expect_err("a missing import fails closed");
    assert!(
        missing_error.to_string().contains("missing import"),
        "{missing_error}"
    );
    assert!(
        store.get(ns, "onto-e").await.expect("read e").is_none(),
        "a missing dependency writes nothing"
    );
}

struct ScenarioEmbedder(usize);

#[async_trait]
impl crate::traits::Embedder for ScenarioEmbedder {
    async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
        Ok(vec![0.1; self.0])
    }
    fn dimensions(&self) -> usize {
        self.0
    }
}

#[tokio::test]
async fn scenario_commit_does_not_double_project_catalog() {
    use crate::rdf::scenario::{
        commit_scenario, create_scenario, stage_scenario_memory, ScenarioCommitOutcome,
        ScenarioMemoryStage,
    };

    let (_dir, store) = test_store().await;
    let embedder = ScenarioEmbedder(4);
    let ns = "scenario-single-projection";
    store.init(ns).await.expect("init");
    let security = crate::rdf::action::ActionSecurityContext {
        session_id: None,
        authenticated_principal: "admin".to_string(),
        requested_principal: Some("bosun".to_string()),
    };
    create_scenario(
        &store,
        ns,
        Some("scen-projection".to_string()),
        None,
        None,
        &security,
    )
    .expect("create scenario");
    let ontology_iri = "http://example.org/scenario/ontology";
    let ttl = format!("@prefix owl: <{OWL}> .\n<{ontology_iri}> a owl:Ontology .\n");
    stage_scenario_memory(
        &store,
        &security,
        ScenarioMemoryStage {
            namespace: ns,
            scenario_id: "scen-projection",
            memory_id: Some("scen-onto".to_string()),
            memory_type: "ontology",
            content: &ttl,
            metadata: ontology_metadata(ontology_iri, &[]),
            retire_id: None,
            edges: Vec::new(),
        },
    )
    .await
    .expect("stage ontology row");

    managed_projection_probe::reset(ns);
    let outcome = commit_scenario(&store, &embedder, ns, "scen-projection", false, &security)
        .await
        .expect("commit scenario");
    assert!(
        matches!(outcome, ScenarioCommitOutcome::Committed { .. }),
        "{outcome:?}"
    );

    assert_eq!(
            managed_projection_probe::count_for_namespace(ns),
            1,
            "the scenario commit projects its managed source exactly once, through the batch transaction"
        );
    assert!(
        store
            .get(ns, "scen-onto")
            .await
            .expect("read committed row")
            .is_some(),
        "the scenario's ontology row is committed"
    );
}

#[tokio::test]
async fn commit_action_batch_refuses_import_satisfied_only_by_inactive_catalog_entry() {
    let (_dir, store) = test_store().await;
    let ns = "batch-import-inactive-ns";
    store.init(ns).await.expect("init");
    let active_iri = "http://example.org/onto/active-entry";
    let inactive_iri = "http://example.org/onto/inactive-entry";
    let active_ttl = format!("@prefix owl: <{OWL}> .\n<{active_iri}> a owl:Ontology .\n");
    let inactive_ttl = format!("@prefix owl: <{OWL}> .\n<{inactive_iri}> a owl:Ontology .\n");
    project_ontology(
        &store,
        ns,
        "seed-active",
        &ontology_payload(&active_ttl, ontology_metadata(active_iri, &[])),
    )
    .await;
    // The entry stays registered with its triples, but is inactive: it
    // must not satisfy an import.
    project_ontology_as(
        &store,
        ns,
        "seed-inactive",
        &ontology_payload(&inactive_ttl, ontology_metadata(inactive_iri, &[])),
        true,
    )
    .await;

    // An active in-scope registered import still resolves: the filter
    // must not reject the healthy case.
    let live_iri = "http://example.org/onto/live-importer";
    let live_ttl = format!(
        "@prefix owl: <{OWL}> .\n<{live_iri}> a owl:Ontology ; owl:imports <{active_iri}> .\n"
    );
    store
        .commit_action_batch(
            ns,
            action_batch(vec![(
                "onto-live-importer",
                ontology_payload(&live_ttl, ontology_metadata(live_iri, &[active_iri])),
            )]),
        )
        .await
        .expect("an active in-scope registered import resolves");

    let stale_iri = "http://example.org/onto/stale-importer";
    let stale_ttl = format!(
        "@prefix owl: <{OWL}> .\n<{stale_iri}> a owl:Ontology ; owl:imports <{inactive_iri}> .\n"
    );
    let error = store
        .commit_action_batch(
            ns,
            action_batch(vec![(
                "onto-stale-importer",
                ontology_payload(&stale_ttl, ontology_metadata(stale_iri, &[inactive_iri])),
            )]),
        )
        .await
        .expect_err("an inactive catalog entry must not satisfy an import");
    assert!(error.to_string().contains("missing import"), "{error}");
    assert!(
        store
            .get(ns, "onto-stale-importer")
            .await
            .expect("read stale importer")
            .is_none(),
        "the refused import writes nothing"
    );
}

#[tokio::test]
async fn commit_action_batch_refuses_import_satisfied_only_by_out_of_scope_graph() {
    let (_dir, store) = test_store().await;
    let ns = "batch-import-scope-ns";
    let other = "batch-import-other-ns";
    store.init(ns).await.expect("init");
    let foreign_iri = "http://example.org/onto/foreign-entry";
    let foreign_ttl = format!("@prefix owl: <{OWL}> .\n<{foreign_iri}> a owl:Ontology .\n");
    // Registered and active, but in another namespace: out of this
    // namespace's projection scope.
    project_ontology(
        &store,
        other,
        "seed-foreign",
        &ontology_payload(&foreign_ttl, ontology_metadata(foreign_iri, &[])),
    )
    .await;

    let importer_iri = "http://example.org/onto/foreign-importer";
    let importer_ttl = format!(
        "@prefix owl: <{OWL}> .\n<{importer_iri}> a owl:Ontology ; owl:imports <{foreign_iri}> .\n"
    );
    let error = store
        .commit_action_batch(
            ns,
            action_batch(vec![(
                "onto-foreign-importer",
                ontology_payload(
                    &importer_ttl,
                    ontology_metadata(importer_iri, &[foreign_iri]),
                ),
            )]),
        )
        .await
        .expect_err("a graph registered in another namespace must not satisfy an import");
    assert!(error.to_string().contains("missing import"), "{error}");
    assert!(
        store
            .get(ns, "onto-foreign-importer")
            .await
            .expect("read foreign importer")
            .is_none(),
        "the refused import writes nothing"
    );
}

fn ontology_row_metadata(valid_from: i64, schema_role: Option<&str>) -> Value {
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

#[tokio::test]
async fn refresh_ontology_loads_active_ontology_rows_deterministically() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let row_ttl = |target: &str, child: &str| {
        format!(
            "@prefix owl: <{OWL}> .\n\
                 @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
                 <{thing}> owl:equivalentClass <{target}> .\n\
                 <https://example.org/{child}> rdfs:subClassOf <https://example.org/Parent> .\n"
        )
    };

    let mut early = ontology_row_metadata(10, None);
    early["ontology"]["ontology_iri"] = json!("https://example.org/onto/early");
    seed_row(
        &store,
        "probe",
        "onto-early",
        &ontology_payload(&row_ttl("https://example.org/Early", "EarlyChild"), early),
    )
    .await;

    // Same valid_from: the id breaks the tie, so onto-late-b is last.
    for (id, target, child) in [
        ("onto-late-a", "https://example.org/LateA", "LateAChild"),
        ("onto-late-b", "https://example.org/LateB", "LateBChild"),
    ] {
        seed_row(
            &store,
            "probe",
            id,
            &ontology_payload(&row_ttl(target, child), ontology_row_metadata(20, None)),
        )
        .await;
    }

    let mut archived = ontology_row_metadata(30, None);
    archived["archived"] = json!(true);
    seed_row(
        &store,
        "probe",
        "onto-archived",
        &ontology_payload(
            &row_ttl("https://example.org/Archived", "ArchivedChild"),
            archived,
        ),
    )
    .await;

    let mut expired = ontology_row_metadata(40, None);
    expired["valid_to"] = json!(1);
    seed_row(
        &store,
        "probe",
        "onto-expired",
        &ontology_payload(
            &row_ttl("https://example.org/Expired", "ExpiredChild"),
            expired,
        ),
    )
    .await;

    let mut conflicting = ontology_row_metadata(50, None);
    conflicting["mesh"] = json!({"conflict": true});
    seed_row(
        &store,
        "probe",
        "onto-conflicting",
        &ontology_payload(
            &row_ttl("https://example.org/Conflicting", "ConflictingChild"),
            conflicting,
        ),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some("https://example.org/LateB".to_string()),
        "rows apply in (valid_from, id) order: the last active row wins"
    );
    for child in ["EarlyChild", "LateAChild", "LateBChild"] {
        assert!(
            idx.super_classes(&format!("https://example.org/{child}"))
                .contains("https://example.org/Parent"),
            "active ontology row '{child}' must contribute its subClassOf assertion"
        );
    }
    for child in ["ArchivedChild", "ExpiredChild", "ConflictingChild"] {
        assert!(
            idx.super_classes(&format!("https://example.org/{child}"))
                .is_empty(),
            "archived, expired, and conflicting row '{child}' must not load"
        );
    }
}

#[tokio::test]
async fn refresh_ontology_registry_metadata_wins_over_ontology_rows() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let row_only = "https://example.org/RowOnly";
    let registry_target = "https://example.org/RegistryTarget";
    let row_target = "https://example.org/RowTarget";
    let row_only_target = "https://example.org/RowOnlyTarget";
    let shape_iri = "https://example.org/PrecedenceShape";
    let rule_class = "https://neurostrata.org/vocab#Rule";
    let domain_path = "https://neurostrata.org/vocab#domain";

    let registry_shape = format!(
            "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{shape_iri}> a sh:NodeShape ;\n\
                 sh:targetClass <{rule_class}> ;\n\
                 sh:property [ sh:path <{domain_path}> ; sh:minCount 1 ; sh:message \"registry shape wins\" ] .\n"
        );
    let mut registry_metadata = crate::registry::registry_metadata(&[]);
    registry_metadata["vocabulary"] = json!({
        "equivalents": [[thing, registry_target]]
    });
    registry_metadata["shacl_shapes"] = json!(registry_shape);
    let registry_id = crate::registry::registry_row_id("probe");
    let registry_payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "owner".to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: registry_metadata,
    };
    seed_row(&store, "probe", &registry_id, &registry_payload).await;

    let row_shape = format!(
            "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{shape_iri}> a sh:NodeShape ;\n\
                 sh:targetClass <{rule_class}> ;\n\
                 sh:property [ sh:path <{domain_path}> ; sh:minCount 2 ; sh:message \"row shape loses\" ] .\n"
        );
    let row_vocabulary_ttl = format!(
        "@prefix owl: <{OWL}> .\n\
             <{thing}> owl:equivalentClass <{row_target}> .\n\
             <{row_only}> owl:equivalentClass <{row_only_target}> .\n"
    );
    seed_row(
        &store,
        "probe",
        "onto-precedence-vocabulary",
        &ontology_payload(
            &row_vocabulary_ttl,
            ontology_row_metadata(1, Some("ontology")),
        ),
    )
    .await;
    seed_row(
        &store,
        "probe",
        "onto-precedence-shape",
        &ontology_payload(&row_shape, ontology_row_metadata(2, Some("shacl"))),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some(registry_target.to_string()),
        "registry vocabulary outranks an ontology row for the same term"
    );
    assert_eq!(
        idx.equivalent_of(row_only),
        Some(row_only_target.to_string()),
        "the ontology row still extends terms the registry does not define"
    );

    let payload = MemoryPayload {
        content: "rule body".to_string(),
        user_id: "u1".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"source": "owner", "enforcement": "ENFORCED"}),
    };
    let violations = idx.validate_strict_post_image(&payload);
    assert!(
        violations
            .iter()
            .any(|v| v.why.contains("registry shape wins")),
        "the registry shape must be the active definition: {violations:?}"
    );
    assert!(
        !violations.iter().any(|v| v.why.contains("row shape loses")),
        "a lower-priority ontology row shape must not survive the registry shape: {violations:?}"
    );
}

#[tokio::test]
async fn refresh_ontology_ignores_inactive_registry_metadata() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let target = "https://example.org/RegistryTarget";
    let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    metadata["vocabulary"] = json!({"equivalents": [[thing, target]]});
    let payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "registry-owner".to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: metadata.clone(),
    };
    let registry_id = crate::registry::registry_row_id("probe");
    seed_row(&store, "probe", &registry_id, &payload).await;

    store.refresh_ontology("probe").await;
    assert_eq!(
        store.get_ontology("probe").equivalent_of(thing),
        Some(target.to_string()),
        "an active registry row contributes its vocabulary"
    );

    for (label, mark) in [
        ("archived", json!({"archived": true})),
        ("expired", json!({"valid_to": 1})),
        ("conflicting", json!({"mesh": {"conflict": true}})),
    ] {
        let mut inactive = metadata.clone();
        for (key, value) in mark.as_object().expect("inactive mark object") {
            inactive[key.as_str()] = value.clone();
        }
        set_row_metadata(&store, "probe", &registry_id, &inactive).await;
        store.refresh_ontology("probe").await;
        assert_eq!(
            store.get_ontology("probe").equivalent_of(thing),
            None,
            "inactive ({label}) registry metadata must not load"
        );
    }

    set_row_metadata(&store, "probe", &registry_id, &metadata).await;
    store.refresh_ontology("probe").await;
    assert_eq!(
        store.get_ontology("probe").equivalent_of(thing),
        Some(target.to_string()),
        "reactivating the registry row loads its metadata again"
    );
}

#[tokio::test]
async fn ontology_row_shapes_affect_strict_post_image_validation() {
    let (_dir, store) = test_store().await;
    let rule_class = "https://neurostrata.org/vocab#Rule";
    let payload = MemoryPayload {
        content: "rule body".to_string(),
        user_id: "u1".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"source": "owner", "enforcement": "ENFORCED"}),
    };
    let before = store
        .get_ontology("probe")
        .validate_strict_post_image(&payload);
    assert!(
        !before.iter().any(|v| v.why.contains("row domain required")),
        "without a refresh no ontology-row shape is loaded: {before:?}"
    );
    assert!(
        !before
            .iter()
            .any(|v| v.why.contains("row mentions required")),
        "without a refresh no ontology-row shape is loaded: {before:?}"
    );

    for (id, vf, path, message) in [
        (
            "onto-shape-domain",
            10,
            "https://neurostrata.org/vocab#domain",
            "row domain required",
        ),
        (
            "onto-shape-mentions",
            20,
            "https://neurostrata.org/vocab#mentions",
            "row mentions required",
        ),
    ] {
        let ttl = format!(
                "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                 <https://example.org/{id}> a sh:NodeShape ;\n\
                     sh:targetClass <{rule_class}> ;\n\
                     sh:property [ sh:path <{path}> ; sh:minCount 1 ; sh:message \"{message}\" ] .\n"
            );
        seed_row(
            &store,
            "probe",
            id,
            &ontology_payload(&ttl, ontology_row_metadata(vf, Some("shacl"))),
        )
        .await;
    }

    store.refresh_ontology("probe").await;
    let after = store
        .get_ontology("probe")
        .validate_strict_post_image(&payload);
    assert!(
        after.iter().any(|v| v.why.contains("row domain required")),
        "the refreshed SHACL row must gate strict post-image validation: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|v| v.why.contains("row mentions required")),
        "SHACL rows are additive in deterministic order: {after:?}"
    );
}

fn rule_shape(shape_iri: &str, path: &str, message: &str) -> String {
    format!(
        "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{shape_iri}> a sh:NodeShape ;\n\
                 sh:targetClass <https://neurostrata.org/vocab#Rule> ;\n\
                 sh:property [ sh:path <{path}> ; sh:minCount 1 ; sh:message \"{message}\" ] .\n"
    )
}

async fn seed_registry_row(store: &LadybugStore, shacl: &str, vocabulary: Value) {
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

fn rule_payload() -> MemoryPayload {
    MemoryPayload {
        content: "rule body".to_string(),
        user_id: "u1".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"source": "owner", "enforcement": "ENFORCED"}),
    }
}

#[tokio::test]
async fn refresh_ontology_skips_oversize_registry_shacl_without_partial_mutation() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let registry_target = "https://example.org/RegistryTarget";
    let oversize = format!(
        "{}\n# {}\n",
        rule_shape(
            "https://example.org/OversizeRegistryShape",
            "https://neurostrata.org/vocab#domain",
            "oversize registry shape must not load",
        ),
        "x".repeat(crate::store::ontology_catalog::MAX_ONTOLOGY_BYTES),
    );
    seed_registry_row(
        &store,
        &oversize,
        json!({"equivalents": [[thing, registry_target]]}),
    )
    .await;
    seed_row(
        &store,
        "probe",
        "onto-oversize-registry",
        &ontology_payload(
            &rule_shape(
                "https://example.org/RowShape",
                "https://neurostrata.org/vocab#mentions",
                "row shape still loads",
            ),
            ontology_row_metadata(1, Some("shacl")),
        ),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some(registry_target.to_string()),
        "registry vocabulary still applies when its SHACL document is skipped"
    );
    let violations = idx.validate_strict_post_image(&rule_payload());
    assert!(
        !violations
            .iter()
            .any(|v| v.why.contains("oversize registry shape must not load")),
        "an oversize registry SHACL document must be skipped, not loaded: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.why.contains("row shape still loads")),
        "skipping registry SHACL must not poison ontology row shapes: {violations:?}"
    );
}

#[tokio::test]
async fn refresh_ontology_skips_malformed_registry_shacl_without_partial_mutation() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let registry_target = "https://example.org/RegistryTarget";
    seed_registry_row(
        &store,
        "<https://example.org/BrokenShape> a sh:NodeShape ;",
        json!({"equivalents": [[thing, registry_target]]}),
    )
    .await;
    seed_row(
        &store,
        "probe",
        "onto-malformed-registry",
        &ontology_payload(
            &rule_shape(
                "https://example.org/RowShape",
                "https://neurostrata.org/vocab#mentions",
                "row shape still loads",
            ),
            ontology_row_metadata(1, Some("shacl")),
        ),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some(registry_target.to_string()),
        "registry vocabulary still applies when its SHACL document is malformed"
    );
    let violations = idx.validate_strict_post_image(&rule_payload());
    assert!(
            violations
                .iter()
                .any(|v| v.why.contains("row shape still loads")),
            "a malformed registry SHACL document must be skipped without partial mutation: {violations:?}"
        );
}

fn registry_payload(
    owner: &str,
    shacl: Option<&str>,
    restricted_to: Option<&str>,
) -> MemoryPayload {
    let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    if let Some(shacl) = shacl {
        metadata["shacl_shapes"] = json!(shacl);
    }
    if let Some(restricted) = restricted_to {
        metadata["visible_to"] = json!([{ "principal": restricted, "role": "owner" }]);
    }
    MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: owner.to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

fn graph_entries(reply: &Value) -> Vec<(String, String, String)> {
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

fn drift_findings(reply: &Value) -> Vec<(String, String, String)> {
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

/// A principal who can read the namespace but not a graph's owning row must
/// not see that graph's metadata. Parsing a graph IRI cannot recover the
/// effective row id (a memory graph carries only a hash, a relocated
/// registry graph the namespace formula), so the read must authorize with
/// the stored `SchemaEntry.sourceId`.
#[tokio::test]
async fn catalog_read_hides_metadata_of_unreadable_source_rows() {
    let (_dir, store) = test_store().await;
    let namespace = "probe";
    let canonical_registry = crate::registry::registry_row_id(namespace);
    let legacy_registry = "legacy-registry-row";
    let memory_id = "probe::onto-secret";
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    let ontology =
        format!("@prefix owl: <{OWL}> .\n<http://example.org/onto/secret> a owl:Ontology .\n");

    // The canonical registry row is unrestricted, so every principal can
    // read the namespace through it.
    store
        .upsert(
            namespace,
            &canonical_registry,
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", None, None),
        )
        .await
        .expect("seed the canonical registry row");
    // A relocated registry row owns the same registry graph under an
    // effective id the IRI cannot recover. Only its owner may read it.
    store
        .upsert(
            namespace,
            legacy_registry,
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", Some(shape), Some("registry-owner")),
        )
        .await
        .expect("seed the relocated registry row");
    // A projectable ontology memory row, private to onto-owner.
    let mut memory_metadata = ontology_metadata("http://example.org/onto/secret", &[]);
    memory_metadata["visible_to"] = json!([{ "principal": "onto-owner", "role": "owner" }]);
    store
        .upsert(
            namespace,
            memory_id,
            vec![],
            ontology_payload(&ontology, memory_metadata),
        )
        .await
        .expect("seed the private ontology memory row");

    // Project the shared embedded manifest so its public behavior is real.
    store
        .ontology_catalog_project(
            namespace,
            crate::store::ontology_catalog::CatalogProjectMode::Reconcile,
            crate::store::ontology_catalog::CatalogProjectSource::Embedded,
            "admin",
        )
        .await
        .expect("project the embedded manifest");
    let registry_iri = ManagedOntologyGraphId::registry(namespace)
        .expect("registry graph")
        .graph_iri()
        .to_string();
    let memory_iri = ManagedOntologyGraphId::memory(namespace, memory_id)
        .expect("memory graph")
        .graph_iri()
        .to_string();
    let read = |principal: &'static str| {
        let store = &store;
        async move {
            store
                .ontology_catalog_read(
                    namespace,
                    crate::store::ontology_catalog::CatalogReadRequest::status(true, None),
                    principal,
                )
                .await
                .expect("catalog status")
        }
    };

    let outsider = graph_entries(&read("outsider").await);
    assert!(
        !outsider.iter().any(|(iri, _, _)| iri == &registry_iri),
        "an unreadable relocated registry row hides its graph: {outsider:?}"
    );
    assert!(
        !outsider.iter().any(|(iri, _, _)| iri == &memory_iri),
        "an unreadable ontology row hides its graph: {outsider:?}"
    );
    assert!(
        outsider.iter().any(|(_, kind, _)| kind == "embedded_shacl"),
        "the shared embedded manifest stays readable by everyone: {outsider:?}"
    );

    let registry_reader = graph_entries(&read("registry-owner").await);
    assert!(
        registry_reader
            .iter()
            .any(|(iri, _, source)| iri == &registry_iri && source == legacy_registry),
        "the owning row's reader sees the graph under its effective id: {registry_reader:?}"
    );

    let memory_reader = graph_entries(&read("onto-owner").await);
    assert!(
        memory_reader
            .iter()
            .any(|(iri, _, source)| iri == &memory_iri && source == memory_id),
        "the owning row's reader sees the graph under its effective id: {memory_reader:?}"
    );
}

/// `verify`'s `source_id` filter must match the stored effective id, not
/// the identity a graph IRI can be parsed back into.
#[tokio::test]
async fn catalog_verify_source_id_filter_matches_stored_effective_ids() {
    let (_dir, store) = test_store().await;
    let namespace = "probe";
    let canonical_registry = crate::registry::registry_row_id(namespace);
    let legacy_registry = "legacy-registry-row";
    let memory_id = "probe::onto-orphan";
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    let ontology =
        format!("@prefix owl: <{OWL}> .\n<http://example.org/onto/orphan> a owl:Ontology .\n");

    // A readable canonical registry row keeps the namespace readable; it
    // carries no shapes, so the registry graph below has no source.
    store
        .upsert(
            namespace,
            &canonical_registry,
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", None, None),
        )
        .await
        .expect("seed the canonical registry row");
    store
        .upsert(
            namespace,
            legacy_registry,
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", Some(shape), None),
        )
        .await
        .expect("seed the relocated registry row");
    store
        .upsert(
            namespace,
            memory_id,
            vec![],
            ontology_payload(
                &ontology,
                ontology_metadata("http://example.org/onto/orphan", &[]),
            ),
        )
        .await
        .expect("seed the ontology memory row");

    // Simulate the rows vanishing after projection: the catalog keeps the
    // registrations and their stored source ids, the sources are gone.
    store
            .with_conn(|conn| -> Result<()> {
                conn.query(
                    "MATCH (m:Memory) WHERE m.id = 'legacy-registry-row' AND m.namespace = 'probe' DETACH DELETE m",
                )?;
                conn.query(
                    "MATCH (m:Memory) WHERE m.id = 'probe::onto-orphan' AND m.namespace = 'probe' DETACH DELETE m",
                )?;
                Ok(())
            })
            .await
            .expect("remove the source rows");

    let verify = |source_id: &str| {
        let store = &store;
        let source_id = source_id.to_string();
        async move {
            store
                .ontology_catalog_read(
                    namespace,
                    crate::store::ontology_catalog::CatalogReadRequest::verify(
                        None,
                        Some(source_id),
                    ),
                    "admin",
                )
                .await
                .expect("catalog verify")
        }
    };

    let memory_findings = drift_findings(&verify(memory_id).await);
    assert!(
        memory_findings
            .iter()
            .any(|(_, source, code)| source == memory_id && code == "missing_source"),
        "the stored effective id selects the ontology entry: {memory_findings:?}"
    );
    let registry_findings = drift_findings(&verify(legacy_registry).await);
    assert!(
        registry_findings
            .iter()
            .any(|(_, source, code)| source == legacy_registry && code == "missing_source"),
        "the stored effective id selects the registry entry: {registry_findings:?}"
    );

    // The parsed identities are not the effective ones: filtering by them
    // must select nothing.
    let parsed_memory = ManagedOntologyGraphId::memory(namespace, memory_id)
        .expect("memory graph")
        .graph_iri()
        .to_string();
    let parsed_memory = ManagedOntologyGraphId::parse(&parsed_memory)
        .expect("parsed memory graph")
        .source_id()
        .to_string();
    assert!(
        drift_findings(&verify(&parsed_memory).await).is_empty(),
        "the memory graph's parsed hash is not its stored source id"
    );
    let parsed_registry = ManagedOntologyGraphId::registry(namespace)
        .expect("registry graph")
        .source_id()
        .to_string();
    assert!(
        drift_findings(&verify(&parsed_registry).await).is_empty(),
        "the registry graph's namespace formula is not its stored source id"
    );
}

/// Inactive ontology rows are not authoritative sources: verify reports no
/// drift after startup drops their graphs, and `project --mode reconcile`
/// must not restore their assertions.
#[tokio::test]
async fn catalog_inactive_ontology_rows_are_not_authoritative_sources() {
    let (_dir, store) = test_store().await;
    let namespace = "probe";
    let mut inactive_graphs = Vec::new();
    for (id, label, kind) in [
        ("probe::onto-archived", "archived", 0u8),
        ("probe::onto-expired", "expired", 1),
        ("probe::onto-conflicting", "conflicting", 2),
    ] {
        let iri = format!("http://example.org/onto/{label}");
        let ttl = format!("@prefix owl: <{OWL}> .\n<{iri}> a owl:Ontology .\n");
        let metadata = ontology_metadata(&iri, &[]);
        store
            .upsert(
                namespace,
                id,
                vec![],
                ontology_payload(&ttl, metadata.clone()),
            )
            .await
            .expect("upsert the active ontology row");
        let graph = ManagedOntologyGraphId::memory(namespace, id).expect("memory graph");
        assert!(
            graph_state(&store, namespace, graph.graph_iri()).await.0,
            "the active ontology row projects before it becomes inactive"
        );
        let mut inactive = metadata;
        match kind {
            0 => inactive["archived"] = json!(true),
            1 => inactive["valid_to"] = json!(1),
            _ => inactive["mesh"] = json!({"conflict": true}),
        }
        set_row_metadata(&store, namespace, id, &inactive).await;
        inactive_graphs.push((id, graph));
    }

    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("startup reconcile");
    for (id, graph) in &inactive_graphs {
        assert_eq!(
            graph_state(&store, namespace, graph.graph_iri()).await,
            (false, 0),
            "inactive ontology row '{id}' owns no projection"
        );
    }
    let verify = store
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::verify(None, None),
            "admin",
        )
        .await
        .expect("verify after dropping inactive graphs");
    assert!(
        drift_findings(&verify).is_empty(),
        "inactive ontology rows are not authoritative sources: {verify}"
    );

    let projected = store
        .ontology_catalog_project(
            namespace,
            crate::store::ontology_catalog::CatalogProjectMode::Reconcile,
            crate::store::ontology_catalog::CatalogProjectSource::All,
            "admin",
        )
        .await
        .expect("reconcile project");
    assert_eq!(projected["ok"], json!(true), "{projected}");
    for (id, graph) in &inactive_graphs {
        assert_eq!(
            graph_state(&store, namespace, graph.graph_iri()).await,
            (false, 0),
            "reconcile project must not restore inactive ontology row '{id}'"
        );
    }
}

/// A relocated registry row keeps its original id in a namespace whose
/// derived id is different. Catalog reconcile, verify, project auth,
/// concept_iri stamping and single/batch ontology refresh must all locate
/// the row by its metadata mark.
#[tokio::test]
async fn catalog_locates_relocated_registry_row_by_metadata() {
    let (_dir, store) = test_store().await;
    let source = "probe";
    let destination = "other";
    let original_id = crate::registry::registry_row_id(source);
    assert_ne!(original_id, crate::registry::registry_row_id(destination));
    let thing = "https://example.org/Thing";
    let target = "https://example.org/Target";
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    metadata["domain_registry"] = json!({
        "version": 2,
        "domains": [{
            "slug": "auth",
            "parent": null,
            "aliases": [],
            "concept_iri": "https://example.org/auth"
        }]
    });
    metadata["shacl_shapes"] = json!(shape);
    metadata["vocabulary"] = json!({"equivalents": [[thing, target]]});
    let payload = MemoryPayload {
        content: crate::registry::registry_content(source),
        user_id: "registry-owner".to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    store
        .upsert(source, &original_id, vec![], payload.clone())
        .await
        .expect("upsert the source registry row");
    assert_eq!(
        store
            .relocate(&original_id, source, destination)
            .await
            .expect("relocate the registry row"),
        RelocateOutcome::Moved
    );
    let graph = ManagedOntologyGraphId::registry(destination).expect("destination graph");
    let (registered, triples) = graph_state(&store, destination, graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "relocation projects the destination registry graph"
    );

    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("startup reconcile");
    let (registered, triples) = graph_state(&store, destination, graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "startup reconcile keeps the relocated row's destination graph"
    );

    store
        .upsert(
            destination,
            "domain-row",
            vec![],
            MemoryPayload {
                content: "domain-typed row".to_string(),
                user_id: "owner".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: "src/domain.rs".to_string(),
                location_lines: "1".to_string(),
                metadata: json!({"domain": "auth"}),
            },
        )
        .await
        .expect("upsert a domain-typed row");
    let (_, stamped) = store
        .get(destination, "domain-row")
        .await
        .expect("read the domain-typed row")
        .expect("domain row present");
    assert_eq!(
        stamped.metadata.get("concept_iri"),
        Some(&json!("https://example.org/auth")),
        "concept_iri stamping finds the relocated registry row"
    );
    let mut batch_enriched = MemoryPayload {
        content: "batch domain-typed row".to_string(),
        user_id: "owner".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: "src/domain.rs".to_string(),
        location_lines: "1".to_string(),
        metadata: json!({"domain": "auth"}),
    };
    store
        .enrich_payload_for_batch(destination, "batch-domain-row", &mut batch_enriched)
        .await;
    assert_eq!(
        batch_enriched.metadata.get("concept_iri"),
        Some(&json!("https://example.org/auth")),
        "batch enrichment finds the relocated registry row"
    );

    let verify = store
        .ontology_catalog_read(
            destination,
            crate::store::ontology_catalog::CatalogReadRequest::verify(
                Some(graph.graph_iri().to_string()),
                None,
            ),
            "admin",
        )
        .await
        .expect("verify the destination registry graph");
    assert!(
        drift_findings(&verify).is_empty(),
        "the relocated registry row is still the graph's source: {verify}"
    );

    let status = store
        .ontology_catalog_read(
            destination,
            crate::store::ontology_catalog::CatalogReadRequest::status(true, None),
            "registry-owner",
        )
        .await
        .expect("status in the destination namespace");
    assert!(
        graph_entries(&status)
            .iter()
            .any(|(iri, kind, source)| iri == graph.graph_iri()
                && kind == "registry_shacl"
                && source == &original_id),
        "status keeps the relocated row's stored source id: {status}"
    );

    let projected = store
        .ontology_catalog_project(
            destination,
            crate::store::ontology_catalog::CatalogProjectMode::Reconcile,
            crate::store::ontology_catalog::CatalogProjectSource::All,
            "registry-owner",
        )
        .await
        .expect("the relocated row's owner may reconcile its namespace");
    assert_eq!(projected["ok"], json!(true), "{projected}");
    assert_eq!(
        graph_state(&store, destination, graph.graph_iri()).await,
        (registered, triples),
        "reconcile keeps the destination registry projection intact"
    );

    store.refresh_ontology(destination).await;
    let idx = store.get_ontology(destination);
    assert_eq!(
        idx.equivalent_of(thing),
        Some(target.to_string()),
        "ontology refresh loads the relocated registry metadata, not the derived id"
    );

    let updated_thing = "https://example.org/UpdatedThing";
    let updated_target = "https://example.org/UpdatedTarget";
    let mut updated = payload.clone();
    updated.metadata["vocabulary"] = json!({
        "equivalents": [[thing, target], [updated_thing, updated_target]]
    });
    store
        .upsert(destination, &original_id, vec![], updated.clone())
        .await
        .expect("upsert the relocated registry row");
    assert_eq!(
        store.get_ontology(destination).equivalent_of(updated_thing),
        Some(updated_target.to_string()),
        "upserting a relocated registry row refreshes the ontology without the derived id"
    );

    let batch_thing = "https://example.org/BatchThing";
    let batch_target = "https://example.org/BatchTarget";
    let mut batch_payload = updated;
    batch_payload.metadata["vocabulary"] = json!({
        "equivalents": [
            [thing, target],
            [updated_thing, updated_target],
            [batch_thing, batch_target]
        ]
    });
    let batch = crate::rdf::action::ActionWriteSet {
        expected_heads: Vec::new(),
        writes: vec![crate::rdf::action::StagedMemoryWrite {
            id: original_id.clone(),
            vector: vec![0.0; 4],
            payload: batch_payload,
        }],
        edge_deltas: Vec::new(),
    };
    store
        .commit_action_batch(destination, batch)
        .await
        .expect("commit the relocated registry row in a batch");
    assert_eq!(
        store.get_ontology(destination).equivalent_of(batch_thing),
        Some(batch_target.to_string()),
        "a batched relocated registry write refreshes the ontology without the derived id"
    );
}

/// `status` carries `graphs` exactly when `include_graphs` asks for it,
/// including the empty page an unreadable namespace produces.
#[tokio::test]
async fn catalog_status_reports_graphs_exactly_when_requested() {
    let (_dir, store) = test_store().await;
    let namespace = "probe";
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    store
        .upsert(
            namespace,
            &crate::registry::registry_row_id(namespace),
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", Some(shape), Some("registry-owner")),
        )
        .await
        .expect("seed a private registry row");

    let requested = store
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::status(true, None),
            "outsider",
        )
        .await
        .expect("status with graphs");
    assert_eq!(requested["initialized"], json!(true));
    assert_eq!(
        requested["graphs"],
        json!([]),
        "include_graphs=true always carries the field: {requested}"
    );

    let omitted = store
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::status(false, None),
            "outsider",
        )
        .await
        .expect("status without graphs");
    assert!(
        omitted.get("graphs").is_none(),
        "graphs is omitted unless requested: {omitted}"
    );

    // The uninitialized shape keeps its spec-mandated graphs: [].
    let fresh_dir = tempfile::tempdir().expect("temp dir");
    let fresh =
        LadybugStore::for_testing(fresh_dir.path().join("db"), 4).expect("open fresh database");
    let absent = fresh
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::status(true, None),
            "admin",
        )
        .await
        .expect("fresh status");
    assert_eq!(absent["initialized"], json!(false));
    assert_eq!(absent["graphs"], json!([]));
}

/// Every authoritative row's stored fields, ordered by id: reconcile may
/// rewrite derived catalog state, never a source row.
///
/// The column list comes from `table_info('Memory')` rather than a fixed
/// list: every column is part of the row's bytes/state (embedding, and any
/// timestamp, revision or migration column added later), so a snapshot
/// that named only some of them could not see a mutation of the rest.
async fn authoritative_rows(store: &LadybugStore, namespace: &str) -> Vec<String> {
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
async fn drop_projection(store: &LadybugStore, namespace: &str, graph: &ManagedOntologyGraphId) {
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
async fn schema_entry_fields(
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
async fn registered_graphs_with_prefix(store: &LadybugStore, prefix: &str) -> Vec<String> {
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
fn store_state_fingerprint(store: &LadybugStore) -> String {
    match store.cached_store_state() {
        CachedStoreState::Recorded(recorded) => format!("recorded:{}", recorded.has_data),
        CachedStoreState::LockedUnknown => "locked-unknown".to_string(),
        CachedStoreState::FreshUnrecorded => "fresh-unrecorded".to_string(),
        CachedStoreState::Unparseable(reason) => format!("unparseable:{reason}"),
    }
}

#[tokio::test]
async fn reopen_reconcile_repairs_missing_or_stale_projection_without_mutating_authoritative_rows()
{
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("db");
    let namespace = "probe";
    let store = LadybugStore::for_testing(path.clone(), 4).expect("open database");
    store.init(namespace).await.expect("create schema");
    let memory_id = "probe::onto-repair";
    let ontology = format!(
            "@prefix owl: <{OWL}> .\n<http://example.org/onto/repair> a owl:Ontology .\n<http://example.org/onto/repair#Class> a owl:Class .\n"
        );
    store
        .upsert(
            namespace,
            memory_id,
            vec![],
            ontology_payload(
                &ontology,
                ontology_metadata("http://example.org/onto/repair", &[]),
            ),
        )
        .await
        .expect("seed the ontology row");
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    store
        .upsert(
            namespace,
            &crate::registry::registry_row_id(namespace),
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", Some(shape), None),
        )
        .await
        .expect("seed the registry row");
    let memory_graph = ManagedOntologyGraphId::memory(namespace, memory_id).expect("graph");
    let registry_graph = ManagedOntologyGraphId::registry(namespace).expect("graph");

    // Missing: the derived projection vanished under a live source.
    drop_projection(&store, namespace, &memory_graph).await;
    assert_eq!(
        graph_state(&store, namespace, memory_graph.graph_iri()).await,
        (false, 0),
        "the projection was really deleted"
    );

    // Stale: the authoritative source changed without its projection.
    let changed = format!(
            "@prefix owl: <{OWL}> .\n<http://example.org/onto/repair> a owl:Ontology .\n<http://example.org/onto/repair#Class> a owl:Class .\n<http://example.org/onto/repair#Other> a owl:Class .\n"
        );
    let content = changed.clone();
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MATCH (m:Memory) WHERE m.id = '{}' SET m.content = '{}'",
                escape_ladybug_string(memory_id),
                escape_ladybug_string(&content)
            ))?;
            Ok(())
        })
        .await
        .expect("change the source behind the projection's back");
    let before = authoritative_rows(&store, namespace).await;

    // Reopen: a new process over the same database.
    drop(store);
    let store = LadybugStore::for_testing(path, 4).expect("reopen database");
    store.init(namespace).await.expect("re-init");
    assert_eq!(
        graph_state(&store, namespace, memory_graph.graph_iri()).await,
        (false, 0),
        "the reopen starts with the missing projection"
    );

    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("startup reconcile");

    let (registered, triples) = graph_state(&store, namespace, memory_graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "the missing projection is rebuilt from its source"
    );
    let entry = schema_entry_fields(&store, memory_graph.graph_iri())
        .await
        .expect("memory entry");
    assert_eq!(
        entry.0,
        crate::store::ontology_catalog::sha256_hex(changed.as_bytes()),
        "the stale hash is replaced by the source's"
    );
    let (registered, triples) = graph_state(&store, namespace, registry_graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "the matching registry projection stays healthy"
    );
    assert_eq!(
        authoritative_rows(&store, namespace).await,
        before,
        "reconcile never mutates authoritative rows"
    );
}

#[tokio::test]
async fn startup_reconcile_is_eager_for_existing_registry_and_ontology_namespaces() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("db");
    let store = LadybugStore::for_testing(path.clone(), 4).expect("open database");
    store.init("alpha").await.expect("create schema");
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    let ontology =
        format!("@prefix owl: <{OWL}> .\n<http://example.org/onto/eager> a owl:Ontology .\n");
    store
        .upsert(
            "alpha",
            &crate::registry::registry_row_id("alpha"),
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", Some(shape), None),
        )
        .await
        .expect("seed alpha's registry row");
    store
        .upsert(
            "beta",
            "beta::onto",
            vec![],
            ontology_payload(
                &ontology,
                ontology_metadata("http://example.org/onto/eager", &[]),
            ),
        )
        .await
        .expect("seed beta's ontology row");
    store
        .upsert(
            "gamma",
            "gamma::onto",
            vec![],
            ontology_payload(
                &ontology,
                ontology_metadata("http://example.org/onto/eager", &[]),
            ),
        )
        .await
        .expect("seed gamma's ontology row");
    let alpha_graph = ManagedOntologyGraphId::registry("alpha").expect("graph");
    let beta_graph = ManagedOntologyGraphId::memory("beta", "beta::onto").expect("graph");
    let gamma_graph = ManagedOntologyGraphId::memory("gamma", "gamma::onto").expect("graph");
    // An unmanaged registration in the store: reconcile must never drop it.
    store
            .with_conn(|conn| {
                conn.query(
                    "CREATE (:SchemaEntry {id: 'https://example.org/unmanaged|shacl', graph: 'https://example.org/unmanaged', role: 'shacl', ontologyIri: '', version: '', sha256: 'unmanaged-sha', active: true, loadedAt: '', appliesTo: '[]', imports: '[]', sourceKind: 'unmanaged', sourceId: 'unmanaged', projectorVersion: 'v0'})",
                )?;
                Ok(())
            })
            .await
            .expect("seed an unmanaged graph");

    // Remove gamma's source row: only its SchemaEntry can still name it.
    store
        .with_conn(|conn| {
            conn.query("MATCH (m:Memory) WHERE m.namespace = 'gamma' DETACH DELETE m")?;
            Ok(())
        })
        .await
        .expect("remove gamma's source");
    drop_projection(&store, "alpha", &alpha_graph).await;
    drop_projection(&store, "beta", &beta_graph).await;

    drop(store);
    let store = LadybugStore::for_testing(path, 4).expect("reopen database");
    store.init("alpha").await.expect("re-init");
    // One eager pass repairs every discovered namespace before serving.
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("startup reconcile");

    let (registered, triples) = graph_state(&store, "alpha", alpha_graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "alpha is discovered from its registry row and repaired"
    );
    let (registered, triples) = graph_state(&store, "beta", beta_graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "beta is discovered from its ontology row and repaired"
    );
    let (registered, _) = graph_state(&store, "gamma", gamma_graph.graph_iri()).await;
    assert!(
        !registered,
        "gamma is discovered from its SchemaEntry alone, and its removed source's graph is dropped"
    );
    assert!(
        schema_entry_fields(&store, "https://example.org/unmanaged")
            .await
            .is_some(),
        "an unmanaged graph IRI is never dropped"
    );
}

#[tokio::test]
async fn reconcile_never_projects_quarantine_rows_and_respects_attestation_order() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open database");

    // Attestation order: before init the reconcile refuses and performs no
    // DDL and no identity change.
    let before_state = store_state_fingerprint(&store);
    let before_marker = store
        .read_store_identity_marker()
        .await
        .expect("read the marker before init");
    let error = store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect_err("reconcile before init is refused");
    assert!(
        format!("{error}").contains("init"),
        "the refusal names the missing attestation: {error}"
    );
    let catalog_table_created = store
        .with_conn(|conn| table_exists_checked(conn, "SchemaEntry"))
        .await
        .expect("probe tables");
    assert!(
        !catalog_table_created,
        "a refused reconcile must not run catalog DDL"
    );
    assert_eq!(store_state_fingerprint(&store), before_state);
    assert_eq!(
        store
            .read_store_identity_marker()
            .await
            .expect("read the marker after the refusal"),
        before_marker
    );

    store.init("probe").await.expect("create schema");
    let after_init_state = store_state_fingerprint(&store);
    let after_init_marker = store
        .read_store_identity_marker()
        .await
        .expect("read the marker after init");

    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    let ontology =
        format!("@prefix owl: <{OWL}> .\n<http://example.org/onto/tenant> a owl:Ontology .\n");
    seed_row(
        &store,
        QUARANTINE_NAMESPACE,
        "quarantine-registry",
        &registry_payload("owner", Some(shape), None),
    )
    .await;
    seed_row(
        &store,
        QUARANTINE_NAMESPACE,
        "quarantine-onto",
        &ontology_payload(
            &ontology,
            ontology_metadata("http://example.org/onto/tenant", &[]),
        ),
    )
    .await;
    // A real tenant row proves the same pass did run.
    seed_row(
        &store,
        "tenant",
        "tenant::onto",
        &ontology_payload(
            &ontology,
            ontology_metadata("http://example.org/onto/tenant", &[]),
        ),
    )
    .await;

    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("startup reconcile skips reserved namespaces");

    let tenant_graph = ManagedOntologyGraphId::memory("tenant", "tenant::onto").expect("graph");
    assert!(
        graph_state(&store, "tenant", tenant_graph.graph_iri())
            .await
            .0,
        "the tenant's managed graph is projected"
    );
    let graphs = registered_graphs_with_prefix(&store, "urn:neurostrata:ontology:").await;
    assert!(
        !graphs.iter().any(|graph| graph.contains("quarantine")),
        "quarantine rows are never projected: {graphs:?}"
    );
    assert!(
        graphs.iter().any(|graph| graph == tenant_graph.graph_iri()),
        "the tenant graph is part of the same reconcile: {graphs:?}"
    );
    assert_eq!(
        store_state_fingerprint(&store),
        after_init_state,
        "reconcile must not flip the first-write store state"
    );
    assert_eq!(
        store
            .read_store_identity_marker()
            .await
            .expect("read the marker after reconcile"),
        after_init_marker,
        "reconcile must not flip the store identity"
    );
}

#[tokio::test]
async fn embedded_shacl_graphs_are_projected_once_and_shared_across_namespaces() {
    let (_dir, store) = test_store().await;
    let ontology =
        format!("@prefix owl: <{OWL}> .\n<http://example.org/onto/shared> a owl:Ontology .\n");
    seed_row(
        &store,
        "alpha",
        "alpha::onto",
        &ontology_payload(
            &ontology,
            ontology_metadata("http://example.org/onto/shared", &[]),
        ),
    )
    .await;
    seed_row(
        &store,
        "beta",
        "beta::onto",
        &ontology_payload(
            &ontology,
            ontology_metadata("http://example.org/onto/shared", &[]),
        ),
    )
    .await;

    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("startup reconcile");
    let manifest = crate::store::ontology_catalog::embedded_manifest();
    assert_eq!(
        manifest.len(),
        8,
        "the shipped embedded manifest holds eight documents"
    );
    let registered = registered_graphs_with_prefix(
        &store,
        crate::store::ontology_catalog::EMBEDDED_GRAPH_PREFIX,
    )
    .await;
    assert_eq!(
        registered.len(),
        manifest.len(),
        "each embedded graph is registered exactly once: {registered:?}"
    );
    for (graph, _) in &manifest {
        assert_eq!(
            registered
                .iter()
                .filter(|iri| *iri == graph.graph_iri())
                .count(),
            1,
            "{} is stored once",
            graph.graph_iri()
        );
        for namespace in ["alpha", "beta", "gamma"] {
            let (visible, triples) = graph_state(&store, namespace, graph.graph_iri()).await;
            assert!(
                visible && triples > 0,
                "{} must be visible from namespace scope {namespace}",
                graph.graph_iri()
            );
        }
    }

    // A second reconcile skips matching graphs instead of re-projecting:
    // a sentinel loadedAt survives only if `add_on` never runs again, in
    // the embedded pass or any namespace pass.
    store
            .with_conn(|conn| {
                conn.query(
                    "MATCH (e:SchemaEntry) WHERE e.graph STARTS WITH 'urn:neurostrata:ontology:_embedded:' SET e.loadedAt = 'sentinel'",
                )?;
                Ok(())
            })
            .await
            .expect("stamp the sentinel");
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("second reconcile");
    let sentinels = store
            .with_conn(|conn| {
                let mut kept = 0i64;
                for row in conn.query(
                    "MATCH (e:SchemaEntry) WHERE e.graph STARTS WITH 'urn:neurostrata:ontology:_embedded:' AND e.loadedAt = 'sentinel' RETURN count(e)",
                )? {
                    let row = row.row_result()?;
                    kept = catalog_column_value(&row, 0).parse().unwrap_or(0);
                }
                Ok(kept)
            })
            .await
            .expect("count the sentinels");
    assert_eq!(
        sentinels,
        manifest.len() as i64,
        "matching embedded graphs are skipped on reopen"
    );
}

#[tokio::test]
async fn catalog_reconcile_restamps_mismatched_source_identity() {
    let (_dir, store) = test_store().await;
    let namespace = "probe";
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    store
        .upsert(
            namespace,
            &crate::registry::registry_row_id(namespace),
            vec![0.1, 0.2, 0.3, 0.4],
            registry_payload("registry-owner", Some(shape), None),
        )
        .await
        .expect("seed the registry row");
    let registry_graph = ManagedOntologyGraphId::registry(namespace).expect("graph");
    // The helper registers without the store-owned provenance: same
    // document, but no source identity and no projector version.
    project_registry(&store, namespace, shape.as_bytes()).await;
    let entry = schema_entry_fields(&store, registry_graph.graph_iri())
        .await
        .expect("registry entry");
    assert_eq!((entry.1.as_str(), entry.3.as_str()), ("", ""));

    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("startup reconcile");

    let entry = schema_entry_fields(&store, registry_graph.graph_iri())
        .await
        .expect("registry entry");
    assert_eq!(entry.1, "registry_shacl");
    assert_eq!(entry.2, crate::registry::registry_row_id(namespace));
    assert_eq!(entry.3, ontobug::ladybug::PROJECTOR_VERSION);
}

/// An invalid authoritative source fails the reconcile before any
/// mutation: no partial managed set survives in that namespace.
#[tokio::test]
async fn catalog_reconcile_fails_closed_on_invalid_source_without_partial_projection() {
    let (_dir, store) = test_store().await;
    let namespace = "probe";
    let valid =
        format!("@prefix owl: <{OWL}> .\n<http://example.org/onto/valid> a owl:Ontology .\n");
    seed_row(
        &store,
        namespace,
        "probe::valid",
        &ontology_payload(
            &valid,
            ontology_metadata("http://example.org/onto/valid", &[]),
        ),
    )
    .await;
    seed_row(
        &store,
        namespace,
        "probe::broken",
        &ontology_payload(
            "this is not turtle",
            ontology_metadata("http://example.org/onto/broken", &[]),
        ),
    )
    .await;

    let error = store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect_err("an invalid source fails the reconcile");
    assert!(
        format!("{error}").contains("probe::broken"),
        "the error names the invalid source: {error}"
    );
    let valid_graph = ManagedOntologyGraphId::memory(namespace, "probe::valid").expect("graph");
    assert_eq!(
        graph_state(&store, namespace, valid_graph.graph_iri()).await,
        (false, 0),
        "the namespace transaction rolled back instead of leaving a partial managed set"
    );
    let embedded = registered_graphs_with_prefix(
        &store,
        crate::store::ontology_catalog::EMBEDDED_GRAPH_PREFIX,
    )
    .await;
    assert_eq!(
        embedded.len(),
        crate::store::ontology_catalog::embedded_manifest().len(),
        "the committed shared embedded pass survives a later namespace failure"
    );
}

/// Overwrite one stored row's metadata directly: the reconcile loader must
/// decide from the stored row, not from what a write path once accepted.
async fn set_row_metadata(store: &LadybugStore, namespace: &str, id: &str, metadata: &Value) {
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

/// F1: the reconcile loader applies the same archived/retired/mesh-conflict
/// filter as the ontology index to the registry row. An inactive registry
/// row is not authoritative, so its managed graph is a drop target; making
/// it active again must project it, or the test would pass on a loader that
/// simply never projects the registry.
#[tokio::test]
async fn task11_review_registry_inactive_row_is_not_authoritative() {
    let (_dir, store) = test_store().await;
    let namespace = "probe";
    let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
    let registry_id = crate::registry::registry_row_id(namespace);
    let active = registry_payload("registry-owner", Some(shape), None);
    seed_row(&store, namespace, &registry_id, &active).await;
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("first reconcile");
    let registry_graph = ManagedOntologyGraphId::registry(namespace).expect("graph");
    let (registered, triples) = graph_state(&store, namespace, registry_graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "the active registry row projects"
    );

    let mut archived = active.clone();
    archived.metadata["archived"] = json!(true);
    set_row_metadata(&store, namespace, &registry_id, &archived.metadata).await;
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("reconcile with an archived registry row");
    assert_eq!(
        graph_state(&store, namespace, registry_graph.graph_iri()).await,
        (false, 0),
        "an archived registry row owns no projection"
    );

    set_row_metadata(&store, namespace, &registry_id, &active.metadata).await;
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("reconcile with an active registry row");
    let (registered, triples) = graph_state(&store, namespace, registry_graph.graph_iri()).await;
    assert!(
        registered && triples > 0,
        "reactivating the registry row projects it again"
    );
}

/// F2: a registered graph with fewer Statement rows than its source
/// projects is drift and is repaired; a complete graph is left alone.
#[tokio::test]
async fn task11_review_partial_projection_is_repaired() {
    let (_dir, store) = test_store().await;
    let namespace = "probe-partial";
    let id = "probe-partial::onto";
    let ontology = format!(
        "@prefix owl: <{OWL}> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             <http://example.org/onto/partial> a owl:Ontology .\n\
             <http://example.org/onto/partial#Class> a owl:Class .\n\
             <http://example.org/onto/partial#label> rdfs:label \"partial\" .\n"
    );
    seed_row(
        &store,
        namespace,
        id,
        &ontology_payload(
            &ontology,
            ontology_metadata("http://example.org/onto/partial", &[]),
        ),
    )
    .await;
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("first reconcile");
    let graph = ManagedOntologyGraphId::memory(namespace, id).expect("graph");
    let (registered, triples) = graph_state(&store, namespace, graph.graph_iri()).await;
    assert!(registered, "the graph is registered");
    assert_eq!(triples, 3, "all three statements are projected");

    // Corrupt it: one statement row disappears under a live registration.
    let graph_iri = graph.graph_iri().to_string();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (a:RdfNode)-[s:Statement]->(b:RdfNode) WHERE s.graph = '<{}>' AND s.predicate = 'http://www.w3.org/2000/01/rdf-schema#label' DELETE s",
                    escape_ladybug_string(&graph_iri)
                ))?;
                Ok(())
            })
            .await
            .expect("remove one statement");
    assert_eq!(
        graph_state(&store, namespace, graph.graph_iri()).await.1,
        2,
        "the stored projection is really partial"
    );

    let verify = store
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::verify(
                Some(graph.graph_iri().to_string()),
                None,
            ),
            "owner",
        )
        .await
        .expect("verify");
    let drift = verify["drift"].as_array().expect("drift findings");
    assert!(
        drift
            .iter()
            .any(|finding| finding["graph_iri"] == json!(graph.graph_iri())
                && finding["drift"] == json!("missing_projection")),
        "a partial projection is reported as drift: {verify}"
    );

    managed_projection_probe::reset(namespace);
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("repair reconcile");
    assert_eq!(
        managed_projection_probe::count_for_namespace(namespace),
        1,
        "the partial graph is re-projected once"
    );
    assert_eq!(
        graph_state(&store, namespace, graph.graph_iri()).await.1,
        3,
        "the statement count is repaired"
    );

    // Healthy control: a second pass must skip the now-complete graph.
    managed_projection_probe::reset(namespace);
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("healthy reconcile");
    assert_eq!(
        managed_projection_probe::count_for_namespace(namespace),
        0,
        "a complete projection is not re-projected"
    );
}

/// F2: a legitimate zero-triple document stays registered and healthy; the
/// count comparison must not mistake "expected zero" for "missing".
#[tokio::test]
async fn task11_review_zero_triple_projection_stays_healthy() {
    let (_dir, store) = test_store().await;
    let namespace = "probe-empty";
    let id = "probe-empty::onto";
    let empty = format!("@prefix owl: <{OWL}> .\n# a valid document with no triples\n");
    seed_row(
        &store,
        namespace,
        id,
        &ontology_payload(
            &empty,
            ontology_metadata("http://example.org/onto/empty", &[]),
        ),
    )
    .await;
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("first reconcile");
    let graph = ManagedOntologyGraphId::memory(namespace, id).expect("graph");
    assert_eq!(
        graph_state(&store, namespace, graph.graph_iri()).await,
        (true, 0),
        "the empty graph is registered with no statements"
    );
    managed_projection_probe::reset(namespace);
    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("second reconcile");
    assert_eq!(
        managed_projection_probe::count_for_namespace(namespace),
        0,
        "a registered zero-triple projection is healthy"
    );
}

/// F3: `_embedded` is the internal storage scope of the shared embedded
/// graphs, never a tenant. Projection identities refuse it, Memory writes
/// refuse it, and the shared graphs keep working from a real tenant.
#[tokio::test]
async fn task11_review_embedded_scope_is_not_a_tenant() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;
    let error = namespace_projection_scope(embedded).expect_err("the embedded scope is reserved");
    assert_eq!(error.code, "QUARANTINE_NAMESPACE_REFUSED");
    assert!(
        ManagedOntologyGraphId::registry(embedded).is_err(),
        "the shared scope has no registry graph"
    );
    assert!(
        ManagedOntologyGraphId::memory(embedded, "row").is_err(),
        "the shared scope has no memory graph"
    );

    let ontology =
        format!("@prefix owl: <{OWL}> .\n<http://example.org/onto/t> a owl:Ontology .\n");
    let error = store
        .upsert(
            embedded,
            "row",
            vec![],
            ontology_payload(
                &ontology,
                ontology_metadata("http://example.org/onto/t", &[]),
            ),
        )
        .await
        .expect_err("a tenant upsert never lands in the shared embedded scope");
    assert!(format!("{error}").contains("_embedded"), "{error}");
    let error = store
        .append_record(embedded, "row", vec![], ordinary_payload("fact"))
        .await
        .expect_err("ingest never lands in the shared embedded scope");
    assert!(format!("{error}").contains("_embedded"), "{error}");

    store
        .reconcile_ontology_catalog_on_startup()
        .await
        .expect("embedded reconcile still runs");
    let (graph, _) = crate::store::ontology_catalog::embedded_manifest()
        .into_iter()
        .next()
        .expect("embedded manifest");
    assert!(
        graph_state(&store, "probe", graph.graph_iri()).await.0,
        "shared embedded graphs stay projected and visible"
    );
}

/// F5: the authoritative snapshot covers every Memory column, including
/// the embedding the old fixed list omitted, so a mutation of any stored
/// field is visible to the "reconcile never mutates sources" assertions.
#[tokio::test]
async fn task11_review_authoritative_snapshot_covers_all_columns() {
    let (_dir, store) = test_store().await;
    let namespace = "probe-columns";
    store
        .upsert(
            namespace,
            "probe-columns::row",
            vec![0.1, 0.2, 0.3, 0.4],
            ordinary_payload("fact"),
        )
        .await
        .expect("seed an ordinary row");
    let before = authoritative_rows(&store, namespace).await;
    store
            .with_conn(|conn| {
                conn.query(
                    "MATCH (m:Memory) WHERE m.namespace = 'probe-columns' SET m.embedding = [0.5, 0.5, 0.5, 0.5]",
                )?;
                Ok(())
            })
            .await
            .expect("mutate the embedding");
    let after = authoritative_rows(&store, namespace).await;
    assert_ne!(
        before, after,
        "the snapshot must cover the embedding column"
    );
}

/// Discovery pages by namespace key in batches of 256 and has no total-row
/// cap: every namespace past the first page is still found.
#[tokio::test]
async fn catalog_discovery_pages_past_the_batch_size_without_a_total_cap() {
    let (_dir, store) = test_store().await;
    let total = 300;
    let metadata = crate::registry::registry_metadata(&[]).to_string();
    store
            .with_conn(move |conn| {
                for index in 0..total {
                    conn.query(&format!(
                        "CREATE (:Memory {{id: 'ns-{index:03}::registry', namespace: 'ns-{index:03}', content: '', user_id: 'owner', memory_type: 'context', agent_name: '', location: '', location_lines: '', metadata: '{}'}})",
                        escape_ladybug_string(&metadata)
                    ))?;
                }
                Ok(())
            })
            .await
            .expect("seed many registry namespaces");

    let discovered = store
        .discover_ontology_catalog_namespaces()
        .await
        .expect("discover namespaces");
    let expected: Vec<String> = (0..total).map(|index| format!("ns-{index:03}")).collect();
    for namespace in &expected {
        assert!(
            discovered.contains(namespace),
            "{namespace} is discovered past the first page"
        );
    }
}

/// The daemon's pre-serving order, exercised through the real production
/// seam: init attests the store, the eager reconcile commits, and only
/// then does the serve callback run.
#[tokio::test]
async fn task11_review_startup_seam_reconciles_before_serving() {
    let (_dir, store) = test_store().await;
    let served = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&served);
    let store_ref = &store;
    crate::start_store_before_serving(&store, || async move {
        let manifest = crate::store::ontology_catalog::embedded_manifest();
        let registered = registered_graphs_with_prefix(
            store_ref,
            crate::store::ontology_catalog::EMBEDDED_GRAPH_PREFIX,
        )
        .await;
        assert_eq!(
            registered.len(),
            manifest.len(),
            "the embedded pass is committed before serve runs: {registered:?}"
        );
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    })
    .await
    .expect("the startup seam serves after reconcile");
    assert!(
        served.load(std::sync::atomic::Ordering::SeqCst),
        "the serve callback ran"
    );
}

/// A reconcile error is a startup error: the serve callback (the listener)
/// must never run on a half-reconciled store.
#[tokio::test]
async fn task11_review_startup_seam_never_serves_on_reconcile_error() {
    let (_dir, store) = test_store().await;
    let registry_id = crate::registry::registry_row_id("probe");
    seed_row(
        &store,
        "probe",
        &registry_id,
        &registry_payload("owner", Some("this is not turtle"), None),
    )
    .await;
    let served = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&served);
    let error = crate::start_store_before_serving(&store, || async move {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    })
    .await
    .expect_err("an invalid registry source fails startup");
    assert!(
        !served.load(std::sync::atomic::Ordering::SeqCst),
        "no serve callback runs after a reconcile error"
    );
    assert!(
        format!("{error}").contains("cannot reconcile"),
        "the reconcile error is returned: {error}"
    );
}

async fn stored_row_count(store: &LadybugStore, namespace: &str) -> i64 {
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

async fn stored_metadata(store: &LadybugStore, namespace: &str, id: &str) -> String {
    let namespace = namespace.to_string();
    let id = id.to_string();
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&format!(
                "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.metadata",
                escape_ladybug_string(&id),
                escape_ladybug_string(&namespace)
            ))?;
            let row = rows.next().expect("the seeded row exists").row_result()?;
            Ok(catalog_column_value(&row, 0))
        })
        .await
        .expect("read stored metadata")
}

async fn generation_row_count(store: &LadybugStore, namespace: &str) -> i64 {
    let namespace = namespace.to_string();
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&format!(
                "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' RETURN count(*)",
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
        .expect("count generation rows")
}

/// F1: a public batch write path must refuse the shared embedded scope
/// before it stages anything, while an ordinary namespace still commits.
#[tokio::test]
async fn task11_review2_commit_action_batch_refuses_embedded_namespace() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;
    let error = store
        .commit_action_batch(
            embedded,
            action_batch(vec![("batch-row", plain_payload("shared scope collision"))]),
        )
        .await
        .expect_err("a kinetic batch never stages Memory rows into the shared scope");
    assert!(
        matches!(
            error,
            crate::rdf::action::ActionError::Storage(ref message)
                if message.contains("_embedded")
        ),
        "{error}"
    );
    assert_eq!(
        stored_row_count(&store, embedded).await,
        0,
        "the refused batch lands no row in the shared scope"
    );

    store
        .commit_action_batch(
            "probe",
            action_batch(vec![("batch-row", plain_payload("ordinary row"))]),
        )
        .await
        .expect("an ordinary namespace batch still commits");
    assert_eq!(
        stored_row_count(&store, "probe").await,
        1,
        "the positive control row lands"
    );
}

#[tokio::test]
async fn task11_review2_delete_refuses_embedded_namespace() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;
    seed_row(
        &store,
        embedded,
        "embedded-row",
        &plain_payload("shared scope row"),
    )
    .await;

    let error = store
        .delete(embedded, "embedded-row")
        .await
        .expect_err("a delete never removes a row from the shared scope");
    assert!(format!("{error}").contains("_embedded"), "{error}");
    assert_eq!(
        stored_row_count(&store, embedded).await,
        1,
        "the refused delete changes nothing"
    );
}

#[tokio::test]
async fn task11_review2_counter_writes_refuse_embedded_namespace() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;
    let id = "embedded-row";
    seed_row(&store, embedded, id, &plain_payload("shared scope row")).await;
    let before = stored_metadata(&store, embedded, id).await;

    let access = store
        .increment_access_count(embedded, id)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let counter = store
        .increment_metadata_counter(embedded, id, "hits")
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    for (name, result) in [("access-count", access), ("metadata-counter", counter)] {
        let error = result.expect_err("a counter never rewrites a shared-scope row");
        assert!(error.contains("_embedded"), "{name}: {error}");
    }
    assert_eq!(
        stored_metadata(&store, embedded, id).await,
        before,
        "no counter changed the shared-scope row"
    );
}

#[tokio::test]
async fn task11_review2_relocate_refuses_embedded_namespace() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;
    seed_row(
        &store,
        embedded,
        "embedded-row",
        &plain_payload("shared scope row"),
    )
    .await;
    seed_row(&store, "probe", "probe-row", &plain_payload("tenant row")).await;

    let out = store
        .relocate("embedded-row", embedded, "probe")
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let into = store
        .relocate("probe-row", "probe", embedded)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    for (name, result) in [("out of", out), ("into", into)] {
        let error = result.expect_err("a relocate never crosses the shared scope");
        assert!(error.contains("_embedded"), "{name}: {error}");
    }
    assert_eq!(stored_row_count(&store, embedded).await, 1);
    assert_eq!(stored_row_count(&store, "probe").await, 1);
}

#[tokio::test]
async fn task11_review2_maintenance_refuses_embedded_namespace() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;
    let mut payload = plain_payload("ingested row");
    payload.user_id = "auto-ingestor".to_string();
    seed_row(&store, embedded, "ingested-row", &payload).await;

    let clear = store
        .clear_ingested(embedded)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let prune = store
        .prune_generations(embedded, 2)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let repair = store
        .repair_namespace_hygiene(embedded)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    for (name, result) in [("clear", clear), ("prune", prune), ("repair", repair)] {
        let error = result.expect_err("maintenance never rewrites the shared scope");
        assert!(error.contains("_embedded"), "{name}: {error}");
    }
    assert_eq!(stored_row_count(&store, embedded).await, 1);
}

#[tokio::test]
async fn task11_review2_generation_lifecycle_refuses_embedded_namespace() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;

    let begin = store
        .begin_generation(embedded, "src")
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let publish = store
        .publish_generation(embedded, "src", 1)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let abort = store
        .abort_generation(embedded, "src", 1)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let cas = store
        .publish_generation_cas(embedded, "src", 0, 1, false)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let recover = store
        .recover_pending_relink(embedded, "src")
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    for (name, result) in [
        ("begin", begin),
        ("publish", publish),
        ("abort", abort),
        ("cas", cas),
        ("recover", recover),
    ] {
        let error = result.expect_err("a generation write never targets the shared scope");
        assert!(error.contains("_embedded"), "{name}: {error}");
    }
    assert_eq!(generation_row_count(&store, embedded).await, 0);
}

#[tokio::test]
async fn task11_review2_declared_edge_paths_refuse_embedded_namespace() {
    let (_dir, store) = test_store().await;
    let embedded = crate::store::ontology_catalog::EMBEDDED_NAMESPACE;
    seed_row(
        &store,
        embedded,
        "edge-row",
        &plain_payload("shared scope edge row"),
    )
    .await;
    let before = stored_metadata(&store, embedded, "edge-row").await;

    let reconcile = store
        .reconcile_declared_edges(embedded, "edge-row", "GOVERNS", &[])
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let rebind = store
        .rebind_declared_edges(embedded, "edge-row", "GOVERNS", &[], &[])
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let relink = store
        .relink_edges(embedded, "src")
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    for (name, result) in [
        ("reconcile", reconcile),
        ("rebind", rebind),
        ("relink", relink),
    ] {
        let error = result.expect_err("an edge path never rewrites the shared scope");
        assert!(error.contains("_embedded"), "{name}: {error}");
    }
    assert_eq!(
        stored_metadata(&store, embedded, "edge-row").await,
        before,
        "no edge path changed the shared-scope row"
    );
}

/// F1: the pending-relink recovery reads generation state, so it must
/// refuse the recovery namespace before that read, like its siblings.
#[tokio::test]
async fn task11_review3_recover_pending_relink_refuses_quarantine() {
    let (_dir, store) = test_store().await;
    let error = store
        .recover_pending_relink(QUARANTINE_NAMESPACE, "src")
        .await
        .expect_err("recovery never reads the quarantine namespace as a tenant");
    assert!(
        format!("{error}").contains("reserved for store migration"),
        "{error}"
    );
    assert_eq!(
        generation_row_count(&store, QUARANTINE_NAMESPACE).await,
        0,
        "the refused recovery creates no generation row"
    );
}

/// F2: the CAS publish is a generation mutator like `publish_generation`,
/// so it refuses the recovery namespace before creating or flipping a
/// pointer there; a real namespace still publishes.
#[tokio::test]
async fn task11_review3_publish_generation_cas_refuses_quarantine() {
    let (_dir, store) = test_store().await;
    let error = store
        .publish_generation_cas(QUARANTINE_NAMESPACE, "src", 0, 1, false)
        .await
        .expect_err("CAS publish never writes a pointer in the quarantine namespace");
    assert!(
        format!("{error}").contains("reserved for store migration"),
        "{error}"
    );
    assert_eq!(
        generation_row_count(&store, QUARANTINE_NAMESPACE).await,
        0,
        "the refused publish creates no pointer row"
    );

    let generation = store
        .begin_generation("probe", "src")
        .await
        .expect("begin in a tenant namespace");
    store
        .publish_generation_cas("probe", "src", 0, generation, false)
        .await
        .expect("a tenant namespace still publishes");
    assert_eq!(
        store
            .active_generation("probe", "src")
            .await
            .expect("active generation"),
        generation
    );
}

/// F3: the quarantine refusal precedes id validation, vault-provenance
/// reads and every other pre-turn step, so a malformed staged row cannot
/// change the refusal a quarantine batch gets.
#[tokio::test]
async fn task11_review3_commit_action_batch_refuses_quarantine_before_validation() {
    let (_dir, store) = test_store().await;
    let error = store
        .commit_action_batch(
            QUARANTINE_NAMESPACE,
            action_batch(vec![("bad row id", plain_payload("never validated"))]),
        )
        .await
        .expect_err("a batch never addresses the quarantine namespace");
    assert!(
        matches!(
            error,
            crate::rdf::action::ActionError::Storage(ref message)
                if message.contains("reserved for store migration")
        ),
        "the quarantine refusal wins over id validation: {error}"
    );
    assert_eq!(
        stored_row_count(&store, QUARANTINE_NAMESPACE).await,
        0,
        "the refused batch lands no row"
    );

    store
        .commit_action_batch(
            "probe",
            action_batch(vec![("batch-row", plain_payload("ordinary row"))]),
        )
        .await
        .expect("a valid namespace batch still commits");
    assert_eq!(stored_row_count(&store, "probe").await, 1);
}
