use super::*;
use crate::store::ladybug::tests::common::registry_payload;
use crate::store::ladybug::tests::ontology::support::{
    authoritative_rows, drop_projection, graph_state, ontology_metadata, ontology_payload,
    project_registry, registered_graphs_with_prefix, schema_entry_fields, seed_row,
    store_state_fingerprint, test_store, OWL,
};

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
