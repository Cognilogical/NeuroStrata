use super::*;
use crate::store::ladybug::tests::common::{WAL_ENV_LOCK, restore_wal_env};
use crate::store::ladybug::tests::wal_recovery::checksums_off_scan_with_commit;

/// `#207` V3b: the wiring seam cannot mark the active side consumed.
/// `consumed_sides` answers "nothing consumed" for an active-only change, so
/// `classify_pair` still refuses the proven commit; widening the set at the
/// call site (`.union(SideSet::ACTIVE)`) does not compile because
/// [`crate::store::wal_accounting::ConsumedSides`] has no set algebra.
#[test]
fn an_emptied_active_side_still_refuses_through_the_wiring() {
    use crate::store::wal_accounting::{
        SideObservation, SideSet, WalAccounting, WalPairBytes, classify_pair, consumed_sides,
    };

    let active = SideObservation {
        pre: 530,
        bytes_scanned: 530,
        post: 0,
        scan: Some(checksums_off_scan_with_commit()),
        foreign: false,
    };
    let pair = pair_observation(&(active, SideObservation::empty()), (0, 0), SideSet::EMPTY)
        .consumed(consumed_sides(
            &WalPairBytes {
                active: 530,
                frozen: 0,
            },
            &WalPairBytes {
                active: 0,
                frozen: 0,
            },
            true,
        ));
    assert_eq!(
        classify_pair(pair),
        WalAccounting::CommittedLost {
            pre_bytes: 530,
            sides: SideSet::ACTIVE
        },
        "an emptied active side is a loss, never a consumed checkpoint"
    );
}

/// #193 + #195: `preserve_unclean_wal` sets `0600` permissions, deduplicates
/// identical `.wal.unclean.<ts>` copies across repeated calls, refuses
/// symlink WALs, and prunes old artifacts to the retention budget.
#[test]
fn preserve_unclean_wal_hardening_symlinks_permissions_dedup_and_retention() {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-preserve-hardening-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("hardened.lbug");
    std::fs::write(&db, b"db").unwrap();
    let wal = root.join("hardened.lbug.wal");
    std::fs::write(&wal, b"wal-payload-v1").unwrap();

    let first = preserve_wal_pair(&db)
        .expect("first preservation succeeds")
        .active
        .expect("active copy path");
    let second = preserve_wal_pair(&db)
        .expect("second preservation deduplicates")
        .active
        .expect("active copy path");
    assert_eq!(
        first, second,
        "repeated preserve_wal_pair on identical WAL bytes must deduplicate (#193)"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&first).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            ".wal.unclean.<ts> must be created with 0600 mode (#193)"
        );
    }

    // Symlink source WAL must be refused.
    #[cfg(unix)]
    {
        let sym_db = root.join("symlinked.lbug");
        std::fs::write(&sym_db, b"db").unwrap();
        let sym_wal = root.join("symlinked.lbug.wal");
        let secret = root.join("secret.txt");
        std::fs::write(&secret, b"secret-content").unwrap();
        std::os::unix::fs::symlink(&secret, &sym_wal).unwrap();
        assert!(
            preserve_wal_pair(&sym_db).is_err(),
            "preserve_wal_pair must refuse a symlinked .wal (#193)"
        );
    }

    // Pruning keeps only the newest `keep` artifacts (#195).
    for ts in 100..108 {
        let p = root.join(format!("hardened.lbug.wal.unclean.{ts}"));
        std::fs::write(&p, format!("payload-{ts}")).unwrap();
    }
    let pruned = crate::storage::snapshot::prune_wal_recovery_artifacts(&db, 3);
    assert!(
        pruned.len() >= 5,
        "should prune older artifacts past keep=3 (#195)"
    );
    let remaining = crate::storage::snapshot::list_wal_recovery_artifacts(&db);
    assert_eq!(
        remaining.len(),
        3,
        "exactly keep=3 WAL recovery artifacts must remain (#195)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// #196: when strict WAL verification refuses to open a store, path-only
/// `compute_storage_status` and `LadybugStore::export_database_files`
/// (`backup --no-open`) still succeed and produce an intact snapshot —
/// whose bytes must match their checksums, while its provenance stays
/// uncoordinated, so it is never a fully `valid` snapshot (#209).
#[tokio::test]
async fn storage_status_and_no_open_backup_succeed_on_strict_wal_refused_store() {
    let _env_guard = WAL_ENV_LOCK.lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-refused-backup-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("refused.lbug");
    let backup_dir = root.join("backup-snap");

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("open db");
    let conn = Connection::new(&raw).expect("conn");
    conn.query(
            "CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[8], PRIMARY KEY (id))",
        )
        .expect("create schema");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("disable checkpoint on close");
    drop(conn);
    drop(raw);

    let mut wal_os = db.clone().into_os_string();
    wal_os.push(".wal");
    let wal = std::path::PathBuf::from(wal_os);
    std::fs::write(&wal, vec![0xFFu8; 128]).expect("corrupt WAL");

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

    assert!(
        LadybugStore::with_system_config(&db, 8, verifying_config()).is_err(),
        "precondition: strict WAL verification refuses the store"
    );

    let status = crate::storage::compute_storage_status(
        &db,
        &crate::storage::StorageHygieneConfig::default(),
    );
    assert_eq!(
        status.wal_bytes, 128,
        "storage status reports WAL bytes without opening DB"
    );
    assert!(
        status.wal_recovery_artifact_count >= 1,
        "storage status inventories preserved .wal.unclean.<ts> artifact (#195, #196)"
    );

    LadybugStore::export_database_files(&db, &backup_dir)
        .expect("no-open backup succeeds on WAL-refused store (#196)");
    let report =
        crate::storage::verify_snapshot(&backup_dir).expect("verify no-open backup snapshot");
    assert!(
        report.integrity_ok,
        "the no-open backup's bytes match their checksums"
    );
    assert!(
        !report.valid,
        "a --no-open snapshot is uncoordinated, so it is never fully valid (#209)"
    );
    assert_eq!(report.provenance, "unverified");
    assert!(
        backup_dir.join("ladybug.store.wal").exists(),
        "no-open backup must include the unrecovered WAL"
    );

    restore_wal_env(previous);
    let _ = std::fs::remove_dir_all(&root);
}
