use super::*;
use crate::store::ladybug::tests::ontology::support::{
    action_batch, graph_state, ontology_metadata, ontology_payload, plain_payload,
    project_ontology, project_ontology_as, test_store, ScenarioEmbedder, OWL,
};
use crate::store::ladybug::tests::ontology::FaultGuard;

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
