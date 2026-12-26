use super::*;
use crate::store::ladybug::tests::common::{
    allow_unverified_wal_recovery, plant_recoverable_wal_with_corrupted_tail, read_sidecar,
    restore_model_env, restore_wal_env, serving_descriptor_dims, serving_descriptor_for,
    store_state_fixture, store_state_payload, without_model_env, WAL_ENV_LOCK,
};
use serde_json::json;

/// Codex P2 (`#222`): the first-write flip caches the store-state sidecar
/// when it loads, but a checkpoint can update the file afterwards without
/// touching that cache. The first data write must not carry the cached
/// (stale) health back over the newer file.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn first_data_write_preserves_health_recorded_after_the_cache_loaded() {
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("a5-flip-health", "BGESmallENV15");
    // The sidecar a previous process left behind: pristine identity plus
    // checkpoint history.
    crate::model_choice::write_store_state_identity(
        &fx.db,
        &crate::model_choice::StoreState::new(false, serving_descriptor_for("BGESmallENV15")),
    )
    .expect("seed the pristine sidecar");
    crate::model_choice::record_store_state_checkpoint(&fx.db, "2026-11-15T00:00:00Z", 5, false)
        .expect("record the old checkpoint");

    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    // `init` loaded and cached the sidecar, health included.
    assert!(
        !crate::model_choice::store_has_data(&fx.db),
        "the fixture is pristine before the first write"
    );

    // A checkpoint lands after the cache was loaded: the file moves, the
    // in-process cache cannot know.
    crate::model_choice::record_store_state_checkpoint(&fx.db, "2026-11-15T00:00:09Z", 9, true)
        .expect("record the newer checkpoint");
    assert_eq!(
        read_sidecar(&fx.db)["last_checkpoint_at"],
        json!("2026-11-15T00:00:09Z")
    );

    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the first data write lands");

    let after = read_sidecar(&fx.db);
    assert_eq!(
        after["has_data"],
        json!(true),
        "the first write flipped the recorded identity"
    );
    assert_eq!(
        after["last_checkpoint_at"],
        json!("2026-11-15T00:00:09Z"),
        "the first data write must not roll the checkpoint back to the cached copy (#212)"
    );
    assert_eq!(
        after["last_checkpoint_duration_ms"],
        json!(9),
        "the newer checkpoint duration survives the flip"
    );
    assert_eq!(
        after["checkpoint_failures"],
        json!(1),
        "the recorded failure count survives the flip"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

/// `#212`: a live store and a path-only query answer different questions.
/// After one recovery, a *verified* reopen **in the same process** must
/// report live state (`opened_via_recovery == false`, no kind), while the
/// recorded timestamp survives as history in `last_recovery_at` — on the
/// live status and on a path-only query alike.
#[tokio::test]
async fn verified_reopen_reports_live_state_while_path_only_status_keeps_history() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-prov-live-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("live.lbug");
    let previous_model = without_model_env();
    let embed = root.join("embed");
    std::fs::create_dir_all(&embed).expect("create the embed config dir");
    std::fs::write(
        embed.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":8}]",
    )
    .expect("write the fixture embedders.json");

    let creator = LadybugStore::for_testing(&db, 8)
        .expect("open temp database")
        .with_embed_config_dir(&embed)
        .with_serving_descriptor(Some(serving_descriptor_dims("BGESmallENV15", 8)));
    creator.init("probe").await.expect("init");
    drop(creator);
    plant_recoverable_wal_with_corrupted_tail(&db, 2);

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let recovered = LadybugStore::for_testing(&db, 8).expect("recovery open");
    assert_eq!(
        recovered.open_provenance(),
        OpenProvenance::UnverifiedWalReplay,
        "the fixture must recover once"
    );
    drop(recovered);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);
    let recorded = read_sidecar(&db)["last_recovery"]["at"]
        .as_str()
        .map(str::to_string)
        .expect("the recovery left a durable timestamp in the sidecar");

    // A verified reopen in this same process: the recovery is now only
    // history, and the live map entry has been cleared by the verified
    // open.
    let live = LadybugStore::for_testing(&db, 8).expect("the post-recovery store reopens verified");
    assert!(
        !live.opened_via_recovery(),
        "the reopen after a drained WAL must be verified"
    );
    assert_eq!(live.open_provenance().recovery_kind_slug(), None);

    // The live composition: the verified handle owns the provenance pair,
    // while the recorded timestamp still flows through as history.
    let live_status = crate::server::live_store_status(
        crate::storage::compute_storage_status(
            &db,
            &crate::storage::StorageHygieneConfig::default(),
        ),
        live.opened_via_recovery(),
        live.open_provenance().recovery_kind_slug(),
    );
    assert!(
        !live_status.opened_via_recovery,
        "a verified live store must not inherit the persisted recovery flag (#212)"
    );
    assert_eq!(
        live_status.recovery_provenance, None,
        "a verified live store must not report a persisted recovery kind (#212)"
    );
    assert_eq!(
        live_status.last_recovery_at.as_deref(),
        Some(recorded.as_str()),
        "the live status still reports when the store last recovered (#212)"
    );

    // The path-only query answers from the sidecar: the kind is history,
    // the handle-scoped flag is false because nothing was opened.
    let path_only = crate::storage::compute_storage_status(
        &db,
        &crate::storage::StorageHygieneConfig::default(),
    );
    assert_eq!(
        path_only.recovery_provenance.as_deref(),
        Some("unverified_wal_replay"),
        "a path-only status reports the persisted kind (#212)"
    );
    assert!(
        !path_only.opened_via_recovery,
        "opened_via_recovery stays handle-scoped for a path-only query (#212)"
    );
    assert_eq!(
        path_only.last_recovery_at.as_deref(),
        Some(recorded.as_str()),
        "a path-only status reports the recorded recovery time (#212)"
    );

    drop(live);
    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#212`: a recovery open persists its provenance to the store-state
