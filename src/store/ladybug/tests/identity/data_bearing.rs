use super::*;
use crate::store::ladybug::tests::common::{
    read_sidecar, restore_model_env, serving_descriptor_dims, serving_descriptor_for,
    store_state_fixture, store_state_payload, without_model_env, write_embedders_config,
};
use crate::store::ladybug::tests::identity::support::{
    data_bearing_store_fixture, remote_descriptor_for, sidecar_identity,
};
use serde_json::json;

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn data_bearing_reopen_under_recorded_model_succeeds() {
    // The refusal must not fire on the legitimate path.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("a5-legit-reopen").await;
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store
        .init("probe")
        .await
        .expect("init under the recorded model");
    store
        .upsert(
            "probe",
            "m2",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("upsert under the recorded model");
    let found = store
        .search("probe", vec![0.1, 0.2, 0.3, 0.4], 5, false, false)
        .await
        .expect("vector search under the recorded model");
    assert!(!found.is_empty(), "the seeded rows are searchable");
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn data_bearing_different_width_switch_refuses_with_identity_error() {
    // The identity refusal precedes the width backstop — a
    // different-width switch reports the identity error, not an
    // engine/FLOAT error.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("a5-width-switch").await;
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let store = LadybugStore::for_testing(&fx.db, 8)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_dims("GTEBaseENV15", 8)));
    let err = store
        .init("probe")
        .await
        .expect_err("a different-width switch must be refused");
    let message = embedding_identity_refusal_message(&err)
        .expect("the refusal must be the identity error, not an engine error");
    assert!(
        message.contains("refusing to open a store that has recorded data"),
        "{message}"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn data_bearing_remote_recorded_store_reopens_under_same_remote_serving() {
    // R recorded from a remote serving descriptor. A
    // config-keyed refusal would compare the local configured
    // descriptor against the remote record and lock the owner out;
    // the serving-keyed check accepts the identical remote S, and
    // the unbound (backup-shaped) open.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("a5-remote-record", "BGESmallENV15");
    let blank = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    blank.init("probe").await.expect("init creates the schema");
    drop(blank);
    let remote = remote_descriptor_for("RemoteModel");
    crate::model_choice::write_store_state_identity(
        &fx.db,
        &crate::model_choice::StoreState::new(true, remote.clone()),
    )
    .expect("record the remote identity");

    let bound = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(remote.clone()));
    bound
        .init("probe")
        .await
        .expect("the identical remote serving descriptor opens its own store");
    bound
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("a write under the recorded remote identity lands");
    drop(bound);

    let unbound = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    unbound
        .init("probe")
        .await
        .expect("an unbound open of a remote-recorded store succeeds");
    drop(unbound);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn data_bearing_unbound_backup_and_report_opens_are_never_refused() {
    // The S == None allow-list under a changed config —
    // backup (construct, no init, export) and direct_report (init,
    // no serving descriptor) both succeed and never move R.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("a5-unbound-opens").await;
    let sidecar_before = sidecar_identity(&fx.db);
    write_embedders_config(&fx.config_dir, "GTEBaseENV15");

    let backup = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    let out = fx.root.join("backup-out");
    backup
        .export_database(&out.to_string_lossy())
        .await
        .expect("the backup open is never refused");
    drop(backup);
    assert_eq!(
            sidecar_identity(&fx.db),
            sidecar_before,
            "backup never moves the recorded descriptor (the checkpoint health beside it may advance, #212)"
        );

    let report = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    report
        .init("probe")
        .await
        .expect("the report open is never refused");
    drop(report);
    assert_eq!(
            sidecar_identity(&fx.db),
            sidecar_before,
            "a report open never moves the recorded descriptor (the checkpoint health beside it may advance, #212)"
        );
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn data_bearing_initless_vector_paths_refuse_and_unbound_recycle_passes() {
    // The vector paths that never init — fallback Add
    // (upsert directly) and Chat Ask (search_with_domain) — refuse
    // under a mismatched serving descriptor; an unbound upsert of
    // a vector read back from the store itself (NormalizeMetadata's
    // shape) succeeds under a changed config.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("a5-initless-paths").await;

    let add = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("GTEBaseENV15")));
    let err = add
        .upsert(
            "probe",
            "m2",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect_err("an init-less upsert under a different model must refuse");
    assert!(embedding_identity_refusal_message(&err).is_some(), "{err}");
    drop(add);

    let chat = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("GTEBaseENV15")));
    let err = chat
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
        .expect_err("an init-less vector search under a different model must refuse");
    assert!(embedding_identity_refusal_message(&err).is_some(), "{err}");
    drop(chat);

    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let normalize = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    let (vector, payload) = normalize
        .get("probe", "m1")
        .await
        .expect("get the stored row")
        .expect("the seeded row exists");
    normalize
        .upsert("probe", "m1", vector, payload)
        .await
        .expect("recycling a store-read vector unbound succeeds under a changed config");
    drop(normalize);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn unparseable_sidecar_refuses_init_and_is_not_reclassified() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("unparseable-init", "BGESmallENV15");
    // A valid pristine sidecar exists before the store is built;
    // the cache is lazy, so corrupting it after construction —
    // before the first identity-consulting call — is what init
    // must classify.
    crate::model_choice::write_store_state_identity(
        &fx.db,
        &crate::model_choice::StoreState::new(false, serving_descriptor_for("BGESmallENV15")),
    )
    .expect("write the pristine sidecar");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    std::fs::write(crate::model_choice::store_state_path(&fx.db), "{not json")
        .expect("corrupt the sidecar");
    let sidecar_before =
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("read sidecar");
    let err = store
        .init("probe")
        .await
        .expect_err("an unparseable sidecar must refuse init");
    let message = err.to_string();
    assert!(
        message.contains("refusing to open the store at")
            && message.contains("unparseable")
            && message.contains("cannot be parsed"),
        "the init refusal is the unparseable-sidecar refusal: {message}"
    );
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::Unparseable(_)),
        "an unparseable sidecar must not be reclassified as LockedUnknown"
    );
    assert_eq!(
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("re-read sidecar"),
        sidecar_before,
        "a refused init leaves the sidecar byte-identical"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn wrong_version_sidecar_refuses_init_and_is_not_stamped_over() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    // The fixture's sidecar is created by a prior, dropped
    // instance; the test store below never inits before the
    // rewrite, so its cache is cold when it classifies version 999.
    let fx = data_bearing_store_fixture("wrong-version-init").await;
    let mut sidecar = read_sidecar(&fx.db);
    sidecar["version"] = json!(999);
    std::fs::write(
        crate::model_choice::store_state_path(&fx.db),
        serde_json::to_string_pretty(&sidecar).expect("serialize sidecar"),
    )
    .expect("rewrite the sidecar at version 999");
    let sidecar_before =
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("read sidecar");
    // Serving equals configured — the shape that, if the corrupt
    // sidecar were misclassified LockedUnknown, would be a
    // candidate for the attest-and-stamp upgrade.
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    let err = store
        .init("probe")
        .await
        .expect_err("a wrong-version sidecar must refuse init");
    assert!(
        err.to_string().contains("unsupported store-state version"),
        "the init refusal names the version problem: {err}"
    );
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::Unparseable(_)),
        "a wrong-version sidecar must not be reclassified as LockedUnknown"
    );
    assert_eq!(
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("re-read sidecar"),
        sidecar_before,
        "a refused init must not stamp over the wrong-version sidecar"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn unparseable_sidecar_refuses_upsert_without_init() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("unparseable-upsert").await;
    // No serving descriptor and never init'ed: the unbound
    // fallback shape. The sidecar is corrupted before this
    // instance's first identity-consulting call (cold cache).
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    let valid_sidecar =
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("read sidecar");
    std::fs::write(crate::model_choice::store_state_path(&fx.db), "{not json")
        .expect("corrupt the sidecar");
    let sidecar_before =
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("read sidecar");
    let err = store
        .upsert(
            "probe",
            "m2",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect_err("an unparseable sidecar must refuse an init-less upsert");
    let message = err.to_string();
    assert!(
        message.contains("refusing to open the store at") && message.contains("unparseable"),
        "the upsert refusal is the unparseable-sidecar refusal: {message}"
    );
    assert_eq!(
        std::fs::read(crate::model_choice::store_state_path(&fx.db)).expect("re-read sidecar"),
        sidecar_before,
        "a refused upsert leaves the sidecar byte-identical"
    );
    drop(store);
    // Cure the sidecar and open a fresh instance (the refused
    // instance's classification is cached), then read the actual
    // stored state: the refused upsert must have written no row.
    std::fs::write(crate::model_choice::store_state_path(&fx.db), valid_sidecar)
        .expect("cure the sidecar");
    let cured = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    cured.init("probe").await.expect("init after the cure");
    assert!(
        cured
            .get("probe", "m1")
            .await
            .expect("get the seeded row")
            .is_some(),
        "the seeded row is present, so the namespace read is live"
    );
    assert!(
        cured
            .get("probe", "m2")
            .await
            .expect("get the refused row")
            .is_none(),
        "a refused upsert must not have written row m2"
    );
    drop(cured);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn backup_restore_round_trip_preserves_store_state_sidecar() {
    // A snapshot that does not carry the sidecar
    // restores a store with no recorded identity — silently
    // LockedUnknown, outside the identity refusal's protection.
    // The round trip must preserve Recorded{has_data, R}, and the
    // identity refusal must still fire on the restored store.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("a5-backup-round-trip").await;
    let opener = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    let out = fx.root.join("snapshot");
    opener
        .export_database(&out.to_string_lossy())
        .await
        .expect("backup");
    drop(opener);
    assert!(
        out.join("ladybug.store.store-state.json").exists(),
        "the snapshot carries the store-state sidecar"
    );
    let report = crate::storage::snapshot::verify_snapshot(&out).expect("verify the snapshot");
    assert!(
        report.valid,
        "the snapshot verifies with the sidecar aboard"
    );

    // The restore shape: the file copies the Restore arm performs
    // (db, WAL, sidecar) into a new path, then the store opens.
    let restored_dir = fx.root.join("restored");
    std::fs::create_dir_all(&restored_dir).expect("create restore dir");
    let restored_db = restored_dir.join("ladybug.db");
    std::fs::copy(out.join("ladybug.store"), &restored_db).expect("copy the db");
    let snapshot_wal = out.join("ladybug.store.wal");
    if snapshot_wal.exists() {
        let mut target_wal = restored_db.clone().into_os_string();
        target_wal.push(".wal");
        std::fs::copy(&snapshot_wal, std::path::PathBuf::from(target_wal)).expect("copy the WAL");
    }
    std::fs::copy(
        out.join("ladybug.store.store-state.json"),
        crate::model_choice::store_state_path(&restored_db),
    )
    .expect("copy the sidecar");
    let crate::model_choice::StoreStateRead::Recorded(state) =
        crate::model_choice::read_store_state(&restored_db)
    else {
        panic!("the restored store keeps its recorded identity");
    };
    assert!(state.has_data);
    assert_eq!(state.descriptor, serving_descriptor_for("BGESmallENV15"));

    let refused = LadybugStore::for_testing(&restored_db, 4)
        .expect("open restored database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("GTEBaseENV15")));
    let err = refused
        .init("probe")
        .await
        .expect_err("the identity refusal still fires on the restored store");
    assert!(embedding_identity_refusal_message(&err).is_some(), "{err}");
    drop(refused);

    let ok = LadybugStore::for_testing(&restored_db, 4)
        .expect("open restored database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    ok.init("probe")
        .await
        .expect("the restored store opens under its recorded model");
    drop(ok);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn export_into_a_reused_snapshot_dir_drops_the_stale_sidecar() {
    // Issue #76: export_database tolerates an existing destination
    // directory and overwrites the store, WAL, and manifest in
    // place, but it copied the store-state sidecar only when the
    // source had one — a destination sidecar from an earlier export
    // survived a later export of a pre-sidecar store, was blessed
    // into the new checksums, and restored as the wrong identity.
    // Reusing a snapshot directory for a pre-sidecar store must
    // leave a snapshot that carries no sidecar at all.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = data_bearing_store_fixture("t5-reuse-recorded").await;
    let out = fx.root.join("snapshot");
    let opener = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    opener
        .export_database(&out.to_string_lossy())
        .await
        .expect("export the recorded store");
    drop(opener);
    assert!(
        out.join("ladybug.store.store-state.json").exists(),
        "the first export carries the recorded store's sidecar"
    );
    let first = crate::storage::snapshot::verify_snapshot(&out).expect("verify export one");
    assert!(first.valid);
    assert!(
        first
            .checksums
            .as_ref()
            .expect("checksums reported")
            .store_state_sha256
            .is_some(),
        "the first export's checksums name the sidecar it placed"
    );
    // A stale destination WAL, planted the way an earlier export
    // whose source still had one after its checkpoint would have
    // placed it: the same-class hazard as the sidecar, covered
    // below once the pre-sidecar export reuses this directory.
    std::fs::write(out.join("ladybug.store.wal"), b"stale wal bytes")
        .expect("plant the stale destination WAL");

    // A pre-sidecar store: the db file exists (created by a
    // non-serving open, exactly as the LockedUnknown fixtures
    // build one) and no sidecar was ever written for it.
    let fx2 = store_state_fixture("t5-reuse-pre-sidecar", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx2.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx2.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        !crate::model_choice::store_state_path(&fx2.db).exists(),
        "the pre-sidecar fixture carries no sidecar"
    );

    let exporter = LadybugStore::for_testing(&fx2.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx2.config_dir);
    exporter
        .export_database(&out.to_string_lossy())
        .await
        .expect("export the pre-sidecar store into the same directory");
    drop(exporter);
    assert!(
        !crate::model_choice::store_state_path(&fx2.db).exists(),
        "exporting must not create a sidecar on the pre-sidecar source"
    );
    assert!(
        !out.join("ladybug.store.store-state.json").exists(),
        "the reused snapshot directory carries no stale sidecar"
    );
    assert!(
            !out.join("ladybug.store.wal").exists(),
            "the reused snapshot directory carries no stale WAL: the pre-sidecar source had none to place"
        );
    let checksums_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(out.join("checksums.json")).expect("read checksums.json"),
    )
    .expect("checksums.json parses");
    assert!(
            checksums_json.get("store_state_sha256").is_none(),
            "checksums.json carries no sidecar entry for a sidecar the export did not place: {checksums_json}"
        );
    let report = crate::storage::snapshot::verify_snapshot(&out).expect("verify export two");
    assert!(report.valid, "the reused snapshot verifies");
    assert!(
        report
            .checksums
            .as_ref()
            .expect("checksums reported")
            .store_state_sha256
            .is_none(),
        "verification reports no sidecar checksum"
    );

    // The restore-side view (the Restore arm's copies in src/main.rs):
    // with no sidecar in the snapshot there is nothing to copy onto
    // the target, and the restored store reads as identity-less.
    let restored_dir = fx.root.join("restored-reuse");
    std::fs::create_dir_all(&restored_dir).expect("create restore dir");
    let restored_db = restored_dir.join("ladybug.db");
    std::fs::copy(out.join("ladybug.store"), &restored_db).expect("copy the db");
    let snapshot_wal = out.join("ladybug.store.wal");
    if snapshot_wal.exists() {
        let mut target_wal = restored_db.clone().into_os_string();
        target_wal.push(".wal");
        std::fs::copy(&snapshot_wal, std::path::PathBuf::from(target_wal)).expect("copy the WAL");
    }
    let snapshot_sidecar = out.join("ladybug.store.store-state.json");
    if snapshot_sidecar.exists() {
        std::fs::copy(
            &snapshot_sidecar,
            crate::model_choice::store_state_path(&restored_db),
        )
        .expect("copy the sidecar");
    }
    assert!(
        !crate::model_choice::store_state_path(&restored_db).exists(),
        "the restore lands no sidecar from the reused snapshot"
    );
    assert!(
        matches!(
            crate::model_choice::read_store_state(&restored_db),
            crate::model_choice::StoreStateRead::Absent
        ),
        "the restored store has no recorded identity"
    );
    let _ = std::fs::remove_dir_all(&fx.root);
    let _ = std::fs::remove_dir_all(&fx2.root);
    restore_model_env(previous);
}
