use super::*;
/// The saved block is public: an entry whose row is restricted now is
/// dropped too, such as a restricted pinned fact saved as a hit before the
/// hit loop checked every Golden Rule. Public entries stay.
#[tokio::test]
async fn task_block_drops_entries_whose_row_is_restricted() {
    use crate::guard::testkit::MockStore;

    let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
    let fact = |metadata: Value| MemoryPayload {
        content: "fact".to_string(),
        user_id: "owner".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    for (id, metadata) in [
        ("fact-public", json!({})),
        (
            "fact-secret",
            json!({ "pinned": true, "visible_to": ["alice"] }),
        ),
        ("fact-twin", json!({ "visible_to": ["alice"] })),
    ] {
        store
            .upsert("probe", id, vec![0.1; 4], fact(metadata))
            .await
            .unwrap();
    }
    // A public row with the same id in `global` does not keep the
    // restricted project row's line.
    store
        .upsert("global", "fact-twin", vec![0.1; 4], fact(json!({})))
        .await
        .unwrap();
    let block = [
        TASK_BLOCK_ENTRIES_HEADER,
        "  - [fact] `fact-public` (memory): Anyone may read this.",
        "  - [fact] `fact-secret` (memory): Only alice may read this.",
        "  - [fact] `fact-twin` (memory): Only alice may read this one either.",
        "- Mandatory Graph-First Lookup Rule: ...",
    ]
    .join("\n");
    let mut task = fact(json!({ "task": { "status": "in_progress" } }));
    task.memory_type = "task".to_string();
    task.metadata["task"]["subagent_prompt_injection"] = json!(block);

    let current = task_payload_without_retired_entries(&store, "probe", &task).await;
    assert_eq!(
        current.metadata["task"]["subagent_prompt_injection"],
        json!(
            [
                TASK_BLOCK_ENTRIES_HEADER,
                "  - [fact] `fact-public` (memory): Anyone may read this.",
                "- Mandatory Graph-First Lookup Rule: ...",
            ]
            .join("\n")
        )
    );
}

#[tokio::test]
async fn waiting_memories_list_only_rows_the_caller_may_read() {
    for (principal, sees_secret) in [("alice", true), ("bob", false)] {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let public = put_decision(
            &store,
            "fact",
            "Anyone may read this",
            json!({ "waits_on": id.as_str() }),
        )
        .await;
        let secret = put_decision(
            &store,
            "fact",
            "Only alice may read this",
            json!({ "waits_on": id.as_str(), "visible_to": ["alice"] }),
        )
        .await;
        let parsed = crate::server::with_authenticated_principal_for_test(
            principal,
            complete_with_lesson(&store, &id),
        )
        .await;
        let listed: Vec<&str> = parsed["waiting_memories"]
            .as_array()
            .expect("waiting_memories is a list")
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(listed.contains(&public.as_str()), "{principal}: {parsed}");
        assert_eq!(
            listed.contains(&secret.as_str()),
            sees_secret,
            "{principal}: {parsed}"
        );
    }
}

/// A bridge quotes its target's text and names its via node, so both pass
/// the same visibility check as the hits: the caller's read access in a
/// reply, unrestricted only in the saved copy (#958).
#[tokio::test]
async fn conceptual_bridges_leave_out_rows_the_caller_may_not_read() {
    // The graph of `task_graph_context_partitions_normative_structural_and_conceptual_bridges`:
    // file-b -> via -> m2, with m2 the only bridge target.
    async fn graph(via_meta: Value, target_meta: Value) -> Arc<dyn VectorStore> {
        let store = store_with_namespace("probe").await;
        let row = |content: &str, kind: &str, location: &str, metadata: Value| MemoryPayload {
            content: content.to_string(),
            user_id: "owner".to_string(),
            memory_type: kind.to_string(),
            agent_name: None,
            location: location.to_string(),
            location_lines: String::new(),
            metadata,
        };
        let rows = [
            (
                "mem-rule-m1",
                vec![0.0f32; 4],
                row(
                    "Daemon caller path check required on ingest",
                    "rule",
                    "src/server.rs",
                    json!({"domain": "backend", "governs": ["src/server.rs"], "source": "owner"}),
                ),
            ),
            (
                "mem-rule-m2",
                vec![1.0f32, 0.0, 0.0, 0.0],
                row(
                    "quarterly metric rollup is archived",
                    "rule",
                    "src/data.rs",
                    target_meta,
                ),
            ),
            (
                "zz-filler-1",
                vec![0.0f32; 4],
                row("filler row 1", "code_ast", "src/filler_1.rs", json!({})),
            ),
            (
                "zz-filler-2",
                vec![0.0f32; 4],
                row("filler row 2", "code_ast", "src/filler_2.rs", json!({})),
            ),
            (
                "mem-file-b",
                vec![0.0f32; 4],
                row(
                    "bundled harness adapter",
                    "code_ast",
                    "plugins/core/index.ts",
                    json!({"domain": "frontend"}),
                ),
            ),
            (
                "mem-via",
                vec![0.0f32; 4],
                row(
                    "adapter entry point",
                    "code_ast",
                    "plugins/core/index.ts#fn:main",
                    via_meta,
                ),
            ),
        ];
        for (id, vector, payload) in rows {
            store
                .upsert("probe", id, vector, payload)
                .await
                .expect("seed");
        }
        let ladybug = VectorStore::as_any(&*store)
            .downcast_ref::<LadybugStore>()
            .expect("test store is a LadybugStore");
        for (rel, a, b) in [
            ("DEPENDS_ON", "mem-file-b", "mem-via"),
            ("RELATES_TO", "mem-via", "mem-rule-m1"),
            ("RELATES_TO", "mem-via", "mem-rule-m2"),
        ] {
            let q = format!(
                "MERGE (a:Memory {{id: '{a}'}}), (b:Memory {{id: '{b}'}}) MERGE (a)-[r:{rel} {{source: 'test', valid_from: 0, valid_to: 0, generation: 0, extractor: 'test', evidence_id: 'e', origin: 'local'}}]->(b)"
            );
            ladybug
                .with_conn(move |conn| {
                    conn.query(&q)?;
                    Ok(())
                })
                .await
                .expect("seed bridge edge");
        }
        store
    }
    let task = MemoryPayload {
        content: "review the harness adapter and its governing rule".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let bridge_ids = |ctx: &Value| -> Vec<String> {
        ctx["conceptual_bridges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("id").and_then(Value::as_str).map(str::to_string))
            .collect()
    };
    let secret = json!({"domain": "data", "source": "owner", "visible_to": ["alice"]});
    let public = json!({"domain": "data", "source": "owner"});
    // mem-file-b is a hit in every run; requiring it means the search ran.
    let caller = |store: Arc<dyn VectorStore>, principal: &'static str| {
        let task = task.clone();
        async move {
            context_with_hit("mem-file-b", || {
                build_task_graph_context_with_delivery_for_principal(
                    &store,
                    "probe",
                    "task-1",
                    &[0.0f32; 4],
                    &task,
                    None,
                    principal,
                )
            })
            .await
        }
    };

    // A restricted target.
    let store = graph(json!({"domain": "frontend"}), secret.clone()).await;
    let (alice, _) = caller(store.clone(), "alice").await;
    assert_eq!(
        bridge_ids(&alice),
        ["mem-rule-m2"],
        "the reader gets the bridge: {alice}"
    );
    let (bob, bob_prompt) = caller(store.clone(), "bob").await;
    assert!(bridge_ids(&bob).is_empty(), "{bob}");
    assert!(
        !bob.to_string().contains("quarterly metric rollup"),
        "{bob}"
    );
    assert!(!bob_prompt.contains("mem-rule-m2"), "{bob_prompt}");
    let (saved, saved_prompt) = context_with_hit("mem-file-b", || {
        build_task_graph_context_public(&store, "probe", "task-1", &[0.0f32; 4], &task)
    })
    .await;
    assert!(bridge_ids(&saved).is_empty(), "{saved}");
    assert!(!saved_prompt.contains("mem-rule-m2"), "{saved_prompt}");

    // A public target reached through a restricted via node.
    let store = graph(
        json!({"domain": "frontend", "visible_to": ["alice"]}),
        public,
    )
    .await;
    let (alice, _) = caller(store.clone(), "alice").await;
    assert_eq!(bridge_ids(&alice), ["mem-rule-m2"], "{alice}");
    let (bob, bob_prompt) = caller(store.clone(), "bob").await;
    assert!(bridge_ids(&bob).is_empty(), "{bob}");
    // The via node is a search hit too, held back from bob like any row
    // he may not read; no bridge line names it either.
    assert!(
        !context_hit_ids(&bob).iter().any(|id| id == "mem-via"),
        "{bob}"
    );
    assert!(
        !bob_prompt.lines().any(|l| l.contains("-> mem-via ->")),
        "{bob_prompt}"
    );
    let (saved, saved_prompt) = context_with_hit("mem-file-b", || {
        build_task_graph_context_public(&store, "probe", "task-1", &[0.0f32; 4], &task)
    })
    .await;
    assert!(bridge_ids(&saved).is_empty(), "{saved}");
    assert!(
        !saved_prompt.lines().any(|l| l.contains("-> mem-via ->")),
        "{saved_prompt}"
    );

    // A Golden Rule left out of this reply for size is not quoted as a
    // bridge snippet either: rules arrive whole or not at all.
    let store = graph(
        json!({"domain": "frontend"}),
        json!({"domain": "data", "source": "owner", "pinned": true}),
    )
    .await;
    store
        .upsert(
            "probe",
            "golden-big",
            vec![1.0f32, 0.0, 0.0, 0.0],
            MemoryPayload {
                content: "g".repeat(7000),
                user_id: "owner".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({"pinned": true, "source": "owner"}),
            },
        )
        .await
        .expect("seed oversized rule");
    let (ctx, _) = caller(store.clone(), "alice").await;
    let shown: Vec<&str> = ctx["golden_rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("id").and_then(Value::as_str))
        .collect();
    assert!(
        !shown.contains(&"mem-rule-m2"),
        "m2 is held back for size: {ctx}"
    );
    assert!(bridge_ids(&ctx).is_empty(), "{ctx}");

    // Nor when the rules were not read at all (the read failed, or the
    // row was pinned after it): the target is checked itself.
    let (ctx, _) = context_with_hit("mem-file-b", || {
        build_task_graph_context_reusing_rules(
            &store,
            "probe",
            "task-1",
            &[0.0f32; 4],
            &task,
            "alice",
            (&[] as &[crate::traits::SearchResult], None),
        )
    })
    .await;
    assert!(bridge_ids(&ctx).is_empty(), "{ctx}");
}

/// Ids of every row a task-context reply lists as a search hit.
fn context_hit_ids(ctx: &Value) -> Vec<String> {
    ["items", "normative_memories", "structural_anchors"]
        .iter()
        .flat_map(|list| ctx[*list].as_array().cloned().unwrap_or_default())
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Builds a task context until its search returns `control`, at most five
/// times: under a full parallel test run the store can be too busy to
/// answer the search, which then yields no hits and would make every
/// "left out" check pass vacuously.
async fn context_with_hit<F, Fut>(control: &str, build: F) -> (Value, String)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = (Value, String)>,
{
    let mut out = build().await;
    for _ in 1..5 {
        if context_hit_ids(&out.0).iter().any(|id| id == control) {
            break;
        }
        out = build().await;
    }
    assert!(
        context_hit_ids(&out.0).iter().any(|id| id == control),
        "the search never returned {control}, so nothing was checked: {}",
        out.0
    );
    out
}

// A pinned row is a Golden Rule whatever its memory type, so a restricted
// pinned fact is held back from the hits like a restricted rule.
#[tokio::test]
async fn restricted_pinned_fact_does_not_leak_into_task_context_hits() {
    let store = temp_store().await;
    store.init("OnceNs").await.expect("init probe");
    store
        .upsert(
            "OnceNs",
            "secret-pinned-fact",
            vec![0.5f32; 4],
            MemoryPayload {
                content: "secret pinned fact content".to_string(),
                user_id: "owner".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({"pinned": true, "visible_to": ["alice"]}),
            },
        )
        .await
        .expect("seed restricted pinned fact");
    // A public fact proves the search ran and its hits reached the reply.
    store
        .upsert(
            "OnceNs",
            "public-plain",
            vec![0.5f32; 4],
            MemoryPayload {
                content: "secret pinned fact plain".to_string(),
                user_id: "owner".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
        )
        .await
        .expect("seed public fact");
    let payload = MemoryPayload {
        content: "secret pinned fact task".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, prompt) = context_with_hit("public-plain", || {
        build_task_graph_context_with_delivery_for_principal(
            &store,
            "OnceNs",
            "task-1",
            &[0.5f32; 4],
            &payload,
            None,
            "bob",
        )
    })
    .await;
    for list in [
        "golden_rules",
        "items",
        "normative_memories",
        "structural_anchors",
    ] {
        let ids: Vec<String> = ctx[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert!(
            !ids.iter().any(|id| id == "secret-pinned-fact"),
            "{list} leaked restricted pinned fact: {ctx}"
        );
    }
    assert!(!prompt.contains("secret pinned fact content"), "{prompt}");
}

/// A Golden Rule reaches a reply whole through the rules list, never cut
/// to a hit snippet: when the rule read found nothing (it failed), a
/// readable pinned row is still no search hit.
#[tokio::test]
async fn a_pinned_row_is_no_hit_when_the_rules_were_not_read() {
    let store = temp_store().await;
    store.init("OnceNs").await.expect("init probe");
    for (id, content, metadata) in [
        (
            "pinned-fact",
            "a pinned fact read whole or not at all",
            json!({ "pinned": true }),
        ),
        ("public-plain", "a pinned fact plain", json!({})),
    ] {
        store
            .upsert(
                "OnceNs",
                id,
                vec![0.5f32; 4],
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .expect("seed");
    }
    let payload = MemoryPayload {
        content: "a pinned fact task".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, _) = context_with_hit("public-plain", || {
        build_task_graph_context_reusing_rules(
            &store,
            "OnceNs",
            "task-1",
            &[0.5f32; 4],
            &payload,
            "bob",
            (&[] as &[crate::traits::SearchResult], None),
        )
    })
    .await;
    assert!(
        !context_hit_ids(&ctx).iter().any(|id| id == "pinned-fact"),
        "{ctx}"
    );
}

// The saved copy holds no restricted Golden Rule of any kind: a pinned
// fact in a project, a `RULE:`, `RULE (` or `Project Rule:` fact in
// `global`, and no restricted unpinned `RULE:` fact in a project either.
// A public `RULE:` fact in `global` arrives whole as a Golden Rule, not
// as a hit; a public unpinned one in a project is no Golden Rule there
// and stays a hit.
#[tokio::test]
async fn public_task_context_holds_back_every_restricted_golden_rule_kind() {
    let store = temp_store().await;
    let row = |content: &str, metadata: Value| MemoryPayload {
        content: content.to_string(),
        user_id: "owner".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    let secret = json!({ "visible_to": ["alice"] });
    let cases: [(&str, &str, &str, Value); 7] = [
        (
            "OnceNs",
            "secret-pinned",
            "secret pinned fact",
            json!({ "pinned": true, "visible_to": ["alice"] }),
        ),
        (
            "global",
            "secret-rule-colon",
            "RULE: secret colon fact",
            secret.clone(),
        ),
        (
            "global",
            "secret-rule-paren",
            "RULE (x): secret paren fact",
            secret.clone(),
        ),
        (
            "global",
            "secret-project-rule",
            "Project Rule: secret project fact",
            secret,
        ),
        (
            "global",
            "public-rule-colon",
            "RULE: public colon fact",
            json!({}),
        ),
        (
            "OnceNs",
            "secret-project-colon",
            "RULE: secret unpinned project fact",
            json!({ "visible_to": ["alice"] }),
        ),
        (
            "OnceNs",
            "public-project-colon",
            "RULE: public unpinned project fact",
            json!({}),
        ),
    ];
    // A public plain fact per namespace proves the search ran and its
    // hits reached the reply, so the checks below are not vacuous.
    for ns in ["OnceNs", "global"] {
        store.init(ns).await.expect("init");
        store
            .upsert(
                ns,
                &format!("public-plain-{ns}"),
                vec![0.5f32; 4],
                row("secret fact plain", json!({})),
            )
            .await
            .expect("seed public fact");
    }
    for (ns, id, content, metadata) in cases.iter().cloned() {
        store.init(ns).await.expect("init");
        store
            .upsert(ns, id, vec![0.5f32; 4], row(content, metadata))
            .await
            .expect("seed");
    }
    let task = MemoryPayload {
        memory_type: "task".to_string(),
        ..row("secret fact task", json!({}))
    };
    for ns in ["OnceNs", "global"] {
        let control = format!("public-plain-{ns}");
        let (ctx, prompt) = context_with_hit(&control, || {
            build_task_graph_context_public(&store, ns, "task-1", &[0.5f32; 4], &task)
        })
        .await;
        let ids: Vec<String> = ["golden_rules", "items", "normative_memories"]
            .iter()
            .flat_map(|list| ctx[*list].as_array().cloned().unwrap_or_default())
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        for (case_ns, id, content, _) in &cases {
            if !id.starts_with("secret") {
                continue;
            }
            assert!(!ids.iter().any(|i| i == id), "{ns}: {id} leaked: {ctx}");
            assert!(
                !prompt.contains(content),
                "{ns}: {case_ns}/{id} text leaked: {prompt}"
            );
        }
        let golden: Vec<String> = ctx["golden_rules"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let hits = context_hit_ids(&ctx);
        if ns == "global" {
            assert!(
                golden.iter().any(|i| i == "public-rule-colon"),
                "a public RULE: fact in global arrives as a Golden Rule: {ctx}"
            );
            assert!(
                !hits.iter().any(|i| i == "public-rule-colon"),
                "a Golden Rule is never also a hit: {ctx}"
            );
        } else {
            assert!(
                hits.iter().any(|i| i == "public-project-colon"),
                "a public unpinned RULE: fact in a project stays a hit: {ctx}"
            );
        }
    }
}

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

/// An edge names both its ends, so the task context leaves out an edge
/// whose end is a row the reader may not read; an end with no memory row
/// (a file) stays, and the listed reader keeps every edge.
#[tokio::test]
async fn related_edges_leave_out_ends_the_caller_may_not_read() {
    let store = temp_store().await;
    store.init("OnceNs").await.expect("init probe");
    let row = |content: &str, metadata: Value| MemoryPayload {
        content: content.to_string(),
        user_id: "owner".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    store
        .upsert(
            "OnceNs",
            "edge-hit",
            vec![0.5f32; 4],
            row(
                "edge probe alpha",
                json!({ "governs": ["edge-secret", "edge-global-secret", "src/open.rs"] }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "OnceNs",
            "edge-secret",
            vec![-0.5f32; 4],
            row("unrelated zzz", json!({ "visible_to": ["alice"] })),
        )
        .await
        .unwrap();
    store.init("global").await.expect("init global");
    store
        .upsert(
            "global",
            "edge-global-secret",
            vec![-0.5f32; 4],
            row("unrelated yyy", json!({ "visible_to": ["alice"] })),
        )
        .await
        .unwrap();
    let task = MemoryPayload {
        memory_type: "task".to_string(),
        ..row("edge probe alpha task", json!({}))
    };
    let targets = |ctx: &Value| -> Vec<String> {
        ctx["related_edges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["source"] == "edge-hit")
            .filter_map(|e| e["target"].as_str().map(str::to_string))
            .collect()
    };
    let for_principal = |principal: &'static str| {
        let store = store.clone();
        let task = task.clone();
        async move {
            context_with_hit("edge-hit", || {
                build_task_graph_context_with_delivery_for_principal(
                    &store,
                    "OnceNs",
                    "task-1",
                    &[0.5f32; 4],
                    &task,
                    None,
                    principal,
                )
            })
            .await
        }
    };
    let (bob, _) = for_principal("bob").await;
    assert!(targets(&bob).iter().any(|t| t == "src/open.rs"), "{bob}");
    assert!(!targets(&bob).iter().any(|t| t == "edge-secret"), "{bob}");
    assert!(
        !targets(&bob).iter().any(|t| t == "edge-global-secret"),
        "{bob}"
    );
    let (saved, _) = context_with_hit("edge-hit", || {
        build_task_graph_context_public(&store, "OnceNs", "task-1", &[0.5f32; 4], &task)
    })
    .await;
    assert!(
        !targets(&saved).iter().any(|t| t == "edge-secret"),
        "{saved}"
    );
    let (alice, _) = for_principal("alice").await;
    assert!(
        targets(&alice).iter().any(|t| t == "edge-secret"),
        "{alice}"
    );
}

/// Fifteen rows the caller may not read outrank the five readable ones, so a
/// single page of twelve held none of them: the fetch widens until five
/// readable rows are found, and no unreadable row reaches the reply.
#[tokio::test]
async fn task_context_widens_past_twelve_unreadable_hits() {
    let store = temp_store().await;
    store.init("WidenNs").await.expect("init probe");
    let q = [0.9f32, 0.3, 0.2, 0.1];
    let row = |content: String, metadata: Value| MemoryPayload {
        content,
        user_id: "owner".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    // Fifteen exact matches for the task text, all restricted to alice.
    for i in 0..15 {
        store
            .upsert(
                "WidenNs",
                &format!("restricted-{i:02}"),
                q.to_vec(),
                row(
                    format!("work with restricted snippet alpha secret item {i:02}"),
                    json!({ "visible_to": ["alice"] }),
                ),
            )
            .await
            .expect("seed restricted fact");
    }
    // Five readable rows further away by meaning than every restricted one.
    for i in 0..5 {
        store
            .upsert(
                "WidenNs",
                &format!("readable-{i}"),
                vec![0.1f32, 0.9, 0.2, 0.1 + 0.01 * i as f32],
                row(
                    format!("public readable background note number {i}"),
                    json!({}),
                ),
            )
            .await
            .expect("seed readable fact");
    }
    let payload = row("work with restricted snippet alpha".to_string(), json!({}));
    let payload = MemoryPayload {
        memory_type: "task".to_string(),
        ..payload
    };

    // The listed reader sees the page the restricted rows fill.
    let (ctx_alice, _) = context_with_hit("restricted-00", || {
        build_task_graph_context_with_delivery_for_principal(
            &store, "WidenNs", "task-1", &q, &payload, None, "alice",
        )
    })
    .await;
    let alice_ids = context_hit_ids(&ctx_alice);
    assert_eq!(
        alice_ids.len(),
        5,
        "all fifteen restricted rows outrank all five readable ones: {ctx_alice}"
    );
    assert!(
        alice_ids.iter().all(|id| id.starts_with("restricted-")),
        "the listed reader's page is the restricted rows: {alice_ids:?}"
    );

    // The non-reader gets the readable rows the widening rounds reached, and
    // no trace of a restricted one.
    let (ctx_bob, prompt_bob) = context_with_hit("readable-0", || {
        build_task_graph_context_with_delivery_for_principal(
            &store, "WidenNs", "task-1", &q, &payload, None, "bob",
        )
    })
    .await;
    let (ctx_public, prompt_public) = context_with_hit("readable-0", || {
        build_task_graph_context_public(&store, "WidenNs", "task-1", &q, &payload)
    })
    .await;
    for (ctx, prompt) in [(&ctx_bob, &prompt_bob), (&ctx_public, &prompt_public)] {
        let text = ctx.to_string();
        assert!(
            !text.contains("restricted-") && !text.contains("secret item"),
            "no restricted row reaches the reply: {ctx}"
        );
        assert!(
            !prompt.contains("restricted-") && !prompt.contains("secret item"),
            "no restricted row reaches the block: {prompt}"
        );
        let ids = context_hit_ids(ctx);
        assert_eq!(
            ids.len(),
            5,
            "the widening rounds fill the page with readable rows: {ctx}"
        );
        for i in 0..5 {
            let id = format!("readable-{i}");
            assert!(
                ids.iter().any(|hit| hit == &id),
                "every readable row reaches the reply: {ctx}"
            );
            assert!(
                prompt.contains(&id),
                "every readable row reaches the block: {prompt}"
            );
        }
    }
}
