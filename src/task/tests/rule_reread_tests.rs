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

/// Stores a row of any memory type with `content` as given.
async fn put_row(
    store: &Arc<dyn VectorStore>,
    ns: &str,
    id: &str,
    memory_type: &str,
    content: &str,
    metadata: Value,
) {
    let payload = MemoryPayload {
        content: content.to_string(),
        user_id: "kenton".to_string(),
        memory_type: memory_type.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    let vector = StubEmbedder.embed(&payload.content).await.unwrap();
    store.upsert(ns, id, vector, payload).await.unwrap();
}

/// The session file's `golden_rules` and `golden_rule_sources` as written.
fn rule_fields(root: &std::path::Path) -> (String, String) {
    let file = stored_session(root);
    (
        serde_json::to_string(&file["golden_rules"]).unwrap(),
        serde_json::to_string(&file[rule_reread::GOLDEN_RULE_SOURCES_KEY]).unwrap(),
    )
}

/// Asserts every source's `line` is its own rule's line and every line but
/// a closing notice is claimed once.
fn assert_sources_match(file: &Value) {
    let lines = file["golden_rules"].as_array().expect("golden_rules");
    let sources = file[rule_reread::GOLDEN_RULE_SOURCES_KEY]
        .as_array()
        .expect("sources");
    let mut claimed = vec![false; lines.len()];
    for s in sources {
        if let Some(line) = s["line"].as_u64() {
            let line = usize::try_from(line).unwrap();
            let (id, ty) = (s["id"].as_str().unwrap(), s["type"].as_str().unwrap());
            assert!(
                lines[line]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("[{ty}] {id}: ")),
                "{file}"
            );
            assert!(!std::mem::replace(&mut claimed[line], true), "{file}");
        }
    }
    for (i, c) in claimed.iter().enumerate() {
        assert!(
            *c || (i + 1 == lines.len() && lines[i].as_str().unwrap().starts_with("(+")),
            "line {i} unclaimed: {file}"
        );
    }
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

/// A failed `global` re-read keeps the file's rule fields byte for byte:
/// a rule collected since the file was written is never added (global or
/// project), and a project rule whose read works and whose text changed
/// keeps the line the file holds.
#[test]
fn a_failed_global_reread_keeps_the_files_lines_byte_for_byte() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-old", "global old", json!({})).await;
        put_rule(&base, NS, "p-rule", "project v1", json!({ "pinned": true })).await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        let before = rule_fields(root.path());
        assert!(before.0.contains("global old") && before.0.contains("project v1"));
        assert_sources_match(&stored_session(root.path()));

        put_rule(&base, "global", "g-new", "global new", json!({})).await;
        put_rule(&base, NS, "p-rule", "project v2", json!({ "pinned": true })).await;
        put_rule(&base, NS, "p-new", "project new", json!({ "pinned": true })).await;
        let collected = collect(&base).await;
        assert!(collected.iter().any(|g| g.rule.id == "g-new"));
        assert!(collected.iter().any(|g| g.rule.id == "p-new"));
        let faulty = failing_get_in(&base, "global");
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;

        assert_eq!(rule_fields(root.path()), before);
    });
}

/// A working project read drops the file's project rules that are no longer
/// public Golden Rules (restricted, unpinned, deleted, or gone from the
/// collection), with their sources; the lines of the failed `global` read
/// stay as written, a restricted one included.
#[test]
fn a_working_project_read_drops_project_lines_while_failed_global_lines_stay() {
    with_store(|base, root| async move {
        for id in ["g-a", "g-b"] {
            put_rule(&base, "global", id, id, json!({})).await;
        }
        for id in [
            "p-keep",
            "p-restricted",
            "p-unpinned",
            "p-deleted",
            "p-gone",
        ] {
            put_rule(&base, NS, id, id, json!({ "pinned": true })).await;
        }
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        let before = stored_session(root.path());
        assert_eq!(before["golden_rules"].as_array().unwrap().len(), 7);

        put_rule(&base, NS, "p-gone", "p-gone", json!({})).await;
        let collected = collect(&base).await;
        put_rule(
            &base,
            NS,
            "p-restricted",
            "p-restricted",
            json!({ "pinned": true, "visible_to": ["alice"] }),
        )
        .await;
        put_rule(&base, NS, "p-unpinned", "p-unpinned", json!({})).await;
        base.delete(NS, "p-deleted").await.unwrap();
        put_rule(
            &base,
            "global",
            "g-b",
            "g-b",
            json!({ "visible_to": ["alice"] }),
        )
        .await;
        let faulty = failing_get_in(&base, "global");
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;

        let after = stored_session(root.path());
        let expected: Vec<Value> = before["golden_rules"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|line| {
                let line = line.as_str().unwrap();
                ["p-restricted", "p-unpinned", "p-deleted", "p-gone"]
                    .iter()
                    .all(|gone| !line.contains(&format!("] {gone}: ")))
            })
            .cloned()
            .collect();
        assert_eq!(after["golden_rules"], json!(expected), "{after}");
        assert!(after["golden_rules"].to_string().contains("ALWAYS: g-b"));
        let ids: Vec<&str> = after[rule_reread::GOLDEN_RULE_SOURCES_KEY]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 3, "{after}");
        for id in ["g-a", "g-b", "p-keep"] {
            assert!(ids.contains(&id), "{after}");
        }
        assert_sources_match(&after);
    });
}

