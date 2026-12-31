use super::*;
use crate::store::ladybug::tests::common::{
    read_sidecar, restore_model_env, result_ids, search_row, serving_descriptor_dims,
    serving_descriptor_for, store_state_fixture, store_state_payload, without_model_env,
    write_embedders_config,
};
use serde_json::json;

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn fresh_unrecorded_first_write_refuses_stale_serving_until_restart() {
    // Regression test for issue #73 (Codex finding T5 on PR #66).
    // During the first daemon start, the pending model-choice
    // marker exists while `build_embedder()` is still loading the
    // default model and the DB does not yet exist. The user picks
    // the Q model in that window: the pick persists (configured =
    // NomicEmbedTextV15Q) while this process still serves the
    // default (NomicEmbedTextV15 FP32). At its first init, serving
    // != configured, so `maintain_store_state` writes no pristine
    // sidecar and the store stays FreshUnrecorded. A first write
    // in that window must refuse with restart-to-apply guidance —
    // before this fix the guard skipped FreshUnrecorded stores, so
    // the write committed FP32 vectors and the flip recorded FP32
    // as the data-bearing identity, after which the restart under
    // the chosen Q model refused to open the store at all.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let dims = 768;
    let fx = store_state_fixture("t5-q-pick-during-first-start", "NomicEmbedTextV15Q");
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        format!("[{{\"model_name\":\"NomicEmbedTextV15Q\",\"dimensions\":{dims}}}]"),
    )
    .expect("write Q fixture config");

    // The first-start process: its embedder was built before the
    // pick landed, so it serves the default FP32 model while the
    // configuration already names Q.
    let store = LadybugStore::for_testing(&fx.db, dims)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("NomicEmbedTextV15", dims)));
    store.init("probe").await.expect("init");
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "serving != configured at first init: no pristine sidecar is written, \
             so the store stays FreshUnrecorded into its first write"
    );

    let refused = store
        .upsert("probe", "m1", vec![0.1; dims], store_state_payload())
        .await;
    let err = refused
        .expect_err("a first write under stale serving on a FreshUnrecorded store must be refused");
    let message = restart_to_apply_message(&err)
        .expect("the refusal must be the typed restart-to-apply error");
    assert!(
        message.contains("Restart the daemon"),
        "the refusal must carry the restart guidance that resolves it: {message}"
    );
    assert!(
        message.contains("'NomicEmbedTextV15'") && message.contains("'NomicEmbedTextV15Q'"),
        "the refusal names the serving and configured models: {message}"
    );
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "a refused first write records no identity: no sidecar may appear"
    );
    let rows = store
        .list("probe", None, None)
        .await
        .expect("list after refusal");
    assert!(rows.is_empty(), "a refused first write lands no row");
    drop(store);

    // The restart the guidance demands: a fresh process serving
    // the configured Q model opens the store cleanly and accepts
    // the first write under Q.
    let restarted = LadybugStore::for_testing(&fx.db, dims)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("NomicEmbedTextV15Q", dims)));
    restarted
        .init("probe")
        .await
        .expect("the store opens cleanly under the chosen Q model after restart");
    restarted
        .upsert("probe", "m1", vec![0.1; dims], store_state_payload())
        .await
        .expect("the first write under the chosen model succeeds after restart");
    let found = restarted
        .search("probe", vec![0.1; dims], 5, false, false)
        .await
        .expect("search under the chosen model");
    assert!(
        !found.is_empty(),
        "the row written after restart is searchable under Q"
    );
    drop(restarted);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn fresh_unrecorded_flip_records_serving_only_when_it_matches_configured() {
    // PREMISE REVISED (issue #73): this test was
    // `fresh_unrecorded_flip_prefers_the_serving_descriptor` and
    // pinned the opposite behavior — an upsert on a
    // FreshUnrecorded store under a serving descriptor that
    // disagreed with the configuration was expected to succeed
    // ("the pristine guard does not cover FreshUnrecorded
    // stores") and the flip to record that serving descriptor as
    // the data-bearing identity. That premise was the defect: a
    // setup pick persisted while the first-start process still
    // serves the default model makes serving != configured, and
    // letting the write land records an identity the user did not
    // choose, bricking the store at the restart setup demands.
    // The flip's serving preference survives only where it is
    // sound — when serving == configured, the serving descriptor
    // (the model that produced the vectors) is what the flip
    // records.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("a5-flip-prefers-serving", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    store.init("probe").await.expect("init");
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "an unbound init of a fresh store records nothing"
    );

    // The stale-serving shape the old premise allowed: serving
    // bound after init to a model the configuration does not
    // name. The write is now refused, and no identity is recorded.
    store.set_serving_descriptor(Some(serving_descriptor_for("ModelServed")));
    let refused = store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await;
    let err = refused.expect_err(
        "the pristine guard now covers FreshUnrecorded stores: \
             a stale-serving first write must be refused",
    );
    assert!(
        restart_to_apply_message(&err).is_some(),
        "the refusal must be the typed restart-to-apply error: {err}"
    );
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "a refused first write records no identity"
    );

    // Bound to the configured model instead, the same write lands
    // and the flip records the serving descriptor as data-bearing.
    store.set_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("a first write whose serving matches the configuration proceeds");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(true));
    assert_eq!(
            sidecar["descriptor"]["model"],
            json!("BGESmallENV15"),
            "the flip records the serving descriptor, which the guard has verified against the configured one"
        );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn direct_report_first_open_then_normal_start_records_and_enforces_identity() {
    // Regression test for issue #74 (Codex finding T4 on PR #66).
    // A fresh install whose first DB touch is the metadata-only
    // path (`direct_report` in main.rs: construct the store and
    // init it with NO embedder bound, so no model download is
    // triggered) creates the DB file but records no sidecar —
    // by design, a non-serving open never moves the record. The
    // defect: that bare file makes every later construction see
    // `db_preexisting == true`, so the store classifies
    // LockedUnknown forever and no later serving open can adopt
    // or enforce the setup model choice. The first touch must
    // not destroy fresh-store provenance: a later normal start
    // (serving bound, serving == configured) on the still-empty
    // store records the pristine identity, and the store is
    // enforceable afterwards exactly like a Recorded store.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("t4-direct-report-first", "BGESmallENV15");

    // The metadata-only first touch, constructed the way
    // `direct_report` constructs it: no serving descriptor.
    let report = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    report.init("probe").await.expect("init");
    assert!(fx.db.exists(), "the metadata-only open creates the DB file");
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "a non-serving open records no descriptor"
    );
    drop(report);

    // The normal start: serving bound and matching the
    // configuration. The still-empty store's identity must
    // become recordable — the pristine sidecar names the
    // configured/serving model.
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(
        sidecar["has_data"],
        json!(false),
        "the normal start records the pristine identity after a metadata-only first touch"
    );
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));

    // Recordable means writable under that identity, and the
    // first write flips the record to data-bearing under it.
    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the first write under the recorded identity succeeds");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(true));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));
    drop(store);

    // Enforceable afterwards: reopening the now data-bearing
    // store under a different model is refused by the identity
    // check, the same enforcement a Recorded store gets.
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let refused = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("GTEBaseENV15")));
    let err = refused
        .init("probe")
        .await
        .expect_err("a differing model is refused once identity is recorded and data-bearing");
    assert!(
        embedding_identity_refusal_message(&err).is_some(),
        "the refusal must be the typed identity refusal: {err}"
    );
    drop(refused);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn refused_first_write_then_restart_under_chosen_model_records_identity() {
    // The combined path from issue #74's additional requirement
    // (the restart leg of issue #73's scenario): a first write is
    // refused (stale serving on a FreshUnrecorded store), leaving
    // a DB file with no data rows and no sidecar. On the next
    // start under the chosen (configured) model the store
    // previously classified LockedUnknown and no identity was
    // ever recorded. After the fix the combined path works end
    // to end: the restart records the pristine identity under
    // the chosen model, and writes are accepted and recorded
    // under that identity.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("t4-refused-write-restart", "GTEBaseENV15");

    // The first-start process serves the stale model while the
    // configuration already names the chosen one.
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "serving != configured at first init: no pristine sidecar is written"
    );
    let refused = store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await;
    let err = refused.expect_err("the stale-serving first write must be refused");
    assert!(
        restart_to_apply_message(&err).is_some(),
        "the refusal must be the typed restart-to-apply error: {err}"
    );
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "a refused first write records no identity"
    );
    let rows = store
        .list("probe", None, None)
        .await
        .expect("list after refusal");
    assert!(rows.is_empty(), "a refused first write lands no row");
    drop(store);

    // The restart under the chosen model: the pristine identity
    // is recorded (sidecar names the configured model, pristine
    // until data lands), then the write is accepted and the
    // flip records has_data under that same descriptor.
    let restarted = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("GTEBaseENV15")));
    restarted.init("probe").await.expect("init after restart");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(
        sidecar["has_data"],
        json!(false),
        "the restart under the chosen model records the pristine identity"
    );
    assert_eq!(sidecar["descriptor"]["model"], json!("GTEBaseENV15"));
    restarted
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the first write under the chosen model succeeds after restart");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(true));
    assert_eq!(
        sidecar["descriptor"]["model"],
        json!("GTEBaseENV15"),
        "the flip records has_data under the chosen model's descriptor"
    );
    let found = restarted
        .search("probe", vec![0.1, 0.2, 0.3, 0.4], 5, false, false)
        .await
        .expect("search under the chosen model");
    assert!(
        !found.is_empty(),
        "the row written after restart is searchable"
    );
    drop(restarted);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

