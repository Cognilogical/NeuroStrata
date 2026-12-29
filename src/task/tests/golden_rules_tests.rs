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
        json!([
            TASK_BLOCK_ENTRIES_HEADER,
            "  - [fact] `fact-public` (memory): Anyone may read this.",
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join("\n"))
    );
}

/// A memory entry or bridge the block cached at claim, by a cut preview,
/// goes when its row has counted as a Golden Rule since: a fact pinned
/// after the claim, a global rule, or a global fact edited to start with
/// `RULE:`. Its preview would be a cut copy of a rule (rule daae1465). An
/// unpinned rule-prefixed fact in the task's own namespace is not a Golden
/// Rule and stays. When the `global` check fails, the ids it would decide
/// count as rules; when the first read fails, every entry and bridge goes.
#[tokio::test]
async fn task_block_drops_a_cached_preview_of_a_row_that_became_a_rule() {
    use crate::guard::testkit::MockStore;

    let mock = Arc::new(MockStore::new());
    let store: Arc<dyn VectorStore> = mock.clone();
    let row = |memory_type: &str, content: &str, metadata: Value| MemoryPayload {
        content: content.to_string(),
        user_id: "kenton".to_string(),
        memory_type: memory_type.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    for (ns, id, payload) in [
        (
            "probe",
            "fact-pinned-later",
            row(
                "fact",
                "Deploys go through the script, except hotfixes.",
                json!({ "pinned": true }),
            ),
        ),
        (
            "global",
            "fact-now-global-rule",
            row("fact", "RULE: never push without the gate.", json!({})),
        ),
        (
            "global",
            "rule-global",
            row("rule", "Every change gets a test first.", json!({})),
        ),
        (
            "probe",
            "fact-plain",
            row("fact", "The script lives in tools.", json!({})),
        ),
        (
            "probe",
            "fact-rule-prefixed-here",
            row("fact", "RULE: local note.", json!({})),
        ),
    ] {
        store.upsert(ns, id, vec![0.1; 4], payload).await.unwrap();
    }
    let block = [
        "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
        TASK_BLOCK_ENTRIES_HEADER,
        "  - [fact] `fact-pinned-later` (memory): Deploys go through the script, ...",
        "  - [fact] `fact-now-global-rule` (memory): RULE: never push ...",
        "  - [rule] `rule-global` (memory): Every change gets ...",
        "  - [fact] `fact-plain` (memory): The script lives in tools.",
        "  - [fact] `fact-rule-prefixed-here` (memory): RULE: local note.",
        TASK_BLOCK_BRIDGES_HEADER,
        "  - fact-plain -> src/a.rs -> fact-pinned-later",
        "  - fact-plain -> src/a.rs -> fact-rule-prefixed-here",
        "- Mandatory Graph-First Lookup Rule: ...",
    ]
    .join("\n");
    let mut task = row(
        "task",
        "task",
        json!({ "task": { "status": "in_progress" } }),
    );
    task.metadata["task"]["subagent_prompt_injection"] = json!(block);

    let current = task_payload_without_retired_entries(&store, "probe", &task).await;
    assert_eq!(
        current.metadata["task"]["subagent_prompt_injection"],
        json!([
            "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
            TASK_BLOCK_ENTRIES_HEADER,
            "  - [fact] `fact-plain` (memory): The script lives in tools.",
            "  - [fact] `fact-rule-prefixed-here` (memory): RULE: local note.",
            TASK_BLOCK_BRIDGES_HEADER,
            "  - fact-plain -> src/a.rs -> fact-rule-prefixed-here",
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join("\n")),
        "a row that became a rule leaves the entries and the bridges"
    );

    // The `global` check fails: the ids it would decide count as rules,
    // and one line says they could not be checked.
    mock.set_get_many_fails_for(Some(&["global"]));
    let current = task_payload_without_retired_entries(&store, "probe", &task).await;
    assert_eq!(
        current.metadata["task"]["subagent_prompt_injection"],
        json!([
            "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
            TASK_BLOCK_ENTRIES_HEADER,
            TASK_BLOCK_UNCHECKED_LINE,
            "  - [fact] `fact-plain` (memory): The script lives in tools.",
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join("\n")),
        "a failed global check keeps no preview it could not clear, and says so"
    );

    // The first read fails: no entry or bridge can be checked, so all go.
    mock.set_get_many_fails_for(Some(&["probe", "global"]));
    let current = task_payload_without_retired_entries(&store, "probe", &task).await;
    assert_eq!(
        current.metadata["task"]["subagent_prompt_injection"],
        json!([
            "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
            TASK_BLOCK_ENTRIES_HEADER,
            TASK_BLOCK_UNCHECKED_LINE,
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join("\n")),
        "a failed first read keeps no cached preview"
    );
}

/// A rule, or a pinned row (a Golden Rule), is never cut in the nudge: an
/// exception past the preview length still reaches the agent (rule
/// daae1465).
#[tokio::test]
async fn ruling_nudge_quotes_a_rule_and_a_pinned_fact_whole() {
    let head = format!(
        "Wait for fork CI to pass before sending a PR upstream {}",
        "a".repeat(120)
    );
    let note = "Owner: no need to wait for fork CI; builds are slow";

    // An unpinned rule: whole because it is a rule.
    let store = store_with_namespace("MyProj").await;
    let rule = format!("{head}, except for docs-only changes.");
    let rule_id = seed_ruling_row(&store, "MyProj", "rule", &rule, json!({})).await;
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        None,
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    let nudge = ruling_nudge("t-1", Some(note), Some(&rows));
    let nudge = nudge.as_str().expect("a nudge");
    assert!(nudge.contains(&rule_id), "{nudge}");
    assert!(
        nudge.contains("except for docs-only changes."),
        "an unpinned rule is quoted whole: {nudge}"
    );

    // A pinned fact: whole because it counts as a Golden Rule.
    let store = store_with_namespace("MyProj").await;
    let fact = format!("{head}, except on release branches.");
    let fact_id = seed_ruling_row(&store, "MyProj", "fact", &fact, json!({ "pinned": true })).await;
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        None,
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    let nudge = ruling_nudge("t-1", Some(note), Some(&rows));
    let nudge = nudge.as_str().expect("a nudge");
    assert!(nudge.contains(&fact_id), "{nudge}");
    assert!(
        nudge.contains("except on release branches."),
        "a pinned fact counts as a Golden Rule and is quoted whole: {nudge}"
    );
}

/// The snapshot is the complete source of rules: a failed read of the
/// global rules is named in the section, never passed off as a full list.
#[tokio::test]
async fn snapshot_rules_name_a_failed_global_read() {
    let store = store_with_namespace("MyProj").await;
    let pinned = SearchResult {
        id: "pinned-1".to_string(),
        score: 1.0,
        payload: MemoryPayload {
            content: "Run the parser tests before a push.".to_string(),
            user_id: "kenton".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "pinned": true }),
        },
        evidence: None,
    };
    let local = [pinned];
    let (rules, failure) =
        collect_golden_rules_for_principal_noting_failure(&store, "MyProj", Some(&local), "admin")
            .await;
    assert_eq!(rules.len(), 1);
    assert!(failure.is_none());

    let mut faulty = FaultStore::new(store.clone());
    faulty.fail_list = true;
    let faulty: Arc<dyn VectorStore> = Arc::new(faulty);
    let (rules, failure) =
        collect_golden_rules_for_principal_noting_failure(&faulty, "MyProj", Some(&local), "admin")
            .await;
    assert_eq!(rules.len(), 1, "the project's own rules still come back");
    let note = failure.expect("the failed global read is named");
    assert!(note.contains("global rules"), "{note}");
    let section = format_golden_rules_section_noting(&rules, Some(&note));
    assert!(
        section.contains("Run the parser tests before a push."),
        "{section}"
    );
    assert!(section.contains("could not be read"), "{section}");
    // With no rule at all the section still says what failed.
    let empty = format_golden_rules_section_noting(&[], Some(&note));
    assert!(empty.starts_with("### Golden Rules"), "{empty}");
    assert!(empty.contains("could not be read"), "{empty}");
}

#[tokio::test]
async fn a_legacy_global_rule_never_arrives_as_a_search_snippet() {
    let store = temp_store().await;
    store.init("global").await.expect("create the schema");
    let content = format!(
        "RULE: release through the signed pipeline {}",
        "x".repeat(400)
    );
    let vector = StubEmbedder.embed(&content).await.unwrap();
    store
        .upsert(
            "global",
            "legacy-rule-fact",
            vector.clone(),
            MemoryPayload {
                content: content.clone(),
                user_id: "alice".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "visible_to": ["alice"] }),
            },
        )
        .await
        .expect("seed the legacy rule");
    let payload = MemoryPayload {
        content: content.clone(),
        user_id: "kenton".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, prompt) = build_task_graph_context_reusing_rules(
        &store,
        "global",
        "task-1",
        &vector,
        &payload,
        "kenton",
        (&[], None),
    )
    .await;
    assert!(!prompt.contains("legacy-rule-fact"), "{prompt}");
    assert!(!ctx.to_string().contains("legacy-rule-fact"), "{ctx}");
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
            (&[], None),
        )
    })
    .await;
    assert!(bridge_ids(&ctx).is_empty(), "{ctx}");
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

