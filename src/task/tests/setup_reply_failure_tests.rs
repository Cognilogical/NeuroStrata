use super::*;

/// The suggested rule a `package.json` project gets.
const JS_RULE_PREFIX: &str = "JavaScript/TypeScript project";

/// Runs `handle_task_setup` for a fresh git + `package.json` project on its
/// own current-thread runtime, with the project-root environment lock held,
/// and returns the parsed reply. `store` builds the store inside the runtime.
fn setup_reply<F, Fut>(store: F, emb: Arc<dyn Embedder>) -> Value
where
    F: FnOnce(Arc<dyn VectorStore>) -> Fut,
    Fut: std::future::Future<Output = Arc<dyn VectorStore>>,
{
    setup_reply_in(|_| {}, store, emb)
}

/// [`setup_reply`] with `prepare` run on the project folder first.
fn setup_reply_in<F, Fut>(
    prepare: impl FnOnce(&std::path::Path),
    store: F,
    emb: Arc<dyn Embedder>,
) -> Value
where
    F: FnOnce(Arc<dyn VectorStore>) -> Fut,
    Fut: std::future::Future<Output = Arc<dyn VectorStore>>,
{
    // Setup checks project_root against NEUROSTRATA_PROJECT_ROOT when it is
    // set; sibling tests set it under this lock.
    let _env_guard = crate::daemon::project_root_env_test_lock_blocking();
    // Setup writes skills and patches agents under HOME: never the real one.
    let _home = crate::rebac::tests::HomeGuard::empty();
    let root = std::env::temp_dir().join(format!("ns-setup-fail-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    prepare(&root);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let reply = runtime.block_on(async {
        let store = store(store_with_namespace("webproj").await).await;
        handle_task_setup(
            json!({ "namespace": "webproj", "project_root": root.to_string_lossy() }),
            emb,
            store,
        )
        .await
    });
    std::fs::remove_dir_all(&root).ok();
    serde_json::from_str(&reply).expect("json reply")
}

fn js_suggestion(reply: &Value) -> &Value {
    reply["suggested_rules"]
        .as_array()
        .expect("suggested rules")
        .iter()
        .find(|r| {
            r["content"]
                .as_str()
                .is_some_and(|c| c.starts_with(JS_RULE_PREFIX))
        })
        .unwrap_or_else(|| panic!("the JS suggestion: {reply}"))
}

/// Fails to embed the JS suggestion; every other text embeds as the stub does.
struct SuggestionFailingEmbedder;

#[async_trait::async_trait]
impl Embedder for SuggestionFailingEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        if text.starts_with(JS_RULE_PREFIX) {
            anyhow::bail!("injected embed failure");
        }
        StubEmbedder.embed(text).await
    }

    fn dimensions(&self) -> usize {
        4
    }
}

#[test]
fn task_setup_reports_a_failed_registry_write_of_setup_state() {
    let ok = setup_reply(|store| async move { store }, emb());
    assert_eq!(ok["setup_state"], json!({ "recorded": true }), "{ok}");

    let failed = setup_reply(
        |inner| async move {
            Arc::new(FaultStore {
                fail_doctor_state_upsert: true,
                ..FaultStore::new(inner)
            }) as Arc<dyn VectorStore>
        },
        emb(),
    );
    assert_eq!(failed["setup_state"]["recorded"], json!(false), "{failed}");
    let error = failed["setup_state"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("injected doctor state write failure"),
        "the error names the failed write: {failed}"
    );
}

/// A failed registry write still compares against the state the read found:
/// wires an earlier setup recorded are not listed as new again.
#[test]
fn task_setup_failed_state_write_keeps_the_earlier_lifecycle_baseline() {
    let failed = setup_reply(
        |inner| async move {
            crate::registry::cache_project_root(&inner, Some(&emb()), "webproj", "/example/old")
                .await;
            let (_, _, seeded) = record_setup_doctor_state(&inner, "webproj").await;
            assert_eq!(seeded, json!({ "recorded": true }));
            Arc::new(FaultStore {
                fail_doctor_state_upsert: true,
                ..FaultStore::new(inner)
            }) as Arc<dyn VectorStore>
        },
        emb(),
    );
    assert_eq!(failed["setup_state"]["recorded"], json!(false), "{failed}");
    assert_eq!(
        failed["lifecycle_delta"],
        json!({
            "new_automatic_wires": [],
            "new_reminder_wires": [],
            "new_fires_on_triggers": [],
        }),
        "{failed}"
    );
}

