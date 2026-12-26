use super::*;
use crate::store::ladybug::tests::common::{
    DIMS, insert_row, insert_row_with_location, memory_ddl, open, query_count, rel_table_ddl,
    row_payload, seed, stored_metadata, stored_namespace,
};
use crate::store::ladybug::tests::migration::support::{edge_statement, outgoing_edge_count};
use serde_json::json;

/// `#7`: an *unqualified* declaration is not exempt from the quarantine
/// boundary. Mention canonicalization does not know the quarantined row, so
/// the target stays a bare id; the resolver and the edge statement must
/// still refuse it (a global exact-id MATCH would otherwise bind it).
#[tokio::test]
async fn an_unqualified_declaration_never_binds_an_edge_to_a_quarantined_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("orphan", None, "{}"),
        // Positive control: an ordinary bare target in the same namespace
        // resolves on the very same unqualified path.
        insert_row("live-bare", Some("alpha"), "{}"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );

    let mut payload = row_payload("declares a quarantined bare target");
    payload.metadata = json!({ "related_to": ["orphan", "live-bare"] });
    store
        .upsert("alpha", "alpha-doc", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands without binding the edge");
    assert_eq!(
        outgoing_edge_count(&store, "RELATES_TO", "alpha-doc").await,
        1,
        "only the live bare target binds"
    );
    assert!(
        store
            .has_edge("alpha", "alpha-doc", "RELATES_TO", "live-bare")
            .await
            .expect("edge lookup"),
        "the positive-control target gains the edge"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) RETURN count(r)"
                .to_string()
        )
        .await,
        0,
        "the quarantined row gains no incoming edge"
    );
}

/// `#7`/`#14`: replaying a retained declaration (and the exact-mode vault
/// path) must recreate a live edge while never materializing an edge whose
/// endpoint is quarantined. Neither declarer has any edge before the
/// replay, so a disabled replay cannot pass on an earlier upsert's work.
/// Provenance is only stamped for a binding the replay actually created.
#[tokio::test]
async fn relink_edges_never_replays_an_edge_onto_a_quarantined_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // Seed only the quarantined row and the relationship table. The live
    // positive-control target is created *after* both declarers, so neither
    // upsert can materialize an edge.
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("orphan", None, "{}"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );

    // Declarers must be non-ingested rules/facts so `relink_edges` treats
    // them as live declarations rather than an un-published ingested file.
    let mut payload = row_payload("declares a quarantined bare target");
    payload.user_id = "agent".to_string();
    payload.memory_type = "rule".to_string();
    payload.metadata = json!({ "related_to": ["orphan", "alpha::live-target"] });
    store
        .upsert("alpha", "alpha-doc", vec![0.0; DIMS], payload)
        .await
        .expect("the upsert lands");

    let mut vault_payload = row_payload("declares a quarantined exact target");
    vault_payload.user_id = "agent".to_string();
    vault_payload.memory_type = "rule".to_string();
    vault_payload.metadata = json!({
        "exact_edge_targets": true,
        "vault_source": true,
        "_ns_trusted_vault_import": true,
        "related_to": ["orphan", "alpha::live-target"],
    });
    // Vault-owned seed: only the trusted importer keeps its stamps
    // past the store boundary.
    vault_payload.agent_name = Some(VAULT_IMPORTER_AGENT.to_string());
    store
        .upsert("alpha", "alpha-vault", vec![0.0; DIMS], vault_payload)
        .await
        .expect("the exact-mode upsert lands");

    // The live target appears only now. An upsert never runs the replay, so
    // both declarations are still unresolved at this point.
    store
        .upsert(
            "alpha",
            "alpha::live-target",
            vec![0.0; DIMS],
            row_payload("live target"),
        )
        .await
        .expect("the live target lands");

    for declarer in ["alpha-doc", "alpha-vault"] {
        assert_eq!(
            outgoing_edge_count(&store, "RELATES_TO", declarer).await,
            0,
            "{declarer} has no edge before the replay, so the later assertions are not vacuous"
        );
    }

    store
        .relink_edges("alpha", "source-a")
        .await
        .expect("the replay runs");

    for declarer in ["alpha-doc", "alpha-vault"] {
        assert_eq!(
            outgoing_edge_count(&store, "RELATES_TO", declarer).await,
            1,
            "{declarer} binds only the live target, never the quarantined row"
        );
        assert!(
            store
                .has_edge("alpha", declarer, "RELATES_TO", "alpha::live-target")
                .await
                .expect("edge lookup"),
            "{declarer} gains the live target from the replay"
        );
        assert!(
            !store
                .has_edge("alpha", declarer, "RELATES_TO", "orphan")
                .await
                .expect("edge lookup"),
            "the replay never binds the quarantined row"
        );
        let metadata = stored_metadata(&store, declarer)
            .await
            .expect("declarer metadata");
        let metadata: serde_json::Value =
            serde_json::from_str(&metadata).expect("declarer metadata is JSON");
        if declarer == "alpha-vault" {
            let sources = metadata
                .get("edge_sources")
                .and_then(|sources| sources.as_array())
                .expect("declarer edge_sources");
            let resolved_targets: Vec<&str> = sources
                .iter()
                .filter_map(|entry| entry.get("resolved_target").and_then(|t| t.as_str()))
                .collect();
            assert!(
                resolved_targets.contains(&"alpha::live-target"),
                "{declarer} provenance cites the live target: {resolved_targets:?}"
            );
            assert!(
                !resolved_targets.contains(&"orphan"),
                "no edge_sources entry may claim a binding that never materialized"
            );
        } else {
            assert!(
                metadata.get("edge_sources").is_none(),
                "ordinary declarer {declarer} must not gain edge_sources: {metadata:?}"
            );
        }
    }
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory {id: 'orphan'}) RETURN count(r)"
                .to_string()
        )
        .await,
        0
    );
}

