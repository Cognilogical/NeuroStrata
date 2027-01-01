//! The Golden Rule lines the daemon keeps in `active_session.json`: the
//! project's current public rules, for a plugin that gets no answer from the
//! daemon and for one from before the plugins asked it.

use super::*;

const NS: &str = "MyProj";
const SID: &str = "s1";
const CURRENT_BUNDLE: &str = "export const RULES_FROM_DAEMON = true;\n";
/// The rules every store here holds, as an old plugin reads them.
const CURRENT_LINES: [&str; 2] = ["[rule] g-a: ALWAYS: first", "[rule] g-b: ALWAYS: second"];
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
/// with a store holding `MyProj`, `global` and the rules of
/// [`CURRENT_LINES`], and a git checkout root.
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
            put_rule(&base, "global", "g-a", "first", json!({})).await;
            put_rule(&base, "global", "g-b", "second", json!({})).await;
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

fn runner_path(root: &std::path::Path, harness: &str) -> std::path::PathBuf {
    root.join(".NeuroStrata/plugins")
        .join(harness)
        .join("cli-hook.mjs")
}

/// Whether no bundle in `root` reads its rules from the session file.
fn current(root: &std::path::Path) -> bool {
    harness_plugins::installed_plugins_ask_daemon(root) != Some(false)
}

/// A git checkout `main` in `base` with a linked worktree `linked`.
fn main_and_worktree(base: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = dunce::canonicalize(base).unwrap();
    let (main, linked) = (base.join("main"), base.join("linked"));
    std::fs::create_dir_all(&main).unwrap();
    let folder = linked.to_string_lossy().to_string();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"],
        &["worktree", "add", "-q", "-b", "linked", &folder],
    ] {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&main)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }
    (main, linked)
}

/// Every file under `dir`, by path, with its bytes.
fn files_under(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(next) = dirs.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let name = path.strip_prefix(dir).unwrap().to_string_lossy();
                found.insert(name.replace('\\', "/"), std::fs::read(&path).unwrap());
            }
        }
    }
    found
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

/// The write left the current rules, the block of `active_task` (none without
/// one), and nothing of an older daemon's fields.
fn assert_rules_saved(root: &std::path::Path, active_task: Option<&str>, step: &str) {
    let file = stored_session(root);
    assert_current_lines(&file, step);
    let block = file
        .get("subagent_prompt_injection")
        .and_then(Value::as_str);
    match active_task {
        Some(id) => assert!(block.is_some_and(|b| b.contains(id)), "{step}: {file}"),
        None => assert_eq!(block, None, "{step}: {file}"),
    }
    assert_ne!(block, Some("### an old brief"), "{step}");
    assert_other_fields(&file, step);
}

/// The write cleared a finished task and left the lines as they were.
fn assert_lines_untouched(root: &std::path::Path, before: &Value, step: &str) {
    let file = stored_session(root);
    assert_eq!(
        file["golden_rules"], before["golden_rules"],
        "{step}: {file}"
    );
    assert!(
        file.get("subagent_prompt_injection").is_none(),
        "{step}: {file}"
    );
    assert_other_fields(&file, step);
}

fn assert_other_fields(file: &Value, step: &str) {
    for (key, value) in other_fields().as_object().unwrap() {
        assert_eq!(&file[key], value, "{step}: {file}");
    }
}

