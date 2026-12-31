use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

#[tokio::test]
async fn test_f1_exact_name_recall_five_identifier_classes() {
    let dir = std::env::temp_dir().join(format!("ns-f1-exact-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let zero = vec![0.1, 0.2, 0.3, 0.4];

    // 1. Symbol
    let mut p_sym =
        retired_test_payload("fact", "agent", json!({"symbol": "verify_bundle_sha256"}));
    p_sym.content = "Bundle verification helper verify_bundle_sha256".to_string();
    store
        .upsert("probe", "m-sym", zero.clone(), p_sym)
        .await
        .unwrap();

    // 2. File path
    let mut p_file = retired_test_payload("fact", "agent", json!({}));
    p_file.location = "src/judgment/laya_onnx.rs".to_string();
    p_file.content = "Local ONNX duplicate judgment provider".to_string();
    store
        .upsert("probe", "m-file", zero.clone(), p_file)
        .await
        .unwrap();

    // 3. Env var
    let mut p_env = retired_test_payload(
        "rule",
        "agent",
        json!({"env": "NEUROSTRATA_HYBRID_SEARCH", "source": "AGENTS.md"}),
    );
    p_env.content =
        "Set NEUROSTRATA_HYBRID_SEARCH in environment to enable hybrid scoring".to_string();
    store
        .upsert("probe", "m-env", zero.clone(), p_env)
        .await
        .unwrap();

    // 4. Error string
    let mut p_err = retired_test_payload(
        "fact",
        "agent",
        json!({"error_code": "ERR_SHACL_CLOSED_WORLD"}),
    );
    p_err.content = "Validation error ERR_SHACL_CLOSED_WORLD when target missing".to_string();
    store
        .upsert("probe", "m-err", zero.clone(), p_err)
        .await
        .unwrap();

    // 5. Quoted phrase
    let mut p_phrase = retired_test_payload("rule", "agent", json!({"source": "AGENTS.md"}));
    p_phrase.content =
        "Always enforce zero compile-time feature flags across workspace".to_string();
    store
        .upsert("probe", "m-phrase", zero.clone(), p_phrase)
        .await
        .unwrap();

    for (query, expected_id) in [
        ("verify_bundle_sha256", "m-sym"),
        ("  SRC/JUDGMENT/LAYA_ONNX.RS  ", "m-file"),
        ("NEUROSTRATA_HYBRID_SEARCH", "m-env"),
        ("ERR_SHACL_CLOSED_WORLD", "m-err"),
        (
            "Always enforce zero compile-time feature flags across workspace",
            "m-phrase",
        ),
    ] {
        let outcome = store
            .search_with_domain(crate::traits::DomainSearchRequest {
                principal: "admin",
                namespace: "probe",
                vector: vec![0.9, 0.0, 0.0, 0.0],
                limit: 5,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                query_text: Some(query),
                exact: true,
            })
            .await
            .unwrap();
        let hit = outcome
            .results
            .iter()
            .find(|r| r.id == expected_id)
            .expect("exact match found");
        assert_eq!(
            hit.score, 0.0,
            "exact match should have score 0.0 for {}",
            query
        );
        assert!(crate::traits::is_direct_match(&hit.evidence));

        let lex = store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: query.trim(),
                limit: 5,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 1,
            })
            .await
            .unwrap();
        assert!(
            lex.results.iter().any(|r| r.id == expected_id),
            "lexical hit for {}",
            query
        );
    }

    // Negative probe: non-existent identifier should not get an exact-name 0.0 score
    let neg = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: vec![0.9, 0.0, 0.0, 0.0],
            limit: 5,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: Some("NON_EXISTENT_SYMBOL_XYZ_999"),
            exact: true,
        })
        .await
        .unwrap();
    assert!(neg.results.iter().all(|r| r.score > 0.0));
    let _ = std::fs::remove_dir_all(&dir);
}