/// A restricted bridge target is omitted from conceptual_bridges, the
/// caller prompt, and the public saved block for non-readers (#958);
/// the owner still gets the bridge.
#[tokio::test]
async fn restricted_bridge_target_does_not_leak_to_non_readers() {
    let store = store_with_namespace("probe").await;
    async fn put(
        store: &Arc<dyn VectorStore>,
        id: &str,
        vector: Vec<f32>,
        content: &str,
        memory_type: &str,
        location: &str,
        metadata: Value,
    ) {
        store
            .upsert(
                "probe",
                id,
                vector,
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: memory_type.to_string(),
                    agent_name: None,
                    location: location.to_string(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .unwrap();
    }

    put(
        &store,
        "mem-rule-m1",
        vec![0.0; 4],
        "Daemon caller path check required on ingest",
        "rule",
        "src/server.rs",
        json!({"domain": "backend", "governs": ["src/server.rs"], "source": "owner 2026-11-07"}),
    )
    .await;
    put(
        &store,
        "mem-rule-m2",
        vec![1.0, 0.0, 0.0, 0.0],
        "quarterly metric rollup is archived",
        "rule",
        "src/data.rs",
        json!({
            "domain": "data",
            "source": "owner 2026-11-07",
            "visible_to": ["alice"]
        }),
    )
    .await;
    for i in 1..=2 {
        put(
            &store,
            &format!("zz-filler-{i}"),
            vec![0.0; 4],
            &format!("filler row {i}"),
            "code_ast",
            &format!("src/filler_{i}.rs"),
            json!({}),
        )
        .await;
    }
    put(
        &store,
        "mem-file-b",
        vec![0.0; 4],
        "bundled harness adapter",
        "code_ast",
        "plugins/core/index.ts",
        json!({"domain": "frontend"}),
    )
    .await;
    put(
        &store,
        "mem-via",
        vec![0.0; 4],
        "adapter entry point",
        "code_ast",
        "plugins/core/index.ts#fn:main",
        json!({"domain": "frontend"}),
    )
    .await;

    let edge = |rel: &str, a: &str, b: &str| {
        format!(
                "MERGE (a:Memory {{id: '{a}'}}), (b:Memory {{id: '{b}'}}) MERGE (a)-[r:{rel} {{source: 'test', valid_from: 0, valid_to: 0, generation: 0, extractor: 'test', evidence_id: 'e', origin: 'local'}}]->(b)"
            )
    };
    let ladybug = VectorStore::as_any(&*store)
        .downcast_ref::<LadybugStore>()
        .expect("test store is a LadybugStore");
    for (rel, a, b) in [
        ("DEPENDS_ON", "mem-file-b", "mem-via"),
        ("RELATES_TO", "mem-via", "mem-rule-m2"),
    ] {
        ladybug
            .with_conn(move |conn| {
                conn.query(&edge(rel, a, b))?;
                Ok(())
            })
            .await
            .expect("seed bridge edge");
    }

    let payload = MemoryPayload {
        content: "review the harness adapter and its restricted policy".to_string(),
        user_id: "kenton".to_string(),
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
            .filter_map(|b| b["id"].as_str().map(str::to_string))
            .collect()
    };

    let (ctx_bob, prompt_bob) = build_task_graph_context_with_delivery_for_principal(
        &store,
        "probe",
        "task-1",
        &[0.0f32; 4],
        &payload,
        None,
        "bob",
    )
    .await;
    assert!(
        !bridge_ids(&ctx_bob).iter().any(|id| id == "mem-rule-m2"),
        "bob must not see the restricted bridge target: {ctx_bob}"
    );
    assert!(!prompt_bob.contains("mem-rule-m2"), "{prompt_bob}");
    assert!(
        !prompt_bob.contains("quarterly metric rollup"),
        "{prompt_bob}"
    );

    let (ctx_owner, prompt_owner) = build_task_graph_context_with_delivery_for_principal(
        &store,
        "probe",
        "task-1",
        &[0.0f32; 4],
        &payload,
        None,
        "kenton",
    )
    .await;
    assert!(
        bridge_ids(&ctx_owner).iter().any(|id| id == "mem-rule-m2"),
        "owner keeps the bridge: {ctx_owner}"
    );
    assert!(prompt_owner.contains("mem-rule-m2"), "{prompt_owner}");

    let (ctx_public, prompt_public) =
        build_task_graph_context_public(&store, "probe", "task-1", &[0.0f32; 4], &payload).await;
    assert!(
        !bridge_ids(&ctx_public).iter().any(|id| id == "mem-rule-m2"),
        "the saved public block must omit the restricted bridge: {ctx_public}"
    );
    assert!(!prompt_public.contains("mem-rule-m2"), "{prompt_public}");
}

/// A row is sent again when a field the agent reads changed, the text
/// unchanged.
#[tokio::test]
async fn a_deprecated_or_moved_memory_is_sent_again() {
    let store = once_store().await;
    let ledger = started_ledger();
    const SESSION: &str = "s1";
    let main = json!({"session_id": SESSION});
    once_call(&store, &ledger, None, main.clone()).await;
    let read = store.get("OnceNs", "fact-1").await.unwrap().unwrap();
    let (vector, mut row) = read;
    row.location = "src/moved.rs".to_string();
    let moved = row.clone();
    row.metadata["refs"] = json!([{"file": "src/moved.rs", "symbol": "run"}]);
    let renamed = row.clone();
    row.metadata["deprecation"] = json!({"status": "deprecated", "reason": "replaced"});
    for (changed, field, shows) in [
        (moved, "location", "src/moved.rs"),
        (renamed, "refs", "run"),
        (row, "deprecation_banner", "replaced"),
    ] {
        store
            .upsert("OnceNs", "fact-1", vector.clone(), changed)
            .await
            .unwrap();
        let reply = once_call(&store, &ledger, None, main.clone()).await;
        assert_eq!(sent_and_held(&reply), (vec!["fact-1"], vec!["rule-1"]));
        let sent = sent_row(&reply, "fact-1");
        assert!(sent[field].to_string().contains(shows), "{field}: {sent}");
        let reply = once_call(&store, &ledger, None, main.clone()).await;
        assert_eq!(sent_and_held(&reply), (vec![], BOTH.to_vec()));
    }
}

/// An unchanged short delivery holds the full row; a full row is sent
/// again when its metadata or content changed, and not because it was
/// read.
#[tokio::test]
async fn a_full_row_is_sent_once_per_metadata() {
    let store = once_store().await;
    let ledger = started_ledger();
    const SESSION: &str = "s1";
    let short = json!({"session_id": SESSION});
    let full = json!({"session_id": SESSION, "include_metadata": true});
    once_call(&store, &ledger, None, short.clone()).await;
    let reply = once_call(&store, &ledger, None, full.clone()).await;
    // F2/N2 (review 6319247073): a mode switch is not a change. The rows
    // were delivered short and nothing changed, so the full call holds
    // them instead of delivering them twice.
    assert_eq!(sent_and_held(&reply), (vec![], BOTH.to_vec()));

    for id in BOTH {
        store.increment_access_count("OnceNs", id).await.unwrap();
    }
    let reply = once_call(&store, &ledger, None, full.clone()).await;
    assert_eq!(sent_and_held(&reply), (vec![], BOTH.to_vec()));

    let (vector, mut row) = store.get("OnceNs", "fact-1").await.unwrap().unwrap();
    row.metadata["scope"] = json!("moved");
    store.upsert("OnceNs", "fact-1", vector, row).await.unwrap();
    let reply = once_call(&store, &ledger, None, full.clone()).await;
    assert_eq!(sent_and_held(&reply), (vec!["fact-1"], vec!["rule-1"]));
    let sent = sent_row(&reply, "fact-1");
    assert_eq!(sent["metadata"]["scope"], json!("moved"), "{sent}");
    // The same change on a Golden Rule resends it once, whole, with its
    // metadata; the unchanged fact stays held.
    let (vector, mut row) = store.get("OnceNs", "rule-1").await.unwrap().unwrap();
    row.metadata["scope"] = json!("moved");
    store.upsert("OnceNs", "rule-1", vector, row).await.unwrap();
    let reply = once_call(&store, &ledger, None, full).await;
    let (sent, held) = sent_and_held(&reply);
    assert_eq!(sent, vec!["rule-1"]);
    assert_eq!(held, vec!["fact-1"]);
    assert_eq!(
        sent_row(&reply, "rule-1")["metadata"]["pinned"],
        json!(true)
    );
    // A short row repeats what the full one said.
    let reply = once_call(&store, &ledger, None, short).await;
    assert_eq!(sent_and_held(&reply), (vec![], BOTH.to_vec()));
}

#[tokio::test]
async fn golden_rules_survive_graph_expansion_budget() {
    let store = temp_store().await;
    store.init("probe").await.expect("init probe");
    // Golden rule.
    store
        .upsert(
            "probe",
            "golden-1",
            vec![0.5f32; 4],
            MemoryPayload {
                content: "Never use unwrap in production code paths.".to_string(),
                user_id: "owner".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({"pinned": true, "access_count": 0}),
            },
        )
        .await
        .expect("seed golden");
    // Bloat structural memories.
    for i in 0..5 {
        store
            .upsert(
                "probe",
                &format!("struct-{}", i),
                vec![0.5f32; 4],
                MemoryPayload {
                    content: "x".repeat(2000),
                    user_id: "owner".to_string(),
                    memory_type: "code_ast".to_string(),
                    agent_name: None,
                    location: format!("src/file{}.rs", i),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
            )
            .await
            .expect("seed struct");
    }
    let payload = MemoryPayload {
        content: "implement feature x".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, prompt) =
        build_task_graph_context(&store, "probe", "task-1", &[0.5f32; 4], &payload).await;
    assert!(
        prompt.chars().count() <= 3500,
        "prompt too long: {}",
        prompt.chars().count()
    );
    assert!(
        prompt.contains("golden-1"),
        "golden rule must survive truncation: {prompt}"
    );
    let golden = ctx["golden_rules"].as_array().expect("golden_rules");
    assert!(!golden.is_empty(), "golden_rules must remain present");
}

// Task 13 P1-9: a 2,500-char goal + many golden rules: the goal is cut,
// every Golden Rule arrives whole (the block goes to a blank subagent),
// and the rules alone may take the prompt past 3,500 chars.
#[tokio::test]
async fn subagent_prompt_cuts_a_long_goal_but_no_golden_rule() {
    let store = temp_store().await;
    store.init("probe").await.expect("init probe");
    let mut ids = Vec::new();
    for i in 0..15 {
        let id = format!("golden-{i}");
        ids.push(id.clone());
        store
            .upsert(
                "probe",
                &id,
                vec![0.5f32; 4],
                MemoryPayload {
                    content: format!("rule {i}: {}", "g".repeat(200)),
                    user_id: "owner".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({"pinned": true, "access_count": 0}),
                },
            )
            .await
            .expect("seed golden");
    }
    let payload = MemoryPayload {
        content: "G".repeat(2500),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, prompt) =
        build_task_graph_context(&store, "probe", "task-bound", &[0.5f32; 4], &payload).await;
    assert!(!prompt.contains(&"G".repeat(241)), "the goal is cut");
    assert!(prompt.chars().count() > 3500, "{prompt}");
    for (i, id) in ids.iter().enumerate() {
        let whole = format!("rule {i}: {}", "g".repeat(200));
        assert!(
            prompt.contains(&format!("`{id}`: {whole}")),
            "golden rule {id} was cut or dropped"
        );
    }
    // The stateless context carries them whole as well.
    for row in ctx["golden_rules"].as_array().expect("golden_rules") {
        let snippet = row["snippet"].as_str().unwrap();
        assert!(snippet.ends_with(&"g".repeat(200)), "{snippet}");
    }
}

#[tokio::test]
async fn restricted_rule_does_not_leak_into_task_context_hits() {
    let store = temp_store().await;
    store.init("OnceNs").await.expect("init probe");
    store
        .upsert(
            "OnceNs",
            "public-fact",
            vec![0.5f32; 4],
            MemoryPayload {
                content: "public fact".to_string(),
                user_id: "owner".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
        )
        .await
        .expect("seed fact");
    store
        .upsert(
            "OnceNs",
            "secret-rule",
            vec![0.5f32; 4],
            MemoryPayload {
                content: "secret rule content".to_string(),
                user_id: "owner".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({"pinned": true, "visible_to": ["alice"]}),
            },
        )
        .await
        .expect("seed restricted rule");
    let payload = MemoryPayload {
        content: "secret rule task".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, prompt) = build_task_graph_context_with_delivery_for_principal(
        &store,
        "OnceNs",
        "task-1",
        &[0.5f32; 4],
        &payload,
        None,
        "bob",
    )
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
            !ids.iter().any(|id| id == "secret-rule"),
            "{list} leaked restricted rule: {ctx}"
        );
    }
    assert!(!prompt.contains("secret-rule"), "{prompt}");
    assert!(!prompt.contains("secret rule content"), "{prompt}");
}

/// Ids of every row a task-context reply lists as a search hit.
pub(super) fn context_hit_ids(ctx: &Value) -> Vec<String> {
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
pub(super) async fn context_with_hit<F, Fut>(control: &str, build: F) -> (Value, String)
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

/// Same-id ordinary global fact must not promote an unpinned project rule to golden.
#[tokio::test]
async fn task_payload_keeps_entry_when_global_same_id_fact_is_not_golden() {
    use crate::guard::testkit::MockStore;
    let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
    store.init("probe").await.unwrap();
    store.init("global").await.unwrap();
    let p = |t: &str, c: &str, m: Value| MemoryPayload {
        content: c.into(),
        user_id: "kenton".into(),
        memory_type: t.into(),
        agent_name: None,
        location: "src/a.rs".into(),
        location_lines: String::new(),
        metadata: m,
    };
    store
        .upsert(
            "probe",
            "shared-id",
            vec![0.1; 4],
            p("rule", "project rule", json!({"source":"owner 2026-11-07"})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "global",
            "shared-id",
            vec![0.2; 4],
            p("fact", "ordinary global fact", json!({})),
        )
        .await
        .unwrap();
    let block = [
        "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
        TASK_BLOCK_ENTRIES_HEADER,
        "  - [rule] `shared-id` (src/a.rs): project rule entry",
        TASK_BLOCK_BRIDGES_HEADER,
        "  - shared-id -> src/a.rs -> other-id",
        "- Mandatory Graph-First Lookup Rule: ...",
    ]
    .join("\n");
    let mut task = p("task", "", json!({"task":{"status":"in_progress"}}));
    task.metadata["task"]["subagent_prompt_injection"] = json!(block);
    assert_eq!(
        task_payload_without_retired_entries(&store, "probe", &task)
            .await
            .metadata["task"]["subagent_prompt_injection"],
        json!(block)
    );
}

/// task_list rebuilds every in-progress block it returns. A stored block
/// that names the goal but lacks the standard header (an imported or old
/// task) is not passed on as is: its rules may be stale (g81j).
#[tokio::test]
async fn task_list_rebuilds_a_cached_block_without_the_header() {
    let store = store_with_namespace("MyProj").await;
    store
        .upsert(
            "MyProj",
            "rule-current",
            StubEmbedder
                .embed("ALWAYS: the current public rule")
                .await
                .unwrap(),
            MemoryPayload {
                content: "ALWAYS: the current public rule".to_string(),
                user_id: "owner".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "pinned": true }),
            },
        )
        .await
        .expect("seed rule");
    let id = create_task(&store, "MyProj", "fix the gate", 2).await;
    let (assignee, session) = ("agent", "s1");
    handle_task_claim(
        json!({ "namespace": "MyProj", "id": id, "assignee": assignee, "session_id": session }),
        store.clone(),
    )
    .await;
    let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
    let stale = [
        format!("- Namespace: `MyProj` | Task ID: `{id}` | Goal: fix the gate"),
        "  - [GOLDEN rule] `rule-stale`: ALWAYS: the stale old rule".to_string(),
        "- Old instructions: do something else".to_string(),
    ]
    .join("\n");
    payload.metadata["task"]["subagent_prompt_injection"] = json!(stale);
    store.upsert("MyProj", &id, vector, payload).await.unwrap();

    let listed: Value = serde_json::from_str(
        &handle_task_list(
            json!({ "namespace": "MyProj", "status": "in_progress", "include_prompt_injection": true }),
            store.clone(),
        )
        .await,
    )
    .unwrap();
    let block = listed["tasks"][0]["subagent_prompt_injection"]
        .as_str()
        .expect("a block");
    assert!(
        block.starts_with("### NeuroStrata Task & Graph Context"),
        "{block}"
    );
    assert!(block.contains("ALWAYS: the current public rule"), "{block}");
    assert!(!block.contains("the stale old rule"), "{block}");
    assert!(!block.contains("Old instructions"), "{block}");
}

/// A listing that returns briefs says whether the Golden Rules read failed,
/// so a launch does not take a failed read for "no rules".
#[tokio::test]
async fn task_list_with_briefs_says_whether_the_rules_read_failed() {
    async fn listed(store: &Arc<dyn VectorStore>, include: bool) -> Value {
        let args = json!({
            "namespace": "MyProj",
            "status": "in_progress",
            "include_prompt_injection": include
        });
        serde_json::from_str(&handle_task_list(args, store.clone()).await).expect("json reply")
    }
    let failing = |store: &Arc<dyn VectorStore>, namespace: &str| -> Arc<dyn VectorStore> {
        let mut faulty = FaultStore::new(store.clone());
        faulty.fail_list_namespace = Some(namespace.to_string());
        Arc::new(faulty)
    };

    let store = store_with_namespace("MyProj").await;
    // No task in progress: the rules prompt is the brief then.
    let none = listed(&store, true).await;
    assert_eq!(none["golden_rules_read_failed"], json!(false), "{none}");
    let unread = listed(&failing(&store, "global"), true).await;
    assert_eq!(unread["golden_rules_read_failed"], json!(true), "{unread}");

    let rule = "ALWAYS: read the rules first";
    store
        .upsert(
            "MyProj",
            "rule-pinned",
            StubEmbedder.embed(rule).await.unwrap(),
            MemoryPayload {
                content: rule.to_string(),
                user_id: "owner".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "pinned": true }),
            },
        )
        .await
        .expect("seed rule");
    let id = create_task(&store, "MyProj", "fix the gate", 2).await;
    claim_from(&store, &id, "s1", git_checkout().path()).await;
    let some = listed(&store, true).await;
    assert_eq!(some["golden_rules_read_failed"], json!(false), "{some}");
    // A partial read is a failed one: the rules that were read still come.
    let partial = listed(&failing(&store, "global"), true).await;
    assert_eq!(
        partial["golden_rules_read_failed"],
        json!(true),
        "{partial}"
    );
    let brief = partial["tasks"][0]["subagent_prompt_injection"]
        .as_str()
        .expect("a brief");
    assert!(brief.contains(rule), "{brief}");

    for store in [store.clone(), failing(&store, "global")] {
        let lean = listed(&store, false).await;
        assert_eq!(lean["count"], json!(1), "{lean}");
        assert!(lean.get("golden_rules_read_failed").is_none(), "{lean}");
    }
}