/// The lines are the store's current rules, whatever an older daemon wrote.
fn assert_current_lines(file: &Value, step: &str) {
    let mut lines: Vec<&str> = file["golden_rules"]
        .as_array()
        .unwrap_or_else(|| panic!("{step}: no rule lines: {file}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, CURRENT_LINES, "{step}: {file}");
    assert!(file.get("golden_rule_sources").is_none(), "{step}: {file}");
}

/// Claim, note, memory change and an update that claims each save the current
/// rules; a release and a completion leave the lines alone. Every other field
/// and the other session's record stay.
#[test]
fn a_write_saves_the_current_rules() {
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
        assert_rules_saved(root, Some(&id), "claim");
        assert_eq!(stored_session(root)["task_id"], json!(id));

        put_old_fields(root);
        note_on(&store, &id, "s1", "Next: write the parser").await;
        assert_rules_saved(root, Some(&id), "note");
        let file = stored_session(root);
        assert_eq!(file["handoff_note"], json!("Next: write the parser"));

        put_old_fields(root);
        let args = json!({ "project_root": root.to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        assert_rules_saved(root, Some(&id), "memory change");

        let before = put_old_fields(root);
        let args = json!({
            "namespace": NS, "id": id, "session_id": SID, "status": "open", "note": "released"
        });
        handle_task_update(args, emb(), store.clone()).await;
        assert_lines_untouched(root, &before, "release");
        assert!(stored_session(root)["sessions"].get("s1").is_none());

        put_old_fields(root);
        let args = json!({
            "namespace": NS, "id": id, "session_id": SID, "assignee": SID,
            "status": "in_progress", "worktree": root.to_string_lossy()
        });
        handle_task_update(args, emb(), store.clone()).await;
        assert_rules_saved(root, Some(&id), "an update that claims");
        assert_eq!(stored_session(root)["sessions"]["s1"]["task_id"], json!(id));

        let before = put_old_fields(root);
        complete_with(&store, &id, json!({ "session_id": SID }))
            .await
            .unwrap();
        assert_lines_untouched(root, &before, "completion");
        let file = stored_session(root);
        assert!(file["sessions"].get("s1").is_none(), "{file}");
        assert_eq!(other(&file), other_before, "{file}");
    });
}

/// A session start that takes over another session's claim, and a proof
/// written for a claim in another folder, save the current rules too.
#[test]
fn a_session_start_and_a_proof_write_save_the_rules() {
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
        assert_rules_saved(root, Some(&id), "session start");
        assert_eq!(
            stored_session(root)["sessions"]["s-new"]["task_id"],
            json!(id)
        );

        let start = git_checkout();
        put_old_fields(start.path());
        assert!(write_session_proof(&store, start.path(), NS, &[id.as_str()], "s-new").await);
        assert_rules_saved(start.path(), None, "proof");
    });
}

/// A project without plugins or a session file gets the lines with the first
/// write, here a memory change; a restricted rule is never among them.
#[test]
fn a_memory_change_saves_the_rules_everyone_may_read() {
    with_store(|store, root| async move {
        put_rule(&store, NS, "p-1", "pinned rule", json!({ "pinned": true })).await;
        let secret = json!({ "pinned": true, "visible_to": ["someone-else"] });
        put_rule(&store, NS, "p-2", "secret rule", secret).await;
        let args = json!({ "project_root": root.path().to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        let file = stored_session(root.path());
        assert_eq!(file["namespace"], json!(NS), "{file}");
        let mut lines: Vec<&str> = file["golden_rules"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        lines.sort_unstable();
        let all = [&CURRENT_LINES[..], &["[rule] p-1: ALWAYS: pinned rule"]].concat();
        assert_eq!(lines, all, "{file}");
        assert!(!file.to_string().contains("secret rule"), "{file}");
    });
}

/// An older plugin is refreshed before the write, which saves the rules in the
/// same step.
#[test]
fn an_old_bundle_is_refreshed_in_the_same_write() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let root = root.path();
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        for step in ["claim", "completion"] {
            let id = create_task(&store, NS, "the work", 2).await;
            if step == "completion" {
                claim_from(&store, &id, "s1", root).await;
            }
            put_bundle(root, "claude", OLD_BUNDLE);
            put_bundle(root, "codex", OLD_BUNDLE);
            let before = put_old_fields(root);
            assert!(!current(root));
            if step == "claim" {
                claim_from(&store, &id, "s1", root).await;
            } else {
                complete_with(&store, &id, json!({ "session_id": SID }))
                    .await
                    .unwrap();
            }
            assert!(current(root), "{step}");
            if step == "claim" {
                assert_rules_saved(root, Some(&id), step);
            } else {
                assert_lines_untouched(root, &before, step);
            }
        }
    });
}

