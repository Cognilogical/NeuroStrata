use super::*;

#[tokio::test]
async fn the_domain_strap_never_shows_a_cut_copy_of_a_golden_rule() {
    let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
    for i in 0..5 {
        let mut p = payload(&format!("high access rule {}", i));
        p.metadata = serde_json::json!({ "access_count": 10 });
        store
            .upsert("probe", &format!("high-{}", i), vec![0.1, 0.2, 0.3, 0.4], p)
            .await
            .expect("seed high");
    }
    // A pinned rule with a domain, outside the top five, whose point is
    // past the strap's 120-character snippet.
    let head = "Builds go through the build script, for every crate in the workspace, on every machine we use for release work.";
    let content = format!("{head} Never run cargo directly.");
    let mut pinned = payload(&content);
    pinned.memory_type = "rule".to_string();
    pinned.metadata = serde_json::json!({ "pinned": true, "domain": "build", "access_count": 0 });
    store
        .upsert("probe", "pinned-build", vec![0.5, 0.6, 0.7, 0.8], pinned)
        .await
        .expect("seed pinned");
    let text = handle_get_snapshot(serde_json::json!({ "namespace": "probe" }), store)
        .await
        .expect("snapshot");
    assert!(text.contains(&content), "the rule is whole: {text}");
    assert_eq!(
        text.matches(head).count(),
        1,
        "the rule appears once, whole, never as a strap snippet: {text}"
    );
}

#[tokio::test]
async fn the_domain_strap_never_shows_a_rule_that_lost_deduplication() {
    let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
    for i in 0..5 {
        let mut p = payload(&format!("high access rule {}", i));
        p.metadata = serde_json::json!({ "access_count": 10 });
        store
            .upsert("probe", &format!("high-{}", i), vec![0.1, 0.2, 0.3, 0.4], p)
            .await
            .expect("seed high");
    }
    // Two pinned rules with the same text: the second loses content
    // deduplication, so only the first is in the rules section. The
    // second must not come back as a strap snippet either.
    let head = "Builds go through the build script, for every crate in the workspace, on every machine we use for release work.";
    let content = format!("{head} Never run cargo directly.");
    for id in ["a-pinned-build", "z-pinned-build"] {
        let mut pinned = payload(&content);
        pinned.memory_type = "rule".to_string();
        pinned.metadata =
            serde_json::json!({ "pinned": true, "domain": "build", "access_count": 0 });
        store
            .upsert("probe", id, vec![0.5, 0.6, 0.7, 0.8], pinned)
            .await
            .expect("seed pinned");
    }
    let text = handle_get_snapshot(serde_json::json!({ "namespace": "probe" }), store)
        .await
        .expect("snapshot");
    assert!(text.contains(&content), "the rule is whole: {text}");
    assert_eq!(
        text.matches(head).count(),
        1,
        "the rule appears once, whole, never as a strap snippet: {text}"
    );
}
