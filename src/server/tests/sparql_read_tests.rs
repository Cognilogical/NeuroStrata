//! Local SPARQL (`neurostrata_sparql_query` without `federated`) shows only
//! rows the caller may read.

use super::super::*;

async fn store_with_open_and_restricted(tag: &str) -> (std::path::PathBuf, Arc<dyn VectorStore>) {
    use crate::traits::MemoryPayload;
    let tmp = std::env::temp_dir().join(format!("ns-sparql-read-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
    store.init("sparql-read").await.expect("init");
    let row = |metadata: Value| MemoryPayload {
        content: "SPARQL read check fact".to_string(),
        user_id: "u1".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    store
        .upsert(
            "sparql-read",
            "open-row",
            vec![0.1, 0.2, 0.3, 0.4],
            row(json!({})),
        )
        .await
        .expect("open row");
    store
        .upsert(
            "sparql-read",
            "restricted-row",
            vec![0.1, 0.2, 0.3, 0.4],
            row(json!({ "visible_to": ["owner-user"] })),
        )
        .await
        .expect("restricted row");
    (tmp, Arc::new(store))
}

async fn subjects_as(principal: &str, store: &Arc<dyn VectorStore>) -> String {
    with_authenticated_principal(
        principal,
        handle_sparql_query(
            &json!({
                "query": "SELECT DISTINCT ?s WHERE { ?s ?p ?o }",
                "namespace": "sparql-read",
            }),
            store.clone(),
        ),
    )
    .await
}

/// A caller outside a row's `visible_to` never sees that row; its reader and
/// admin still do.
#[tokio::test]
async fn local_sparql_hides_rows_the_caller_may_not_read() {
    let (tmp, store) = store_with_open_and_restricted("hide").await;

    let stranger = subjects_as("stranger", &store).await;
    assert!(
        stranger.contains("urn:neurostrata:memory:open-row"),
        "{stranger}"
    );
    assert!(!stranger.contains("restricted-row"), "{stranger}");

    let reader = subjects_as("owner-user", &store).await;
    assert!(
        reader.contains("urn:neurostrata:memory:restricted-row"),
        "{reader}"
    );

    let admin = subjects_as("admin", &store).await;
    assert!(
        admin.contains("urn:neurostrata:memory:restricted-row"),
        "{admin}"
    );
    assert!(admin.contains("urn:neurostrata:memory:open-row"), "{admin}");
    let _ = std::fs::remove_dir_all(&tmp);
}
