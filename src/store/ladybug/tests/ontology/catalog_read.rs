use super::*;
use crate::store::ladybug::tests::common::registry_payload;
use crate::store::ladybug::tests::ontology::support::{
    OWL, drift_findings, graph_entries, graph_state, ontology_metadata, ontology_payload,
    set_row_metadata, test_store,
};
use serde_json::json;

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

#[tokio::test]
async fn ontobug_catalog_marks_dirty_only_after_the_turn_is_held() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
    let _ = store.dirty.take();

    // A caller that gave up while queued dispatched nothing, so it must
    // not mark the store dirty for a checkpoint to flush.
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let queued = store.with_ontobug_catalog(|_| Ok::<(), ontobug::Error>(()));
    let timed_out = tokio::time::timeout(std::time::Duration::from_millis(20), queued).await;
    assert!(timed_out.is_err(), "a held turn must not be acquired");
    assert!(
        !store.dirty.is_set(),
        "a queued cancellation must not mark the store dirty"
    );
    drop(held);

    // The turn is held now: a catalog operation that ends in an error has
    // still had its chance to mutate the database, so it must mark dirty.
    let err = store
        .with_ontobug_catalog(|_| -> std::result::Result<(), ontobug::Error> {
            Err(ontobug::Error::Other("boom".to_string()))
        })
        .await;
    assert!(err.is_err(), "the catalog error must reach the caller");
    assert!(
        store.dirty.is_set(),
        "a catalog mutation that ends in an error must leave the store dirty"
    );
}

#[tokio::test]
async fn ontobug_catalog_read_does_not_acquire_write_turn_or_run_ddl() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
    let _ = store.dirty.take();
    let namespace = "probe";

    let status = store
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::status(false, None),
            "admin",
        )
        .await
        .expect("the fresh read answers");
    assert_eq!(status["action"], json!("status"));
    assert_eq!(status["namespace"], json!(namespace));
    assert_eq!(status["initialized"], json!(false));
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["graphs"], json!([]));

    let verify = store
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::verify(None, None),
            "admin",
        )
        .await
        .expect("the fresh verify answers");
    assert_eq!(verify["initialized"], json!(false));
    assert_eq!(verify["ok"], json!(false));
    assert_eq!(verify["drift"], json!([]));
    assert_eq!(
        verify["error"]["code"],
        json!(crate::store::ontology_catalog::CATALOG_UNINITIALIZED)
    );

    let graphs = store
        .ontology_catalog_read(
            namespace,
            crate::store::ontology_catalog::CatalogReadRequest::graphs(None, None),
            "admin",
        )
        .await
        .expect("the fresh graphs read answers");
    assert_eq!(graphs["initialized"], json!(false));
    assert_eq!(graphs["ok"], json!(true));
    assert_eq!(graphs["graphs"], json!([]));

    assert!(
        !store.dirty.is_set(),
        "a catalog read must not mark the store dirty for a checkpoint"
    );
    // No DDL ran: the catalog tables are still absent after all three reads.
    store
        .with_conn(|conn| -> Result<()> {
            for table in ["SchemaEntry", "ManagedNamespace", "Statement"] {
                assert!(
                    !table_exists_checked(conn, table)?,
                    "a read must not create the {table} table"
                );
            }
            Ok(())
        })
        .await
        .expect("probe the catalog tables");
}
