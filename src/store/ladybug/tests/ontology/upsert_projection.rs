use super::*;
use crate::store::ladybug::tests::ontology::support::{
    graph_state, ontology_metadata, ontology_payload, ordinary_payload, projected_ids,
    schema_entry, test_store, OWL,
};
use crate::store::ladybug::tests::ontology::FaultGuard;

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
