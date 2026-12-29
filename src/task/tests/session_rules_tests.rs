//! What the daemon writes into `active_session.json` now that the plugins ask
//! for the Golden Rules themselves: no rules, unless a plugin in the folder is
//! an older one that still reads them there and could not be refreshed.

use super::*;

const NS: &str = "MyProj";
const RULE_KEYS: [&str; 3] = [
    "golden_rules",
    "golden_rule_sources",
    "subagent_prompt_injection",
];
const SID: &str = "s1";
const CURRENT_BUNDLE: &str = "export const RULES_FROM_DAEMON = true;\n";
const OLD_BUNDLE: &str = "export function workingSetInjection() {}\n";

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

fn bundle_path(root: &std::path::Path, harness: &str) -> std::path::PathBuf {
    root.join(".NeuroStrata/plugins")
        .join(harness)
        .join("dist/index.js")
}

fn put_bundle(root: &std::path::Path, harness: &str, text: &str) {
    let path = bundle_path(root, harness);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A home folder of its own, so a plugin refresh writes nothing outside the
/// test's folders.
fn temp_home() -> (tempfile::TempDir, crate::rebac::tests::EnvGuard) {
    let home = tempfile::tempdir().unwrap();
    let guard = crate::rebac::tests::EnvGuard::set("HOME", &home.path().to_string_lossy());
    (home, guard)
}

/// Fields of the session file no write here owns.
fn other_fields() -> Value {
    json!({
        "handoffs": [{ "task_id": "t-else", "note": "their note" }],
        "conceptual_bridges": [{ "id": "b-1" }],
        "working_set": { "schema_version": 1, "roots": [] },
        "pending_events": [{ "kind": "start", "session": "s-queued" }],
        "a_field_of_a_later_build": { "keep": [1, 2, 3] },
    })
}

/// Puts the rule fields an older daemon wrote, and [`other_fields`], into the
/// session file.
fn put_old_fields(root: &std::path::Path) -> Value {
    let path = session_events::active_session_path(root);
    let mut file = if path.exists() {
        stored_session(root)
    } else {
        json!({ "namespace": NS })
    };
    let fields = json!({
        "golden_rules": ["[rule] g-a:  spaced   \u{201c}text\u{201d}", "[rule] g-b: second"],
        "golden_rule_sources": [{ "namespace": "global", "id": "g-a", "type": "rule", "line": 0 }],
        "subagent_prompt_injection": "### an old brief",
    });
    for (key, value) in fields
        .as_object()
        .unwrap()
        .iter()
        .chain(other_fields().as_object().unwrap())
    {
        file[key] = value.clone();
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
    file
}

fn assert_no_rules(root: &std::path::Path, step: &str) {
    let file = stored_session(root);
    for key in RULE_KEYS {
        assert!(file.get(key).is_none(), "{step}: '{key}' stayed: {file}");
    }
    assert_other_fields(&file, step);
}

fn assert_other_fields(file: &Value, step: &str) {
    for (key, value) in other_fields().as_object().unwrap() {
        assert_eq!(&file[key], value, "{step}: {file}");
    }
}

/// The rule lines and their sources, as serialized.
fn rule_lines(file: &Value) -> String {
    format!("{}{}", file["golden_rules"], file["golden_rule_sources"])
}

/// Claim, note, memory change, release and completion each take the rule
/// fields out and leave every other field, and the other session's record.
#[test]
fn a_write_removes_rules_and_the_brief_copy() {
    with_store(|store, root| async move {
        let root = root.path();
        put_bundle(root, "claude", CURRENT_BUNDLE);
        put_bundle(root, "codex", CURRENT_BUNDLE);
        let theirs = create_task(&store, NS, "their work", 2).await;
        claim_from(&store, &theirs, "s-other", root).await;
        let other = |file: &Value| {
            let mut entry = file["sessions"]["s-other"].clone();
            entry.as_object_mut().unwrap().remove("attestation");
            entry
        };
        let other_before = other(&stored_session(root));
        let id = create_task(&store, NS, "the work", 2).await;

        put_old_fields(root);
        claim_from(&store, &id, "s1", root).await;
        assert_no_rules(root, "claim");
        assert_eq!(stored_session(root)["task_id"], json!(id));

        put_old_fields(root);
        note_on(&store, &id, "s1", "Next: write the parser").await;
        assert_no_rules(root, "note");
        let file = stored_session(root);
        assert_eq!(file["handoff_note"], json!("Next: write the parser"));

        put_old_fields(root);
        let args = json!({ "project_root": root.to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        assert_no_rules(root, "memory change");

        put_old_fields(root);
        let args = json!({
            "namespace": NS, "id": id, "session_id": SID, "status": "open", "note": "released"
        });
        handle_task_update(args, emb(), store.clone()).await;
        assert_no_rules(root, "release");
        assert!(stored_session(root)["sessions"].get("s1").is_none());

        claim_from(&store, &id, "s1", root).await;
        put_old_fields(root);
        complete_with(&store, &id, json!({ "session_id": SID }))
            .await
            .unwrap();
        assert_no_rules(root, "completion");
        let file = stored_session(root);
        assert!(file["sessions"].get("s1").is_none(), "{file}");
        assert_eq!(other(&file), other_before, "{file}");
    });
}

/// A session start that takes over another session's claim, and a proof
/// written for a claim in another folder, take the rules out too.
#[test]
fn a_session_start_and_a_proof_write_remove_the_rules() {
    with_store(|store, root| async move {
        ensure_test_credential_tokens();
        let root = root.path();
        let (old, new) = ("s-old", "s-new");
        let id = create_task(&store, NS, "handed over", 2).await;
        claim_from(&store, &id, "s-old", root).await;
        put_old_fields(root);
        for body in [
            json!({ "namespace": NS, "session_id": old, "kind": "end" }),
            json!({ "namespace": NS, "session_id": new, "kind": "start", "replaces": old }),
        ] {
            let mut body = body;
            body["folder"] = json!(root.to_string_lossy());
            session_events::handle_session_event(
                session_events::SessionEvent::from_json(&body),
                store.clone(),
                "admin",
            )
            .await;
        }
        assert_no_rules(root, "session start");
        assert_eq!(
            stored_session(root)["sessions"]["s-new"]["task_id"],
            json!(id)
        );

        let start = git_checkout();
        put_old_fields(start.path());
        assert!(write_session_proof(&store, start.path(), NS, &[id.as_str()], "s-new").await);
        assert_no_rules(start.path(), "proof");
    });
}

/// Rules are never written, so a refresh after a memory change cannot put
/// older rules over newer ones.
#[test]
fn a_memory_change_writes_no_rule() {
    with_store(|store, root| async move {
        put_rule(&store, NS, "p-1", "pinned rule", json!({ "pinned": true })).await;
        let args = json!({ "project_root": root.path().to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        let file = stored_session(root.path());
        assert_eq!(file["namespace"], json!(NS), "{file}");
        assert!(!file.to_string().contains("pinned rule"), "{file}");
        assert!(file.get("golden_rules").is_none(), "{file}");
    });
}

/// An older plugin is refreshed before the write, which then takes the rule
/// fields out: no second write is needed.
#[test]
fn an_old_bundle_is_refreshed_and_the_lines_go_in_the_same_write() {
    with_store(|store, root| async move {
        let (_home, _guard) = temp_home();
        let root = root.path();
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        for step in ["claim", "completion"] {
            let id = create_task(&store, NS, "the work", 2).await;
            if step == "completion" {
                claim_from(&store, &id, "s1", root).await;
            }
            put_bundle(root, "claude", OLD_BUNDLE);
            put_bundle(root, "opencode", OLD_BUNDLE);
            put_old_fields(root);
            assert!(!harness_plugins::installed_plugins_ask_daemon(root));
            if step == "claim" {
                claim_from(&store, &id, "s1", root).await;
            } else {
                complete_with(&store, &id, json!({ "session_id": SID }))
                    .await
                    .unwrap();
            }
            assert!(
                harness_plugins::installed_plugins_ask_daemon(root),
                "{step}"
            );
            assert_no_rules(root, step);
        }
    });
}

/// A plugin that cannot be refreshed (its bundle is a symlink, which the
/// installer refuses) still finds its rules, byte for byte. The refresh runs
/// and warns once, not on each write; once the bundle is current the lines go.
#[cfg(unix)]
#[test]
fn a_failed_refresh_keeps_the_lines() {
    with_store(|store, root| async move {
        let (_home, _guard) = temp_home();
        let logs = crate::util::CapturedLogs::default();
        let _logs = tracing::dispatcher::set_default(&logs.warn_dispatch());
        let root = root.path();
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        put_bundle(root, "codex", CURRENT_BUNDLE);
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("index.js");
        std::fs::write(&target, OLD_BUNDLE).unwrap();
        let bundle = bundle_path(root, "claude");
        std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &bundle).unwrap();

        let id = create_task(&store, NS, "the work", 2).await;
        let before = put_old_fields(root);
        claim_from(&store, &id, "s1", root).await;
        let file = stored_session(root);
        assert_eq!(rule_lines(&file), rule_lines(&before));
        assert_other_fields(&file, "claim");
        // The brief stays the claimed task's own, never another task's.
        assert_ne!(file["subagent_prompt_injection"], json!("### an old brief"));
        let refreshed = root.join(".agents/skills/neurostrata/SKILL.md");
        std::fs::remove_file(&refreshed).expect("the refresh ran");

        note_on(&store, &id, "s1", "Next: write the parser").await;
        let file = stored_session(root);
        assert_eq!(rule_lines(&file), rule_lines(&before));
        assert_eq!(file["handoff_note"], json!("Next: write the parser"));
        complete_with(&store, &id, json!({ "session_id": SID }))
            .await
            .unwrap();
        let file = stored_session(root);
        assert_eq!(rule_lines(&file), rule_lines(&before));
        assert!(file.get("task_id").is_none(), "{file}");
        assert!(!refreshed.exists(), "a later write ran the refresh again");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), OLD_BUNDLE);
        let warnings = logs.text().matches("keeps its Golden Rule lines").count();
        assert_eq!(warnings, 1, "{}", logs.text());

        std::fs::remove_file(&bundle).unwrap();
        put_bundle(root, "claude", CURRENT_BUNDLE);
        let args = json!({ "project_root": root.to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        assert_no_rules(root, "after a later refresh");
    });
}

#[test]
fn an_unreadable_bundle_counts_as_old() {
    with_store(|store, root| async move {
        let (_home, _guard) = temp_home();
        let root = root.path();
        let current = || harness_plugins::installed_plugins_ask_daemon(root);
        assert!(current(), "no plugin at all");
        put_bundle(root, "codex", CURRENT_BUNDLE);
        std::fs::create_dir_all(root.join(".NeuroStrata/plugins/hermes")).unwrap();
        assert!(current(), "a folder without a bundle has no old one");
        put_bundle(root, "claude", OLD_BUNDLE);
        assert!(!current(), "one old bundle is enough");
        std::fs::write(bundle_path(root, "claude"), b"\xff\xfe").unwrap();
        assert!(!current(), "not text");
        // A folder in the bundle's place can be neither read nor replaced.
        std::fs::remove_file(bundle_path(root, "claude")).unwrap();
        std::fs::create_dir_all(bundle_path(root, "claude")).unwrap();
        assert!(!current(), "not a file");

        let before = put_old_fields(root);
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        assert_eq!(rule_lines(&stored_session(root)), rule_lines(&before));
    });
}

/// A write that names another project's folder refreshes nothing there.
#[test]
fn another_projects_plugins_are_not_refreshed() {
    with_store(|store, root| async move {
        let (_home, _guard) = temp_home();
        let root = root.path();
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        put_bundle(root, "claude", OLD_BUNDLE);
        std::fs::write(
            root.join(".NeuroStrata/config.json"),
            r#"{"version":1,"namespace":"OtherProj"}"#,
        )
        .unwrap();
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        let bundle = std::fs::read_to_string(bundle_path(root, "claude")).unwrap();
        assert_eq!(bundle, OLD_BUNDLE);
    });
}

/// With no rule lines beside it the note has the section to itself; beside
/// kept lines it takes only the room they leave, and never cuts them.
#[test]
fn the_handoff_note_gets_the_whole_section_budget() {
    with_store(|store, root| async move {
        let root = root.path();
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        note_on(&store, &id, "s1", &"n".repeat(6000)).await;
        let note_len = || stored_session(root)["handoff_note"].as_str().unwrap().len();
        assert_eq!(note_len(), SESSION_START_SECTION_MAX_BYTES);

        harness_plugins::put_unrefreshable_plugin(root);
        for (line_bytes, most) in [
            (100, SESSION_START_SECTION_MAX_BYTES / 4),
            (3800, SESSION_START_SECTION_MAX_BYTES - 3802),
        ] {
            let mut file = stored_session(root);
            file["golden_rules"] = json!(["r".repeat(line_bytes)]);
            let path = session_events::active_session_path(root);
            std::fs::write(&path, file.to_string()).unwrap();
            note_on(&store, &id, "s1", &"m".repeat(6000)).await;
            let after = stored_session(root);
            assert_eq!(after["golden_rules"], file["golden_rules"]);
            assert_eq!(note_len(), most);
        }
    });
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

/// A session file that is there but cannot be read (a transient I/O error,
/// not a missing file) gets nothing written.
#[test]
fn an_unreadable_session_file_is_left_byte_identical() {
    with_store(|store, root| async move {
        put_old_fields(root.path());
        let path = session_events::active_session_path(root.path());
        let bytes = std::fs::read(&path).unwrap();
        super::super::FAILING_SESSION_READS
            .lock()
            .unwrap()
            .push(path.clone());
        let args = json!({ "project_root": root.path().to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        super::super::FAILING_SESSION_READS
            .lock()
            .unwrap()
            .retain(|p| p != &path);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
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
        let mut fired = 0;
        for nth in 0..16 {
            let before = std::fs::read(&path).unwrap();
            super::super::fail_session_read_at(&path, nth);
            refresh_active_session_file(&base, root.path(), NS, None, None).await;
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
