//! A project whose harness still has an older plugin, followed through the
//! memory tools and the snapshot.

use super::*;

const PROBE: &str = "probe";

async fn put_rule(store: &Arc<dyn VectorStore>, id: &str, text: &str, metadata: Value) {
    let mut row = payload(text);
    row.metadata = metadata;
    store
        .upsert(PROBE, id, vec![0.1f32; StubEmbedder.dimensions()], row)
        .await
        .expect("seed rule");
}

/// The plugin on disk is current, but OpenCode loaded the one before it: until
/// it restarts, its window reads the rules from the session file. A corrected,
/// an added and a retired rule reach it there, and a restricted one never does.
#[tokio::test]
async fn an_open_old_window_gets_corrected_added_and_retired_rules() {
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("repo");
    let bundle = root.join(".NeuroStrata/plugins/opencode/dist/index.js");
    std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
    std::fs::write(&bundle, "export const RULES_FROM_DAEMON = true;\n").unwrap();
    std::fs::write(
        root.join(".NeuroStrata/config.json"),
        r#"{"version":1,"namespace":"probe"}"#,
    )
    .unwrap();
    let session_file = root.join(".NeuroStrata/active_session.json");
    let before = json!({
        "namespace": PROBE,
        "golden_rules": ["[rule] fix-me: Deploy on Friday.", "[rule] retire-me: Use tabs."],
        "golden_rule_sources": [
            { "namespace": PROBE, "id": "fix-me", "type": "rule", "line": 0 },
            { "namespace": PROBE, "id": "retire-me", "type": "rule", "line": 1 },
        ],
    });
    std::fs::write(&session_file, before.to_string()).unwrap();
    let lines = || -> Vec<String> {
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(&session_file).unwrap()).unwrap();
        file["golden_rules"]
            .as_array()
            .unwrap_or_else(|| panic!("no rule lines: {file}"))
            .iter()
            .map(|line| line.as_str().unwrap().to_string())
            .collect()
    };

    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::LadybugStore::for_testing(tmp.path().join("db"), StubEmbedder.dimensions())
            .expect("open"),
    );
    store.init("global").await.expect("init global");
    store.init(PROBE).await.expect("init probe");
    put_rule(
        &store,
        "fix-me",
        "Deploy on Friday.",
        json!({ "pinned": true }),
    )
    .await;
    put_rule(&store, "retire-me", "Use tabs.", json!({ "pinned": true })).await;
    let secret = json!({ "pinned": true, "visible_to": ["someone-else"] });
    put_rule(&store, "secret", "The vault is in room 5.", secret).await;
    let args = |extra: Value| {
        let mut args = json!({ "namespace": PROBE, "project_root": root.to_string_lossy() });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        args
    };

    let reply = handle_supersede_memory(
        args(json!({
            "id": "fix-me",
            "content": "Deploy on Monday.",
            "metadata": { "pinned": true },
        })),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    assert!(reply.starts_with("Superseded"), "{reply}");
    let shown = lines();
    assert!(
        shown
            .iter()
            .any(|line| line.ends_with(": Deploy on Monday.")),
        "the correction is missing: {shown:?}"
    );
    assert!(!shown.concat().contains("Friday"), "{shown:?}");
    assert!(shown.concat().contains("Use tabs."), "{shown:?}");

    put_rule(
        &store,
        "added",
        "Sign every commit.",
        json!({ "pinned": true }),
    )
    .await;
    let reply = crate::handlers::archive_memory::handle_archive_memory(
        args(json!({ "id": "retire-me" })),
        store.clone(),
        quiet_bus(),
    )
    .await;
    let shown = lines();
    assert!(!shown.concat().contains("Use tabs."), "{reply}: {shown:?}");
    assert!(
        shown.contains(&"[rule] added: Sign every commit.".to_string()),
        "{shown:?}"
    );
    assert!(!shown.concat().contains("room 5"), "{shown:?}");
}

