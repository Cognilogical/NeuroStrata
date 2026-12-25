use super::*;
use crate::store::ladybug::tests::common::generation_row_count;
use crate::store::ladybug::tests::ontology::support::{
    action_batch, plain_payload, seed_row, stored_row_count, test_store,
};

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

pub(in crate::store::ladybug::tests) async fn stored_metadata(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
) -> String {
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
