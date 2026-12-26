use super::*;
use crate::store::ladybug::tests::common::{
    read_sidecar, restore_model_env, retired_test_payload, retired_test_store,
    serving_descriptor_dims, serving_descriptor_for, store_state_fixture, store_state_payload,
    without_model_env, write_embedders_config,
};
use crate::store::ladybug::tests::identity::support::{
    data_bearing_store_fixture, placeholder_descriptor, remote_descriptor_for,
    write_remote_embedders_config,
};
use serde_json::json;

/// Composite Recommendation #11: the first embedding descriptor recorded
/// per namespace is authoritative; an incompatible descriptor (different
/// dimensions or model) follows with an Err, a compatible one with Ok.
#[test]
fn embedding_descriptor_registry_accepts_compatible_rejects_mismatch() {
    let dir = std::env::temp_dir().join(format!("ns-embed-desc-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    let desc = crate::traits::EmbeddingDescriptor {
        provider: "store-registered".into(),
        model: "test-model".into(),
        revision: "store-lifetime".into(),
        dims: 4,
        normalization: "unknown".into(),
        preprocessing: "unknown".into(),
        distance_metric: "cosine".into(),
    };
    store
        .verify_or_record_embedding_descriptor("probe", &desc)
        .expect("first record for a namespace");
    store
        .verify_or_record_embedding_descriptor("probe", &desc)
        .expect("re-running with a compatible descriptor is idempotent");

    let mut dims_mismatch = desc.clone();
    dims_mismatch.dims = 8;
    let dims_err = store
        .verify_or_record_embedding_descriptor("probe", &dims_mismatch)
        .expect_err("dimension mismatch must be rejected");
    assert!(
        dims_err
            .to_string()
            .contains("embedding descriptor mismatch"),
        "unexpected error: {dims_err}"
    );

    let mut model_mismatch = desc.clone();
    model_mismatch.model = "other-model".into();
    let model_err = store
        .verify_or_record_embedding_descriptor("probe", &model_mismatch)
        .expect_err("model change must be rejected");
    assert!(
        model_err
            .to_string()
            .contains("embedding descriptor mismatch"),
        "unexpected error: {model_err}"
    );

    // Other namespaces keep their own descriptor, so an incompatible
    // descriptor is fine there until it, too, is recorded.
    store
        .verify_or_record_embedding_descriptor("other-ns", &dims_mismatch)
        .expect("a distinct namespace records its own descriptor");
}

/// #579: `concurrent_writes` is a witness, not a constant. A quiet walk
/// reports an all-clear; a balanced write (a replacement that leaves
/// COUNT(*) unchanged) is still flagged because the store's write
/// generation moved between the audit's samples.
#[tokio::test]
async fn row_identity_audit_flags_balanced_writes_and_clears_when_quiet() {
    let quiet = retired_test_store().await;
    let audit = quiet.last_row_identity_audit().expect("audit recorded");
    assert!(
        !audit.concurrent_writes,
        "no write during the walk must report an all-clear"
    );

    let store = retired_test_store().await;
    store
        .append_record(
            "probe",
            "audit-row",
            vec![1.0, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .expect("seed a row to replace");
    // A completed audit is permanent; clear it so a second walk runs.
    *store.last_row_identity_audit.lock().unwrap() = None;

    // Hold the writer turn so the audit is mid-walk when the replacement
    // is submitted, then release it. The replacement keeps COUNT(*)
    // equal, so only the write generation can witness it.
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let audit_fut = store.audit_row_identity_at_init();
    let write_fut = store.put_record(
        "probe",
        "audit-row",
        vec![0.0, 1.0, 0.0, 0.0],
        retired_test_payload("fact", "agent", json!({ "replaced": true })),
    );
    drop(held);
    let ((), write_result) = tokio::join!(audit_fut, write_fut);
    write_result.expect("the balanced replacement lands");

    let audit = store
        .last_row_identity_audit()
        .expect("second audit recorded");
    assert!(
        audit.concurrent_writes,
        "a balanced write during the walk must be flagged, not reported as an all-clear"
    );
}

/// #409: a schema-ready re-init retries the row-identity audit when no
/// completed result is cached (the first-init call is pinned by
/// `row_identity_audit_flags_balanced_writes_and_clears_when_quiet`).
#[tokio::test]
async fn row_identity_audit_reinit_retries_on_the_schema_ready_path() {
    let store = retired_test_store().await;
    *store.last_row_identity_audit.lock().unwrap() = None;

    store
        .init("probe")
        .await
        .expect("the schema-ready re-init succeeds");

    let audit = store
        .last_row_identity_audit()
        .expect("the schema-ready init retried the row-identity audit");
    assert!(
        !audit.concurrent_writes,
        "a quiet retried audit reports an all-clear"
    );
}

#[test]
fn configured_descriptor_for_remote_entry_matches_remote_serving_shape() {
    let _model_env = crate::model_choice::model_env_test_lock_blocking();
    let previous = without_model_env();
    let fx = store_state_fixture("remote-configured", "BGESmallENV15");
    write_remote_embedders_config(&fx.config_dir, Some("RemoteModel"));
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    let configured = store
        .configured_embedding_descriptor()
        .expect("the remote entry resolves");
    assert_eq!(
        configured,
        remote_descriptor_for("RemoteModel"),
        "a remote configured entry synthesizes the remote serving shape"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);

    // Without api_model, the synthesis resolves the same default
    // model build_embedder constructs the remote embedder with.
    let fx2 = store_state_fixture("remote-configured-default", "BGESmallENV15");
    write_remote_embedders_config(&fx2.config_dir, None);
    let store2 = LadybugStore::for_testing(&fx2.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx2.config_dir);
    let configured2 = store2
        .configured_embedding_descriptor()
        .expect("the remote entry without api_model resolves");
    assert_eq!(
        configured2,
        remote_descriptor_for("text-embedding-3-small"),
        "an api_model-absent remote entry synthesizes the default remote model"
    );
    drop(store2);
    let _ = std::fs::remove_dir_all(&fx2.root);
    restore_model_env(previous);
}

#[test]
fn configured_descriptor_resolves_unrecognized_name_to_the_serving_name() {
    let _model_env = crate::model_choice::model_env_test_lock_blocking();
    let previous = without_model_env();
    let fx = store_state_fixture("unrecognized-config", "UnrecognizedModel");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    let configured = store
        .configured_embedding_descriptor()
        .expect("the local entry resolves");
    assert_eq!(
        configured,
        serving_descriptor_dims(crate::embed::FALLBACK_LOCAL_MODEL_NAME, 4),
        "a mistyped configured name synthesizes the name the loader serves"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn unrecognized_configured_name_records_fresh_store_and_accepts_first_write() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("unrecognized-fresh", "UnrecognizedModel");
    let serving = serving_descriptor_dims(crate::embed::FALLBACK_LOCAL_MODEL_NAME, 4);
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving.clone()));
    store.init("probe").await.expect("init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(
        sidecar["descriptor"]["model"],
        json!(crate::embed::FALLBACK_LOCAL_MODEL_NAME),
        "a fresh store records the served fallback under strict equality"
    );
    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the first write must not be refused for a mistyped name");
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(true));
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn pristine_record_under_unrecognized_name_is_adopted_by_fallback_server() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("unrecognized-pristine", "UnrecognizedModel");
    crate::model_choice::write_store_state_identity(
        &fx.db,
        &crate::model_choice::StoreState::new(false, serving_descriptor_for("UnrecognizedModel")),
    )
    .expect("write the pristine sidecar under the verbatim name");
    let serving = serving_descriptor_dims(crate::embed::FALLBACK_LOCAL_MODEL_NAME, 4);
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving.clone()));
    store.init("probe").await.expect("init");
    assert_eq!(
        read_sidecar(&fx.db)["descriptor"]["model"],
        json!(crate::embed::FALLBACK_LOCAL_MODEL_NAME),
        "the recorded-pristine store is adopted instead of refused forever"
    );
    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the adopted store accepts its first write");
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(true));
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_switch_on_pristine_store_adopts_and_first_write_passes() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("remote-switch", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert_eq!(
        read_sidecar(&fx.db)["descriptor"]["model"],
        json!("BGESmallENV15")
    );
    assert!(!crate::model_choice::store_has_data(&fx.db));
    drop(store);

    // The config is rewritten to a same-width remote entry and the
    // next process serves that remote embedder: its serving
    // descriptor must equal the configured synthesis, so the
    // pristine store adopts the remote descriptor at init and the
    // first write under it proceeds.
    write_remote_embedders_config(&fx.config_dir, Some("RemoteModel"));
    let remote = remote_descriptor_for("RemoteModel");
    let store2 = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(remote.clone()));
    store2.init("probe").await.expect("init under remote");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(
        sidecar["descriptor"]["provider"],
        json!("openai-compatible"),
        "init adopts the remote descriptor into the sidecar"
    );
    assert_eq!(sidecar["descriptor"]["model"], json!("RemoteModel"));
    assert!(
        !crate::model_choice::store_has_data(&fx.db),
        "adoption keeps the store pristine"
    );
    store2
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("first upsert under the remote model succeeds");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(true));
    assert_eq!(
        sidecar["descriptor"]["provider"],
        json!("openai-compatible"),
        "the flip records the remote descriptor"
    );
    assert_eq!(sidecar["descriptor"]["model"], json!("RemoteModel"));
    drop(store2);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_sidecar_records_configured_model_not_placeholder() {
    // NEUROSTRATA_MODEL is unset (pinned out by without_model_env).
    // The serving descriptor bound here is the one a daemon builds
    // from the embedders.json entry — FastEmbedder's descriptor for
    // the configured model — and the record must be that descriptor
    // verbatim, never the "local-fastembed" placeholder the
    // in-memory registry records.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("provenance", "MultilingualE5Small");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("MultilingualE5Small")));
    store.init("probe").await.expect("init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["descriptor"]["model"], json!("MultilingualE5Small"));
    assert_eq!(sidecar["descriptor"]["provider"], json!("fastembed"));
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn registry_records_serving_descriptor_when_bound() {
    // A bound init records S in the registry — S verifies,
    // the legacy placeholder does not.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("a5-registry-serving", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    store
        .verify_or_record_embedding_descriptor("probe", &serving_descriptor_for("BGESmallENV15"))
        .expect("the serving descriptor verifies against the registry");
    assert!(
        store
            .verify_or_record_embedding_descriptor("probe", &placeholder_descriptor(4))
            .is_err(),
        "the registry holds the serving descriptor, not the placeholder"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn registry_seeds_from_recorded_descriptor_when_unbound() {
    // An unbound init of a recorded store seeds the
    // registry from R — R verifies, the (changed) configured
    // descriptor does not.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("a5-registry-recorded").await;
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store
        .init("probe")
        .await
        .expect("the unbound open succeeds (allow-list)");
    store
        .verify_or_record_embedding_descriptor("probe", &serving_descriptor_for("BGESmallENV15"))
        .expect("the recorded descriptor verifies against the registry");
    assert!(
        store
            .verify_or_record_embedding_descriptor("probe", &serving_descriptor_for("GTEBaseENV15"))
            .is_err(),
        "the registry holds the recorded descriptor, not the configured one"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn feature_created_store_never_records_local_fastembed_placeholder() {
    // With NEUROSTRATA_MODEL unset, the placeholder the old
    // init recorded ("local-fastembed") must not verify after a
    // bound init of a feature-created store.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("a5-registry-no-placeholder", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    assert!(
        store
            .verify_or_record_embedding_descriptor("probe", &placeholder_descriptor(4))
            .is_err(),
        "a feature-created store never records the local-fastembed placeholder"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}