/// The listing also says a failed read of the project's own pinned rules. A
/// rule the caller may not read is no failure: it is left out, unsaid.
#[tokio::test]
async fn task_list_tells_a_failed_project_read_from_a_rule_the_caller_may_not_read() {
    let store = store_with_namespace("MyProj").await;
    let rows = [
        (
            "rule-open",
            "ALWAYS: read the rules first",
            json!({ "pinned": true }),
        ),
        (
            "rule-secret",
            "ALWAYS: only alice knows this",
            json!({ "pinned": true, "visible_to": ["alice"] }),
        ),
    ];
    for (id, content, metadata) in rows {
        store
            .upsert(
                "MyProj",
                id,
                StubEmbedder.embed(content).await.unwrap(),
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .expect("seed rule");
    }
    let id = create_task(&store, "MyProj", "fix the gate", 2).await;
    claim_from(&store, &id, "s1", git_checkout().path()).await;
    let listed = |principal: &'static str, store: Arc<dyn VectorStore>| async move {
        let args = json!({
            "namespace": "MyProj",
            "status": "in_progress",
            "include_prompt_injection": true
        });
        let reply = crate::server::with_authenticated_principal_for_test(
            principal,
            handle_task_list(args, store),
        )
        .await;
        serde_json::from_str::<Value>(&reply).expect("json reply")
    };

    for (principal, sees_secret) in [("alice", true), ("bob", false)] {
        let reply = listed(principal, store.clone()).await;
        assert_eq!(reply["golden_rules_read_failed"], json!(false), "{reply}");
        for brief in [
            &reply["tasks"][0]["subagent_prompt_injection"],
            &reply["golden_rules_prompt"],
        ] {
            let brief = brief.as_str().expect("a brief");
            assert!(brief.contains("read the rules first"), "{brief}");
            assert_eq!(
                brief.contains("only alice knows this"),
                sees_secret,
                "{principal}: {brief}"
            );
            assert_eq!(
                brief.contains("rule-secret"),
                sees_secret,
                "{principal}: {brief}"
            );
        }
    }

    let mut faulty = FaultStore::new(store.clone());
    faulty.fail_pinned_namespace = Some("MyProj".to_string());
    let reply = listed("bob", Arc::new(faulty)).await;
    assert_eq!(reply["count"], json!(1), "{reply}");
    assert_eq!(reply["golden_rules_read_failed"], json!(true), "{reply}");
}