#[test]
fn task_setup_marks_a_suggestion_whose_embedding_failed() {
    let ok = setup_reply(|store| async move { store }, emb());
    let checked = js_suggestion(&ok);
    assert_eq!(checked["similarity_checked"], json!(true), "{ok}");
    assert!(checked.get("similarity_error").is_none(), "{ok}");

    let failed = setup_reply(
        |store| async move { store },
        Arc::new(SuggestionFailingEmbedder),
    );
    let suggestion = js_suggestion(&failed);
    assert_eq!(suggestion["similarity_checked"], json!(false), "{failed}");
    assert_eq!(suggestion["similar_existing"], json!([]), "{failed}");
    let error = suggestion["similarity_error"].as_str().unwrap_or_default();
    assert!(error.contains("injected embed failure"), "{failed}");
}

#[test]
fn task_setup_marks_a_suggestion_whose_similarity_search_failed() {
    let failed = setup_reply(
        |inner| async move {
            Arc::new(FaultStore {
                fail_search: true,
                ..FaultStore::new(inner)
            }) as Arc<dyn VectorStore>
        },
        emb(),
    );
    let suggestion = js_suggestion(&failed);
    assert_eq!(suggestion["similarity_checked"], json!(false), "{failed}");
    assert_eq!(suggestion["similar_existing"], json!([]), "{failed}");
    let error = suggestion["similarity_error"].as_str().unwrap_or_default();
    assert!(error.contains("injected search failure"), "{failed}");
}

/// A legacy pre-push hook and a `.beads` file: setup creates two tasks.
fn legacy_hook_and_beads(root: &std::path::Path) {
    std::fs::write(root.join(".git/hooks/pre-push"), "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::create_dir_all(root.join(".beads")).unwrap();
    std::fs::write(root.join(".beads/issues.jsonl"), "{\"id\":\"b-1\"}\n").unwrap();
}

/// A setup task that cannot be created ends nothing: the reply still lists
/// the task created before it and every other outcome, and names the step.
#[test]
fn task_setup_reports_earlier_outcomes_when_a_later_task_fails() {
    let ok = setup_reply_in(legacy_hook_and_beads, |store| async move { store }, emb());
    assert_eq!(
        ok["tasks_created"].as_array().map(Vec::len),
        Some(2),
        "{ok}"
    );
    assert_eq!(ok["setup_errors"], json!([]), "{ok}");

    let failed = setup_reply_in(
        legacy_hook_and_beads,
        |inner| async move {
            Arc::new(FaultStore {
                fail_upsert_content_prefix: Some("Migrate ".to_string()),
                ..FaultStore::new(inner)
            }) as Arc<dyn VectorStore>
        },
        emb(),
    );
    let created = failed["tasks_created"].as_array().expect("tasks_created");
    assert_eq!(created.len(), 1, "{failed}");
    assert!(
        created[0]["title"]
            .as_str()
            .is_some_and(|t| t.contains("legacy pre-push hook")),
        "{failed}"
    );
    let errors = failed["setup_errors"].as_array().expect("setup_errors");
    assert_eq!(errors.len(), 1, "{failed}");
    assert_eq!(errors[0]["step"], json!("beads_migration_task"), "{failed}");
    assert!(
        errors[0]["error"]
            .as_str()
            .is_some_and(|e| e.contains("injected task write failure")),
        "{failed}"
    );
    assert_eq!(
        failed["setup_state"],
        json!({ "recorded": true }),
        "{failed}"
    );
    assert!(failed["root_marker"].is_object(), "{failed}");
    let import_listed = failed["instructions"]
        .as_array()
        .expect("instructions")
        .iter()
        .any(|i| {
            i["cmd"]
                .as_str()
                .is_some_and(|c| c.contains("--from-beads"))
        });
    assert!(import_listed, "the import command survives: {failed}");
}

/// A search the store cut short is not a clean comparison, even when its
/// page came back short: the check widens to the bound and then reports it.
#[test]
fn task_setup_marks_a_suggestion_whose_search_was_cut_short() {
    let failed = setup_reply(
        |inner| async move {
            Arc::new(FaultStore {
                report_incomplete_search: true,
                ..FaultStore::new(inner)
            }) as Arc<dyn VectorStore>
        },
        emb(),
    );
    let suggestion = js_suggestion(&failed);
    assert_eq!(suggestion["similarity_checked"], json!(false), "{failed}");
    let error = suggestion["similarity_error"].as_str().unwrap_or_default();
    assert!(error.contains("hit its bound"), "{failed}");
}

/// A full window the store's own filters cut short may hide rows past it,
/// so the check widens to the bound and reports it, as for a cut-short scan.
#[test]
fn task_setup_widens_past_a_full_window_cut_short() {
    let failed = setup_reply(
        |inner| async move {
            Arc::new(FaultStore {
                report_window_filled: true,
                ..FaultStore::new(inner)
            }) as Arc<dyn VectorStore>
        },
        emb(),
    );
    let suggestion = js_suggestion(&failed);
    assert_eq!(suggestion["similarity_checked"], json!(false), "{failed}");
    let error = suggestion["similarity_error"].as_str().unwrap_or_default();
    assert!(error.contains("hit its bound"), "{failed}");
}

/// Runs `record_setup_doctor_state` for `webproj` on a current-thread runtime.
fn recorded_setup_state<F, Fut>(store: F) -> Value
where
    F: FnOnce(Arc<dyn VectorStore>) -> Fut,
    Fut: std::future::Future<Output = Arc<dyn VectorStore>>,
{
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = store(store_with_namespace("webproj").await).await;
            record_setup_doctor_state(&store, "webproj").await.2
        })
}

