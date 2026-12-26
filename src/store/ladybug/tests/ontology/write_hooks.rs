use super::*;
use crate::store::ladybug::tests::ontology::FaultGuard;
use crate::store::ladybug::tests::ontology::support::{
    OWL, graph_state, ontology_metadata, ontology_payload, ordinary_payload, project_ontology,
    project_registry, schema_entry, seed_row, test_store,
};
use crate::store::ontology_catalog::{managed_source_graphs, namespace_projection_scope};
use serde_json::json;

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
    assert!(
        store
            .get("other", &registry_id)
            .await
            .expect("read dest")
            .is_none()
    );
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
    assert!(
        managed_source_graphs("probe", "probe::fact", &ordinary)
            .expect("ordinary row")
            .is_empty()
    );
    let mut marked_relocated = ordinary.clone();
    marked_relocated.metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    assert_eq!(
        managed_source_graphs("probe", "probe::fact", &marked_relocated)
            .expect("registry metadata"),
        vec![ManagedOntologyGraphId::registry("probe").expect("registry graph")],
        "registry metadata names the registry graph even under another id"
    );
}