/// A write that refreshes an old plugin's files adds postToolUse to the hooks
/// file of a Copilot installation from before that hook was wired, and keeps
/// the user's own entries. Without a hooks file it makes none, and it leaves
/// another harness's wiring alone.
#[tokio::test]
async fn a_write_wires_post_tool_use_for_an_old_copilot_installation() {
    use crate::task::harness_plugins::{auto_install_detected_plugins, ConfigNamespace};
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let _home = crate::rebac::tests::HomeGuard::empty();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = dunce::canonicalize(tmp.path()).unwrap().join("repo");
    // Another harness is in use here too, so Copilot is not found by default.
    std::fs::create_dir_all(root.join(".claude")).unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&root)
        .status()
        .unwrap();
    assert!(init.success());
    let _ = auto_install_detected_plugins(&root, ConfigNamespace::Set(PROBE), Some("github-cli"));
    let hooks_file = root.join(".github/hooks/neurostrata.json");
    let hooks = || -> Value {
        serde_json::from_str(&std::fs::read_to_string(&hooks_file).unwrap()).unwrap()
    };
    let mut old = hooks();
    assert!(old["hooks"]["sessionStart"].is_array(), "{old}");
    let own = json!({ "type": "command", "bash": "./mine.sh", "powershell": "./mine.ps1" });
    let old_hooks = old["hooks"].as_object_mut().unwrap();
    old_hooks.remove("postToolUse");
    old_hooks["sessionStart"]
        .as_array_mut()
        .unwrap()
        .push(own.clone());
    old_hooks.insert("preToolUse".into(), json!([own]));
    std::fs::write(&hooks_file, old.to_string()).unwrap();
    let codex_bundle = root.join(".NeuroStrata/plugins/codex/dist/index.js");
    std::fs::create_dir_all(codex_bundle.parent().unwrap()).unwrap();
    let bundle = root.join(".NeuroStrata/plugins/github-cli/dist/index.js");
    let old_bundle = "export function workingSetInjection() {}\n";
    std::fs::write(&bundle, old_bundle).unwrap();
    std::fs::write(&codex_bundle, old_bundle).unwrap();

    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::LadybugStore::for_testing(tmp.path().join("db"), StubEmbedder.dimensions())
            .expect("open"),
    );
    store.init("global").await.expect("init global");
    store.init(PROBE).await.expect("init probe");
    put_rule(&store, "retire-me", "Use tabs.", json!({ "pinned": true })).await;
    let args = json!({ "namespace": PROBE, "project_root": root.to_string_lossy() });
    let mut archive = args.clone();
    archive["id"] = json!("retire-me");
    let reply =
        crate::handlers::archive_memory::handle_archive_memory(archive, store.clone(), quiet_bus())
            .await;
    for bundle in [&bundle, &codex_bundle] {
        let text = std::fs::read_to_string(bundle).unwrap();
        assert_ne!(text, old_bundle, "{bundle:?}: {reply}");
    }
    let wired = hooks();
    let entries = wired["hooks"]["postToolUse"].as_array();
    assert_eq!(entries.map(Vec::len), Some(1), "{wired}");
    assert!(wired["hooks"]["preToolUse"]
        .as_array()
        .unwrap()
        .contains(&own));
    assert_eq!(
        wired["hooks"]["sessionStart"], old["hooks"]["sessionStart"],
        "{wired}"
    );
    assert!(!root.join(".codex").exists(), "Codex was wired");
}

/// Cursor, Kiro and Antigravity installations from before their last hook
/// change are repaired the same way. The user's entries stay, except in Kiro's
/// file, which is written whole. A project without the hooks file gets none.
#[test]
fn a_refresh_wires_the_missing_hooks_of_other_old_installations() {
    use crate::task::harness_plugins::{
        auto_install_detected_plugins, refresh_installed_plugin_files, ConfigNamespace,
    };
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let _home = crate::rebac::tests::HomeGuard::empty();
    for (harness, rel, event) in [
        ("cursor", ".cursor/hooks.json", "preCompact"),
        ("kiro", ".kiro/hooks/neurostrata.json", "PostCompact"),
        ("antigravity", ".agents/hooks.json", "|call_mcp_tool"),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let _ = auto_install_detected_plugins(&root, ConfigNamespace::Set(PROBE), Some(harness));
        let hooks_file = root.join(rel);
        let current = std::fs::read_to_string(&hooks_file).unwrap();
        assert!(current.contains(event), "{harness}: {current}");
        let mut old: Value = serde_json::from_str(&current).unwrap();
        let own = json!({ "command": "./mine.sh" });
        match harness {
            "cursor" => {
                old["hooks"].as_object_mut().unwrap().remove(event);
                old["hooks"]["stop"].as_array_mut().unwrap().push(own);
            }
            "kiro" => {
                let hooks = old["hooks"].as_array_mut().unwrap();
                hooks.retain(|hook| hook["trigger"] != event);
                hooks.push(json!({ "name": "mine", "trigger": "Stop", "action": own }));
            }
            _ => {
                old = serde_json::from_str(&current.replace(event, "")).unwrap();
                old["mine"] = own;
            }
        }
        std::fs::write(&hooks_file, old.to_string()).unwrap();
        let bundle = root.join(format!(".NeuroStrata/plugins/{harness}/dist/index.js"));
        std::fs::write(&bundle, "old").unwrap();
        let warnings = refresh_installed_plugin_files(&root);
        assert!(warnings.is_empty(), "{harness}: {warnings:?}");
        assert_ne!(std::fs::read_to_string(&bundle).unwrap(), "old");
        let wired = std::fs::read_to_string(&hooks_file).unwrap();
        assert!(wired.contains(event), "{harness}: {wired}");
        assert_eq!(wired.contains("./mine.sh"), harness != "kiro", "{wired}");

        std::fs::remove_file(&hooks_file).unwrap();
        let warnings = refresh_installed_plugin_files(&root);
        assert!(warnings.is_empty(), "{harness}: {warnings:?}");
        assert!(!hooks_file.exists(), "{harness}");
    }
}

