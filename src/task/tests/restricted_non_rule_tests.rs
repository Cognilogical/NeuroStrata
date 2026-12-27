use super::*;
/// Restricted non-rule hits (`fact`, `code_ast`) must be gated by the same
/// visibility check as rules: a non-reader and the public/shared builder
/// must not receive their ids or snippets, while a listed reader keeps them.
#[tokio::test]
async fn restricted_non_rule_hits_do_not_leak_into_task_context() {
    async fn put(
        store: &Arc<dyn VectorStore>,
        id: &str,
        memory_type: &str,
        content: &str,
        metadata: Value,
    ) {
        store
            .upsert(
                "OnceNs",
                id,
                vec![0.5f32; 4],
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: memory_type.to_string(),
                    agent_name: None,
                    location: "src/secret.rs".to_string(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .unwrap();
    }
    let store = temp_store().await;
    store.init("OnceNs").await.expect("init probe");
    put(
        &store,
        "restricted-fact",
        "fact",
        "RESTRICTED_FACT leak check alpha",
        json!({"visible_to": ["alice"]}),
    )
    .await;
    put(
        &store,
        "restricted-code",
        "code_ast",
        "fn restricted_fn() { /* RESTRICTED_CODE leak check */ }",
        json!({
            "visible_to": ["alice"],
            "symbol": "restricted_fn",
            "domain": "backend"
        }),
    )
    .await;
    put(
        &store,
        "public-fact",
        "fact",
        "public control fact alpha",
        json!({}),
    )
    .await;
    let payload = MemoryPayload {
        content: "work with restricted snippet alpha".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx_bob, prompt_bob) = build_task_graph_context_with_delivery_for_principal(
        &store,
        "OnceNs",
        "task-1",
        &[0.5f32; 4],
        &payload,
        None,
        "bob",
    )
    .await;
    let (ctx_public, prompt_public) =
        build_task_graph_context_public(&store, "OnceNs", "task-1", &[0.5f32; 4], &payload).await;
    let (ctx_alice, prompt_alice) = build_task_graph_context_with_delivery_for_principal(
        &store,
        "OnceNs",
        "task-1",
        &[0.5f32; 4],
        &payload,
        None,
        "alice",
    )
    .await;

    // The public control row proves the search returned rows, so the
    // absence assertions below cannot pass vacuously.
    for (label, ctx, prompt) in [
        ("bob", &ctx_bob, &prompt_bob),
        ("public", &ctx_public, &prompt_public),
    ] {
        let text = ctx.to_string();
        for needle in [
            "restricted-fact",
            "RESTRICTED_FACT",
            "restricted-code",
            "RESTRICTED_CODE",
        ] {
            assert!(
                !text.contains(needle) && !prompt.contains(needle),
                "{label} leaked restricted non-rule row via {needle}: ctx={ctx} prompt={prompt}"
            );
        }
        assert!(text.contains("public-fact"), "{label}: {ctx}");
        assert!(prompt.contains("public-fact"), "{label}: {prompt}");
    }
    for needle in [
        "restricted-fact",
        "RESTRICTED_FACT",
        "restricted-code",
        "RESTRICTED_CODE",
    ] {
        assert!(
            ctx_alice.to_string().contains(needle) || prompt_alice.contains(needle),
            "listed reader alice lost {needle}: ctx={ctx_alice} prompt={prompt_alice}"
        );
    }
}