/// A plugin that cannot be refreshed (its bundle is a symlink, which the
/// installer refuses) still finds its rules. The refresh runs
/// and warns once in ten minutes, not on each write. The current rules are
/// saved before and after the bundle is current.
#[cfg(unix)]
#[test]
fn a_failed_refresh_still_saves_the_rules() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let logs = crate::util::CapturedLogs::default();
        let _logs = tracing::dispatcher::set_default(&logs.warn_dispatch());
        let root = root.path();
        put_bundle(root, "codex", OLD_BUNDLE);
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("index.js");
        std::fs::write(&target, OLD_BUNDLE).unwrap();
        let bundle = bundle_path(root, "claude");
        std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &bundle).unwrap();

        let id = create_task(&store, NS, "the work", 2).await;
        put_old_fields(root);
        claim_from(&store, &id, "s1", root).await;
        let file = stored_session(root);
        assert_current_lines(&file, "saved");
        assert_other_fields(&file, "claim");
        // The brief stays the claimed task's own, never another task's.
        let brief = file["subagent_prompt_injection"].as_str();
        assert!(brief.is_some_and(|b| b.contains(&id)), "{file}");
        // The refresh ran: it made the other old bundle current.
        let codex = || std::fs::read_to_string(bundle_path(root, "codex")).unwrap();
        assert_ne!(codex(), OLD_BUNDLE);
        put_bundle(root, "codex", OLD_BUNDLE);

        note_on(&store, &id, "s1", "Next: write the parser").await;
        let file = stored_session(root);
        assert_current_lines(&file, "saved");
        assert_eq!(file["handoff_note"], json!("Next: write the parser"));
        complete_with(&store, &id, json!({ "session_id": SID }))
            .await
            .unwrap();
        let file = stored_session(root);
        assert_current_lines(&file, "saved");
        assert!(file.get("task_id").is_none(), "{file}");
        assert_eq!(codex(), OLD_BUNDLE, "a later write ran the refresh again");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), OLD_BUNDLE);
        let warnings = logs.text().matches("plugin was not refreshed").count();
        assert_eq!(warnings, 1, "{}", logs.text());

        // Ten minutes after a failure the refresh is tried again, once.
        let later = |secs| std::time::Instant::now() + std::time::Duration::from_secs(secs);
        let refresh = |now| harness_plugins::refresh_old_plugins(root, now);
        assert_eq!(refresh(later(540)), Ok(false));
        assert_eq!(codex(), OLD_BUNDLE);
        assert!(refresh(later(601)).is_err());
        assert_ne!(codex(), OLD_BUNDLE);
        assert_eq!(refresh(later(1140)), Ok(false));

        std::fs::remove_file(&bundle).unwrap();
        put_bundle(root, "claude", CURRENT_BUNDLE);
        let args = json!({ "project_root": root.to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        assert_rules_saved(root, None, "after a later refresh");
    });
}

#[test]
fn an_unreadable_bundle_counts_as_old() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let root = root.path();
        let current = || current(root);
        assert!(current(), "no plugin at all");
        put_bundle(root, "codex", CURRENT_BUNDLE);
        std::fs::create_dir_all(root.join(".NeuroStrata/plugins/muse")).unwrap();
        assert!(current(), "a folder without a bundle has no old one");
        put_bundle(root, "claude", OLD_BUNDLE);
        assert!(!current(), "one old bundle is enough");
        std::fs::write(bundle_path(root, "claude"), b"\xff\xfe").unwrap();
        assert!(!current(), "not text");
        // A folder in the bundle's place can be neither read nor replaced.
        std::fs::remove_file(bundle_path(root, "claude")).unwrap();
        std::fs::create_dir_all(bundle_path(root, "claude")).unwrap();
        assert!(!current(), "not a file");

        put_old_fields(root);
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        assert_current_lines(&stored_session(root), "saved");
    });
}

/// Old plugins are refreshed whether or not their harness is in use here,
/// and only their files: no harness config, nothing in the home folder.
#[test]
fn undetected_harnesses_are_refreshed_and_no_config_is_touched() {
    with_store(|store, root| async move {
        let home = crate::rebac::tests::HomeGuard::empty();
        let home_dir = crate::util::home_dir().unwrap();
        let root = root.path();
        for harness in ["codex", "pi"] {
            put_bundle(root, harness, OLD_BUNDLE);
            std::fs::write(runner_path(root, harness), "// old runner\n").unwrap();
        }
        let id = create_task(&store, NS, "the work", 2).await;
        let (at_home, here) = (files_under(&home_dir), files_under(root));
        claim_from(&store, &id, "s1", root).await;
        assert!(current(root));
        for harness in ["codex", "pi"] {
            let bundle = std::fs::read_to_string(bundle_path(root, harness)).unwrap();
            assert_ne!(bundle, OLD_BUNDLE, "{harness}");
        }
        assert_eq!(files_under(&home_dir), at_home);
        let others = |files: std::collections::BTreeMap<String, Vec<u8>>| {
            let ours = |name: &str| {
                name.starts_with(".NeuroStrata/plugins/")
                    || name.starts_with(".NeuroStrata/active_session.json")
            };
            files
                .into_iter()
                .filter(|(name, _)| !ours(name))
                .collect::<Vec<_>>()
        };
        assert_eq!(others(files_under(root)), others(here));
        assert!(!root.join(".NeuroStrata/plugins/claude").exists());
        drop(home);
    });
}

