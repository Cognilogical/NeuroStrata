use super::*;
use crate::store::ladybug::tests::common::{
    allow_unverified_wal_recovery, plant_corrupted_uncheckpointed_wal, read_sidecar,
    restore_model_env, restore_wal_env, serving_descriptor_dims, serving_descriptor_for,
    store_state_fixture, store_state_payload, without_model_env, write_embedders_config,
    WAL_ENV_LOCK,
};
use crate::store::ladybug::tests::identity::support::{
    data_bearing_store_fixture, physical_embedding_width,
};
use serde_json::json;

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_non_serving_open_never_adopts() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("non-serving", "BGESmallENV15");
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

    // A non-serving open (the backup / restore-verify / report
    // shape: no embedder is ever built, so no serving descriptor is
    // bound) under a changed configuration must not move the
    // record, however often it inits.
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let opener = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    opener.init("probe").await.expect("init");
    opener.init("probe").await.expect("re-init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(
        sidecar["descriptor"]["model"],
        json!("BGESmallENV15"),
        "a process with no serving embedder never adopts"
    );
    drop(opener);
    let _ = std::fs::remove_dir_all(&fx.root);

    // And a fresh store opened without a serving embedder records
    // nothing at all.
    let fx2 = store_state_fixture("non-serving-fresh", "BGESmallENV15");
    let fresh = LadybugStore::for_testing(&fx2.db, 4)
        .expect("open fresh database")
        .with_embed_config_dir(&fx2.config_dir);
    fresh.init("probe").await.expect("init");
    assert!(
        !crate::model_choice::store_state_path(&fx2.db).exists(),
        "a non-serving open of a fresh store records no descriptor"
    );
    drop(fresh);
    let _ = std::fs::remove_dir_all(&fx2.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_serving_config_mismatch_at_open_does_not_adopt() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("mismatch-at-open", "BGESmallENV15");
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

    // The pick lands before the next process starts, but that
    // process still serves the old model: serving != configured at
    // its first init, so it adopts nothing, and its write refuses.
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let stale = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    stale.init("probe").await.expect("init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(
        sidecar["descriptor"]["model"],
        json!("BGESmallENV15"),
        "a serving/configured mismatch at open must not adopt"
    );
    let refused = stale
        .upsert("probe", "m1", vec![0.0; 4], store_state_payload())
        .await;
    let err = refused.expect_err("the mismatched process's write must be refused");
    assert!(
        err.to_string().contains("Restart the daemon"),
        "the refusal must be the restart-to-apply error: {err}"
    );
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));
    drop(stale);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn store_state_guard_refuses_serving_config_record_mismatches() {
    // Guard-level triples (serving, configured, recorded), each
    // state built on disk by a serving instance, then faced by a
    // second instance whose upsert — with no intervening init —
    // must refuse. The guard never rewrites the record.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let cases: [(&str, &str, &str, &str); 3] = [
        // A process serving the old model after a pick landed.
        (
            "triple-pick-landed",
            "GTEBaseENV15",
            "BGESmallENV15",
            "BGESmallENV15",
        ),
        // The record is never trusted over the serving descriptor.
        (
            "triple-record-over-serving",
            "BGESmallENV15",
            "BGESmallENV15",
            "GTEBaseENV15",
        ),
        // The post-adoption shape: record and config agree on
        // the new model, the process still serves the old one.
        (
            "triple-post-adoption",
            "BGESmallENV15",
            "GTEBaseENV15",
            "GTEBaseENV15",
        ),
    ];
    for (tag, serving, configured, recorded) in cases {
        let fx = store_state_fixture(tag, recorded);
        let recorder = LadybugStore::for_testing(&fx.db, 4)
            .expect("open temp database")
            .with_embed_config_dir(&fx.config_dir)
            .with_serving_descriptor(Some(serving_descriptor_for(recorded)));
        recorder.init("probe").await.expect("init");
        assert_eq!(read_sidecar(&fx.db)["descriptor"]["model"], json!(recorded));
        drop(recorder);

        write_embedders_config(&fx.config_dir, configured);
        let store = LadybugStore::for_testing(&fx.db, 4)
            .expect("reopen temp database")
            .with_embed_config_dir(&fx.config_dir)
            .with_serving_descriptor(Some(serving_descriptor_for(serving)));
        // No init on this instance: the guard is evaluated at
        // upsert entry, against the recorded state as loaded.
        let refused = store
            .upsert("probe", "m1", vec![0.0; 4], store_state_payload())
            .await;
        let err = refused.expect_err("the guard must refuse every disagreement triple");
        assert!(
            err.to_string().contains("Restart the daemon"),
            "{tag}: the refusal must be the restart-to-apply error: {err}"
        );
        let sidecar = read_sidecar(&fx.db);
        assert_eq!(sidecar["has_data"], json!(false), "{tag}");
        assert_eq!(
            sidecar["descriptor"]["model"],
            json!(recorded),
            "{tag}: a refused write leaves the record untouched"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&fx.root);
    }
    restore_model_env(previous);
}

