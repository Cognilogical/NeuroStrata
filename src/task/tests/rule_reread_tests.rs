use super::*;

const NS: &str = "MyProj";

/// Stores a rule row: pass `{"pinned": true}` for a project Golden Rule; a
/// plain rule counts in `global` alone.
async fn put_rule(store: &Arc<dyn VectorStore>, ns: &str, id: &str, text: &str, metadata: Value) {
    let payload = MemoryPayload {
        content: format!("ALWAYS: {text}"),
        user_id: "kenton".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    let vector = StubEmbedder.embed(&payload.content).await.unwrap();
    store.upsert(ns, id, vector, payload).await.unwrap();
}

/// Runs `body` on a current-thread runtime under the project-root lock,
/// with a store holding `MyProj` and `global`, and a git checkout root.
fn with_store<F, Fut>(body: F)
where
    F: FnOnce(Arc<dyn VectorStore>, tempfile::TempDir) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // The lock is held across the whole run without holding a guard across
    // an await: the runtime runs inside it.
    let _env_guard = crate::daemon::project_root_env_test_lock();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let base = store_with_namespace(NS).await;
            base.init("global").await.ok();
            body(base, git_checkout()).await;
        });
}

async fn collect(store: &Arc<dyn VectorStore>) -> Vec<GoldenRule> {
    try_collect_golden_rules_public(store, NS).await.unwrap()
}

fn failing_get_in(base: &Arc<dyn VectorStore>, ns: &str) -> Arc<dyn VectorStore> {
    let mut faulty = FaultStore::new(base.clone());
    faulty.fail_get_many_namespace = Some(ns.to_string());
    Arc::new(faulty)
}

/// The session file's `golden_rules` list as one string.
fn file_rules(root: &std::path::Path) -> String {
    stored_session(root)["golden_rules"].to_string()
}

/// A failed `global` re-read keeps the global rules the file holds, and a
/// global rule collected since the file was written is not added: a rule
/// restricted after that collection would otherwise leak. The project
/// read works, so its fresh row is written.
#[test]
fn a_failed_global_reread_keeps_the_files_global_rules_only() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-old", "global old", json!({})).await;
        put_rule(&base, NS, "p-rule", "project v1", json!({ "pinned": true })).await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        assert!(file_rules(root.path()).contains("global old"));

        put_rule(&base, "global", "g-new", "global new", json!({})).await;
        put_rule(&base, NS, "p-rule", "project v2", json!({ "pinned": true })).await;
        let collected = collect(&base).await;
        assert!(collected.iter().any(|g| g.rule.id == "g-new"));
        let faulty = failing_get_in(&base, "global");
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;

        let rules = file_rules(root.path());
        assert!(rules.contains("global old"), "{rules}");
        assert!(!rules.contains("global new"), "{rules}");
        assert!(rules.contains("project v2"), "the refresh wrote: {rules}");
    });
}

/// A failed project re-read keeps the project rules the file holds, not one
/// collected since; the working `global` read is rechecked as usual, so a
/// global rule restricted, retired or deleted since collection is dropped.
#[test]
fn a_failed_project_reread_keeps_the_files_project_rules_and_rechecks_global() {
    with_store(|base, root| async move {
        for id in ["g-keep", "g-restricted", "g-retired", "g-deleted"] {
            put_rule(&base, "global", id, id, json!({})).await;
        }
        put_rule(&base, NS, "p-old", "project old", json!({ "pinned": true })).await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;

        put_rule(&base, NS, "p-new", "project new", json!({ "pinned": true })).await;
        let collected = collect(&base).await;
        assert_eq!(collected.len(), 6, "{collected:?}");
        put_rule(
            &base,
            "global",
            "g-restricted",
            "g-restricted",
            json!({ "visible_to": ["alice"] }),
        )
        .await;
        put_rule(
            &base,
            "global",
            "g-retired",
            "g-retired",
            json!({ "superseded_by": "g-keep" }),
        )
        .await;
        base.delete("global", "g-deleted").await.unwrap();
        let faulty = failing_get_in(&base, NS);
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;

        let rules = file_rules(root.path());
        assert!(rules.contains("ALWAYS: g-keep"), "{rules}");
        assert!(rules.contains("project old"), "{rules}");
        for gone in ["project new", "g-restricted", "g-retired", "g-deleted"] {
            assert!(!rules.contains(gone), "{gone} in {rules}");
        }
    });
}

