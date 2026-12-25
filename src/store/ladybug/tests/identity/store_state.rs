use super::*;
use crate::store::ladybug::tests::common::{
    read_sidecar, restore_model_env, serving_descriptor_for, store_state_fixture,
    store_state_payload, without_model_env, write_embedders_config,
};
use serde_json::json;

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_sidecar_records_pristine_then_flips_on_first_upsert() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("flip", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert!(
        !crate::model_choice::store_has_data(&fx.db),
        "init on a fresh store records a pristine sidecar"
    );
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));

    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("first upsert");
    assert!(
        crate::model_choice::store_has_data(&fx.db),
        "the first successful upsert flips has_data"
    );
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(true));
    drop(store);

    // A second instance on the same path reads the recorded state.
    let store2 = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store2.init("probe").await.expect("re-init");
    assert!(crate::model_choice::store_has_data(&fx.db));
    drop(store2);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_failed_upsert_does_not_flip() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("failed-upsert", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert!(!crate::model_choice::store_has_data(&fx.db));
    // Wrong-width vector: the Memory table's FLOAT[4] column rejects it.
    let failed = store
        .upsert("probe", "bad", vec![0.0; 3], store_state_payload())
        .await;
    assert!(
        failed.is_err(),
        "a wrong-width upsert must fail at the engine"
    );
    assert!(
        !crate::model_choice::store_has_data(&fx.db),
        "a failed upsert must not flip has_data"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn upsert_times_out_to_caller_but_committing_task_records_first_data() {
    // The finding's scenario: a first write that outlives the
    // caller's deadline inside its committing task. The deadline
    // releases the caller, not the query — the blocking task keeps
    // running and its MERGE lands — so the first-data transition
    // must be recorded by that task, not by the caller.
    //
    // The slowdown is the write closure's own edge bookkeeping:
    // thousands of declared-but-missing edge targets keep the
    // committing task busy for seconds after the core MERGE lands
    // (measured ~4.6 s per 2,000 targets on the gate VM; 4,000 are
    // declared here), against a 1 s caller deadline. Holding the
    // store's write turn to queue the write instead does not
    // reproduce the scenario at this HEAD: upsert's pre-write reads
    // take the same turn through `with_conn` with no deadline, so a
    // held turn deadlocks the upsert before its write task exists,
    // and a write still queued when its deadline fires is dropped
    // with the timed future, never committed.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("flip-timeout", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert!(
        !crate::model_choice::store_has_data(&fx.db),
        "init on a fresh store records a pristine sidecar"
    );
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(false));

    let mut payload = store_state_payload();
    payload.metadata = json!({
        "related_to": (0..4000)
            .map(|i| format!("missing-target-{i}"))
            .collect::<Vec<_>>(),
    });
    // write_timeout() is read at invocation; the guard restores the
    // process-wide override only after this test's write has ended.
    let _timeout_guard = WriteTimeoutEnvGuard::set("1");
    let timed_out = store
        .upsert("probe", "m1", vec![0.1, 0.2, 0.3, 0.4], payload)
        .await;
    let err = timed_out.expect_err("the slow first write must time out to the caller");
    assert!(
        err.to_string().contains("the database is busy"),
        "the caller must see the deadline error: {err}"
    );

    // The committing task is still running its edge bookkeeping;
    // its MERGE has landed, so the sidecar must flip without the
    // caller ever having observed success.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut flipped = false;
    while std::time::Instant::now() < deadline {
        if let crate::model_choice::StoreStateRead::Recorded(state) =
            crate::model_choice::read_store_state(&fx.db)
        {
            if state.has_data {
                flipped = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
            flipped,
            "the committing task must flip has_data after its write lands, even though the caller timed out"
        );
    // The committing task still owns the write turn while it resolves the
    // edge backlog, so a read can legitimately report StoreBusy. Poll the
    // record view until the turn is released instead of asserting that a
    // 250 ms read budget was enough.
    let read_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut landed = None;
    while std::time::Instant::now() < read_deadline {
        match store.get("probe", "m1").await {
            Ok(row) => {
                landed = row;
                break;
            }
            Err(error) if is_store_busy(&error) => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(error) => panic!("get failed after the write landed: {error}"),
        }
    }
    assert!(landed.is_some(), "the timed-out write actually landed");
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_has_data_is_monotonic_across_delete_and_reinit() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("monotonic", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("upsert");
    assert!(crate::model_choice::store_has_data(&fx.db));

    store.delete("probe", "m1").await.expect("delete");
    assert!(
            crate::model_choice::store_has_data(&fx.db),
            "deleting the only memory must not reset has_data: a store that held data stays identity-locked even when emptied"
        );
    store.init("probe").await.expect("re-init same instance");
    assert!(crate::model_choice::store_has_data(&fx.db));
    drop(store);

    let store2 = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store2.init("probe").await.expect("re-init new instance");
    assert!(crate::model_choice::store_has_data(&fx.db));
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(true));
    drop(store2);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_upsert_refused_when_configured_model_changed_while_pristine() {
    // The guard-only path: the config changes and `upsert` is called
    // directly, with no intervening `init`. This does NOT cover the
    // init-mediated path — the live write half always re-inits
    // first, which is where config-keyed adoption disarmed this
    // guard; that path is covered by
    // store_state_same_instance_reinit_after_pick_does_not_adopt_and_upsert_refuses.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("race", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert_eq!(
        read_sidecar(&fx.db)["descriptor"]["model"],
        json!("BGESmallENV15")
    );

    // A pick lands while this process holds the pristine store open:
    // embedders.json now selects a different model.
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let refused = store
        .upsert("probe", "m1", vec![0.0; 4], store_state_payload())
        .await;
    let err = refused
        .expect_err("an upsert under a changed configured model must be refused, not landed");
    assert!(
        err.to_string().contains("Restart the daemon"),
        "the refusal must be the restart-to-apply error: {err}"
    );
    assert!(
        !crate::model_choice::store_has_data(&fx.db),
        "a refused write leaves the store pristine"
    );
    let gone = store.get("probe", "m1").await.expect("get");
    assert!(gone.is_none(), "no data lands under the stale model");
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_same_instance_reinit_after_pick_does_not_adopt_and_upsert_refuses() {
    // Regression, at the exact step the live write path
    // performs: the pre-pick daemon's add re-inits the
    // store (embed_dedup_and_upsert calls init before embedding),
    // and under config-keyed adoption that re-init rewrote the
    // recorded descriptor to the picked model, disarming the guard
    // for the write that followed. Serving-keyed adoption must
    // leave the record untouched, and the write must refuse.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("reinit-after-pick", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert_eq!(
        read_sidecar(&fx.db)["descriptor"]["model"],
        json!("BGESmallENV15")
    );
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(false));

    // The pick lands while this process holds the store open.
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    // The intervening re-init the write half always performs.
    store.init("probe").await.expect("re-init same instance");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(
        sidecar["descriptor"]["model"],
        json!("BGESmallENV15"),
        "a same-instance re-init after a pick must not adopt the new configured model"
    );

    let refused = store
        .upsert("probe", "m1", vec![0.0; 4], store_state_payload())
        .await;
    let err = refused.expect_err("the pre-pick process's write must be refused, not landed");
    assert!(
        err.to_string().contains("Restart the daemon"),
        "the refusal must be the restart-to-apply error: {err}"
    );
    assert!(
        err.to_string().contains("BGESmallENV15") && err.to_string().contains("GTEBaseENV15"),
        "the refusal must name the serving and configured models: {err}"
    );
    // The refusal carries the RestartToApplyError
    // identity, so user-facing surfaces can extract and surface it
    // verbatim instead of a generic store-error message.
    let extracted = restart_to_apply_message(&err)
        .expect("the guard's refusal must be the typed restart-to-apply error");
    assert_eq!(extracted, err.to_string());
    assert!(
        !crate::model_choice::store_has_data(&fx.db),
        "a refused write leaves the store pristine"
    );
    let gone = store.get("probe", "m1").await.expect("get");
    assert!(gone.is_none(), "no data lands under the stale model");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[test]
fn restart_to_apply_message_matches_only_the_typed_refusal() {
    // Extraction sees through context layers a caller may add
    // above the store.
    let wrapped = anyhow::Error::new(RestartToApplyError::new(
        "refusing to store data: restart".to_string(),
    ))
    .context("while storing");
    assert_eq!(
        restart_to_apply_message(&wrapped).as_deref(),
        Some("refusing to store data: restart")
    );
    // Ordinary errors are not refusals.
    assert!(restart_to_apply_message(&anyhow::anyhow!("store exploded")).is_none());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_post_pick_instance_adopts_serving_descriptor_and_first_write_passes() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("reopen-new-model", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert_eq!(
        read_sidecar(&fx.db)["descriptor"]["model"],
        json!("BGESmallENV15")
    );
    drop(store);

    // The pick is in place before this process starts, and this
    // process serves the picked model (it built its embedder after
    // the pick): serving == configured at its first init, so it
    // adopts the serving descriptor, and the first write under it
    // proceeds.
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let store2 = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("GTEBaseENV15")));
    store2
        .init("probe")
        .await
        .expect("init under the new model");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(
        sidecar["descriptor"]["model"],
        json!("GTEBaseENV15"),
        "a pristine store opened under a new model records that model"
    );
    store2
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("first upsert under the recorded model succeeds");
    assert!(crate::model_choice::store_has_data(&fx.db));
    assert_eq!(
        read_sidecar(&fx.db)["descriptor"]["model"],
        json!("GTEBaseENV15")
    );
    drop(store2);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[cfg(unix)]
#[test]
fn alias_side_store_state_sidecar_is_still_consulted() {
    let root = std::env::temp_dir().join(format!("ns-alias-sidecar-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let database = root.join("database.lbug");
    std::fs::write(&database, b"fixture").unwrap();
    let alias = root.join("database-alias.lbug");
    std::os::unix::fs::symlink(&database, &alias).unwrap();

    let descriptor = crate::traits::EmbeddingDescriptor {
        provider: "alias-provider".into(),
        model: "alias-model".into(),
        dims: 4,
        ..Default::default()
    };
    let state = crate::model_choice::StoreState::new(true, descriptor.clone());
    crate::model_choice::write_store_state_identity(&alias, &state).unwrap();

    // The canonical spelling has no sidecar; only the alias does.
    assert!(matches!(
        crate::model_choice::read_store_state(&db_alias_key(&alias)),
        crate::model_choice::StoreStateRead::Absent
    ));
    match read_store_state_for_path(&alias) {
        crate::model_choice::StoreStateRead::Recorded(recorded) => {
            assert_eq!(recorded.descriptor, descriptor)
        }
        other => panic!("alias-side sidecar was not consulted: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&root);
}