/// What this program ships counts as current, for every harness.
#[test]
fn every_shipped_bundle_and_runner_counts_as_current() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let now = std::time::Instant::now();
    for harness in harness_plugins::KNOWN_HARNESSES {
        // Hermes and fx have no bundle in the plugins folder.
        if harness_plugins::bundle_for(harness).is_none() {
            continue;
        }
        put_bundle(root, harness, OLD_BUNDLE);
        assert!(!current(root), "{harness}");
        assert_eq!(
            harness_plugins::refresh_old_plugins(root, now),
            Ok(true),
            "{harness}"
        );
        assert!(runner_path(root, harness).is_file(), "{harness}");
        assert!(current(root), "{harness}");
    }
    // Pi loads its extension: an older one beside a new bundle asks for none.
    let extension = root.join(".NeuroStrata/plugins/pi/pi-extension.mjs");
    std::fs::write(&extension, "// old extension\n").unwrap();
    assert!(!current(root));
    assert_eq!(harness_plugins::refresh_old_plugins(root, now), Ok(true));
    assert!(current(root));
}

/// The Hermes plugin lives in `.hermes`. The bundle an older release left in
/// the plugins folder is loaded by nothing and does not count.
#[test]
fn a_projects_hermes_plugin_is_checked_and_refreshed() {
    let _home = crate::rebac::tests::HomeGuard::empty();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    put_bundle(root, "hermes", OLD_BUNDLE);
    assert!(current(root), "the old folder");
    let bridge = root.join(".hermes/plugins/neurostrata/dist/bridge.mjs");
    std::fs::create_dir_all(bridge.parent().unwrap()).unwrap();
    std::fs::write(&bridge, OLD_BUNDLE).unwrap();
    assert!(!current(root));
    let now = std::time::Instant::now();
    assert_eq!(harness_plugins::refresh_old_plugins(root, now), Ok(true));
    assert!(current(root));
    assert_ne!(std::fs::read_to_string(&bridge).unwrap(), OLD_BUNDLE);
}

/// The Hermes plugin is looked at also when nothing else is installed here.
#[test]
fn an_old_hermes_plugin_counts_without_the_plugins_folder() {
    let _home = crate::rebac::tests::HomeGuard::empty();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    assert_eq!(harness_plugins::installed_plugins_ask_daemon(root), None);
    let bridge = root.join(".hermes/plugins/neurostrata/dist/bridge.mjs");
    std::fs::create_dir_all(bridge.parent().unwrap()).unwrap();
    std::fs::write(&bridge, OLD_BUNDLE).unwrap();
    let asks = || harness_plugins::installed_plugins_ask_daemon(root);
    assert_eq!(asks(), Some(false));
    let now = std::time::Instant::now();
    assert_eq!(harness_plugins::refresh_old_plugins(root, now), Ok(true));
    assert_eq!(asks(), Some(true));
}

