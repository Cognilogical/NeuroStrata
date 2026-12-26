use super::*;
use crate::store::ladybug::tests::common::{
    WAL_ENV_LOCK, allow_unverified_wal_recovery, restore_model_env, restore_wal_env,
    without_model_env,
};

/// #82: `NEUROSTRATA_STRICT_WAL=1` wins over
/// `NEUROSTRATA_ALLOW_UNVERIFIED_WAL=1`; strictness is the fail-closed
/// default when neither knob is set.
#[test]
fn strict_wal_one_overrides_allow_unverified_wal_one() {
    assert!(
        strict_wal_verification_from(Some("1"), Some("1")),
        "STRICT_WAL=1 must win over ALLOW_UNVERIFIED_WAL=1"
    );
    assert!(strict_wal_verification_from(Some("1"), Some("0")));
    assert!(strict_wal_verification_from(Some("1"), None));
    assert!(!strict_wal_verification_from(Some("0"), Some("1")));
    assert!(!strict_wal_verification_from(Some("0"), None));
    assert!(!strict_wal_verification_from(None, Some("1")));
    assert!(strict_wal_verification_from(None, None));
    assert!(strict_wal_verification_from(None, Some("0")));
    assert!(strict_wal_verification_from(Some(""), None));
    assert!(!strict_wal_verification_from(Some("0"), Some("0")));
}