#[test]
fn task_setup_state_names_a_missing_registry_row() {
    let state = recorded_setup_state(|store| async move {
        let row = crate::registry::registry_row_id("webproj");
        store.delete("webproj", &row).await.ok();
        assert!(store.get("webproj", &row).await.unwrap().is_none());
        store
    });
    assert_eq!(state["recorded"], json!(false), "{state}");
    assert!(
        state["error"]
            .as_str()
            .is_some_and(|e| e.contains("has no registry row")),
        "{state}"
    );
}

#[test]
fn task_setup_state_names_a_failed_registry_read() {
    let state = recorded_setup_state(|inner| async move {
        Arc::new(FaultStore {
            fail_get_id: Some(crate::registry::registry_row_id("webproj")),
            ..FaultStore::new(inner)
        }) as Arc<dyn VectorStore>
    });
    assert_eq!(state["recorded"], json!(false), "{state}");
    let error = state["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("could not be read") && error.contains("injected get failure"),
        "{state}"
    );
}

/// A store built inside the setup's runtime.
type StoreFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Arc<dyn VectorStore>>>>;

/// The store refuses to create a task whose content starts with `prefix`.
fn failing_task_write(prefix: &'static str) -> impl FnOnce(Arc<dyn VectorStore>) -> StoreFuture {
    move |inner| {
        Box::pin(async move {
            Arc::new(FaultStore {
                fail_upsert_content_prefix: Some(prefix.to_string()),
                ..FaultStore::new(inner)
            }) as Arc<dyn VectorStore>
        })
    }
}

/// A failed legacy-hook task goes into `setup_errors`, and setup still
/// creates the beads task after it.
#[test]
fn task_setup_carries_on_when_the_legacy_hook_task_fails() {
    let failed = setup_reply_in(
        legacy_hook_and_beads,
        failing_task_write("Replace the legacy"),
        emb(),
    );
    let errors = failed["setup_errors"].as_array().expect("setup_errors");
    assert_eq!(errors.len(), 1, "{failed}");
    assert_eq!(errors[0]["step"], json!("legacy_hook_task"), "{failed}");
    let created = failed["tasks_created"].as_array().expect("tasks_created");
    assert_eq!(created.len(), 1, "{failed}");
    assert!(
        created[0]["title"]
            .as_str()
            .is_some_and(|t| t.starts_with("Migrate ")),
        "{failed}"
    );
    assert_eq!(
        failed["setup_state"],
        json!({ "recorded": true }),
        "{failed}"
    );
}

/// In a project without git, a failed gate-point task goes into
/// `setup_errors` and the rest of the reply stays.
#[test]
fn task_setup_carries_on_when_the_gate_point_task_fails() {
    let no_git = |root: &std::path::Path| std::fs::remove_dir_all(root.join(".git")).unwrap();
    let ok = setup_reply_in(no_git, |store| async move { store }, emb());
    assert!(
        ok["tasks_created"]
            .as_array()
            .expect("tasks_created")
            .iter()
            .any(|t| t["title"]
                .as_str()
                .is_some_and(|t| t.starts_with("Identify and wire"))),
        "{ok}"
    );

    let failed = setup_reply_in(no_git, failing_task_write("Identify and wire"), emb());
    let errors = failed["setup_errors"].as_array().expect("setup_errors");
    assert_eq!(errors.len(), 1, "{failed}");
    assert_eq!(errors[0]["step"], json!("gate_point_task"), "{failed}");
    assert_eq!(
        failed["setup_state"],
        json!({ "recorded": true }),
        "{failed}"
    );
    assert!(failed["root_marker"].is_object(), "{failed}");
    assert!(failed["harness_plugins"].is_object(), "{failed}");
}
