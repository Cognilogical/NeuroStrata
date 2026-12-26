use super::*;
use crate::store::ladybug::tests::common::registry_payload;
use crate::store::ladybug::tests::ontology::support::{
    authoritative_rows, graph_state, ontology_metadata, ontology_payload, ordinary_payload,
    seed_row, set_row_metadata, test_store, OWL,
};
use crate::store::ontology_catalog::namespace_projection_scope;
use serde_json::json;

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