/// A failed read never requalifies the file's old text with a newer row: a
/// global pinned fact edited into an unpinned `RULE:` fact still qualifies,
/// and the failed `global` read keeps the old line as written.
#[test]
fn a_failed_reread_never_requalifies_the_files_old_text() {
    with_store(|base, root| async move {
        put_row(
            &base,
            "global",
            "g-fact",
            "fact",
            "Always test",
            json!({ "pinned": true }),
        )
        .await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        let before = rule_fields(root.path());
        assert!(
            before.0.contains("[fact] g-fact: Always test"),
            "{before:?}"
        );

        put_row(
            &base,
            "global",
            "g-fact",
            "fact",
            "RULE: Always test",
            json!({}),
        )
        .await;
        let collected = collect(&base).await;
        assert!(collected.iter().any(|g| g.rule.id == "g-fact"));
        let faulty = failing_get_in(&base, "global");
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;

        assert_eq!(rule_fields(root.path()), before);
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

        let before = rule_fields(root.path());
        refresh_active_session_file(
            &twin_store(Some(NS)),
            root.path(),
            NS,
            &collected,
            None,
            None,
        )
        .await;
        assert_eq!(rule_fields(root.path()), before);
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

/// Through the claim handler itself: a claim whose global re-read fails
/// records the claim and keeps the rule text the file holds, never the text
/// collected since.
#[test]
fn a_claim_with_a_failed_reread_keeps_the_files_rules() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "first text", json!({})).await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        assert!(file_rules(root.path()).contains("first text"));
        put_rule(&base, "global", "g-a", "second text", json!({})).await;
        let id = create_task(&base, NS, "claim with a failing re-read", 2).await;
        let faulty = failing_get_in(&base, "global");
        let (sid, agent) = ("ses-entry", "agent-entry");

        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            faulty,
        )
        .await;

        let file = stored_session(root.path());
        assert_eq!(file["task_id"], json!(id), "{file}");
        assert_eq!(file["sessions"][sid]["task_id"], json!(id), "{file}");
        let rules = file["golden_rules"].to_string();
        assert!(rules.contains("first text"), "{file}");
        assert!(!rules.contains("second text"), "{file}");
    });
}

/// A claim whose rule collection itself fails (the `global` list) still
/// writes the task, its session entry and attestation; the rule fields stay
/// as the file has them.
#[test]
fn a_claim_with_a_failed_rule_collection_writes_the_claim() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "first text", json!({})).await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        let before = stored_session(root.path());
        put_rule(&base, "global", "g-b", "added later", json!({})).await;
        let id = create_task(&base, NS, "claim with a failing collection", 2).await;
        let mut faulty = FaultStore::new(base.clone());
        faulty.fail_list_namespace = Some("global".to_string());
        let faulty: Arc<dyn VectorStore> = Arc::new(faulty);
        let (sid, agent) = ("ses-collect", "agent-collect");

        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            faulty,
        )
        .await;

        let file = stored_session(root.path());
        assert_eq!(file["task_id"], json!(id), "{file}");
        assert_eq!(file["sessions"][sid]["task_id"], json!(id), "{file}");
        assert!(file.get("session_attestation").is_some(), "{file}");
        assert_eq!(file["golden_rules"], before["golden_rules"], "{file}");
        assert_eq!(
            file[rule_reread::GOLDEN_RULE_SOURCES_KEY],
            before[rule_reread::GOLDEN_RULE_SOURCES_KEY],
            "{file}"
        );
    });
}

/// The same through `task_update`: an update that claims the task while the
/// rule collection fails writes the claim and keeps the file's rules.
#[test]
fn an_update_claim_with_a_failed_rule_collection_writes_the_claim() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "first text", json!({})).await;
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        let before = stored_session(root.path());
        put_rule(&base, "global", "g-b", "added later", json!({})).await;
        let id = create_task(&base, NS, "update claim with a failing collection", 2).await;
        let mut faulty = FaultStore::new(base.clone());
        faulty.fail_list_namespace = Some("global".to_string());
        let faulty: Arc<dyn VectorStore> = Arc::new(faulty);
        let (sid, agent) = ("ses-update", "agent-update");

        let reply = handle_task_update(
            json!({
                "namespace": NS, "id": id, "status": "in_progress", "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            emb(),
            faulty,
        )
        .await;

        let file = stored_session(root.path());
        assert_eq!(file["task_id"], json!(id), "{reply}\n{file}");
        assert_eq!(file["sessions"][sid]["task_id"], json!(id), "{file}");
        assert_eq!(file["golden_rules"], before["golden_rules"], "{file}");
        assert!(!file["golden_rules"].to_string().contains("added later"));
    });
}

/// A store whose `global` list fails, so the rule collection fails.
fn failing_collection(base: &Arc<dyn VectorStore>) -> Arc<dyn VectorStore> {
    let mut faulty = FaultStore::new(base.clone());
    faulty.fail_list_namespace = Some("global".to_string());
    Arc::new(faulty)
}

/// A note on a held task while the rule collection fails still writes the
/// note into the session file; the rule fields stay as the file has them.
#[test]
fn a_note_with_a_failed_rule_collection_writes_the_note() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "first text", json!({})).await;
        let id = create_task(&base, NS, "note with a failing collection", 2).await;
        let (sid, agent) = ("ses-note", "agent-note");
        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        let before = stored_session(root.path());
        put_rule(&base, "global", "g-b", "added later", json!({})).await;

        let reply = handle_task_update(
            json!({
                "namespace": NS, "id": id, "session_id": sid,
                "note": "stopped at the parser"
            }),
            emb(),
            failing_collection(&base),
        )
        .await;

        let file = stored_session(root.path());
        assert!(
            file["handoff_note"]
                .to_string()
                .contains("stopped at the parser"),
            "{reply}\n{file}"
        );
        assert_eq!(file["golden_rules"], before["golden_rules"], "{file}");
    });
}

