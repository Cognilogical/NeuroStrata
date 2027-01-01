use super::*;
use crate::store::ladybug::tests::common::{
    WAL_ENV_LOCK, allow_unverified_wal_recovery, plant_corrupted_uncheckpointed_wal, read_sidecar,
    restore_model_env, restore_wal_env, serving_descriptor_for, store_state_fixture,
    store_state_payload, without_model_env, write_embedders_config,
};
use crate::store::ladybug::tests::identity::support::{
    ATTESTATION_REL_DDLS, attestation_node_ddl, physical_embedding_width, with_attestation_conn,
};
use serde_json::json;

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn locked_unknown_opens_exactly_as_today() {
    // A pre-sidecar store (db predates this process, no
    // sidecar ever written) opens, writes, and searches under a
    // changed config exactly as it did before the feature — and
    // no sidecar is backfilled, at open or at first write.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("a5-locked-unknown", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the pre-sidecar fixture carries no sidecar"
    );

    write_embedders_config(&fx.config_dir, "GTEBaseENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store
        .init("probe")
        .await
        .expect("a pre-sidecar store opens as it always has");
    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("writes land as they always have");
    let found = store
        .search("probe", vec![0.1, 0.2, 0.3, 0.4], 5, false, false)
        .await
        .expect("search works as it always has");
    assert!(!found.is_empty());
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "no sidecar is backfilled for a pre-sidecar store — establishing its identity is Phase B"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn locked_unknown_width_change_fails_at_the_engine_not_the_identity_check() {
    // The width backstop is unchanged for pre-sidecar
    // stores — a different width fails at vector use with the
    // engine's error, never with the identity refusal.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("a5-locked-unknown-width", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);

    let store = LadybugStore::for_testing(&fx.db, 8)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store
        .init("probe")
        .await
        .expect("init succeeds: the backstop is at vector use, as today");
    let err = store
        .upsert("probe", "m1", vec![0.1; 8], store_state_payload())
        .await
        .expect_err("the FLOAT[4] column rejects an 8-wide vector");
    assert!(
        embedding_identity_refusal_message(&err).is_none(),
        "a pre-sidecar width failure is not the identity refusal: {err}"
    );
    assert!(restart_to_apply_message(&err).is_none(), "{err}");
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn open_provenance_variants_gate_reconciliation_and_upgrade() {
    // #84: only the normal verified open authenticates the
    // engine's view; every recovery variant is unverified, and
    // both the width-reconciliation arm and the LockedUnknown
    // upgrade candidate gate on `is_verified()`.
    assert!(OpenProvenance::Verified.is_verified());
    assert!(!OpenProvenance::ChecksumConfigMismatch.is_verified());
    assert!(!OpenProvenance::UnverifiedWalReplay.is_verified());
    assert!(!OpenProvenance::DiscardedUnreadableWal.is_verified());

    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("open-provenance-normal", "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::Verified,
        "a normal verified open records Verified provenance"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);

    // A checksum-config mismatch reopen: the database written
    // without checksums, left with a WAL behind by an unclean
    // shutdown (clean closes checkpoint and remove the WAL, so
    // the fixture closes without the checkpoint), fails the
    // verifying open at the WAL header check, and the engine
    // falls back to unverified_config() — provenance is
    // unverified and nothing may reconcile or migrate from
    // this open. That close left a non-empty WAL in
    // place (#94), so the reopen exercises the
    // NEUROSTRATA_STRICT_WAL=0 opt-in under WAL_ENV_LOCK.
    let fx = store_state_fixture("open-provenance-mismatch", "BGESmallENV15");
    let no_checksums = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true)
        .enable_checksums(false);
    {
        let creator = LadybugStore::with_system_config(&fx.db, 4, no_checksums)
            .expect("open temp database without checksums");
        creator.init("probe").await.expect("init");
        // Close without the checkpoint a clean close would run, so
        // the WAL stays behind and the engine's file lock is
        // released (a leaked handle keeps it on Windows, and the
        // reopen below fails with OS error 33).
        creator
            .with_conn(|conn| {
                conn.query("CALL force_checkpoint_on_close=false")?;
                Ok(())
            })
            .await
            .expect("turn off the checkpoint on close");
        creator.dirty.take();
        drop(creator);
    }
    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let reopened = LadybugStore::with_system_config(&fx.db, 4, verifying_config())
        .expect("the checksum-mismatch reopen succeeds");
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);
    assert_eq!(
        reopened.open_provenance(),
        OpenProvenance::ChecksumConfigMismatch,
        "a checksum-config mismatch reopen records its provenance"
    );
    assert!(!reopened.open_provenance().is_verified());
    // The Phase B migration gate: a non-verified open attests
    // nothing.
    let migrated = reopened
        .migrate_locked_unknown_data_bearing_store_state()
        .await
        .expect("the migration gate answers");
    assert!(
        !migrated,
        "a ChecksumConfigMismatch open refuses to migrate"
    );
    drop(reopened);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[test]
fn shared_width_reconcile_and_five_rel_table_uuid_attestation() {
    // #83, #88, #96 P8-4/P8-5: the attestation fixture mirrors
    // the production schema — all five rel tables — on a
    // UUID-unique temp path, and the shared width-reconcile
    // inspection + drop/recreate helpers reconcile a mismatched
    // empty table through the whole schema.
    assert_eq!(
        ATTESTATION_REL_DDLS.len(),
        5,
        "the fixture carries all five production rel tables"
    );
    with_attestation_conn("shared-width-reconcile", |conn| {
        conn.query(&attestation_node_ddl(4)).expect("create Memory");
        for ddl in ATTESTATION_REL_DDLS {
            conn.query(ddl).expect("create rel table");
        }
        // A width mismatch on an empty table reconciles through
        // the shared inspection + drop/recreate helpers.
        let attested = reconcile_empty_locked_unknown_width(
            conn,
            8,
            &attestation_node_ddl(8),
            &ATTESTATION_REL_DDLS,
        )
        .expect("the empty store attests empty");
        assert!(attested, "the engine attests the table empty");
        // The recreated schema is at the serving width, and all
        // five rel tables survived the drop/recreate.
        let mut widths = Vec::new();
        for row in conn
            .query("CALL table_info('Memory') RETURN *")
            .expect("table_info after reconcile")
        {
            let row = row.row_result().expect("table_info row after reconcile");
            if let Some(lbug::Value::String(ty)) = row.get(2) {
                widths.push(ty.clone());
            }
        }
        assert!(
            widths.contains(&"FLOAT[8]".to_string()),
            "the embedding column was recreated at the serving width: {widths:?}"
        );
        for table in [
            "RELATES_TO",
            "CONTAINS",
            "GOVERNS",
            "EXTRACTED_FROM",
            "DEPENDS_ON",
        ] {
            let rows = match conn.query(&format!("CALL table_info('{table}') RETURN *")) {
                Ok(rows) => rows,
                Err(e) => panic!("table_info for rel table {table} failed: {e}"),
            };
            assert!(
                rows.into_iter().count() > 0,
                "rel table {table} exists after the shared drop/recreate"
            );
        }
    });
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn recovery_open_never_upgrades_empty_locked_unknown_store() {
    // Panel condition 1 (finding P1-F1): a pre-sidecar store
    // whose rows exist only in an uncheckpointed WAL can present
    // as empty on a recovery open — the verified replay refuses
    // the corrupted WAL and the unverified fallback opens over
    // the main file alone. That unauthenticated empty view must
    // never run the LockedUnknown provenance upgrade: no pristine
    // sidecar may be stamped, the cached state must stay
    // LockedUnknown, and the physical width must not be
    // reconciled (the upgrade helper would drop and recreate all
    // six tables at the serving width first). The trigger arm is
    // the unverified-WAL replay (arm b): it is the arm the
    // existing harness can drive deterministically in-process
    // (raw seed + leaked handle + in-place WAL corruption), and
    // it is the arm upstream issue #69 measured recovering 0 of 6
    // records. The checksum-mismatch and WAL-discard arms set the
    // same recovery flag in `with_system_config`.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("cond1-recovery-wal-rows", "BGESmallENV15");

    // The pre-sidecar store: schema at FLOAT[8], created by a
    // non-serving open, so no sidecar exists and the next
    // construction classifies LockedUnknown.
    let creator = LadybugStore::for_testing(&fx.db, 8)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the pre-sidecar fixture carries no sidecar"
    );

    // Six rows that live only in the WAL, behind a corrupted WAL
    // the verified replay refuses.
    plant_corrupted_uncheckpointed_wal(&fx.db, 6, false);

    // The recovery open: serving bound, serving == configured
    // (BGESmallENV15 at the store's width 4), unverified recovery opted
    // in — exactly the shape that used to stamp the sidecar.
    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("the recovery open succeeds")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store
        .init("probe")
        .await
        .expect("init succeeds on the recovery open");
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "a recovery open must not stamp a pristine sidecar over an unauthenticated empty view"
    );
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "the cached state stays LockedUnknown after a recovery open"
    );
    assert_eq!(
        physical_embedding_width(&store).await,
        Some(8),
        "the physical width is unchanged: the upgrade helper never ran"
    );
    drop(store);
    restore_wal_env(previous_wal);

    // The conservatism is per-open, not a permanent lockout: a
    // later verified open of the (now genuinely empty) store can
    // still run the upgrade and record the pristine identity.
    let verified = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    verified.init("probe").await.expect("verified init");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));
    drop(verified);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn recovery_open_of_genuinely_empty_store_stays_locked_unknown() {
    // Companion case: a genuinely empty pre-sidecar store (its
    // WAL writes insert and delete the same rows, so the table
    // truly holds nothing) on a recovery open also stays
    // LockedUnknown. That is intended conservatism: a recovery
    // open cannot distinguish this store from one whose WAL-only
    // rows it failed to recover, so neither may be upgraded.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("cond1-recovery-empty", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 8)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the pre-sidecar fixture carries no sidecar"
    );

    plant_corrupted_uncheckpointed_wal(&fx.db, 2, true);

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("the recovery open succeeds")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store
        .init("probe")
        .await
        .expect("init succeeds on the recovery open");
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "even a genuinely empty store earns no sidecar from a recovery open"
    );
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "the cached state stays LockedUnknown after a recovery open"
    );
    assert_eq!(
        physical_embedding_width(&store).await,
        Some(8),
        "the physical width is unchanged: the upgrade helper never ran"
    );
    drop(store);
    restore_wal_env(previous_wal);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}
