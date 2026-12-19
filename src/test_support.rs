//! Support shared by the whole crate's test build.
//!
//! `std::env` is process-global, so tests that mutate the same variable
//! must not run concurrently: one test's `remove_var` strands another's
//! `expect`. [`ENV_LOCK`] is the crate-wide lock that serializes the
//! env-mutating tests across module boundaries — the daemon tests
//! (`NEUROSTRATA_PROJECT_ROOT`) and the config tests (`TYPESAFE_API_KEY`).
//! It is re-exported here from [`crate::daemon`] (which owns the
//! project-root env contract) so every test module names the *same* lock
//! object — exactly one mutex per resource, never a parallel duplicate that
//! would fail to coordinate. A test mutating a variable no other test reads
//! does not race and needs no lock.
//!
//! The credential files are the second process-global resource:
//! `daemon.token` and `operator.token` under `~/.config/neurostrata` are
//! created by every spawned test daemon at startup and reread by its
//! shutdown path, while the server proxy tests rewrite and delete them.
//! Their shared lock is [`crate::daemon::CREDENTIAL_FILE_TEST_LOCK`], owned
//! by the daemon module that owns the files — see
//! [`crate::daemon::credential_file_test_lock`].

/// The crate-wide lock serializing the env-mutating tests that route through
/// it; held for each test's full body. Poisoning (a panic while holding it)
/// is tolerated — `.unwrap_or_else(|e| e.into_inner())`.
///
/// Re-exported from [`crate::daemon::ENV_LOCK`] so `crate::test_support` and
/// `crate::daemon` name the same object.
pub(crate) use crate::daemon::ENV_LOCK;

/// Acquire [`ENV_LOCK`] for an env-mutating test, recovering poison left by an
/// earlier panicking holder. Environment changes are restored by RAII guards
/// before unwind reaches this mutex, so a prior panic cannot leak a value and
/// must not cascade into later tests panicking on the poisoned lock.
pub(crate) fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Holds [`ENV_LOCK`] while a request without a principal header runs as
/// `base`. Fields drop in order: the variables are restored, then the lock
/// is released.
pub(crate) struct BasePrincipal {
    _strict: crate::rebac::tests::EnvGuard,
    _principal: crate::rebac::tests::EnvGuard,
    _env: std::sync::MutexGuard<'static, ()>,
}

pub(crate) fn base_principal(base: &str) -> BasePrincipal {
    use crate::rebac::tests::EnvGuard;
    let env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    BasePrincipal {
        _strict: EnvGuard::unset("NEUROSTRATA_STRICT_REBAC"),
        _principal: EnvGuard::set("NEUROSTRATA_PRINCIPAL", base),
        _env: env,
    }
}

/// The texts [`seed_access_rules`] stores, in the order [`rules_in`] names them.
pub(crate) const ALL_RULES: &[&str] = &[
    "HIDDEN-GLOBAL",
    "HIDDEN-PROJECT",
    "OPEN-GLOBAL",
    "OPEN-PROJECT",
];
/// Those of [`ALL_RULES`] anyone may read.
pub(crate) const OPEN_RULES: &[&str] = &["OPEN-GLOBAL", "OPEN-PROJECT"];

/// Which of [`ALL_RULES`] `text` shows. Comparing the whole list checks in one
/// step that the public rules arrived and the hidden ones did not.
pub(crate) fn rules_in(text: &str) -> Vec<&'static str> {
    let shown = ALL_RULES.iter().filter(|rule| text.contains(**rule));
    shown.copied().collect()
}

/// Stores a Golden Rule owned by `alice` whose id and text are both `text`.
/// An empty `visible_to` leaves it public.
pub(crate) async fn seed_rule(
    store: &std::sync::Arc<dyn crate::traits::VectorStore>,
    namespace: &str,
    text: &str,
    visible_to: &[&str],
) {
    let payload = crate::traits::MemoryPayload {
        content: text.to_string(),
        user_id: "alice".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: serde_json::json!({
            "pinned": namespace != "global",
            "visible_to": visible_to,
        }),
    };
    store
        .upsert(namespace, text, vec![0.1f32; 4], payload)
        .await
        .expect("seed the rule");
}

/// In `global` and in `project`: one rule only `alice`, `bob` and an admin may
/// read, and one public rule.
pub(crate) async fn seed_access_rules(
    store: &std::sync::Arc<dyn crate::traits::VectorStore>,
    project: &str,
) {
    store.init("global").await.expect("create the schema");
    seed_rule(store, "global", "HIDDEN-GLOBAL", &["bob"]).await;
    seed_rule(store, project, "HIDDEN-PROJECT", &["bob"]).await;
    seed_rule(store, "global", "OPEN-GLOBAL", &[]).await;
    seed_rule(store, project, "OPEN-PROJECT", &[]).await;
}

/// The rule lines of a snapshot's `### Golden Rules` block.
pub(crate) fn golden_rules_block(snapshot: &str) -> String {
    snapshot
        .lines()
        .skip_while(|line| !line.starts_with("### Golden Rules"))
        .skip(1)
        .take_while(|line| line.starts_with("  - "))
        .collect::<Vec<_>>()
        .join("\n")
}