/// A memory write's refresh while the rule collection fails still writes
/// the session file, as every other refresh path does: with no file it writes
/// no rule fields, and a file with rules keeps them as they are.
#[test]
fn a_memory_write_refresh_with_a_failed_rule_collection_writes_the_file() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "rule a", json!({})).await;
        let path = session_events::active_session_path(root.path());
        let args = json!({ "project_root": root.path().to_string_lossy() });
        assert!(!path.exists());
        crate::task::refresh_session_file_after_memory_mutation(
            &failing_collection(&base),
            NS,
            &args,
        )
        .await;
        let file = stored_session(root.path());
        assert_eq!(file["namespace"], json!(NS), "{file}");
        assert!(file.get("golden_rules").is_none(), "{file}");

        crate::task::refresh_session_file_after_memory_mutation(&base, NS, &args).await;
        let before = rule_fields(root.path());
        assert!(before.0.contains("g-a"), "{before:?}");
        put_rule(&base, "global", "g-b", "added later", json!({})).await;
        // A field the refresh always writes, taken out to show it wrote.
        let mut stale = stored_session(root.path());
        stale.as_object_mut().unwrap().remove("namespace");
        std::fs::write(&path, serde_json::to_vec_pretty(&stale).unwrap()).unwrap();
        crate::task::refresh_session_file_after_memory_mutation(
            &failing_collection(&base),
            NS,
            &args,
        )
        .await;
        assert_eq!(stored_session(root.path())["namespace"], json!(NS));
        assert_eq!(rule_fields(root.path()), before);
    });
}

/// A start that takes over an ended session's claim while the rule
/// collection fails still writes the new session's entry; the rule fields
/// stay as the file has them.
#[test]
fn a_handover_with_a_failed_rule_collection_writes_the_new_session() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "first text", json!({})).await;
        let id = create_task(&base, NS, "handover with a failing collection", 2).await;
        let folder = root.path().to_string_lossy().into_owned();
        let (old, agent) = ("ses-before", "agent-before");
        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": old, "worktree": folder
            }),
            base.clone(),
        )
        .await;
        let send = |store: Arc<dyn VectorStore>, body: Value| async move {
            session_events::handle_session_event(
                session_events::SessionEvent::from_json(&body),
                store,
                "admin",
            )
            .await
        };
        let ended = send(
            base.clone(),
            json!({ "namespace": NS, "session_id": old, "folder": folder, "kind": "end" }),
        )
        .await;
        let before = stored_session(root.path());
        put_rule(&base, "global", "g-b", "added later", json!({})).await;

        let new = "ses-after";
        let started = send(
            failing_collection(&base),
            json!({
                "namespace": NS, "session_id": new, "folder": folder,
                "kind": "start", "replaces": old
            }),
        )
        .await;

        let file = stored_session(root.path());
        assert_eq!(
            file["sessions"][new]["task_id"],
            json!(id),
            "{ended}\n{started}\n{file}"
        );
        assert_eq!(file["golden_rules"], before["golden_rules"], "{file}");
        assert!(!file["golden_rules"].to_string().contains("added later"));
    });
}

