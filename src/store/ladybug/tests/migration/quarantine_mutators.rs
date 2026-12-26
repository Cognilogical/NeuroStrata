use super::*;
use crate::store::ladybug::tests::common::{
    DIMS, insert_row, insert_row_with_location, memory_ddl, open, query_count, rel_table_ddl,
    row_payload, seed, stored_namespace,
};
use crate::store::ladybug::tests::migration::support::{edge_statement, outgoing_edge_count};
use serde_json::json;

/// `#19`: the reserved namespace must not be a legal tenant name (so no
/// caller can ever address it), and a pre-existing tenant literally named
/// `_quarantine` must keep every row and every read path.
#[tokio::test]
async fn a_legacy_tenant_named_quarantine_keeps_its_rows_and_read_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let tenant_row = "CREATE (:Memory {id: 'tenant-row', namespace: '_quarantine', content: 'tenant content', user_id: 'tenant-user', memory_type: 'fact', agent_name: 'unknown', location: 'notes.md', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-tenant'})".to_string();
    let orphan = insert_row("orphan-row", None, "{}");
    let statements = [tenant_row, orphan];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");

    assert!(
        reject_quarantine_namespace(QUARANTINE_NAMESPACE, "a test").is_err(),
        "store mutation guards refuse the reserved quarantine namespace"
    );

    // The legacy `_quarantine` tenant is an ordinary tenant, untouched.
    assert!(
        store
            .get("_quarantine", "tenant-row")
            .await
            .expect("tenant lookup")
            .is_some()
    );
    assert_eq!(
        store.list("_quarantine", None, None).await.unwrap().len(),
        1
    );
    let hits = store
        .search("_quarantine", vec![0.0; DIMS], 10, false, false)
        .await
        .expect("tenant search");
    assert!(
        hits.iter().any(|hit| hit.id == "tenant-row"),
        "a pre-existing `_quarantine` tenant stays searchable"
    );
    assert!(
        store
            .list_namespaces()
            .await
            .unwrap()
            .contains(&"_quarantine".to_string())
    );
    let graph = store
        .export_graph(false, true, &std::collections::HashMap::new(), None)
        .await
        .expect("export");
    assert!(graph.to_string().contains("tenant-row"));
    store
        .upsert(
            "_quarantine",
            "tenant-row-2",
            vec![0.0; DIMS],
            row_payload("tenant write"),
        )
        .await
        .expect("an ordinary tenant named `_quarantine` accepts writes");

    // The orphan moved to the real reserved namespace, hidden from every
    // ordinary surface and reachable only through recovery.
    assert_eq!(
        stored_namespace(&store, "orphan-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .list(QUARANTINE_NAMESPACE, None, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .get(QUARANTINE_NAMESPACE, "orphan-row")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_quarantined("orphan-row")
            .await
            .expect("recovery lookup")
            .is_some()
    );
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.quarantined, 1);
    assert_eq!(report.null_namespace_recovered, 0);
}

