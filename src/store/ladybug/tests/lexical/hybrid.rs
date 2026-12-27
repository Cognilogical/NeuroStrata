use super::*;
use crate::store::ladybug::tests::common::{result_ids, retired_test_payload};
use serde_json::json;

#[tokio::test]
async fn hybrid_rrf_surfaces_lexical_only_code_ast_and_respects_include_code_ast() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("hybrid-rrf.lbug"), 4).unwrap();
    store.init("hyb").await.unwrap();

    // Seed 6 vector-aligned distractor rows with no lexical overlap.
    for i in 0..6 {
        let mut payload = retired_test_payload("fact", "agent", json!({}));
        payload.content = format!("unrelated vector background entry {i}");
        store
            .upsert(
                "hyb",
                &format!("vec-only-{i}"),
                vec![1.0, 0.0, 0.0, 0.0],
                payload,
            )
            .await
            .unwrap();
    }

    // Seed a code_ast row whose vector is orthogonal to the query vector,
    // so only Tantivy / symbol tracks match `parse_cypher_query`.
    let mut ast_payload = retired_test_payload(
        "code_ast",
        "ast_ingestor",
        json!({
            "symbol": "crate::parser::parse_cypher_query",
            "node_kind": "function_item"
        }),
    );
    ast_payload.content = "pub fn parse_cypher_query(input: &str) -> Result<Ast>".to_string();
    ast_payload.location = "src/parser/cypher.rs".to_string();
    store
        .upsert("hyb", "ast-target", vec![0.0, 1.0, 0.0, 0.0], ast_payload)
        .await
        .unwrap();

    let hybrid_with_ast = store
        .search_hybrid_with_domain(HybridDomainSearchRequest {
            principal: "admin",
            namespace: "hyb",
            vector: vec![1.0, 0.0, 0.0, 0.0],
            limit: 5,
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[],
            query_text: Some("parseCypherQuery"),
            exact: false,
            search_mode: crate::traits::SearchMode::Hybrid,
            shown: None,
            keeps: None,
        })
        .await
        .unwrap()
        .results;

    assert!(
            hybrid_with_ast.iter().any(|r| r.id == "ast-target"),
            "Hybrid RRF + CodeTokenizer must surface camelCase/snake_case code_ast match in top-5: {:?}",
            result_ids(&hybrid_with_ast)
        );

    let hybrid_without_ast = store
        .search_hybrid_with_domain(HybridDomainSearchRequest {
            principal: "admin",
            namespace: "hyb",
            vector: vec![1.0, 0.0, 0.0, 0.0],
            limit: 5,
            include_tasks: false,
            include_archived: false,
            include_code_ast: false,
            domains: &[],
            query_text: Some("parseCypherQuery"),
            exact: false,
            search_mode: crate::traits::SearchMode::Hybrid,
            shown: None,
            keeps: None,
        })
        .await
        .unwrap()
        .results;

    assert!(
        !hybrid_without_ast.iter().any(|r| r.id == "ast-target"),
        "include_code_ast=false must exclude code_ast rows from hybrid search"
    );
}

#[tokio::test]
async fn hybrid_rrf_boosts_dual_track_and_reserves_governs_expansion_slot() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("hybrid-slots.lbug"), 4).unwrap();
    store.init("hyb").await.unwrap();

    // Dual-track hit: strong vector match AND lexical match.
    let mut dual = retired_test_payload(
        "code_ast",
        "ast_ingestor",
        json!({"symbol": "hybrid_rrf_ target"}),
    );
    dual.content = "fn hybrid_rrf_fusion_engine() {}".to_string();
    dual.location = "src/graph_read/hybrid.rs".to_string();
    store
        .upsert("hyb", "dual-hit", vec![1.0, 0.0, 0.0, 0.0], dual)
        .await
        .unwrap();

    // Single-track flood: 10 structural code_ast rows matching vector only.
    for i in 0..10 {
        let mut flood = retired_test_payload("code_ast", "ast_ingestor", json!({}));
        flood.content = format!("structural helper function {i}");
        flood.location = format!("src/flood_{i}.rs");
        store
            .upsert(
                "hyb",
                &format!("flood-{i}"),
                vec![0.99, 0.01 * (i as f32 + 1.0), 0.0, 0.0],
                flood,
            )
            .await
            .unwrap();
    }

    // Normative rule governing `dual-hit`, orthogonal vector and no query terms,
    // so it enters strictly via 1-hop GOVERNS graph expansion.
    let mut gov_rule = retired_test_payload(
        "rule",
        "architect",
        json!({
            "bi_directional_anchors": {
                "governs": ["dual-hit"]
            }
        }),
    );
    gov_rule.content =
        "All ranking fusion kernels must be deterministic and total-ordered.".to_string();
    gov_rule.location = "docs/architecture.md".to_string();
    store
        .upsert("hyb", "governing-rule", vec![0.0, 0.0, 1.0, 0.0], gov_rule)
        .await
        .unwrap();

    let outcome = store
        .search_hybrid_with_domain(HybridDomainSearchRequest {
            principal: "admin",
            namespace: "hyb",
            vector: vec![1.0, 0.0, 0.0, 0.0],
            limit: 25,
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[],
            query_text: Some("hybrid_rrf_fusion_engine"),
            exact: false,
            search_mode: crate::traits::SearchMode::Hybrid,
            shown: None,
            keeps: None,
        })
        .await
        .unwrap();

    let dual_res = outcome
        .results
        .iter()
        .find(|r| r.id == "dual-hit")
        .expect("dual-hit present");
    let flood0_res = outcome
        .results
        .iter()
        .find(|r| r.id == "flood-0")
        .expect("flood-0 present");
    assert!(
        dual_res.score < flood0_res.score,
        "dual-track hit ({}) must have strictly smaller RRF distance than single-track hit ({})",
        dual_res.score,
        flood0_res.score
    );

    let top10 = super::reserve_normative_and_expansion_slots(outcome.results, 10);
    assert_eq!(top10.len(), 10);
    assert!(
            top10.iter().any(|r| r.id == "governing-rule"),
            "slot reservation must preserve the 1-hop GOVERNS rule in top-10 despite 10 structural code_ast hits: {:?}",
            result_ids(&top10)
        );
}