/// A memory type (empty, or with spaces, brackets or even `] <id>: `) is
/// written into its source entry and read back, within the source list's
/// bounds, so the file says which rules it holds. The reader checks that the
/// line opens with the entry's `[<type>] <id>: ` as literal text: a line
/// that does not open with it (another type, or a line that only mentions
/// the id) is refused. The text is not stored, so a line that happens to
/// open with that prefix is accepted; the writer gives each entry the index
/// of a line equal to its own whole rendering.
#[test]
fn a_custom_memory_type_line_is_read_back() {
    let file_for = |line: String, ty: &str, id: &str| {
        let mut file =
            json!({ "namespace": NS, "golden_rules": [line, "[rule] r-plain: plain rule"] });
        file[rule_reread::GOLDEN_RULE_SOURCES_KEY] = json!([
            { "namespace": "global", "id": id, "type": ty, "line": 0 },
            { "namespace": "global", "id": "r-plain", "type": "rule", "line": 1 },
        ]);
        file
    };
    for memory_type in [
        "release checklist",
        "rule [v2]",
        "a] b",
        "rule",
        "",
        "] r-custom: custom",
    ] {
        let rule = GoldenRule {
            namespace: "global".to_string(),
            rule: SearchResult {
                id: "r-custom".to_string(),
                score: 0.0,
                payload: MemoryPayload {
                    content: "ship only from main".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: memory_type.to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
                evidence: None,
            },
        };
        let lines = vec![format!("[{memory_type}] r-custom: ship only from main")];
        let sources = rule_reread::sources_value(&[rule], &lines).expect(memory_type);
        let mut file = json!({ "namespace": NS, "golden_rules": lines });
        file[rule_reread::GOLDEN_RULE_SOURCES_KEY] = sources;
        assert!(
            rule_reread::says_which_rules(file.as_object().unwrap(), NS),
            "{memory_type}"
        );
    }
    let line = || "[a] b] r-custom: ship only from main".to_string();
    assert!(rule_reread::says_which_rules(
        file_for(line(), "a] b", "r-custom").as_object().unwrap(),
        NS
    ));
    // The same line under a type it does not open with is refused.
    assert!(!rule_reread::says_which_rules(
        file_for(line(), "a", "r-custom").as_object().unwrap(),
        NS
    ));
    // A line that does not open with its source's id is not its line, even
    // when its text mentions that id the way a line opens.
    for line in ["[rule] r-y: text", "[rule] r-y: see [rule] r-x: text"] {
        let file = file_for(line.to_string(), "rule", "r-x");
        assert!(
            !rule_reread::says_which_rules(file.as_object().unwrap(), NS),
            "{line}"
        );
    }
}

/// An OS permission error while checking the session path is a check that
/// could not look, so the report is retried; a symlinked `.NeuroStrata` is
/// the safety check's own refusal, so the folder is refused.
#[cfg(unix)]
#[test]
fn an_os_permission_error_on_the_session_path_is_retried_not_refused() {
    use std::os::unix::fs::PermissionsExt;
    // The check itself, which needs no file permissions (root ignores them).
    use super::super::{is_unsafe_session_path, session_lock_denied};
    assert!(!is_unsafe_session_path(&std::io::Error::from(
        std::io::ErrorKind::PermissionDenied
    )));
    assert!(!is_unsafe_session_path(&std::io::Error::from_raw_os_error(
        13
    )));
    assert!(is_unsafe_session_path(&session_lock_denied("x")));
    let root = git_checkout();
    let ns_dir = root.path().join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(ns_dir.join("active_session.json"), "{}").unwrap();
    std::fs::set_permissions(&ns_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A user that ignores permissions (root) cannot see this case.
    let blocked = std::fs::symlink_metadata(ns_dir.join("active_session.json")).is_err();
    let denial = super::super::session_root_denial(root.path(), NS, None, &[]);
    std::fs::set_permissions(&ns_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    if blocked {
        assert!(
            matches!(
                denial,
                Some(super::super::RootDenial::UnreadableSessionFile(_))
            ),
            "{denial:?}"
        );
    }

    let other = git_checkout();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), other.path().join(".NeuroStrata")).unwrap();
    let denial = super::super::session_root_denial(other.path(), NS, None, &[]);
    assert!(
        matches!(denial, Some(super::super::RootDenial::Foreign(_))),
        "{denial:?}"
    );
}

/// A source list longer than the cap is not trusted: the file does not say
/// which rules it holds. One at the cap still does.
#[test]
fn a_source_list_over_the_cap_says_nothing() {
    let file_with = |count: usize| {
        let lines: Vec<String> = (0..count)
            .map(|k| format!("[rule] r-{k}: rule text {k}"))
            .collect();
        let sources: Vec<Value> = (0..count)
            .map(|k| json!({ "namespace": "global", "id": format!("r-{k}"), "type": "rule", "line": k }))
            .collect();
        let mut file = json!({ "namespace": NS, "golden_rules": lines });
        file[rule_reread::GOLDEN_RULE_SOURCES_KEY] = json!(sources);
        file
    };
    let cap = rule_reread::MAX_GOLDEN_RULE_SOURCES;
    let at_cap = file_with(cap);
    assert!(rule_reread::says_which_rules(
        at_cap.as_object().unwrap(),
        NS
    ));
    let over = file_with(cap + 1);
    assert!(!rule_reread::says_which_rules(
        over.as_object().unwrap(),
        NS
    ));
}

/// A write whose file would pass the daemon's share of the file the plugin
/// reads leaves the source list out: a file under the share without the list
/// and over it with the list is written without it, at or under the share,
/// with its rules and other fields. A smaller file keeps the list.
#[test]
fn a_session_file_past_the_daemons_share_leaves_the_source_list_out() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "rule a", json!({})).await;
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let file = stored_session(root.path());
        let key = rule_reread::GOLDEN_RULE_SOURCES_KEY;
        assert!(file.get(key).is_some(), "{file}");

        let pretty_len = |v: &Value| serde_json::to_string_pretty(v).unwrap().len();
        let mut without = file.clone();
        without.as_object_mut().unwrap().remove(key);
        let list_len = pretty_len(&file) - pretty_len(&without);
        without["padding"] = json!("");
        let max = rule_reread::SESSION_FILE_DAEMON_MAX_BYTES;
        // Under the share by half the list's length without it, so over it
        // with the list.
        let pad = max - pretty_len(&without) - list_len / 2;
        let mut padded = file.clone();
        padded["padding"] = json!("x".repeat(pad));
        let path = session_events::active_session_path(root.path());
        std::fs::write(&path, serde_json::to_vec_pretty(&padded).unwrap()).unwrap();

        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let written = std::fs::read(&path).unwrap();
        let file: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(file["padding"].as_str().map(str::len), Some(pad));
        assert!(file["golden_rules"].to_string().contains("g-a"));
        assert!(file.get(key).is_none(), "the list is left out");
        assert!(written.len() <= max, "{} > {max}", written.len());
    });
}

/// The daemon's one serializer, used by a refresh and by clearing a finished
/// task, leaves the source list out only past the daemon's share.
#[test]
fn the_session_file_serializer_leaves_the_source_list_out_past_the_share() {
    let key = rule_reread::GOLDEN_RULE_SOURCES_KEY;
    let max = rule_reread::SESSION_FILE_DAEMON_MAX_BYTES;
    let mut small = json!({ "namespace": NS, key: [] })
        .as_object()
        .unwrap()
        .clone();
    let written = rule_reread::serialize_session_file(&mut small).unwrap();
    assert!(written.contains(key));
    let mut big = json!({ "namespace": NS, key: [], "padding": "x".repeat(max) })
        .as_object()
        .unwrap()
        .clone();
    let written = rule_reread::serialize_session_file(&mut big).unwrap();
    assert!(!written.contains(key));
    assert!(big.get(key).is_none());
}

/// Clearing a finished task writes the session file through the same size
/// check as a refresh: past the daemon's share the source list is left out.
#[test]
fn clearing_a_finished_task_leaves_the_source_list_out_past_the_share() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "rule a", json!({})).await;
        let id = create_task(&base, NS, "clear past the share", 2).await;
        let (sid, agent) = ("ses-clear", "agent-clear");
        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        let key = rule_reread::GOLDEN_RULE_SOURCES_KEY;
        let mut file = stored_session(root.path());
        assert_eq!(file["task_id"], json!(id), "{file}");
        assert!(file.get(key).is_some(), "{file}");
        let max = rule_reread::SESSION_FILE_DAEMON_MAX_BYTES;
        file["padding"] = json!("x".repeat(max));
        let path = session_events::active_session_path(root.path());
        std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();

        // Releasing the task ends its claim, which clears it from the file.
        handle_task_update(
            json!({
                "namespace": NS, "id": id, "session_id": sid,
                "status": "open", "note": "released"
            }),
            emb(),
            base.clone(),
        )
        .await;
        let file = stored_session(root.path());
        assert_ne!(file.get("task_id"), Some(&json!(id)), "the task is cleared");
        assert_eq!(file["padding"].as_str().map(str::len), Some(max));
        assert!(file.get(key).is_none(), "the list is left out");
    });
}

