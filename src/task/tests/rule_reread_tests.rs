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

/// With a failed re-read and no file naming the rules to keep (unparsable,
/// written before the file named its rules' sources, or absent), the file
/// is left byte for byte as it is, never written with no rules.
#[test]
fn a_failed_reread_leaves_a_file_with_no_readable_sources_untouched() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-rule", "global rule", json!({})).await;
        let collected = collect(&base).await;
        let faulty = failing_get_in(&base, "global");
        let path = session_events::active_session_path(root.path());

        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        assert!(!path.exists(), "no file is created from a failed read");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = json!({
            "namespace": NS,
            "golden_rules": ["[rule] g-rule: ALWAYS: global rule"],
        });
        for bytes in [
            serde_json::to_vec_pretty(&legacy).unwrap(),
            b"{ not json".to_vec(),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }

        // Control: a working read writes over the same legacy file.
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        assert!(stored_session(root.path())[rule_reread::GOLDEN_RULE_SOURCES_KEY].is_array());
    });
}