/// `#8`: no ordinary graph, export, file-form, generation or lexical read
/// path may return or index a quarantined row or edge — including a
/// quarantined row whose id still begins with a tenant prefix.
#[tokio::test]
async fn quarantined_rows_never_leak_through_read_export_or_lexical_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let orphan_a = insert_row_with_location("orphan-a", None, "{}", "src/main.rs");
    let orphan_b = insert_row_with_location(
        "alpha::7::orphan-b",
        None,
        r#"{"namespace":"beta"}"#,
        "src/orphan.rs",
    );
    // A non-structural tenant row so the lexical rebuild has exactly one
    // indexable document (`file` rows are deliberately not indexed).
    let tenant = "CREATE (:Memory {id: 'alpha-file', namespace: 'alpha', content: 'content-alpha-file', user_id: 'auto-ingestor', memory_type: 'fact', agent_name: 'unknown', location: 'src/main.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-alpha-file'})".to_string();
    // An unrecoverable `NULL`-namespace row whose type is just as
    // indexable as the tenant's: `fact` is not a structural type, so the
    // only reason the whole-store rebuild leaves it out is the quarantine
    // guard. Without it the `indexed == 1` assertion below would pass
    // vacuously on the structural-type skip alone.
    let orphan_fact = "CREATE (:Memory {id: 'orphan-fact', content: 'orphan fact secret needle', user_id: 'auto-ingestor', memory_type: 'fact', agent_name: 'unknown', location: 'src/orphan-fact.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n-orphan-fact'})".to_string();
    let statements = [
        rel_table_ddl().to_string(),
        orphan_a,
        orphan_b,
        orphan_fact,
        tenant,
        edge_statement("RELATES_TO", "orphan-a", "alpha-file", "alpha"),
        edge_statement("RELATES_TO", "orphan-a", "alpha::7::orphan-b", "alpha"),
        edge_statement("RELATES_TO", "alpha-file", "alpha::7::orphan-b", "alpha"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "orphan-a").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "alpha::7::orphan-b")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "orphan-fact").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "an unrecoverable NULL-namespace `fact` row is quarantined"
    );

    // Direct traversal of the reserved namespace is empty.
    let direct = store
        .related(crate::traits::RelatedRequest {
            namespace: QUARANTINE_NAMESPACE,
            seed: "orphan-a",
            relations: &[],
            direction: crate::graph_read::related::Direction::Both,
            max_hops: 2,
            memory_types: &[],
            limit: 50,
            cursor: None,
            cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy::new(true, vec![]),
        })
        .await
        .expect("direct quarantine traversal");
    assert!(direct.nodes.is_empty() && direct.edges.is_empty());

    // `#8`: the public graph-read API refuses the recovery namespace even
    // for an edge that exists in the database between two quarantined rows.
    assert!(
        !store
            .has_edge(
                QUARANTINE_NAMESPACE,
                "orphan-a",
                "RELATES_TO",
                "alpha::7::orphan-b",
            )
            .await
            .expect("quarantine has_edge")
    );

    // Cross-namespace traversal from a tenant must not walk into it, even
    // though `alpha::7::orphan-b` still carries the `alpha` prefix.
    let cross = store
        .related(crate::traits::RelatedRequest {
            namespace: "alpha",
            seed: "alpha-file",
            relations: &[],
            direction: crate::graph_read::related::Direction::Both,
            max_hops: 2,
            memory_types: &[],
            limit: 50,
            cursor: None,
            cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy::new(true, vec![]),
        })
        .await
        .expect("cross-namespace traversal");
    let leaked_nodes: Vec<&str> = cross
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .filter(|id| id.contains("orphan"))
        .collect();
    assert!(
        leaked_nodes.is_empty(),
        "cross-namespace traversal leaked: {leaked_nodes:?}"
    );

    assert!(
        store
            .memories_for_file_forms(
                QUARANTINE_NAMESPACE,
                None,
                &["src/main.rs".to_string()],
                None,
                false,
                &[],
                &[],
                10,
            )
            .await
            .expect("file forms")
            .hits
            .is_empty()
    );
    assert!(
        store
            .list_edges(QUARANTINE_NAMESPACE)
            .await
            .unwrap()
            .is_empty()
    );
    let (docs, edges) = store
        .export_wasm_snapshot(QUARANTINE_NAMESPACE, true)
        .await
        .expect("quarantine snapshot");
    assert!(docs.is_empty() && edges.is_empty());

    let (related_memories, ast_summary) = store
        .ast_neighborhood_for_file(QUARANTINE_NAMESPACE, None, "src/main.rs", &[])
        .await
        .expect("quarantine AST neighborhood");
    assert!(related_memories.is_empty());
    assert_eq!(ast_summary["blast_radius_count"], json!(0));
    assert_eq!(ast_summary["symbols"], json!([]));
    assert_eq!(ast_summary["callers"], json!([]));
    assert_eq!(ast_summary["callees"], json!([]));
    assert_eq!(ast_summary["imports"], json!([]));
    assert_eq!(ast_summary["importers"], json!([]));
    assert_eq!(ast_summary["truncated"], json!(false));
    assert_eq!(ast_summary["truncated_collections"], json!([]));
    assert_eq!(ast_summary["related_memories_truncated"], json!(false));

    assert!(
        store
            .resolve_canonical_file_seed_id(QUARANTINE_NAMESPACE, &["src/main.rs".to_string()])
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .nearest_by_raw_distance(
                QUARANTINE_NAMESPACE,
                vec![0.0; DIMS],
                crate::traits::RawDistanceQuery {
                    limit: 5,
                    scope: crate::traits::DedupCandidateScope::Domain,
                },
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .find_active_exact_content(
                QUARANTINE_NAMESPACE,
                "content-orphan-a",
                crate::traits::DedupCandidateScope::Domain,
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .dangling_edges(QUARANTINE_NAMESPACE)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .project_namespace_rdf(QUARANTINE_NAMESPACE, crate::rdf::Tier::Domain, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .rebuild_lexical_index(Some(QUARANTINE_NAMESPACE))
            .await
            .unwrap(),
        0
    );

    // A whole-store rebuild indexes every reachable tenant row and no
    // quarantine row: one ordinary row is seeded here, and the quarantined
    // `fact` row is just as indexable, so `1` (not `2`) proves the guard.
    let (indexed, version) = store
        .rebuild_tantivy_lexical(None)
        .await
        .expect("whole-store lexical rebuild");
    assert_eq!(
        indexed, 1,
        "only the ordinary tenant row is indexed; the quarantined `fact` row is not"
    );
    assert!(!version.is_empty());
    assert_eq!(
        store
            .active_generations_public(QUARANTINE_NAMESPACE)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .generation_nodes(QUARANTINE_NAMESPACE, 1)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .generation_summary(QUARANTINE_NAMESPACE, 1)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .active_generation(QUARANTINE_NAMESPACE, "source-a")
            .await
            .unwrap(),
        0
    );

    // `export_wasm_snapshot` for a tenant never carries quarantined ids.
    let (tenant_docs, tenant_edges) = store
        .export_wasm_snapshot("alpha", true)
        .await
        .expect("tenant snapshot");
    assert!(tenant_docs.iter().all(|doc| !doc.id.contains("orphan")));
    assert!(
        tenant_edges
            .iter()
            .all(|edge| !edge.source.contains("orphan") && !edge.target.contains("orphan"))
    );

    // Recovery still reaches the quarantined rows.
    assert!(store.get_quarantined("orphan-a").await.unwrap().is_some());
    assert!(
        store
            .get_quarantined("alpha::7::orphan-b")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get_quarantined("orphan-fact")
            .await
            .unwrap()
            .is_some(),
        "the quarantined `fact` row is still recoverable"
    );
}