#[test]
fn embedding_identity_refusal_message_matches_only_the_typed_refusal() {
    let recorded = serving_descriptor_for("BGESmallENV15");
    let serving = serving_descriptor_for("GTEBaseENV15");
    let wrapped = anyhow::Error::new(EmbeddingIdentityRefusal::between(&recorded, &serving))
        .context("while opening");
    let extracted = embedding_identity_refusal_message(&wrapped)
        .expect("the typed refusal extracts through context layers");
    assert!(extracted.contains("'BGESmallENV15'") && extracted.contains("'GTEBaseENV15'"));
    assert!(embedding_identity_refusal_message(&anyhow::anyhow!("store exploded")).is_none());
    // The two refusal types never extract as each other.
    let restart = anyhow::Error::new(RestartToApplyError::new("restart".to_string()));
    assert!(embedding_identity_refusal_message(&restart).is_none());
    assert!(restart_to_apply_message(&wrapped).is_none());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn setup_shortlist_same_width_switch_is_refused() {
    // The setup pair at its real
    // width. FP32 and Q are both 768, so only an identity check —
    // never the width backstop — can refuse this switch.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fp32_dims = crate::embed::default_acceptable_embedders()
        .iter()
        .find(|e| e.model_name == "NomicEmbedTextV15")
        .expect("the default list carries the FP32 model")
        .dimensions;
    let q = &crate::model_choice::candidates()[0];
    assert_eq!(q.model_name, "NomicEmbedTextV15Q");
    assert_eq!(
        fp32_dims, q.dimensions,
        "the pair must be same-width for this test to mean anything"
    );
    let dims = fp32_dims;

    let fx = store_state_fixture("a5-pair-switch", "NomicEmbedTextV15");
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        format!("[{{\"model_name\":\"NomicEmbedTextV15\",\"dimensions\":{dims}}}]"),
    )
    .expect("write FP32 fixture config");
    let store = LadybugStore::for_testing(&fx.db, dims)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("NomicEmbedTextV15", dims)));
    store.init("probe").await.expect("init");
    store
        .upsert("probe", "m1", vec![0.1; 768], store_state_payload())
        .await
        .expect("seed upsert under the FP32 model");
    let sidecar_before =
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("read sidecar");
    assert_eq!(
        read_sidecar(&fx.db)["descriptor"]["model"],
        json!("NomicEmbedTextV15")
    );
    drop(store);

    // The same store reopened under the quantized pick.
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        format!("[{{\"model_name\":\"NomicEmbedTextV15Q\",\"dimensions\":{dims}}}]"),
    )
    .expect("write Q fixture config");
    let reopened = LadybugStore::for_testing(&fx.db, dims)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("NomicEmbedTextV15Q", dims)));
    let err = reopened
        .init("probe")
        .await
        .expect_err("a same-width model switch against recorded data must be refused");
    let message = embedding_identity_refusal_message(&err)
        .expect("the refusal must be the typed identity refusal");
    assert!(
        message.contains("'NomicEmbedTextV15'") && message.contains("'NomicEmbedTextV15Q'"),
        "the refusal names the recorded and serving models: {message}"
    );
    assert_eq!(
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("re-read sidecar"),
        sidecar_before,
        "a refused open leaves the sidecar byte-identical"
    );
    // The init-less write path on the refused instance refuses too.
    let err = reopened
        .upsert("probe", "m2", vec![0.1; 768], store_state_payload())
        .await
        .expect_err("an upsert on the refused instance must refuse");
    assert!(embedding_identity_refusal_message(&err).is_some());
    drop(reopened);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn recovery_open_never_reconciles_or_adopts_recorded_pristine_store() {
    // Overseer panel condition 1 (findings AC-F1/SA-F2): the
    // recovery gate landed for the LockedUnknown provenance
    // stamp in 54b85ac must cover the whole init trust surface.
    // A recorded-pristine store whose rows exist only in an
    // uncheckpointed WAL can present as empty on a recovery
    // open; that unauthenticated view must neither arm the
    // pristine width reconciliation (which reads a stale
    // `count(m)` and would drop/recreate all six tables) nor
    // run the recorded-pristine adoption in
    // `maintain_store_state` (which would rewrite the sidecar
    // descriptor to the serving descriptor on the sole basis
    // of the sidecar's has_data=false claim).
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("cond1-recovery-pristine", "BGESmallENV15");
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":8}]",
    )
    .expect("write 8-wide fixture config");

    // The recorded-pristine store: schema at FLOAT[8], sidecar
    // recording BGESmallENV15 with has_data=false.
    let creator = LadybugStore::for_testing(&fx.db, 8)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("BGESmallENV15", 8)));
    creator.init("probe").await.expect("init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));
    assert_eq!(sidecar["descriptor"]["dims"], json!(8));
    drop(creator);

    // Six rows that live only in the WAL, behind a corrupted
    // WAL the verified replay refuses.
    plant_corrupted_uncheckpointed_wal(&fx.db, 6, false);

    // The configured model switches to GTEBaseENV15 at dims 4.
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        "[{\"model_name\":\"GTEBaseENV15\",\"dimensions\":4}]",
    )
    .expect("write 4-wide fixture config");

    // The recovery open: serving bound, serving == configured
    // (GTEBaseENV15 at dims 4), unverified recovery opted in. Init
    // succeeds, but nothing may be reconciled or adopted from
    // the unauthenticated view.
    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("the recovery open succeeds")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("GTEBaseENV15", 4)));
    store
        .init("probe")
        .await
        .expect("init succeeds on the recovery open");
    assert_eq!(
        physical_embedding_width(&store).await,
        Some(8),
        "a recovery open must not reconcile the physical width"
    );
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(
        sidecar["descriptor"]["model"],
        json!("BGESmallENV15"),
        "a recovery open must not adopt the serving descriptor"
    );
    assert_eq!(sidecar["descriptor"]["dims"], json!(8));
    match store.cached_store_state() {
        CachedStoreState::Recorded(recorded) => {
            assert!(!recorded.has_data);
            assert_eq!(
                recorded.descriptor,
                serving_descriptor_dims("BGESmallENV15", 8)
            );
        }
        _ => panic!("the cached state stays Recorded after a recovery open"),
    }
    drop(store);
    restore_wal_env(previous_wal);

    // The conservatism is per-open, not a permanent lockout: a
    // later verified open at dims 4 under GTEBaseENV15 reconciles
    // and adopts exactly as today.
    let verified = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("GTEBaseENV15", 4)));
    verified.init("probe").await.expect("verified init");
    assert_eq!(
        physical_embedding_width(&verified).await,
        Some(4),
        "a verified open reconciles the physical width as today"
    );
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("GTEBaseENV15"));
    assert_eq!(sidecar["descriptor"]["dims"], json!(4));
    drop(verified);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn pristine_store_reconciles_width_on_different_width_adoption() {
    // A pristine store created under the default-width model
    // adopts a different-width pick end-to-end: init reconciles
    // the physical FLOAT column to the serving width (the engine
    // attests the table is empty) before the descriptor is
    // adopted, so the first write under the pick lands.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("fwidth-reconcile", "NomicEmbedTextV15");
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        "[{\"model_name\":\"NomicEmbedTextV15\",\"dimensions\":768}]",
    )
    .expect("write 768 fixture config");
    let creator = LadybugStore::for_testing(&fx.db, 768)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("NomicEmbedTextV15", 768)));
    creator.init("probe").await.expect("init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("NomicEmbedTextV15"));
    assert_eq!(sidecar["descriptor"]["dims"], json!(768));
    drop(creator);

    std::fs::write(
        fx.config_dir.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15Q\",\"dimensions\":384}]",
    )
    .expect("write 384 fixture config");
    let store = LadybugStore::for_testing(&fx.db, 384)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("BGESmallENV15Q", 384)));
    store
        .init("probe")
        .await
        .expect("init adopts the different-width pick on a pristine store");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15Q"));
    assert_eq!(sidecar["descriptor"]["dims"], json!(384));

    store
        .upsert("probe", "m1", vec![0.1; 384], store_state_payload())
        .await
        .expect("a 384-wide upsert lands after width reconciliation");
    let found = store
        .search("probe", vec![0.1; 384], 5, false, false)
        .await
        .expect("search under the reconciled width");
    assert!(!found.is_empty(), "the reconciled store reads its row back");
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(true));

    let err = store
        .upsert("probe", "m2", vec![0.1; 768], store_state_payload())
        .await
        .expect_err("the reconciled FLOAT[384] column rejects a 768-wide vector");
    assert!(
        err.to_string().contains("Expected: 384"),
        "the old width is rejected by the engine at the new width: {err}"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn pristine_labelled_store_with_rows_refuses_width_reconciliation() {
    // The stale-label state (the F1 residual class): the sidecar
    // says pristine but the table holds a row. Reconciliation
    // must refuse the mismatched open with a truthful error and
    // leave the store byte-untouched — never alter a table the
    // engine attests is not empty.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("fwidth-stale-label", "BGESmallENV15");
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":768}]",
    )
    .expect("write 768 fixture config");
    let creator = LadybugStore::for_testing(&fx.db, 768)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("BGESmallENV15", 768)));
    creator.init("probe").await.expect("init");
    creator
        .upsert("probe", "m1", vec![0.1; 768], store_state_payload())
        .await
        .expect("seed upsert");
    assert_eq!(read_sidecar(&fx.db)["has_data"], json!(true));
    drop(creator);

    // Hand-rewrite the sidecar to the stale pristine label.
    crate::model_choice::write_store_state_identity(
        &fx.db,
        &crate::model_choice::StoreState::new(false, serving_descriptor_dims("BGESmallENV15", 768)),
    )
    .expect("rewrite the sidecar to the stale pristine label");
    let sidecar_before =
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("read sidecar");

    std::fs::write(
        fx.config_dir.join("embedders.json"),
        "[{\"model_name\":\"GTEBaseENV15\",\"dimensions\":384}]",
    )
    .expect("write 384 fixture config");
    let store = LadybugStore::for_testing(&fx.db, 384)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("GTEBaseENV15", 384)));
    let err = store
        .init("probe")
        .await
        .expect_err("a pristine-labelled store with rows refuses width reconciliation");
    let message = err.to_string();
    assert!(
        message.contains("pristine") && message.contains("768") && message.contains("384"),
        "the error names the recorded-pristine inconsistency and both widths: {message}"
    );
    assert!(
        embedding_identity_refusal_message(&err).is_none(),
        "the reconciliation refusal is a plain error, not the identity refusal: {err}"
    );
    assert!(restart_to_apply_message(&err).is_none(), "{err}");
    assert_eq!(
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("re-read sidecar"),
        sidecar_before,
        "a refused reconciliation leaves the sidecar byte-identical"
    );
    drop(store);

    // The schema is untouched: the store still opens and writes
    // under its recorded width.
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":768}]",
    )
    .expect("restore 768 fixture config");
    let store = LadybugStore::for_testing(&fx.db, 768)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("BGESmallENV15", 768)));
    store
        .init("probe")
        .await
        .expect("the store still opens under its recorded model");
    store
        .upsert("probe", "m2", vec![0.1; 768], store_state_payload())
        .await
        .expect("a 768-wide upsert still lands: the column was never altered");
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn set_serving_descriptor_binds_post_construction() {
    // The fallback binding setter — a store constructed
    // unbound refuses after being bound to a different model, and
    // passes after being bound to the recorded one.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("a5-setter").await;

    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store.set_serving_descriptor(Some(serving_descriptor_for("GTEBaseENV15")));
    let err = store
        .upsert(
            "probe",
            "m2",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect_err("a post-construction binding keys the write check");
    assert!(embedding_identity_refusal_message(&err).is_some(), "{err}");
    let err = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: vec![0.1, 0.2, 0.3, 0.4],
            limit: 5,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: None,
            exact: true,
        })
        .await
        .expect_err("a post-construction binding keys the search check");
    assert!(embedding_identity_refusal_message(&err).is_some(), "{err}");
    drop(store);

    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store.set_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store
        .upsert(
            "probe",
            "m2",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("binding the recorded model passes the write check");
    store
        .search("probe", vec![0.1, 0.2, 0.3, 0.4], 5, false, false)
        .await
        .expect("binding the recorded model passes the search check");
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}