/// The runner is what asks for the rules, so an older one beside a current
/// bundle is an old plugin, refreshed when it can be. The rules are saved
/// either way.
#[test]
fn a_runner_that_cannot_be_written_still_saves_the_rules() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let root = root.path();
        put_bundle(root, "codex", CURRENT_BUNDLE);
        assert!(current(root), "a bundle without a runner");
        std::fs::write(runner_path(root, "codex"), "// old runner\n").unwrap();
        assert!(!current(root), "an old runner beside a current bundle");
        put_old_fields(root);
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        assert!(current(root));
        assert_rules_saved(root, Some(&id), "claim");

        // A folder in the runner's place cannot be replaced. The bundle is
        // left old beside it, by this refresh and by a snapshot's.
        put_bundle(root, "claude", OLD_BUNDLE);
        std::fs::create_dir_all(runner_path(root, "claude")).unwrap();
        put_old_fields(root);
        note_on(&store, &id, "s1", "Next: write the parser").await;
        assert_current_lines(&stored_session(root), "saved");
        let bundle = || std::fs::read_to_string(bundle_path(root, "claude")).unwrap();
        assert_eq!(bundle(), OLD_BUNDLE);
        harness_plugins::auto_install_detected_plugins(
            root,
            harness_plugins::ConfigNamespace::Keep(None),
            Some("claude"),
        );
        assert_eq!(bundle(), OLD_BUNDLE);

        put_bundle(root, "claude", CURRENT_BUNDLE);
        assert!(!current(root), "a runner that cannot be read");
    });
}

/// A linked worktree without plugins is served by the main checkout's: also
/// while those are old, the worktree gets its rules, and nothing in the main
/// checkout is changed.
#[test]
fn a_worktree_without_a_bundle_has_rules_for_the_main_checkouts_old_plugin() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let (main, linked) = main_and_worktree(root.path());
        put_bundle(&main, "claude", OLD_BUNDLE);
        let mains = files_under(&main.join(".NeuroStrata"));
        put_old_fields(&linked);
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", &linked).await;
        let file = stored_session(&linked);
        assert_eq!(file["task_id"], json!(id), "{file}");
        assert_current_lines(&file, "saved");
        assert_eq!(files_under(&main.join(".NeuroStrata")), mains);

        put_bundle(&main, "claude", CURRENT_BUNDLE);
        note_on(&store, &id, "s1", "Next: write the parser").await;
        assert_rules_saved(
            &linked,
            Some(&id),
            "once the main checkout's plugin is current",
        );
        assert!(!linked.join(".NeuroStrata/plugins").exists());
    });
}

/// The main checkout's copy may be the one that runs, whatever the worktree
/// has of its own: the worktree's file has the rules for an old plugin there.
#[test]
fn a_worktree_with_its_own_plugin_has_rules_for_the_main_checkouts_old_plugin() {
    for (own, text) in [
        ("codex", CURRENT_BUNDLE),
        ("codex", OLD_BUNDLE),
        ("claude", CURRENT_BUNDLE),
    ] {
        with_store(|store, root| async move {
            let _home = crate::rebac::tests::HomeGuard::empty();
            let (main, linked) = main_and_worktree(root.path());
            put_bundle(&main, "claude", OLD_BUNDLE);
            put_bundle(&linked, own, text);
            let mains = files_under(&main.join(".NeuroStrata"));
            put_old_fields(&linked);
            let id = create_task(&store, NS, "the work", 2).await;
            claim_from(&store, &id, "s1", &linked).await;
            assert_current_lines(&stored_session(&linked), "saved");
            assert!(current(&linked), "its own plugin");
            // The main checkout's plugin does not hold up a later refresh here.
            put_bundle(&linked, own, OLD_BUNDLE);
            note_on(&store, &id, "s1", "Next: write the parser").await;
            assert!(current(&linked), "its own plugin, again");
            assert_current_lines(&stored_session(&linked), "saved");
            assert_eq!(files_under(&main.join(".NeuroStrata")), mains);

            // Which checkout is the main one is remembered: with the link
            // gone, git could no longer tell.
            std::fs::remove_file(linked.join(".git")).unwrap();
            let refresh = |secs| {
                let now = std::time::Instant::now() + std::time::Duration::from_secs(secs);
                harness_plugins::refresh_old_plugins(&linked, now)
            };
            assert_eq!(refresh(0), Ok(false));
            assert_eq!(refresh(601), Ok(true));
        });
    }
}