/// The same write makes no hooks file where there is none.
#[test]
fn a_refresh_makes_no_copilot_hooks_file() {
    use crate::task::harness_plugins::refresh_installed_plugin_files;
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let _home = crate::rebac::tests::HomeGuard::empty();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = dunce::canonicalize(tmp.path()).unwrap();
    let bundle = root.join(".NeuroStrata/plugins/github-cli/dist/index.js");
    std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
    std::fs::create_dir_all(root.join(".github/hooks")).unwrap();
    std::fs::write(&bundle, "old").unwrap();
    let warnings = refresh_installed_plugin_files(&root);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_ne!(std::fs::read_to_string(&bundle).unwrap(), "old");
    assert!(!root.join(".github/hooks/neurostrata.json").exists());
}

/// A hooks file the refresh cannot wire is named in the log: the plugin is
/// current afterwards, so no later write comes back to it.
#[test]
fn a_hooks_file_that_cannot_be_wired_is_logged() {
    use crate::task::harness_plugins::refresh_old_plugins;
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let _home = crate::rebac::tests::HomeGuard::empty();
    let logs = crate::util::CapturedLogs::default();
    let _logs = tracing::dispatcher::set_default(&logs.warn_dispatch());
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = dunce::canonicalize(tmp.path()).unwrap();
    let bundle = root.join(".NeuroStrata/plugins/github-cli/dist/index.js");
    let hooks_file = root.join(".github/hooks/neurostrata.json");
    for (path, text) in [(&bundle, "old"), (&hooks_file, "{ not json")] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let done = refresh_old_plugins(&root, std::time::Instant::now());
    assert_eq!(done, Ok(true));
    assert_eq!(std::fs::read_to_string(&hooks_file).unwrap(), "{ not json");
    let logged = logs.text();
    assert!(logged.contains("neurostrata.json"), "{logged}");
    assert!(
        logged.contains("no Copilot hook was wired; check"),
        "{logged}"
    );
}

/// As in a snapshot, Copilot is not wired while the shared core could not be
/// written (here its folder is a file).
#[test]
fn a_refresh_without_the_core_wires_no_copilot_hook() {
    use crate::task::harness_plugins::refresh_installed_plugin_files;
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let _home = crate::rebac::tests::HomeGuard::empty();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = dunce::canonicalize(tmp.path()).unwrap();
    let bundle = root.join(".NeuroStrata/plugins/github-cli/dist/index.js");
    let hooks_file = root.join(".github/hooks/neurostrata.json");
    let core = root.join(".NeuroStrata/plugins/core");
    for (path, text) in [(&bundle, "old"), (&hooks_file, "{}"), (&core, "a file")] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let warnings = refresh_installed_plugin_files(&root);
    assert!(!warnings.is_empty());
    assert_eq!(std::fs::read_to_string(&hooks_file).unwrap(), "{}");
}

/// A new project gets its saved rules with the first snapshot: each whole on
/// a line, in the order to show them, and never a restricted one.
#[tokio::test]
async fn a_first_snapshot_saves_the_rules() {
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let _home = crate::rebac::tests::HomeGuard::empty();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = dunce::canonicalize(tmp.path()).unwrap().join("repo");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&root)
        .status();
    assert!(init.unwrap().success());
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::LadybugStore::for_testing(tmp.path().join("db"), StubEmbedder.dimensions())
            .expect("open"),
    );
    store.init("global").await.expect("init global");
    store.init(PROBE).await.expect("init probe");
    put_rule(
        &store,
        "tabs",
        "Use tabs.\nAlways.",
        json!({ "pinned": true }),
    )
    .await;
    let secret = json!({ "pinned": true, "visible_to": ["someone-else"] });
    put_rule(&store, "secret", "The vault is in room 5.", secret).await;
    let args = json!({ "namespace": PROBE, "project_root": root.to_string_lossy() });
    handle_get_snapshot(args, store).await.expect("snapshot");
    let file = std::fs::read_to_string(root.join(".NeuroStrata/active_session.json")).unwrap();
    let file: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(
        file["golden_rules"],
        json!(["[rule] tabs: Use tabs. Always."]),
        "{file}"
    );
}