/// `#7`: every mutator refuses the reserved namespace and a refusal leaves
/// the quarantined row and its edges exactly as they were.
#[tokio::test]
async fn quarantine_mutators_are_refused_and_preserve_rows_and_edges() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let orphan = insert_row_with_location("orphan", None, "{}", "src/orphan.rs");
    let tenant = insert_row("alpha-file", Some("alpha"), "{}");
    let edge = edge_statement("RELATES_TO", "orphan", "alpha-file", "alpha");
    let statements = [rel_table_ddl().to_string(), orphan, tenant, edge];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(outgoing_edge_count(&store, "RELATES_TO", "orphan").await, 1);

    let error = store
        .delete(QUARANTINE_NAMESPACE, "orphan")
        .await
        .expect_err("delete must refuse the reserved namespace");
    assert!(
        error.to_string().contains("reserved for store migration"),
        "{error}"
    );
    assert!(store.get_quarantined("orphan").await.unwrap().is_some());
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "orphan").await,
        1,
        "a refused delete keeps the row's edges"
    );

    assert!(
        store
            .relocate("orphan", QUARANTINE_NAMESPACE, "alpha")
            .await
            .is_err()
    );
    assert!(
        store
            .relocate("orphan", "alpha", QUARANTINE_NAMESPACE)
            .await
            .is_err()
    );
    assert!(store.clear_ingested(QUARANTINE_NAMESPACE).await.is_err());
    assert!(
        store
            .increment_metadata_counter(QUARANTINE_NAMESPACE, "orphan", "hits")
            .await
            .is_err()
    );
    assert!(
        store
            .increment_access_count(QUARANTINE_NAMESPACE, "orphan")
            .await
            .is_err()
    );
    assert!(
        store
            .begin_generation(QUARANTINE_NAMESPACE, "source-a")
            .await
            .is_err()
    );
    assert!(
        store
            .publish_generation(QUARANTINE_NAMESPACE, "source-a", 1)
            .await
            .is_err()
    );
    assert!(
        store
            .abort_generation(QUARANTINE_NAMESPACE, "source-a", 1)
            .await
            .is_err()
    );
    assert!(
        store
            .reconcile_declared_edges(QUARANTINE_NAMESPACE, "orphan", "RELATES_TO", &[])
            .await
            .is_err()
    );
    assert!(
        store
            .rebind_declared_edges(QUARANTINE_NAMESPACE, "orphan", "RELATES_TO", &[], &[])
            .await
            .is_err()
    );
    assert!(
        store
            .relink_edges(QUARANTINE_NAMESPACE, "source-a")
            .await
            .is_err()
    );
    assert!(
        store
            .prune_generations(QUARANTINE_NAMESPACE, 2)
            .await
            .is_err()
    );
    assert!(
        store
            .delete_generation(QUARANTINE_NAMESPACE, 1)
            .await
            .is_err()
    );
    assert!(
        store
            .repair_namespace_hygiene(QUARANTINE_NAMESPACE)
            .await
            .is_err()
    );

    let action_error = store
        .commit_action_batch(
            QUARANTINE_NAMESPACE,
            crate::rdf::action::ActionWriteSet {
                expected_heads: Vec::new(),
                writes: Vec::new(),
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a kinetic action batch must refuse the reserved namespace");
    assert!(matches!(
        action_error,
        crate::rdf::action::ActionError::Storage(_)
    ));

    // The refused mutators changed nothing.
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(outgoing_edge_count(&store, "RELATES_TO", "orphan").await, 1);
}

/// `#7`: a quarantined row is not an exact edge target, so an ordinary
/// upsert cannot bind a new tenant edge onto it.
#[tokio::test]
async fn a_quarantined_row_is_not_an_exact_edge_target() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let quarantined = insert_row_with_location(
        "beta::orphan-exact",
        None,
        r#"{"namespace":"alpha"}"#,
        "orphan-exact",
    );
    let tenant = insert_row("alpha-file", Some("alpha"), "{}");
    // Positive control: the same declaration path must still bind a live
    // tenant target, so the assertions below cannot pass vacuously.
    let live_target = insert_row("alpha::live-target", Some("alpha"), "{}");
    let statements = [
        rel_table_ddl().to_string(),
        quarantined,
        tenant,
        live_target,
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "beta::orphan-exact")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );

    let mut payload = row_payload("declares a quarantined target");
    payload.metadata = json!({ "related_to": ["beta::orphan-exact", "alpha::live-target"] });
    store
        .upsert("alpha", "alpha-declarer", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands without binding the edge");
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-declarer").await,
        1,
        "the live target binds and the quarantined target does not"
    );
    assert!(
        store
            .has_edge(
                "alpha",
                "alpha-declarer",
                "RELATES_TO",
                "alpha::live-target"
            )
            .await
            .expect("edge lookup"),
        "the positive-control target gains the edge"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory {id: 'beta::orphan-exact'}) RETURN count(r)"
                    .to_string()
            )
            .await,
            0,
            "no ordinary edge may bind onto a quarantined row"
        );
}

/// `#7`: tenant edge cleanup must never strip an edge whose target is a
/// quarantined row. The recovery-only relationship stays intact while the
/// ordinary cleanup paths still run.
#[tokio::test]
async fn tenant_edge_cleanup_never_strips_edges_to_quarantined_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // The `upsert` edge models a modern settled edge (`valid_to: 0`), so
    // the legacy provenance backfill skips it. The `mention-detector` edge
    // models a pre-provenance edge (`valid_to` NULL) whose pre-existing
    // extractor must survive the backfill.
    let upsert_edge = "MATCH (a:Memory {id: 'alpha-doc'}), (b:Memory {id: 'orphan'}) \
                           CREATE (a)-[:RELATES_TO {source: 'alpha', valid_from: 0, valid_to: 0, generation: 0, extractor: 'upsert'}]->(b)";
    let mention_edge = "MATCH (a:Memory {id: 'alpha-doc'}), (b:Memory {id: 'orphan'}) \
                            CREATE (a)-[:RELATES_TO {source: 'alpha', extractor: 'mention-detector'}]->(b)";
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rel_table_ddl(),
            &insert_row("alpha-doc", Some("alpha"), "{}"),
            &insert_row("orphan", Some(QUARANTINE_NAMESPACE), "{}"),
            upsert_edge,
            mention_edge,
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-doc").await,
        2,
        "both recovery edges are seeded"
    );

    store
        .reconcile_declared_edges("alpha", "alpha-doc", "RELATES_TO", &[])
        .await
        .expect("declared-edge reconciliation runs");
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory {id: 'alpha-doc'})-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) \
                 WHERE r.extractor = 'upsert' RETURN count(r)"
                .to_string()
        )
        .await,
        1,
        "declared-edge cleanup must not strip the quarantined target's edge"
    );

    // A re-upsert with no mentions clears stale mention edges only for
    // ordinary targets, never the quarantined one.
    let mut payload = row_payload("no mentions");
    payload.user_id = "agent".to_string();
    store
        .upsert("alpha", "alpha-doc", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands");
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory {id: 'alpha-doc'})-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) \
                 WHERE r.extractor = 'mention-detector' RETURN count(r)"
                .to_string()
        )
        .await,
        1,
        "mention cleanup must not strip the quarantined target's edge"
    );
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-doc").await,
        2,
        "both edges survive the tenant cleanup passes"
    );
}