/// These harnesses load the plugin once: a running one reads the file until
/// it is restarted, so the current rules are saved after the refresh too.
#[test]
fn a_plugin_that_may_still_run_finds_the_current_rules() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let logs = crate::util::CapturedLogs::default();
        let _logs = tracing::dispatcher::set_default(&logs.warn_dispatch());
        let (main, linked) = main_and_worktree(root.path());
        let id = create_task(&store, NS, "the work", 2).await;
        for harness in ["opencode", "pi", "openclaw"] {
            put_bundle(&main, harness, OLD_BUNDLE);
            put_old_fields(&main);
            claim_from(&store, &id, "s1", &main).await;
            assert!(current(&main), "{harness}");
            assert_rules_saved(&main, Some(&id), harness);

            put_old_fields(&linked);
            let args = json!({ "project_root": linked.to_string_lossy() });
            refresh_session_file_after_memory_mutation(&store, NS, &args).await;
            assert_rules_saved(&linked, None, harness);
        }
        // A completion decides it the same way, and leaves the lines as they are.
        put_bundle(&main, "opencode", CURRENT_BUNDLE);
        let before = put_old_fields(&main);
        complete_with(&store, &id, json!({ "session_id": SID }))
            .await
            .unwrap();
        let file = stored_session(&main);
        assert!(file.get("task_id").is_none(), "{file}");
        assert_eq!(file["golden_rules"], before["golden_rules"]);
        assert!(
            !logs.text().contains("plugin was not refreshed"),
            "{}",
            logs.text()
        );
    });
}

/// A file without lines gets them, and the note still has the whole section.
#[test]
fn a_file_without_lines_gets_them_beside_a_whole_note() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let root = root.path();
        put_rule(&store, NS, "p-1", "pinned rule", json!({ "pinned": true })).await;
        put_bundle(root, "opencode", CURRENT_BUNDLE);
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        note_on(&store, &id, "s1", &"n".repeat(6000)).await;
        let file = stored_session(root);
        assert!(
            file["golden_rules"].to_string().contains("pinned rule"),
            "{file}"
        );
        let note = file["handoff_note"].as_str().unwrap();
        assert_eq!(note.len(), SESSION_START_SECTION_MAX_BYTES);
    });
}

/// A new runner may not load an old bundle, so the runner is left alone when
/// the bundle's path is refused (here it is a folder).
#[test]
fn a_bundle_that_cannot_be_replaced_keeps_its_runner() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::create_dir_all(bundle_path(root, "claude")).unwrap();
    std::fs::write(runner_path(root, "claude"), "// old runner\n").unwrap();
    let now = std::time::Instant::now();
    assert!(harness_plugins::refresh_old_plugins(root, now).is_err());
    let runner = std::fs::read_to_string(runner_path(root, "claude")).unwrap();
    assert_eq!(runner, "// old runner\n");
}

/// A bundle is read again only when its size or modification time changed.
#[test]
fn a_bundle_is_read_again_only_after_it_changed() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let path = bundle_path(root, "claude");
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let put = |text: &str, at| {
        put_bundle(root, "claude", text);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(at).unwrap();
    };
    put(CURRENT_BUNDLE, at);
    assert!(current(root));
    let same_size = "x".repeat(CURRENT_BUNDLE.len());
    put(&same_size, at);
    assert!(current(root), "the remembered answer");
    put(&same_size, at + std::time::Duration::from_secs(1));
    assert!(!current(root), "a new modification time");
    put(CURRENT_BUNDLE, at + std::time::Duration::from_secs(2));
    assert!(current(root));
}

/// A write that names another project's folder refreshes nothing there.
#[test]
fn another_projects_plugins_are_not_refreshed() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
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

/// The note gets the whole 4,096 bytes, whatever rule lines stand beside it,
/// and never cuts them.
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
        for text_bytes in [100, 3800] {
            let rule = "r".repeat(text_bytes);
            put_rule(&store, NS, "p-1", &rule, json!({ "pinned": true })).await;
            note_on(&store, &id, "s1", &"m".repeat(6000)).await;
            let after = stored_session(root);
            assert!(after["golden_rules"].to_string().contains(&rule), "{after}");
            assert_eq!(note_len(), SESSION_START_SECTION_MAX_BYTES);
        }
    });
}