/// A `for_testing` store resolves its embedder config beside its own
/// database, not from HOME. Tests that point HOME at a temporary folder run in
/// parallel; a store built in that window used to write its default
/// embedders.json into that folder, and once the folder was deleted every
/// vector search on the store was refused (the task_claim/task_create epoch
/// tests lost their searched fact). The HOME change happens only in a child
/// run of this test, so this test changes nothing for the tests beside it.
#[test]
fn a_test_store_built_under_a_temporary_home_still_searches_after_it_is_gone() {
    const CHILD: &str = "NS_TEST_TEMP_HOME_CHILD";
    const MARKER: &str = "ns-test-temporary-home";
    if let Some(owned) = std::env::var_os(CHILD) {
        // Only a home the parent created and marked is ever touched.
        let home = crate::util::home_dir().expect("the child's temporary home");
        assert_eq!(
            home,
            std::path::PathBuf::from(&owned),
            "HOME is the parent's temporary home"
        );
        assert!(
            home.join(MARKER).is_file(),
            "the parent marked its temporary home"
        );
        let db = tempfile::tempdir().expect("tempdir");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store =
                LadybugStore::for_testing(db.path().join("db"), 4).expect("open temp database");
            store.init("probe").await.expect("init");
            store
                .upsert(
                    "probe",
                    "row",
                    vec![1.0, 0.0, 0.0, 0.0],
                    search_row("fact", "a searched fact", json!({})),
                )
                .await
                .expect("first write records the store's embedding identity");
            // The test that owned the temporary home ends: its config is deleted.
            match std::fs::remove_dir_all(home.join(".config")) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => panic!("delete the temporary config: {e}"),
            }
            let hits = store
                .search("probe", vec![1.0, 0.0, 0.0, 0.0], 5, false, false)
                .await
                .expect("a vector search still runs after the temporary home is gone");
            assert_eq!(result_ids(&hits), vec!["row".to_string()]);
        });
        return;
    }
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join(MARKER), b"").expect("mark the temporary home");
    let out = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args([
            "--exact",
            "store::ladybug::tests::identity::first_write::a_test_store_built_under_a_temporary_home_still_searches_after_it_is_gone",
            "--test-threads=1",
        ])
        .env(CHILD, home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .expect("run the child test");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("1 passed"),
        "the child must run this test and pass: {said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Two test databases in one folder get different default embedder config
/// folders (a test may still pass one folder to both with
/// `with_embed_config_dir`).
#[test]
fn two_test_stores_in_one_folder_keep_separate_embedder_configs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = LadybugStore::for_testing(dir.path().join("a"), 4).expect("open first");
    let second = LadybugStore::for_testing(dir.path().join("b"), 4).expect("open second");
    assert_ne!(first.embed_config_dir, second.embed_config_dir);
    let folder = crate::store::ladybug::db_alias_key(dir.path());
    for store in [&first, &second] {
        assert!(store.embed_config_dir.starts_with(&folder));
    }
}