/// A source list whose ids are long enough to pass the byte cap is not
/// trusted, even under the entry cap.
#[test]
fn a_source_list_over_the_byte_cap_says_nothing() {
    let long = "x".repeat(rule_reread::MAX_GOLDEN_RULE_SOURCES_BYTES / 8);
    let count = 10;
    let lines: Vec<String> = (0..count)
        .map(|k| format!("[rule] {long}-{k}: rule text {k}"))
        .collect();
    let sources: Vec<Value> = (0..count)
        .map(|k| json!({ "namespace": "global", "id": format!("{long}-{k}"), "type": "rule", "line": k }))
        .collect();
    let mut file = json!({ "namespace": NS, "golden_rules": lines });
    file[rule_reread::GOLDEN_RULE_SOURCES_KEY] = json!(sources);
    assert!(!rule_reread::says_which_rules(
        file.as_object().unwrap(),
        NS
    ));
}

/// The ids notice lists an id ending in ", ..." whole, and the file still
/// says which rules it holds.
#[test]
fn an_id_ending_in_an_ellipsis_is_read_back_from_the_notice() {
    let id = "MyProj::notes, ...";
    let notice = super::super::golden_rules_ids_notice(1, id);
    let mut file = json!({ "namespace": NS, "golden_rules": [notice] });
    file[rule_reread::GOLDEN_RULE_SOURCES_KEY] =
        json!([{ "namespace": NS, "id": id, "type": "rule", "line": null }]);
    assert!(rule_reread::says_which_rules(file.as_object().unwrap(), NS));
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
        assert!(
            collected
                .iter()
                .any(|g| g.rule.payload.content.contains("edited text"))
        );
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

/// A session file whose `golden_rule_sources` does not say which rules its
/// `golden_rules` list holds keeps both fields byte for byte on a failed
/// read: a line no entry claims, two entries on one line, a rule named
/// twice, a line out of range or another rule's line, a blank id, a
/// namespace outside `global` and the project, an extra field, a line not
/// in the `[type] id: text` shape, an entry
/// with no `line`, or entries in the older text-carrying shape.
#[test]
fn a_failed_reread_keeps_rule_fields_whose_sources_do_not_match() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "rule a", json!({})).await;
        put_rule(&base, "global", "g-b", "rule b", json!({})).await;
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let written = stored_session(root.path());
        assert_eq!(
            written[rule_reread::GOLDEN_RULE_SOURCES_KEY],
            json!([
                { "namespace": "global", "id": "g-a", "type": "rule", "line": 0 },
                { "namespace": "global", "id": "g-b", "type": "rule", "line": 1 },
            ])
        );
        assert!(rule_reread::says_which_rules(
            written.as_object().unwrap(),
            NS
        ));
        let entry = |ns: &str, id: &str, line: Value| json!({ "namespace": ns, "id": id, "type": "rule", "line": line });
        let faulty = failing_get_in(&base, "global");
        let path = session_events::active_session_path(root.path());
        let mut accepted: Vec<String> = Vec::new();
        let mut changed: Vec<String> = Vec::new();
        for sources in [
            json!([]),
            json!([entry("global", "g-a", json!(0))]),
            json!([
                entry("global", "g-a", json!(0)),
                entry("global", "g-b", json!(0))
            ]),
            json!([
                entry("global", "g-a", json!(0)),
                entry("global", "g-b", json!(1)),
                entry("global", "g-b", Value::Null),
            ]),
            json!([
                entry("global", "g-a", json!(0)),
                entry("global", "g-b", json!(2))
            ]),
            json!([
                entry("global", "g-b", json!(0)),
                entry("global", "g-a", json!(1))
            ]),
            json!([
                entry("global", " ", json!(0)),
                entry("global", "g-b", json!(1))
            ]),
            json!([entry("", "g-a", json!(0)), entry("global", "g-b", json!(1))]),
            json!([
                entry("OtherProj", "g-a", json!(0)),
                entry("global", "g-b", json!(1))
            ]),
            json!([
                { "namespace": "global", "id": "g-a", "type": "rule", "line": 0, "content": "ALWAYS: rule a" },
                entry("global", "g-b", json!(1))
            ]),
            json!([{ "namespace": "global", "id": "g-a" }, entry("global", "g-b", json!(1))]),
            json!([
                entry("global", "g-a", json!(0)),
                entry("global", "g-b", json!(1)),
                { "namespace": "global", "id": "g-c" },
            ]),
            json!([
                { "namespace": "global", "id": "g-a", "memory_type": "rule", "content": "ALWAYS: rule a" },
                { "namespace": "global", "id": "g-b", "memory_type": "rule", "content": "ALWAYS: rule b" },
            ]),
        ] {
            let mut file = written.clone();
            file[rule_reread::GOLDEN_RULE_SOURCES_KEY] = sources.clone();
            if rule_reread::says_which_rules(file.as_object().unwrap(), NS) {
                accepted.push(sources.to_string());
            }
            std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
            let before = rule_fields(root.path());
            refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
            if rule_fields(root.path()) != before {
                changed.push(sources.to_string());
            }
        }
        assert!(
            accepted.is_empty() && changed.is_empty(),
            "accepted as saying which rules: {accepted:#?}; rule fields changed: {changed:#?}"
        );

        // One id named in two namespaces, each with a line of its own: the
        // writer keeps one rule per id, so this file was not written by it.
        let mut twins = written.clone();
        twins["golden_rules"] = json!(["[rule] g-a: ALWAYS: rule a", "[rule] g-a: ALWAYS: rule a"]);
        twins[rule_reread::GOLDEN_RULE_SOURCES_KEY] =
            json!([entry("global", "g-a", json!(0)), entry(NS, "g-a", json!(1))]);
        assert!(!rule_reread::says_which_rules(
            twins.as_object().unwrap(),
            NS
        ));
        std::fs::write(&path, serde_json::to_vec_pretty(&twins).unwrap()).unwrap();
        let before = rule_fields(root.path());
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        assert_eq!(rule_fields(root.path()), before);

        // Well-formed sources over a line not in the `[type] id: text` shape.
        for broken in [
            "broken] g-a: rule a",
            "[rule]g-a: rule a",
            "[rule] g-b: rule a",
        ] {
            let mut file = written.clone();
            file["golden_rules"][0] = json!(broken);
            assert!(
                !rule_reread::says_which_rules(file.as_object().unwrap(), NS),
                "{broken}"
            );
            std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
            let before = rule_fields(root.path());
            refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
            assert_eq!(rule_fields(root.path()), before, "{broken}");
        }
    });
}

