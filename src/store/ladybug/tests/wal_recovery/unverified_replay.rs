use super::*;
use crate::store::ladybug::tests::wal_recovery::write_wal_header;

/// `#207` BC-3: the lenient replay picks `enable_checksums` from the WAL
/// header, whose flag lives at byte 16. A 17-byte checksums-off WAL must
/// select `false`; the old reader required 25 bytes and defaulted to `true`,
/// which replayed it as checksums-on and discarded every record.
#[test]
fn unverified_replay_selects_checksums_off_for_a_seventeen_byte_wal() {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-header-17-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("h17.lbug");
    std::fs::write(&db, b"db").unwrap();
    write_wal_header(&WalSide::Active.path(&db), false, 17);

    assert!(
        !unverified_replay_checksums_for(&db),
        "a 17-byte checksums-off WAL must replay with enable_checksums(false)"
    );

    // Same header, checksums on: 25 bytes are needed and the flag is read.
    write_wal_header(&WalSide::Active.path(&db), true, 25);
    assert!(
        unverified_replay_checksums_for(&db),
        "a checksums-on WAL must replay with enable_checksums(true)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `#207` BC-3: a 0-byte active `.wal` must not hide a frozen header, and an
/// unreadable or mixed pair stays fail-closed (checksums on).
#[test]
fn unverified_replay_header_selection_handles_hidden_and_mixed_pairs() {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-header-pair-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("hpair.lbug");
    std::fs::write(&db, b"db").unwrap();

    // No WAL at all: fail closed.
    assert!(unverified_replay_checksums_for(&db));

    // 0-byte active + a 17-byte checksums-off frozen WAL.
    std::fs::write(WalSide::Active.path(&db), b"").unwrap();
    write_wal_header(&WalSide::Frozen.path(&db), false, 17);
    assert!(
        !unverified_replay_checksums_for(&db),
        "a 0-byte active .wal must not hide the frozen header"
    );

    // Mixed pair: fail closed, the pre-flight refuses it before a replay.
    write_wal_header(&WalSide::Active.path(&db), true, 25);
    assert!(
        unverified_replay_checksums_for(&db),
        "a disagreeing pair must fall back to checksums-on (fail closed)"
    );

    // Short file only: unusable header, fail closed.
    let short = root.join("short.lbug");
    std::fs::write(&short, b"db").unwrap();
    std::fs::write(WalSide::Active.path(&short), [0u8; 12]).unwrap();
    assert!(
        unverified_replay_checksums_for(&short),
        "a 12-byte file has no readable flag and must fail closed"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `#207` C3: a lenient open that fails even unverified must still act on
/// the verdict it computed, instead of always quarantining.
#[test]
fn a_failed_lenient_open_still_honours_the_verdict() {
    use crate::store::wal_accounting::{SideSet, UnknownReason, WalAccounting};

    assert_eq!(
        lenient_failure_action(WalAccounting::CommittedLost {
            pre_bytes: 1,
            sides: SideSet::ACTIVE
        }),
        LenientFailure::Refuse
    );
    assert_eq!(
        lenient_failure_action(WalAccounting::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable,
            sides: SideSet::ACTIVE
        }),
        LenientFailure::Refuse
    );
    assert_eq!(
        lenient_failure_action(WalAccounting::Deferred {
            pre_bytes: 1,
            sides: SideSet::ACTIVE
        }),
        LenientFailure::Refuse
    );
    assert_eq!(
        lenient_failure_action(WalAccounting::ForeignWal {
            pre_bytes: 1,
            sides: SideSet::ACTIVE
        }),
        LenientFailure::Quarantine
    );
    assert_eq!(
        lenient_failure_action(WalAccounting::Replayed {
            pre_bytes: 1,
            residual_bytes: 1,
            truncated_bytes: 0,
            checkpoint: None
        }),
        LenientFailure::ArmD
    );
    assert_eq!(
        lenient_failure_action(WalAccounting::NothingCommitted {
            uncommitted_bytes: 1,
            sides: SideSet::ACTIVE
        }),
        LenientFailure::ArmD
    );
    assert_eq!(
        lenient_failure_action(WalAccounting::NoWal),
        LenientFailure::ArmD
    );
}

/// `#207` C4: the clean-foreign arm must act on the pair snapshot it
/// already computed — a pair whose bytes cannot be attributed, or
/// whose committed loss is proven, is refused, not quarantined on the
/// engine's foreign attribution alone.
#[test]
fn a_clean_foreign_open_still_honours_the_verdict() {
    use crate::store::wal_accounting::{SideSet, UnknownReason, WalAccounting};

    assert_eq!(
        clean_foreign_action(WalAccounting::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable,
            sides: SideSet::ACTIVE
        }),
        CleanForeignAction::Refuse
    );
    assert_eq!(
        clean_foreign_action(WalAccounting::CommittedLost {
            pre_bytes: 1,
            sides: SideSet::ACTIVE
        }),
        CleanForeignAction::Refuse
    );
    assert_eq!(
        clean_foreign_action(WalAccounting::Deferred {
            pre_bytes: 1,
            sides: SideSet::ACTIVE
        }),
        CleanForeignAction::Refuse
    );
    assert_eq!(
        clean_foreign_action(WalAccounting::ForeignWal {
            pre_bytes: 1,
            sides: SideSet::FROZEN
        }),
        CleanForeignAction::Quarantine
    );
    assert_eq!(
        clean_foreign_action(WalAccounting::Replayed {
            pre_bytes: 1,
            residual_bytes: 1,
            truncated_bytes: 0,
            checkpoint: None
        }),
        CleanForeignAction::Quarantine
    );
    assert_eq!(
        clean_foreign_action(WalAccounting::NothingCommitted {
            uncommitted_bytes: 1,
            sides: SideSet::ACTIVE
        }),
        CleanForeignAction::Quarantine
    );
    assert_eq!(
        clean_foreign_action(WalAccounting::NoWal),
        CleanForeignAction::Quarantine
    );
}

/// `#207` C5: the drop flag must be *known* to be applied. A failed CALL
/// leaks the handle instead of letting `~Database()` checkpoint the WAL.
#[test]
fn release_handle_leaks_when_the_flag_call_is_not_known_to_succeed() {
    use std::sync::atomic::Ordering;

    let _guard = RECOVERY_HANDLE_FLAG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let root = std::env::temp_dir().join(format!(
        "lbug-release-leak-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("leak.lbug");
    let raw = Database::new(
        &db,
        SystemConfig::default()
            .max_db_size(512 * 1024 * 1024)
            .buffer_pool_size(64 * 1024 * 1024),
    )
    .expect("open a disposable database");

    let before = LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst);
    release_handle(raw, |_| false);
    assert_eq!(
        LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst),
        before + 1,
        "a failed `force_checkpoint_on_close=false` must leak the handle, not drop it"
    );

    // The leaked handle owns the file, so directory removal is best-effort:
    // the test pins the decision, not the engine's checkpoint behaviour.
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn release_handle_drops_when_the_flag_call_succeeds() {
    use std::sync::atomic::Ordering;

    let _guard = RECOVERY_HANDLE_FLAG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let root = std::env::temp_dir().join(format!(
        "lbug-release-ok-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("ok.lbug");
    let raw = Database::new(
        &db,
        SystemConfig::default()
            .max_db_size(512 * 1024 * 1024)
            .buffer_pool_size(64 * 1024 * 1024),
    )
    .expect("open a disposable database");

    let before = LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst);
    release_handle(raw, |_| true);
    assert_eq!(
        LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst),
        before,
        "a successful flag call must drop the handle normally"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `#207` C5, second call site: when the post-recovery `CHECKPOINT`
/// fails, the handle must be released through the same flag discipline
/// as a refusal — a failed `force_checkpoint_on_close=false` CALL leaks
/// it instead of letting `~Database()` checkpoint over the WAL.
#[test]
fn recovery_checkpoint_failure_leaks_when_the_flag_call_is_not_known_to_succeed() {
    use std::sync::atomic::Ordering;

    let _guard = RECOVERY_HANDLE_FLAG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let root = std::env::temp_dir().join(format!(
        "lbug-ckpt-fail-leak-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("ckpt-fail-leak.lbug");
    let raw = Database::new(
        &db,
        SystemConfig::default()
            .max_db_size(512 * 1024 * 1024)
            .buffer_pool_size(64 * 1024 * 1024),
    )
    .expect("open a disposable database");

    let before = LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst);
    let result = run_recovery_checkpoint_with(
        raw,
        |_| Err("injected checkpoint failure".to_string()),
        |_| false,
    );
    let err = match result {
        Ok(_) => panic!("a failed CHECKPOINT must return an error"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("WAL recovery CHECKPOINT failed"),
        "the original checkpoint error must be reported: {err}"
    );
    assert_eq!(
        LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst),
        before + 1,
        "a failed flag CALL after a failed CHECKPOINT must leak the handle, not drop it"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn recovery_checkpoint_failure_drops_when_the_flag_call_succeeds() {
    use std::sync::atomic::Ordering;

    let _guard = RECOVERY_HANDLE_FLAG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let root = std::env::temp_dir().join(format!(
        "lbug-ckpt-fail-drop-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("ckpt-fail-drop.lbug");
    let raw = Database::new(
        &db,
        SystemConfig::default()
            .max_db_size(512 * 1024 * 1024)
            .buffer_pool_size(64 * 1024 * 1024),
    )
    .expect("open a disposable database");

    let before = LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst);
    let result = run_recovery_checkpoint_with(
        raw,
        |_| Err("injected checkpoint failure".to_string()),
        |_| true,
    );
    assert!(result.is_err(), "a failed CHECKPOINT must return an error");
    assert_eq!(
        LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst),
        before,
        "a successful flag CALL must drop the handle normally"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn recovery_checkpoint_success_returns_the_handle() {
    use std::sync::atomic::Ordering;

    let _guard = RECOVERY_HANDLE_FLAG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let root = std::env::temp_dir().join(format!(
        "lbug-ckpt-ok-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("ckpt-ok.lbug");
    let raw = Database::new(
        &db,
        SystemConfig::default()
            .max_db_size(512 * 1024 * 1024)
            .buffer_pool_size(64 * 1024 * 1024),
    )
    .expect("open a disposable database");

    let before = LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst);
    let returned = run_recovery_checkpoint_with(raw, |_| Ok(()), |_| true)
        .expect("a successful CHECKPOINT returns the handle to the caller");
    drop(returned);
    assert_eq!(
        LEAKED_RECOVERY_HANDLES.load(Ordering::SeqCst),
        before,
        "a successful CHECKPOINT must not leak the handle"
    );

    let _ = std::fs::remove_dir_all(&root);
}