/// A test database path that ends in `.embed-config` would be another test
/// store's config folder, so the test constructor refuses it before opening.
#[test]
fn a_test_store_refuses_a_database_path_that_is_a_config_folder_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A trailing separator, another letter case and a trailing dot (Windows
    // drops it) all still name a config folder.
    for name in [
        "a.embed-config",
        "b.embed-config/",
        "c.EMBED-Config",
        "d.embed-config.",
    ] {
        let path = dir.path().join(name);
        let err = LadybugStore::for_testing(&path, 4)
            .err()
            .unwrap_or_else(|| panic!("{name} must be refused"));
        assert!(
            format!("{err:#}").contains("the name of a test store's embedder config folder"),
            "the guard refused it, not the engine: {err:#}"
        );
        assert!(!path.exists(), "nothing is created at the refused {name}");
    }
}

/// A database path with a trailing separator gets its config folder beside
/// the database, not inside it. (The engine itself refuses such a path, so
/// this checks the folder rule directly.)
#[test]
fn a_trailing_separator_keeps_the_config_folder_beside_the_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = crate::store::ladybug::lifecycle::test_embed_config_dir(&dir.path().join("db/"))
        .expect("a plain name is accepted");
    assert_eq!(
        config,
        crate::store::ladybug::db_alias_key(dir.path()).join("db.embed-config")
    );
}