/// Rules may fill the section when there is no note. The first note still gets
/// its room beside them, and a rule with no room left is named.
#[test]
fn a_first_note_beside_a_full_section_of_kept_lines_gets_its_room() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let root = root.path();
        put_bundle(root, "opencode", CURRENT_BUNDLE);
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        let mut file = stored_session(root);
        assert!(file.get("handoff_note").is_none(), "{file}");
        file["golden_rules"] = json!([]);
        let path = session_events::active_session_path(root);
        std::fs::write(&path, file.to_string()).unwrap();
        for (rule, letter) in [("p-1", "r"), ("p-2", "q")] {
            let text = letter.repeat(2010);
            put_rule(&store, NS, rule, &text, json!({ "pinned": true })).await;
        }
        note_on(&store, &id, "s1", &"n".repeat(6000)).await;
        let after = stored_session(root);
        let lines = after["golden_rules"].as_array().unwrap();
        assert_eq!(lines.len(), 4, "{after}");
        assert_eq!(
            lines[3],
            json!("(+1 more Golden Rules: ids g-b; call neurostrata_get_snapshot)")
        );
        let note = after["handoff_note"].as_str().unwrap_or_default();
        assert_eq!(note.len(), SESSION_START_SECTION_MAX_BYTES);
    });
}