/// A rule is re-read in the namespace it was collected from: a same-id row
/// in `global` that counts as a rule never stands in for the project's
/// pinned rule, whether the project read works or fails. The store refuses
/// a second row with an existing id, so the global twin is injected into
/// the re-read.
#[test]
fn a_same_id_row_in_another_namespace_never_replaces_a_rule() {
    with_store(|base, root| async move {
        put_rule(&base, NS, "twin", "project twin", json!({ "pinned": true })).await;
        // A collected global rule, so `global` is re-read too.
        put_rule(&base, "global", "g-rule", "global rule", json!({})).await;
        let collected = collect(&base).await;
        let (_, mut global_twin) = base.get(NS, "twin").await.unwrap().unwrap();
        global_twin.content = "ALWAYS: global twin".to_string();
        global_twin.metadata = json!({});
        let twin_store = |fail: Option<&str>| -> Arc<dyn VectorStore> {
            let mut faulty = FaultStore::new(base.clone());
            faulty.get_many_twin = Some((
                "global".to_string(),
                "twin".to_string(),
                global_twin.clone(),
            ));
            faulty.fail_get_many_namespace = fail.map(str::to_string);
            Arc::new(faulty)
        };

        refresh_active_session_file(&twin_store(None), root.path(), NS, &collected, None, None)
            .await;
        let rules = file_rules(root.path());
        assert!(rules.contains("project twin"), "{rules}");
        assert!(rules.contains("global rule"), "{rules}");
        assert!(!rules.contains("global twin"), "{rules}");

        refresh_active_session_file(
            &twin_store(Some(NS)),
            root.path(),
            NS,
            &collected,
            None,
            None,
        )
        .await;
        let rules = file_rules(root.path());
        assert!(rules.contains("project twin"), "{rules}");
        assert!(!rules.contains("global twin"), "{rules}");
    });
}

/// With a failed re-read and a file that does not say which rules it holds
/// (unparsable, written before the file named its rules' sources, or
/// absent), the file's rule fields stay as they are, never emptied, and the
/// rest of the file is still written.
#[test]
fn a_failed_reread_keeps_the_rule_fields_of_a_file_with_no_readable_sources() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-rule", "global rule", json!({})).await;
        let collected = collect(&base).await;
        let faulty = failing_get_in(&base, "global");
        let path = session_events::active_session_path(root.path());

        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        let file = stored_session(root.path());
        assert_eq!(file["namespace"], json!(NS), "{file}");
        assert!(file.get("golden_rules").is_none(), "{file}");
        assert!(file.get(rule_reread::GOLDEN_RULE_SOURCES_KEY).is_none());

        std::fs::write(&path, b"{ not json").unwrap();
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        let file = stored_session(root.path());
        assert_eq!(file["namespace"], json!(NS), "{file}");
        assert!(file.get("golden_rules").is_none(), "{file}");

        let legacy = json!({
            "namespace": NS,
            "golden_rules": ["[rule] g-rule: ALWAYS: global rule"],
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        let file = stored_session(root.path());
        assert_eq!(file["golden_rules"], legacy["golden_rules"], "{file}");
        assert!(file.get(rule_reread::GOLDEN_RULE_SOURCES_KEY).is_none());
        assert!(
            file.get("updated_at").is_some(),
            "the file was written: {file}"
        );

        // Control: a working read writes over the same legacy file.
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        assert!(stored_session(root.path())[rule_reread::GOLDEN_RULE_SOURCES_KEY].is_array());
    });
}

/// A claim whose rule re-read fails over a file from an older build still
/// records the claim: task fields, the session's entry and its attestation
/// are written, and only the rule fields stay as the file has them.
#[test]
fn a_failed_reread_still_writes_the_claim() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-rule", "global rule", json!({})).await;
        let id = create_task(&base, NS, "claim over a legacy file", 2).await;
        let (sid, agent) = ("ses-legacy", "agent-legacy");
        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        let path = session_events::active_session_path(root.path());
        let legacy = json!({
            "namespace": NS,
            "task_id": "old-task",
            "status": "in_progress",
            "golden_rules": ["[rule] g-rule: ALWAYS: global rule"],
        });
        let legacy_bytes = serde_json::to_vec_pretty(&legacy).unwrap();
        std::fs::write(&path, &legacy_bytes).unwrap();
        let (_, payload) = base.get(NS, &id).await.unwrap().unwrap();
        let collected = collect(&base).await;
        let faulty = failing_get_in(&base, "global");

        refresh_active_session_file(
            &faulty,
            root.path(),
            NS,
            &collected,
            Some((&id, &payload)),
            None,
        )
        .await;

        let file = stored_session(root.path());
        assert_eq!(file["task_id"], json!(id), "{file}");
        assert_eq!(file["sessions"][sid]["task_id"], json!(id), "{file}");
        assert!(file["session_attestation"].is_string(), "{file}");
        assert_eq!(
            serde_json::to_string(&file["golden_rules"]).unwrap(),
            serde_json::to_string(&legacy["golden_rules"]).unwrap(),
            "{file}"
        );
        assert!(file.get(rule_reread::GOLDEN_RULE_SOURCES_KEY).is_none());
    });
}