/// sidecar, so a fresh, path-only `storage status` reports the recovery and
/// its WAL bytes instead of `opened_via_recovery=false`. The identity
/// fields the sidecar already held are untouched.
#[tokio::test]
async fn recovery_provenance_is_persisted_for_a_fresh_path_only_status() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-prov-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("prov.lbug");
    let previous_model = without_model_env();
    let embed = root.join("embed");
    std::fs::create_dir_all(&embed).expect("create the embed config dir");
    std::fs::write(
        embed.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":8}]",
    )
    .expect("write the fixture embedders.json");

    // A sidecar recorded by a prior process — the shape a recovery open
    // must extend rather than invent.
    let creator = LadybugStore::for_testing(&db, 8)
        .expect("open temp database")
        .with_embed_config_dir(&embed)
        .with_serving_descriptor(Some(serving_descriptor_dims("BGESmallENV15", 8)));
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        crate::model_choice::store_state_path(&db).exists(),
        "the fixture records a sidecar before the recovery open"
    );
    let sidecar_before = read_sidecar(&db);

    plant_recoverable_wal_with_corrupted_tail(&db, 3);
    let mut wal_os = db.clone().into_os_string();
    wal_os.push(".wal");
    let wal_file = std::path::PathBuf::from(wal_os);
    let pre_wal_bytes = std::fs::metadata(&wal_file).map(|m| m.len()).unwrap_or(0);
    assert!(pre_wal_bytes > 0, "the recovery has WAL bytes to report");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let store = LadybugStore::for_testing(&db, 8)
        .expect("the unverified replay recovers the committed prefix");
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::UnverifiedWalReplay,
        "the fixture must exercise the recovery arm"
    );
    drop(store);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let sidecar = read_sidecar(&db);
    assert_eq!(
        sidecar["last_recovery"]["kind"],
        json!("unverified_wal_replay"),
        "the recovery arm is persisted to the sidecar"
    );
    assert_eq!(
        sidecar["last_recovery"]["wal_bytes"],
        json!(pre_wal_bytes),
        "the record carries the WAL bytes the recovery was about"
    );
    let at = sidecar["last_recovery"]["at"]
        .as_str()
        .expect("the record carries a timestamp");
    assert!(
        at.contains('T') && (at.ends_with('Z') || at.ends_with("+00:00")),
        "the record carries an RFC 3339 UTC timestamp: {at}"
    );
    assert!(
        sidecar["last_checkpoint_at"].is_string(),
        "the recovery CHECKPOINT records its outcome durably"
    );
    assert_eq!(
        sidecar["has_data"], sidecar_before["has_data"],
        "the recovery provenance write leaves has_data alone"
    );
    assert_eq!(
        sidecar["descriptor"], sidecar_before["descriptor"],
        "the recovery provenance write leaves the recorded identity alone"
    );

    // The fresh-process shape: no live entry for this path, so the kind
    // and history are answered by the sidecar alone.
    crate::storage::snapshot::record_recovery_provenance(&db, None);
    let status = crate::storage::compute_storage_status(
        &db,
        &crate::storage::StorageHygieneConfig::default(),
    );
    assert_eq!(
        status.recovery_provenance.as_deref(),
        Some("unverified_wal_replay"),
        "a path-only status reports the persisted recovery kind (#212)"
    );
    assert!(
        !status.opened_via_recovery,
        "opened_via_recovery is handle-scoped and a path-only query opened nothing (#212)"
    );
    assert_eq!(
        status.last_recovery_at.as_deref(),
        sidecar["last_recovery"]["at"].as_str(),
        "a path-only status reports when the recovery happened (#212)"
    );
    assert!(
        status.last_checkpoint_at.is_some(),
        "the persisted checkpoint timestamp reaches the path-only status"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// #69 + #90: the unverified-WAL replay checkpoints the recovered rows
/// and then reopens the session under `verifying_config()`, so the
/// store never keeps serving an unauthenticated configuration, and the
/// pre-replay WAL stays preserved at `.wal.unclean.<ts>`.
#[tokio::test]
async fn unverified_wal_recovery_reopens_with_verifying_config_after_checkpoint() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-reopen-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("reopen.lbug");
    // The schema has to exist before rows can live WAL-only.
    let previous_model = without_model_env();
    let embed = root.join("embed");
    std::fs::create_dir_all(&embed).expect("create the embed config dir");
    std::fs::write(
        embed.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":8}]",
    )
    .expect("write the fixture embedders.json");
    let creator = LadybugStore::for_testing(&db, 8)
        .expect("open temp database")
        .with_embed_config_dir(&embed);
    creator.init("probe").await.expect("init");
    drop(creator);
    plant_recoverable_wal_with_corrupted_tail(&db, 6);

    let mut wal_os = db.clone().into_os_string();
    wal_os.push(".wal");
    let wal_file = std::path::PathBuf::from(wal_os);

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let store = LadybugStore::for_testing(&db, 4)
        .expect("the recovery open succeeds with unverified replay opted in");
    assert!(
        store.opened_via_recovery(),
        "a recovery open records its provenance"
    );
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::UnverifiedWalReplay,
        "unverified WAL replay must record UnverifiedWalReplay provenance"
    );

    // #192 (Mutation C guard): before `store` is dropped (which would
    // otherwise trigger `~Database()`'s own checkpoint), the recovery
    // `CHECKPOINT;` inside `with_system_config` must already have drained
    // the active `.wal`.
    assert!(
        !wal_file.exists() || std::fs::metadata(&wal_file).map(|m| m.len()).unwrap_or(0) == 0,
        "the post-recovery CHECKPOINT must drain the active .wal before verified reopen (#192)"
    );

    let recovered_rows: i64 = store
        .with_conn(|conn| {
            let mut rows =
                conn.query("MATCH (m:Memory) WHERE m.id STARTS WITH 'wal-only-' RETURN count(m);")?;
            match rows.next() {
                Some(row) => match row.row_result()?.first() {
                    Some(lbug::Value::Int64(n)) => Ok(*n),
                    other => anyhow::bail!("unexpected count cell: {other:?}"),
                },
                None => Ok(0),
            }
        })
        .await
        .expect("query recovered row count");
    assert_eq!(
        recovered_rows, 6,
        "unverified WAL recovery must recover the 6 committed WAL-only rows (#189/#192)"
    );

    // #192 (Mutation A guard): verify the live `store` handle is running
    // under `verifying_config()` (`enable_checksums(true)`), NOT
    // `unverified_config()` (`enable_checksums(false)`). Writing one probe
    // row creates a fresh `<db>.wal` whose 25-byte header carries
    // `enableChecksums` at byte 16.
    store
            .with_conn(|conn| {
                conn.query(
                    "CREATE (m:Memory {id: 'live-verified-probe', namespace: 'probe', content: 'probe', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})",
                )?;
                Ok(())
            })
            .await
            .expect("write probe row on recovered live session");
    let live_wal_header = std::fs::read(&wal_file).expect("live session wrote .wal");
    assert_eq!(
            live_wal_header.get(16).copied(),
            Some(1),
            "live recovered session must run under verifying_config() (WAL header byte 16 enableChecksums == 1), not unverified_config() (#192)"
        );

    drop(store);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let status = crate::storage::compute_storage_status(
        &db,
        &crate::storage::StorageHygieneConfig::default(),
    );
    assert!(
        status.last_checkpoint_duration_ms.is_some(),
        "recovery CHECKPOINT must record its outcome in StorageStatus (#194)"
    );
    assert_eq!(
        status.recovery_provenance.as_deref(),
        Some("unverified_wal_replay"),
        "StorageStatus must surface recovery_provenance (#194)"
    );

    // The post-recovery CHECKPOINT flushed the replayed WAL, so a
    // verified open of the same files succeeds.
    let reopened = Database::new(&db, verifying_config())
        .expect("the post-recovery checkpoint left a verified-clean store");
    drop(reopened);

    // The pre-replay WAL was preserved before the unverified replay
    // truncated it, with non-zero bytes.
    let unclean_entries: Vec<_> = std::fs::read_dir(&root)
        .expect("read the recovery dir")
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("reopen.lbug.wal.unclean.")
        })
        .collect();
    assert_eq!(
        unclean_entries.len(),
        1,
        "the preserved copy of the pre-replay WAL is kept at .wal.unclean.<ts>"
    );
    assert!(
        std::fs::metadata(unclean_entries[0].path())
            .map(|m| m.len() > 0)
            .unwrap_or(false),
        "preserved .wal.unclean.<ts> must be non-empty (#192)"
    );
    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}
