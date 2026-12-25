use super::*;
use crate::store::ladybug::tests::ontology::support::{
    ontology_metadata, ontology_payload, ordinary_payload, test_store, OWL,
};
use crate::store::ontology_catalog::{managed_source_graphs, namespace_projection_scope};
use serde_json::json;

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