/// #94: an `enableChecksums` mismatch over a non-empty WAL refuses to
/// open under strict WAL verification instead of silently falling back
/// to the unverified configuration; the fallback stays available when
/// strict verification is opted out of.
#[tokio::test]
async fn enable_checksums_mismatch_with_wal_refuses_under_strict_wal() {
    let _env_guard = WAL_ENV_LOCK.lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-mismatch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("mismatch.lbug");

    // Seed a database written with checksums disabled, leaving rows
    // only in the WAL, so the WAL header records enableChecksums=0.
    let seed = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .enable_checksums(false)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, seed).expect("raw seed open");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(
            "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[8], PRIMARY KEY (id))",
        )
        .expect("create the schema");
    conn.query(
            "CREATE (m:Memory {id: 'mismatch-1', namespace: 'probe', content: 'wal row', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})",
        )
        .expect("seed a WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("keep the WAL uncheckpointed");
    drop(conn);
    drop(raw);
    let mut wal_os = db.clone().into_os_string();
    wal_os.push(".wal");
    let wal = std::path::PathBuf::from(wal_os);
    assert!(
        std::fs::metadata(&wal)
            .map(|m| m.len() > 0)
            .unwrap_or(false),
        "the seeded store left a non-empty WAL"
    );

    // Strict verification (the default) refuses the open outright.
    let previous = (
        std::env::var("NEUROSTRATA_STRICT_WAL").ok(),
        std::env::var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL").ok(),
    );
    unsafe {
        std::env::remove_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL");
    }
    unsafe {
        std::env::set_var("NEUROSTRATA_STRICT_WAL", "1");
    }
    match LadybugStore::with_system_config(&db, 4, verifying_config()) {
        Ok(_) => {
            panic!("strict WAL verification must refuse a checksum mismatch over a live WAL")
        }
        Err(err) => {
            let text = err.to_string();
            assert!(
                text.contains("DB checksum config mismatch"),
                "the refusal must name the mismatch: {text}"
            );
            assert!(
                text.contains("NEUROSTRATA_STRICT_WAL=0"),
                "the refusal must name the opt-out: {text}"
            );
        }
    }
    assert!(
        wal.exists(),
        "the refusal leaves the WAL in place for inspection"
    );

    // Opting out of strict verification keeps the legacy fallback.
    unsafe {
        std::env::set_var("NEUROSTRATA_STRICT_WAL", "0");
    }
    let store = LadybugStore::with_system_config(&db, 4, verifying_config())
        .expect("the unverified fallback opens with strict WAL disabled");
    assert!(
        store.opened_via_recovery(),
        "the fallback open records its recovery provenance"
    );
    drop(store);
    match previous.0 {
        Some(v) => unsafe { std::env::set_var("NEUROSTRATA_STRICT_WAL", v) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_STRICT_WAL") },
    }
    match previous.1 {
        Some(v) => unsafe { std::env::set_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL", v) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL") },
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// #189 + #190: when every record in a non-empty WAL is unreadable
/// (zero-record replay), even on a pre-existing store where the `Memory`
/// table already exists in the main file, recovery must refuse rather than
/// checkpointing 0 recovered records over the WAL, must disable
/// `force_checkpoint_on_close` before dropping `unverified_db`, must keep
/// `.wal.unclean.<ts>` intact, and must report its real path.
#[tokio::test]
async fn zero_record_wal_replay_on_preexisting_store_refuses_and_preserves_wal() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-zero-record-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("zero.lbug");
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

    // Write 6 rows to the WAL, then overwrite the entire WAL from byte 0
    // with 0xFF so 0 records can be deserialized.
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    for i in 0..6 {
        conn.query(&format!(
                "CREATE (m:Memory {{id: 'zero-{i}', namespace: 'probe', content: 'wal row {i}', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]}})"
            ))
            .expect("seed a WAL-only row");
    }
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let mut wal_os = db.clone().into_os_string();
    wal_os.push(".wal");
    let wal = std::path::PathBuf::from(wal_os);
    let pre_len = std::fs::metadata(&wal).expect("WAL exists").len();
    assert!(pre_len > 0, "seeded non-empty WAL");
    std::fs::write(&wal, vec![0xFFu8; pre_len as usize]).expect("corrupt entire WAL from byte 0");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let res = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match res {
        Ok(_) => {
            panic!("zero-record WAL replay on a pre-existing store must be refused (#189)")
        }
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("zero"),
        "refusal must explain that zero records were recovered: {err}"
    );
    assert!(
        !err.contains("<local_path>"),
        "refusal must not contain literal <local_path> placeholder (#190): {err}"
    );
    assert!(
        err.contains("zero.lbug.wal.unclean."),
        "refusal must include the real preserved .wal.unclean.<ts> path (#190): {err}"
    );

    // Both `<db>.wal` and `.wal.unclean.<ts>` must still hold the pre-replay bytes.
    let post_wal_len = std::fs::metadata(&wal)
        .expect("active .wal restored after drop(unverified_db)")
        .len();
    assert_eq!(
        post_wal_len, pre_len,
        "active .wal must not be left truncated by ~Database() (#189)"
    );
    let unclean_files: Vec<_> = std::fs::read_dir(&root)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("zero.lbug.wal.unclean.")
        })
        .collect();
    assert_eq!(
        unclean_files.len(),
        1,
        "preserved .wal.unclean.<ts> file must remain on disk (#190)"
    );
    assert_eq!(
        std::fs::metadata(unclean_files[0].path()).unwrap().len(),
        pre_len,
        "preserved .wal.unclean.<ts> must retain all pre-replay bytes"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// #191: strict WAL verification must also refuse a frozen checkpoint WAL
/// (`<db>.wal.checkpoint`) when `<db>.wal` is absent, and opting out must
/// checkpoint and reopen under `verifying_config()`.
#[tokio::test]
async fn strict_wal_refuses_frozen_checkpoint_wal_mismatch_and_reopens_verified_on_opt_out() {
    let _env_guard = WAL_ENV_LOCK.lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-frozen-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("frozen.lbug");

    let seed = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .enable_checksums(false)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, seed).expect("raw seed open");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(
            "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[8], PRIMARY KEY (id))",
        )
        .expect("create the schema");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("keep the WAL uncheckpointed");
    drop(conn);
    drop(raw);

    let mut wal_os = db.clone().into_os_string();
    wal_os.push(".wal");
    let wal = std::path::PathBuf::from(&wal_os);
    let mut ckpt_os = db.clone().into_os_string();
    ckpt_os.push(".wal.checkpoint");
    let ckpt_wal = std::path::PathBuf::from(&ckpt_os);
    std::fs::rename(&wal, &ckpt_wal).expect("move .wal to .wal.checkpoint");
    assert!(!wal.exists(), "no active .wal on disk");
    assert!(ckpt_wal.exists(), "frozen .wal.checkpoint is on disk");

    let previous = (
        std::env::var("NEUROSTRATA_STRICT_WAL").ok(),
        std::env::var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL").ok(),
    );
    unsafe {
        std::env::remove_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL");
    }
    unsafe {
        std::env::set_var("NEUROSTRATA_STRICT_WAL", "1");
    }

    match LadybugStore::with_system_config(&db, 8, verifying_config()) {
        Ok(_) => panic!(
            "strict WAL verification must refuse a checksum mismatch on .wal.checkpoint even when .wal is absent (#191)"
        ),
        Err(err) => {
            let text = err.to_string();
            assert!(
                text.contains("DB checksum config mismatch"),
                "refusal must name the mismatch: {text}"
            );
        }
    }

    // Opting out of strict WAL verification drains `.wal.checkpoint` via
    // CHECKPOINT and reopens the live handle under `verifying_config()` (#191).
    unsafe {
        std::env::set_var("NEUROSTRATA_STRICT_WAL", "0");
    }
    let recovered = LadybugStore::with_system_config(&db, 8, verifying_config())
        .expect("opted-out open drains .wal.checkpoint and reopens verified");
    assert_eq!(
        recovered.open_provenance(),
        OpenProvenance::ChecksumConfigMismatch
    );
    assert!(
        !ckpt_wal.exists(),
        "post-recovery CHECKPOINT must remove .wal.checkpoint (#191)"
    );
    recovered
            .with_conn(|conn| {
                conn.query(
                    "CREATE (m:Memory {id: 'frozen-probe', namespace: 'probe', content: 'probe', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})",
                )?;
                Ok(())
            })
            .await
            .expect("write probe row on recovered session");
    let live_wal_header = std::fs::read(&wal).expect("live session wrote .wal");
    assert_eq!(
        live_wal_header.get(16).copied(),
        Some(1),
        "recovered session after .wal.checkpoint drain must run under verifying_config() (#191)"
    );
    drop(recovered);

    restore_wal_env(previous);
    let _ = std::fs::remove_dir_all(&root);
}

