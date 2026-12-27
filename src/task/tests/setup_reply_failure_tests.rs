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
    // Setup checks project_root against NEUROSTRATA_PROJECT_ROOT when it is
    // set; sibling tests set it under this lock.
    let _env_guard = crate::daemon::project_root_env_test_lock_blocking();
    let root = std::env::temp_dir().join(format!("ns-setup-fail-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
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