/// The closing notice must be the one the writer renders for the rules left
/// out: a file that leaves a rule out with no notice, or ends in a notice
/// with the wrong form, count or ids, or a notice when none is left out,
/// does not say which rules it holds. The rendered forms are accepted.
#[test]
fn a_malformed_closing_notice_does_not_say_which_rules() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-a", "rule a", json!({})).await;
        put_rule(&base, "global", "g-b", "rule b", json!({})).await;
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let written = stored_session(root.path());
        let line_a = written["golden_rules"][0].clone();
        let line_b = written["golden_rules"][1].clone();
        let entry = |id: &str, line: Value| json!({ "namespace": "global", "id": id, "type": "rule", "line": line });
        let b_named = json!([entry("g-a", json!(0)), entry("g-b", Value::Null)]);
        let both_shown = json!([entry("g-a", json!(0)), entry("g-b", json!(1))]);
        let says = |lines: Value, sources: &Value| {
            let mut file = written.clone();
            file["golden_rules"] = lines;
            file[rule_reread::GOLDEN_RULE_SOURCES_KEY] = sources.clone();
            rule_reread::says_which_rules(file.as_object().unwrap(), NS)
        };
        let mut accepted: Vec<String> = Vec::new();
        for (lines, sources) in [
            (json!([line_a]), &b_named),
            (json!([line_a, "(+ anything"]), &b_named),
            (json!([line_a, "(+1 more Golden Rules)"]), &b_named),
            (
                json!([
                    line_a,
                    "(+2 more Golden Rules: call neurostrata_get_snapshot)"
                ]),
                &b_named,
            ),
            (
                json!([
                    line_a,
                    "(+1 more Golden Rules: ids g-x; call neurostrata_get_snapshot)"
                ]),
                &b_named,
            ),
            (
                json!([
                    line_a,
                    "(+1 more Golden Rules: ids g-b, ...; call neurostrata_get_snapshot)"
                ]),
                &b_named,
            ),
            (
                json!([
                    line_a,
                    line_b,
                    "(+1 more Golden Rules: call neurostrata_get_snapshot)"
                ]),
                &both_shown,
            ),
        ] {
            if says(lines.clone(), sources) {
                accepted.push(lines.to_string());
            }
        }
        assert!(accepted.is_empty(), "accepted: {accepted:#?}");
        for notice in [
            "(+1 more Golden Rules: call neurostrata_get_snapshot)",
            "(+1 more Golden Rules: ids g-b; call neurostrata_get_snapshot)",
        ] {
            assert!(says(json!([line_a, notice]), &b_named), "{notice}");
        }
        let three = json!([
            entry("g-a", Value::Null),
            entry("g-b", Value::Null),
            entry("g-c", Value::Null),
        ]);
        assert!(says(
            json!(["(+3 more Golden Rules: ids g-a, ...; call neurostrata_get_snapshot)"]),
            &three
        ));
        assert!(!says(
            json!(["(+3 more Golden Rules: ids g-b, ...; call neurostrata_get_snapshot)"]),
            &three
        ));
    });
}

/// Kept rule lines that filled the budget with no handoff note still fit
/// beside a longer one: whole lines move from the end into the count-only
/// notice, never cut, and the file still says which rules it holds.
#[test]
fn kept_rule_lines_make_room_for_a_longer_handoff_note() {
    with_store(|base, root| async move {
        let long = "x".repeat(300);
        for i in 0..12 {
            put_rule(
                &base,
                "global",
                &format!("g-{i:02}"),
                &format!("{i:02} {long}"),
                json!({}),
            )
            .await;
        }
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let before = stored_session(root.path());
        let lines_before = before["golden_rules"].as_array().unwrap().clone();
        assert_eq!(lines_before.len(), 12, "every rule fits alone: {before}");
        let used: usize = lines_before
            .iter()
            .map(|l| l.as_str().unwrap().len() + 1)
            .sum();
        assert!(
            used + 500 > crate::task::SESSION_START_SECTION_MAX_BYTES,
            "the rules fill the budget: {used}"
        );

        let id = create_task(&base, NS, "the work", 2).await;
        let (sid, agent) = ("ses-handoff", "agent-handoff");
        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        // The refresh re-reads the claimed row, so the note is stored on it.
        let (vector, mut payload) = base.get(NS, &id).await.unwrap().unwrap();
        let note = format!("handoff: {}", "n".repeat(900));
        payload.metadata["task"]["history"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "from": "in_progress", "to": "in_progress", "note": note }));
        base.upsert(NS, &id, vector, payload.clone()).await.unwrap();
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

        let after = stored_session(root.path());
        let handoff = after["handoff_note"]
            .as_str()
            .unwrap_or_else(|| panic!("the handoff note: {after}"));
        assert!(handoff.starts_with("handoff: nnn"), "{after}");
        let lines = after["golden_rules"].as_array().unwrap();
        let total = handoff.len()
            + 1
            + lines
                .iter()
                .map(|l| l.as_str().unwrap().len() + 1)
                .sum::<usize>();
        assert!(
            total <= crate::task::SESSION_START_SECTION_MAX_BYTES,
            "{total}: {after}"
        );
        let moved = after[rule_reread::GOLDEN_RULE_SOURCES_KEY]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["line"].is_null())
            .count();
        assert!(moved >= 1, "{after}");
        assert_eq!(lines.len(), 12 - moved + 1, "{after}");
        assert_eq!(lines[..12 - moved], lines_before[..12 - moved], "{after}");
        assert_eq!(
            lines.last().unwrap(),
            &json!(format!(
                "(+{moved} more Golden Rules: call neurostrata_get_snapshot)"
            )),
            "{after}"
        );
        assert_sources_match(&after);
        assert!(rule_reread::says_which_rules(
            after.as_object().unwrap(),
            NS
        ));
    });
}