/// #192 + #193 + #194: when a WAL fails `verifying_config()` with a WAL
/// integrity error AND also fails `unverified_replay_config_for` during
/// the second-pass replay (e.g. a cross-database WAL whose `databaseID`
/// fails `FileDBIDUtils::verifyDatabaseID`), Arm 3 renames `<db>.wal`
/// aside to `<db>.wal.corrupted.<ts>` with `0600` permissions, sets
/// `OpenProvenance::DiscardedUnreadableWal`, and reopens cleanly under
/// `verifying_config()`.
#[tokio::test]
async fn corrupted_wal_arm_moves_unreadable_wal_and_records_provenance() {
    let _env_guard = WAL_ENV_LOCK.lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-corrupted-arm-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db1 = root.join("target.lbug");
    let db2 = root.join("donor.lbug");

    let cfg1 = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw1 = Database::new(&db1, cfg1).expect("open db1");
    let conn1 = Connection::new(&raw1).expect("conn1");
    conn1
            .query(
                "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[8], PRIMARY KEY (id))",
            )
            .expect("create schema on db1");
    drop(conn1);
    drop(raw1);

    // Create a WAL on db2 (different databaseID) with one valid committed
    // record followed by a corrupted tail record.
    let cfg2 = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw2 = Database::new(&db2, cfg2).expect("open db2");
    let conn2 = Connection::new(&raw2).expect("conn2");
    conn2
            .query(
                "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[8], PRIMARY KEY (id))",
            )
            .expect("create schema in db2 WAL");
    let mut wal2_os = db2.clone().into_os_string();
    wal2_os.push(".wal");
    let wal2 = std::path::PathBuf::from(wal2_os);
    let valid_len = std::fs::metadata(&wal2).expect("wal2 exists").len() as usize;
    conn2
            .query(
                "CREATE (m:Memory {id: 'tail', namespace: 'probe', content: 'tail', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})",
            )
            .expect("seed tail record in db2 WAL");
    conn2
        .query("CALL force_checkpoint_on_close=false")
        .expect("disable checkpoint on close");
    drop(conn2);
    drop(raw2);

    let mut wal_bytes = std::fs::read(&wal2).expect("read wal2");
    wal_bytes[valid_len..].fill(0xFF);
    let mut wal1_os = db1.clone().into_os_string();
    wal1_os.push(".wal");
    let wal1 = std::path::PathBuf::from(wal1_os);
    std::fs::write(&wal1, &wal_bytes).expect("plant donor WAL onto db1");

    let previous_wal = allow_unverified_wal_recovery();
    let store = LadybugStore::for_testing(&db1, 8)
        .expect("Arm 3 moves the unreadable WAL aside to .corrupted.<ts> and reopens");
    restore_wal_env(previous_wal);

    assert_eq!(
        store.open_provenance(),
        OpenProvenance::DiscardedUnreadableWal,
        "Arm 3 must record DiscardedUnreadableWal provenance (#192/#194)"
    );
    let status = crate::storage::compute_storage_status(
        &db1,
        &crate::storage::StorageHygieneConfig::default(),
    );
    assert_eq!(
        status.recovery_provenance.as_deref(),
        Some("discarded_unreadable_wal"),
        "StorageStatus must report discarded_unreadable_wal (#194)"
    );
    drop(store);

    let corrupted: Vec<_> = std::fs::read_dir(&root)
        .expect("read root")
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("target.lbug.wal.corrupted.")
        })
        .collect();
    assert_eq!(
        corrupted.len(),
        1,
        "unreadable WAL must be renamed to .wal.corrupted.<ts> (#192)"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(corrupted[0].path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            ".wal.corrupted.<ts> must have 0600 permissions (#193)"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