/// A database opened through a symlink uses the same config folder as the
/// database itself, so a reopen by another spelling keeps its embedder.
#[cfg(unix)]
#[test]
fn a_symlinked_database_path_shares_the_config_folder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("db");
    drop(LadybugStore::for_testing(&db, 4).expect("open db"));
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&db, &alias).expect("symlink");
    let direct = LadybugStore::for_testing(&db, 4).expect("reopen db");
    let config_of_alias =
        crate::store::ladybug::lifecycle::test_embed_config_dir(&alias).expect("alias accepted");
    assert_eq!(config_of_alias, direct.embed_config_dir);
}

/// A symlink whose target is named like a config folder is refused too: the
/// guard checks the canonical name, not only the spelling given.
#[cfg(unix)]
#[test]
fn a_symlink_to_a_config_folder_name_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("x.embed-config");
    std::fs::create_dir(&target).expect("target folder");
    let alias = dir.path().join("plain");
    std::os::unix::fs::symlink(&target, &alias).expect("symlink");
    let err = crate::store::ladybug::lifecycle::test_embed_config_dir(&alias)
        .expect_err("an alias of a config folder name must be refused");
    assert!(
        format!("{err:#}").contains("the name of a test store's embedder config folder"),
        "the guard refused it: {err:#}"
    );
}

/// A config folder that already exists as a symlink (say to another store's
/// folder) is refused. (Links inside a real folder, and a folder a test sets
/// with `with_embed_config_dir`, are not checked.)
#[cfg(unix)]
#[test]
fn a_symlinked_config_folder_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let other = dir.path().join("b.embed-config");
    std::fs::create_dir(&other).expect("other store's folder");
    std::os::unix::fs::symlink(&other, dir.path().join("a.embed-config")).expect("symlink");
    let err = crate::store::ladybug::lifecycle::test_embed_config_dir(&dir.path().join("a"))
        .expect_err("a symlinked config folder must be refused");
    assert!(format!("{err:#}").contains("is a symlink"), "{err:#}");
}

/// A config folder the filesystem cannot check (here a name too long for it)
/// is refused, not taken as free.
#[cfg(unix)]
#[test]
fn a_config_folder_that_cannot_be_checked_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err =
        crate::store::ladybug::lifecycle::test_embed_config_dir(&dir.path().join("n".repeat(250)))
            .expect_err("an unusable config folder name must be refused");
    assert!(format!("{err:#}").contains("cannot be checked"), "{err:#}");
}

/// A config path that already exists as a regular file is refused: the store
/// could not keep its embedder config there.
#[test]
fn a_config_path_that_is_a_file_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("db.embed-config"), b"").expect("file");
    let err = crate::store::ladybug::lifecycle::test_embed_config_dir(&dir.path().join("db"))
        .expect_err("a file at the config path must be refused");
    assert!(format!("{err:#}").contains("is not a folder"), "{err:#}");
}

/// A store set to remove its folder on drop takes its database and its
/// embedder config folder with it.
#[tokio::test]
async fn a_store_removing_its_folder_on_drop_leaves_nothing() {
    let parent = tempfile::tempdir().expect("tempdir");
    let dir = parent.path().join("ns-task-x");
    std::fs::create_dir_all(&dir).expect("folder");
    let store = LadybugStore::for_testing(dir.join("db"), 4)
        .expect("open")
        .removing_dir_on_drop(dir.clone());
    store.init("global").await.expect("schema");
    assert_eq!(
        store.embed_config_dir,
        dunce::canonicalize(&dir)
            .expect("canonical")
            .join("db.embed-config")
    );
    drop(store);
    assert!(!dir.exists(), "the folder goes with the store");
}