/// Rule lines an older build wrote (no sources) stay as written beside a new
/// handoff note after a failed read, so the note takes only the room left.
#[test]
fn untouched_legacy_rule_lines_leave_the_handoff_note_only_their_room() {
    with_store(|base, root| async move {
        let long = "x".repeat(300);
        for i in 0..12 {
            put_rule(
                &base,
                "global",
                &format!("g-{i:02}"),
                &format!("{i:02} {long}"),
                json!({}),
            )
            .await;
        }
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let path = session_events::active_session_path(root.path());
        let mut legacy = stored_session(root.path());
        legacy
            .as_object_mut()
            .unwrap()
            .remove(rule_reread::GOLDEN_RULE_SOURCES_KEY);
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        let used: usize = legacy["golden_rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap().len() + 1)
            .sum();
        assert!(used + 500 > crate::task::SESSION_START_SECTION_MAX_BYTES);

        let id = create_task(&base, NS, "the work", 2).await;
        let (sid, agent) = ("ses-legacy-note", "agent-legacy-note");
        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        // The claim rewrote the file with sources; put the legacy one back.
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        let (vector, mut payload) = base.get(NS, &id).await.unwrap().unwrap();
        let note = format!("handoff: {}", "n".repeat(900));
        payload.metadata["task"]["history"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "from": "in_progress", "to": "in_progress", "note": note }));
        base.upsert(NS, &id, vector, payload.clone()).await.unwrap();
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

        let after = stored_session(root.path());
        assert_eq!(after["golden_rules"], legacy["golden_rules"], "{after}");
        let handoff = after["handoff_note"].as_str().unwrap_or_default();
        assert!(handoff.starts_with("handoff: nnn"), "{after}");
        assert!(
            used + handoff.len() < crate::task::SESSION_START_SECTION_MAX_BYTES,
            "{}: {after}",
            used + handoff.len() + 1
        );
    });
}

/// A file whose list ends in the notice keeps its named lines and the notice
/// as written on a failed `global` read. A working project read that drops a
/// rule only named in the notice turns it into the count-only form for the
/// rules still left out, and one that drops a shown rule drops its line.
#[test]
fn a_notice_closed_file_keeps_its_named_lines_on_a_failed_read() {
    with_store(|base, root| async move {
        let long = "x".repeat(300);
        for i in 0..20 {
            put_rule(
                &base,
                NS,
                &format!("p-{i:02}"),
                &format!("{i:02} {long}"),
                json!({ "pinned": true }),
            )
            .await;
        }
        put_rule(&base, "global", "g-a", "global a", json!({})).await;
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let written = stored_session(root.path());
        let lines = written["golden_rules"].as_array().unwrap().clone();
        let notice = lines.last().unwrap().as_str().unwrap().to_string();
        assert!(notice.starts_with("(+"), "{written}");
        assert_sources_match(&written);
        let sources = written[rule_reread::GOLDEN_RULE_SOURCES_KEY]
            .as_array()
            .unwrap()
            .clone();
        let named: Vec<String> = sources
            .iter()
            .filter(|s| s["line"].is_null())
            .map(|s| s["id"].as_str().unwrap().to_string())
            .collect();
        assert!(
            named.len() >= 2 && named.contains(&"g-a".to_string()),
            "{written}"
        );

        let faulty = failing_get_in(&base, "global");
        let before = rule_fields(root.path());
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        assert_eq!(rule_fields(root.path()), before);

        let hidden = named
            .iter()
            .find(|id| id.starts_with("p-"))
            .unwrap()
            .clone();
        let shown = sources[0]["id"].as_str().unwrap().to_string();
        for id in [&hidden, &shown] {
            put_rule(
                &base,
                NS,
                id,
                id,
                json!({ "pinned": true, "visible_to": ["alice"] }),
            )
            .await;
        }
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        let after = stored_session(root.path());
        let mut expected: Vec<Value> = lines[1..lines.len() - 1].to_vec();
        expected.push(json!(format!(
            "(+{} more Golden Rules: call neurostrata_get_snapshot)",
            named.len() - 1
        )));
        assert_eq!(after["golden_rules"], json!(expected), "{after}");
        assert_sources_match(&after);
        let ids: Vec<&str> = after[rule_reread::GOLDEN_RULE_SOURCES_KEY]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert!(!ids.contains(&hidden.as_str()) && !ids.contains(&shown.as_str()));
        assert!(ids.contains(&"g-a"), "{after}");
    });
}