/// A failed re-read keeps a rule in the text the file holds for it: a rule
/// edited after the file was written and then restricted never reaches the
/// file through the collection taken between the two.
#[test]
fn a_failed_reread_keeps_the_text_the_file_holds() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "first text", json!({})).await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        assert!(file_rules(root.path()).contains("first text"));

        put_rule(&base, "global", "g-a", "edited text", json!({})).await;
        let collected = collect(&base).await;
        assert!(collected
            .iter()
            .any(|g| g.rule.payload.content.contains("edited text")));
        put_rule(
            &base,
            "global",
            "g-a",
            "edited text",
            json!({ "visible_to": ["alice"] }),
        )
        .await;
        let faulty = failing_get_in(&base, "global");
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;

        let file = stored_session(root.path());
        let rules = file["golden_rules"].to_string();
        assert!(rules.contains("first text"), "{rules}");
        assert!(!file.to_string().contains("edited text"), "{file}");
    });
}

/// A session file whose `golden_rule_sources` does not match its
/// `golden_rules` list (empty, blank, or naming other rules or other text)
/// does not say which rules it holds: a failed re-read keeps both fields.
#[test]
fn a_failed_reread_keeps_rules_whose_sources_do_not_match() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-rule", "global rule", json!({})).await;
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let written = stored_session(root.path());
        assert!(file_rules(root.path()).contains("global rule"));
        let entry = |ns: &str, id: &str, content: &str| json!({ "namespace": ns, "id": id, "memory_type": "rule", "content": content });
        let faulty = failing_get_in(&base, "global");
        let path = session_events::active_session_path(root.path());
        for sources in [
            json!([]),
            json!([entry("", "g-rule", "ALWAYS: global rule")]),
            json!([entry("global", " ", "ALWAYS: global rule")]),
            json!([entry("global", "g-other", "ALWAYS: global rule")]),
            json!([entry("global", "g-rule", "ALWAYS: other text")]),
        ] {
            let mut file = written.clone();
            file[rule_reread::GOLDEN_RULE_SOURCES_KEY] = sources.clone();
            std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
            refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
            let after = stored_session(root.path());
            assert_eq!(after["golden_rules"], written["golden_rules"], "{sources}");
            assert_eq!(after[rule_reread::GOLDEN_RULE_SOURCES_KEY], sources);
        }
    });
}

/// Duplicates are dropped after the re-read: a global rule with the same
/// text as the file's project rule never hides it when the global read
/// fails, and with both reads working the text is written once.
#[test]
fn a_same_text_rule_whose_read_fails_never_hides_one_that_reads() {
    with_store(|base, root| async move {
        put_rule(
            &base,
            NS,
            "z-proj",
            "shared text",
            json!({ "pinned": true }),
        )
        .await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;

        put_rule(
            &base,
            "global",
            "a-global",
            "shared text",
            json!({ "pinned": true }),
        )
        .await;
        let collected = collect(&base).await;
        let faulty = failing_get_in(&base, "global");
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        let rules = file_rules(root.path());
        assert!(
            rules.contains("[rule] z-proj: ALWAYS: shared text"),
            "{rules}"
        );

        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let rules = file_rules(root.path());
        assert_eq!(rules.matches("shared text").count(), 1, "{rules}");
    });
}

/// The same for a same-id row: a global row with the project rule's id,
/// collected beside it, never hides it when the global read fails. The store
/// refuses a second row with an existing id, so the project rule is given as
/// the namespace listing and injected into the re-read.
#[test]
fn a_same_id_rule_whose_read_fails_never_hides_one_that_reads() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "twin", "global twin", json!({})).await;
        let (_, mut project) = base.get("global", "twin").await.unwrap().unwrap();
        project.content = "ALWAYS: project twin".to_string();
        project.metadata = json!({ "pinned": true });
        let project_row = SearchResult {
            id: "twin".to_string(),
            score: 0.0,
            payload: project.clone(),
            evidence: None,
        };
        let twin_store = |fail: Option<&str>| -> Arc<dyn VectorStore> {
            let mut faulty = FaultStore::new(base.clone());
            faulty.get_many_twin = Some((NS.to_string(), "twin".to_string(), project.clone()));
            faulty.fail_get_many_namespace = fail.map(str::to_string);
            Arc::new(faulty)
        };
        let first = vec![GoldenRule {
            namespace: NS.to_string(),
            rule: project_row.clone(),
        }];
        refresh_active_session_file(&twin_store(None), root.path(), NS, &first, None, None).await;
        assert!(file_rules(root.path()).contains("project twin"));

        let collected = try_collect_golden_rules_public_with_local(
            &base,
            NS,
            Some(std::slice::from_ref(&project_row)),
        )
        .await
        .unwrap();
        refresh_active_session_file(
            &twin_store(Some("global")),
            root.path(),
            NS,
            &collected,
            None,
            None,
        )
        .await;
        let rules = file_rules(root.path());
        assert!(rules.contains("project twin"), "{rules}");
        assert!(!rules.contains("global twin"), "{rules}");
    });
}