/// The notice after the kept lines names at most 20 left-out rules, however
/// many there are, and counts them all.
#[test]
fn the_notice_of_many_left_out_rules_stays_short() {
    with_store(|store, root| async move {
        let _home = crate::rebac::tests::HomeGuard::empty();
        let root = root.path();
        put_bundle(root, "opencode", CURRENT_BUNDLE);
        let id = create_task(&store, NS, "the work", 2).await;
        claim_from(&store, &id, "s1", root).await;
        let mut file = stored_session(root);
        file["golden_rules"] = json!([]);
        let path = session_events::active_session_path(root);
        std::fs::write(&path, file.to_string()).unwrap();
        for n in 0..60 {
            let rule = format!("many-{n:02}");
            let text = format!("{rule} {}", "r".repeat(400));
            put_rule(&store, NS, &rule, &text, json!({ "pinned": true })).await;
        }
        let all = try_collect_golden_rules_shown(&store, NS, GoldenReader::Public);
        let all = all.await.unwrap().len();
        note_on(&store, &id, "s1", "Next: write the parser").await;
        let after = stored_session(root);
        let lines = after["golden_rules"].as_array().unwrap();
        let notice = lines.last().unwrap().as_str().unwrap();
        let left_out = all - (lines.len() - 1);
        let rest = notice
            .strip_prefix(&format!("(+{left_out} more Golden Rules: ids "))
            .unwrap_or_else(|| panic!("{left_out}: {notice}"));
        let ids = rest
            .strip_suffix(", ...; call neurostrata_get_snapshot)")
            .unwrap_or_else(|| panic!("{notice}"));
        assert_eq!(ids.split(", ").count(), 20, "{notice}");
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

/// One failed read keeps the lines of the rules it would have answered. A rule
/// that the other read shows as restricted goes, whichever read failed, also
/// one whose line begins with a banner.
#[test]
fn a_failed_read_still_drops_a_rule_that_became_restricted() {
    for (failing, restricted, kept) in [(NS, "g-a", "p-1"), ("global", "p-1", "g-a")] {
        with_store(|store, root| async move {
            let root = root.path();
            let bounded = json!({ "pinned": true, "not_definition": "a draft: v1] x" });
            put_rule(&store, NS, "p-1", "pinned rule", bounded).await;
            let args = json!({ "project_root": root.to_string_lossy() });
            refresh_session_file_after_memory_mutation(&store, NS, &args).await;
            let before = stored_session(root)["golden_rules"].clone();
            assert_eq!(before.as_array().unwrap().len(), 3, "{before}");
            let line = "[rule] p-1: NOT DEFINITION: a draft: v1] x ALWAYS: pinned rule";
            assert!(
                before.as_array().unwrap().contains(&json!(line)),
                "{before}"
            );

            let (ns, secret) = if failing == NS {
                ("global", json!({}))
            } else {
                (NS, json!({ "pinned": true }))
            };
            let mut secret = secret;
            secret["visible_to"] = json!(["alice"]);
            put_rule(&store, ns, restricted, "changed text", secret).await;
            let mut faulty = FaultStore::new(store.clone());
            if failing == NS {
                faulty.fail_pinned_namespace = Some(NS.to_string());
            } else {
                faulty.fail_list_namespace = Some(failing.to_string());
            }
            let faulty: Arc<dyn VectorStore> = Arc::new(faulty);
            refresh_session_file_after_memory_mutation(&faulty, NS, &args).await;
            let mut left = before.as_array().unwrap().clone();
            left.retain(|line| !line.as_str().unwrap().contains(restricted));
            let file = stored_session(root);
            assert_eq!(file["golden_rules"], json!(left), "{failing}: {file}");
            assert!(json!(left).to_string().contains(kept), "{file}");
        });
    }
}

/// A change to a global rule reaches the file of the project it was made from,
/// found by its root marker. Another project's file waits for its own write.
#[test]
fn a_global_change_refreshes_the_callers_project() {
    with_store(|store, root| async move {
        let other = git_checkout();
        for (root, ns) in [(root.path(), NS), (other.path(), "OtherProj")] {
            let marker = crate::root_marker::RootConfig::new(ns);
            crate::root_marker::write_new_marker(root, &marker).unwrap();
        }
        put_old_fields(root.path());
        let theirs = json!({ "namespace": "OtherProj", "golden_rules": ["[rule] g-a: old"] });
        let their_path = session_events::active_session_path(other.path());
        std::fs::write(&their_path, theirs.to_string()).unwrap();
        // The proxy stamps the folder the session runs in.
        let args = json!({ "cwd": root.path().to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, "global", &args).await;
        assert_rules_saved(root.path(), None, "global change");
        assert_eq!(stored_session(other.path()), theirs);
    });
}

/// A call can come from a subfolder, or from a folder that is gone: the file at
/// the checkout's top is written, the one the plugins read, and no other.
#[test]
fn a_change_from_a_subfolder_writes_the_file_at_the_top() {
    with_store(|store, root| async move {
        let (main, linked) = main_and_worktree(root.path());
        let marker = crate::root_marker::RootConfig::new(NS);
        crate::root_marker::write_new_marker(&main, &marker).unwrap();
        for top in [&main, &linked] {
            std::fs::create_dir_all(top.join("src")).unwrap();
            for ns in ["global", NS] {
                for sub in ["src", "gone/deep"] {
                    let step = format!("{ns} from {}", top.join(sub).display());
                    put_old_fields(top);
                    let args = json!({ "cwd": top.join(sub).to_string_lossy() });
                    refresh_session_file_after_memory_mutation(&store, ns, &args).await;
                    assert!(!top.join("src/.NeuroStrata").exists(), "{step}");
                    assert!(!top.join("gone").exists(), "{step}");
                    assert_rules_saved(top, None, &step);
                }
            }
        }
        // No project above it: nothing is written there either.
        let gone = root.path().join("no-project");
        let args = json!({ "cwd": gone.to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, "global", &args).await;
        assert!(!gone.exists());
    });
}

/// The plugins read a line as `[<type>] <id>: <text>`: a type that is empty or
/// holds a bracket or a line break must not hide its rule.
#[test]
fn an_odd_memory_type_keeps_its_rule_readable() {
    with_store(|store, root| async move {
        for (id, kind) in [
            ("p-1", ""),
            ("p-2", "release [v2]"),
            ("p-3", "a] b"),
            ("p-4", "two\r\nlines"),
            ("p-5", " [] "),
        ] {
            let payload = MemoryPayload {
                content: format!("text {id}"),
                user_id: "kenton".to_string(),
                memory_type: kind.to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "pinned": true }),
            };
            store.upsert(NS, id, vec![0.5; 4], payload).await.unwrap();
        }
        let args = json!({ "project_root": root.path().to_string_lossy() });
        refresh_session_file_after_memory_mutation(&store, NS, &args).await;
        let file = stored_session(root.path());
        let lines = file["golden_rules"].as_array().unwrap();
        // The reader's pattern in plugins/core/index.ts.
        let reader = regex::Regex::new(r"(?s)^\[.*?\] (\S+|.+?): (.+)$").unwrap();
        for id in ["p-1", "p-2", "p-3", "p-4", "p-5"] {
            let read = lines.iter().filter_map(|line| {
                let line = reader.captures(line.as_str().unwrap())?;
                (&line[1] == id).then(|| line[2].to_string())
            });
            assert_eq!(read.collect::<Vec<_>>(), [format!("text {id}")], "{file}");
        }
        assert!(!lines
            .iter()
            .any(|l| l.as_str().unwrap().contains(['\r', '\n'])));
        assert!(lines.contains(&json!("[rule] p-1: text p-1")), "{file}");
        assert!(
            lines.contains(&json!("[release  v2] p-2: text p-2")),
            "{file}"
        );
    });
}