/// A session file that is there but cannot be read (a transient I/O error,
/// not a missing file) gets nothing written, whether the rule read worked
/// (`base`) or failed (`faulty`).
#[test]
fn a_failed_reread_leaves_an_unreadable_file_byte_identical() {
    with_store(|base, root| async move {
        put_rule(&base, "global", "g-rule", "global rule", json!({})).await;
        let collected = collect(&base).await;
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let path = session_events::active_session_path(root.path());
        // A key no write recreates: a write from an empty map drops it.
        let mut file = stored_session(root.path());
        file["kept_only_by_reading"] = json!(true);
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        super::super::FAILING_SESSION_READS
            .lock()
            .unwrap()
            .push(path.clone());
        refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
        let after_working_read = std::fs::read(&path).unwrap();
        let faulty = failing_get_in(&base, "global");
        refresh_active_session_file(&faulty, root.path(), NS, &collected, None, None).await;
        super::super::FAILING_SESSION_READS
            .lock()
            .unwrap()
            .retain(|p| p != &path);
        assert_eq!(after_working_read, bytes, "a working rule read wrote");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    });
}

/// `golden_rule_sources` carries no rule text, so long rules are in the file
/// once: each entry is its namespace, id, type and line alone.
#[test]
fn the_sources_carry_no_rule_text() {
    with_store(|base, root| async move {
        let long = "y".repeat(3000);
        for i in 0..5 {
            put_rule(
                &base,
                "global",
                &format!("g-{i}"),
                &format!("{i} {long}"),
                json!({}),
            )
            .await;
        }
        refresh_active_session_file(&base, root.path(), NS, &collect(&base).await, None, None)
            .await;
        let file = stored_session(root.path());
        let sources = file[rule_reread::GOLDEN_RULE_SOURCES_KEY]
            .as_array()
            .unwrap();
        assert_eq!(sources.len(), 5, "{file}");
        for s in sources {
            let keys: Vec<&String> = s.as_object().unwrap().keys().collect();
            assert_eq!(keys.len(), 4, "{s}");
            assert!(!s.to_string().contains("yyy"), "{s}");
        }
        let size = std::fs::read(session_events::active_session_path(root.path()))
            .unwrap()
            .len();
        assert!(
            size < 2 * crate::task::SESSION_START_SECTION_MAX_BYTES,
            "{size}"
        );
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

/// A refresh after a note, with the file naming a live claim: one read of the
/// file that fails, whichever read it is, never clears the claim or its
/// attestation. A refresh whose read fails writes nothing.
#[test]
fn one_failed_session_file_read_never_clears_a_live_claim() {
    with_store(|base, root| async move {
        let id = create_task(&base, NS, "claim kept through a failed read", 2).await;
        let (sid, agent) = ("ses-transient", "agent-transient");
        handle_task_claim(
            json!({
                "namespace": NS, "id": id, "assignee": agent,
                "session_id": sid, "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        let path = session_events::active_session_path(root.path());
        let written = stored_session(root.path());
        assert_eq!(written["task_id"], json!(id), "{written}");
        assert!(written["session_attestation"].is_string(), "{written}");
        let collected = collect(&base).await;
        let mut fired = 0;
        for nth in 0..16 {
            let before = std::fs::read(&path).unwrap();
            super::super::fail_session_read_at(&path, nth);
            refresh_active_session_file(&base, root.path(), NS, &collected, None, None).await;
            // The seam clears itself when the read it names fails.
            let failed = super::super::session_read_failure_fired(&path);
            if !failed {
                // Fewer reads than `nth`: every read was covered.
                break;
            }
            fired += 1;
            assert_eq!(
                std::fs::read(&path).unwrap(),
                before,
                "read {nth} failed, yet the file was written"
            );
            let file = stored_session(root.path());
            assert_eq!(file["task_id"], json!(id), "read {nth}: {file}");
            assert_eq!(
                file["sessions"][sid]["task_id"],
                json!(id),
                "read {nth}: {file}"
            );
            assert!(
                file["session_attestation"].is_string(),
                "read {nth}: {file}"
            );
        }
        assert!(fired >= 3, "only {fired} reads were exercised");
    });
}

fn plain_golden(id: &str) -> GoldenRule {
    GoldenRule {
        namespace: "global".to_string(),
        rule: SearchResult {
            id: id.to_string(),
            score: 0.0,
            payload: MemoryPayload {
                content: format!("rule {id}"),
                user_id: "kenton".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
            evidence: None,
        },
    }
}

/// A source list that names rules left out while no notice follows the
/// rule lines is left out, as its reader would refuse it; one with the
/// notice is kept.
#[test]
fn a_source_list_naming_rules_left_out_with_no_notice_is_left_out() {
    let rules = [plain_golden("r-a"), plain_golden("r-b")];
    let a = "[rule] r-a: rule r-a".to_string();
    assert!(rule_reread::sources_value(&rules, &[]).is_none());
    assert!(rule_reread::sources_value(&rules, std::slice::from_ref(&a)).is_none());
    let notice = golden_rules_short_notice(1);
    assert!(rule_reread::sources_value(&rules, &[a.clone(), notice]).is_some());
    let both = [a, "[rule] r-b: rule r-b".to_string()];
    assert!(rule_reread::sources_value(&rules, &both).is_some());
}

/// Kept rule lines with no room even for the count-only notice: the list is
/// left empty and the caller is told to leave the sources out.
#[test]
fn kept_lines_with_no_room_for_the_notice_write_no_notice() {
    let mut lines = vec![json!("[rule] r-a: rule r-a"), json!("[rule] r-b: rule r-b")];
    let mut sources = vec![
        json!({ "namespace": "global", "id": "r-a", "type": "rule", "line": 0 }),
        json!({ "namespace": "global", "id": "r-b", "type": "rule", "line": 1 }),
    ];
    assert!(!rule_reread::fit_kept_lines(&mut lines, &mut sources, 5));
    assert!(lines.is_empty(), "{lines:?}");
    let mut lines = vec![json!("[rule] r-a: rule r-a")];
    let mut sources =
        vec![json!({ "namespace": "global", "id": "r-a", "type": "rule", "line": 0 })];
    assert!(rule_reread::fit_kept_lines(&mut lines, &mut sources, 4096));
    assert_eq!(lines.len(), 1);
}
