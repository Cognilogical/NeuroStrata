use super::*;

fn fixture(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-preserve-pair-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn artifacts(db: &std::path::Path) -> Vec<std::path::PathBuf> {
    crate::storage::snapshot::list_wal_recovery_artifacts(db)
        .into_iter()
        .map(|(path, _, _)| path)
        .collect()
}

#[test]
fn preserve_wal_pair_copies_both_sides_and_dedupes() {
    let root = fixture("both");
    let db = root.join("pair.lbug");
    std::fs::write(&db, b"db").unwrap();
    let active = WalSide::Active.path(&db);
    let frozen = WalSide::Frozen.path(&db);
    std::fs::write(&active, b"active-wal-bytes").unwrap();
    std::fs::write(&frozen, b"frozen-wal-bytes-longer").unwrap();

    let first = preserve_wal_pair(&db).expect("preserve both sides");
    let active_copy = first.active.clone().expect("active copy path");
    let frozen_copy = first.frozen.clone().expect("frozen copy path");
    assert_eq!(
        std::fs::read(&active_copy).unwrap(),
        b"active-wal-bytes".to_vec()
    );
    assert_eq!(
        std::fs::read(&frozen_copy).unwrap(),
        b"frozen-wal-bytes-longer".to_vec()
    );
    assert_eq!(first.get(WalSide::Active), Some(&active_copy));
    assert_eq!(first.get(WalSide::Frozen), Some(&frozen_copy));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [&active_copy, &frozen_copy] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600,
                "preserved artifacts must be 0600"
            );
        }
    }

    let second = preserve_wal_pair(&db).expect("second preservation dedupes");
    assert_eq!(second.active, first.active);
    assert_eq!(second.frozen, first.frozen);
    assert_eq!(
        artifacts(&db).len(),
        2,
        "one artifact per side, no duplicates"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `#212`: the refusal restore must never write through a symlink planted
/// at `<db>.wal`. It refuses, names the side, and leaves both the link and
/// its target byte-intact. The pre-#212 restore (`std::fs::copy`, which
/// follows the link) fails this test by overwriting the target.
#[cfg(unix)]
#[test]
fn restore_refuses_a_symlinked_wal_and_leaves_the_target_intact() {
    use crate::store::wal_accounting::{SideObservation, SideSet, WalAccounting};
    let root = fixture("restore-symlink");
    let db = root.join("sym.lbug");
    std::fs::write(&db, b"db").unwrap();
    let victim = root.join("operator-notes.txt");
    std::fs::write(&victim, b"operator bytes must survive").unwrap();
    let target = WalSide::Active.path(&db);
    std::os::unix::fs::symlink(&victim, &target).unwrap();

    let preserved = root.join("sym.lbug.wal.unclean.100");
    std::fs::write(&preserved, b"preserved-wal-bytes").unwrap();
    let pair = PreservedPair {
        active: Some(preserved.clone()),
        frozen: None,
    };

    let message = wal_refusal(
        &db,
        WalAccounting::CommittedLost {
            pre_bytes: 16,
            sides: SideSet::ACTIVE,
        },
        &(SideObservation::empty(), SideObservation::empty()),
        (0, 0),
        &pair,
        SideSet::ACTIVE,
        "Refusing to open: test fixture",
    )
    .to_string();
    assert!(
        message.contains("could not be restored"),
        "the refusal reports the restore failure: {message}"
    );
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        b"operator bytes must survive".to_vec(),
        "the restore must never write through a symlink at .wal (#212)"
    );
    assert!(
        std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the planted link is left in place for the operator"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// `#212`: the refusal restore recreates its target `0600`. The mode on
/// `create` only applies to a *new* file, so a pre-existing looser target
/// (0644 here) must be tightened explicitly; `create|truncate` alone
/// would silently keep the old mode.
#[cfg(unix)]
#[test]
fn restore_recreates_the_target_0600() {
    use std::os::unix::fs::PermissionsExt;
    let root = fixture("restore-mode");
    let src = root.join("mode.lbug.wal.unclean.100");
    std::fs::write(&src, b"restored-wal-bytes").unwrap();
    let dst = WalSide::Active.path(&root.join("mode.lbug"));
    std::fs::write(&dst, b"stale-bytes").unwrap();
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o644)).unwrap();

    let copied = restore_regular_file_no_follow(&src, &dst)
        .expect("restore over an existing regular target");
    assert_eq!(copied, 18, "every preserved byte is restored");
    assert_eq!(std::fs::read(&dst).unwrap(), b"restored-wal-bytes".to_vec());
    assert_eq!(
        std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
        0o600,
        "the restored WAL is 0600 even when the target already existed (#212)"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn quarantine_is_foreign_only_when_the_engine_named_a_side() {
    use crate::store::wal_accounting::SideSet;
    assert!(!quarantine_is_foreign(&SideSet::EMPTY));
    assert!(quarantine_is_foreign(&SideSet::ACTIVE));
    assert!(quarantine_is_foreign(&SideSet::FROZEN));
    assert!(quarantine_is_foreign(&SideSet::BOTH));
}

/// The attribution branch through the production function: the message is
/// returned (not printed), so both branches are asserted end to end.
#[test]
fn quarantine_wal_side_picks_the_message_from_the_attribution() {
    let root = fixture("message");
    let db = root.join("message.lbug");
    std::fs::write(&db, b"db").unwrap();
    let wal = WalSide::Active.path(&db);

    std::fs::write(&wal, b"same-db-bytes").unwrap();
    let own = quarantine_wal_side(&db, WalSide::Active, false)
        .expect("quarantine a same-database WAL")
        .expect("the WAL exists");
    assert!(
        own.message
            .contains("could not be replayed even unverified"),
        "{}",
        own.message
    );
    assert!(!own.message.contains("another database"), "{}", own.message);
    assert!(own.artifact.exists());

    std::fs::write(&wal, b"foreign-bytes").unwrap();
    let foreign = quarantine_wal_side(&db, WalSide::Active, true)
        .expect("quarantine a foreign WAL")
        .expect("the WAL exists");
    assert!(
        foreign.message.contains("set aside as foreign"),
        "{}",
        foreign.message
    );
    assert!(
        foreign
            .message
            .contains("If this store's own WAL was misattributed"),
        "{}",
        foreign.message
    );
    assert!(
        !foreign.message.contains("DATA LOSS"),
        "{}",
        foreign.message
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn quarantine_message_distinguishes_foreign_from_same_database() {
    let target = std::path::Path::new("/tmp/x.lbug.wal");
    let corrupted = std::path::Path::new("/tmp/x.lbug.wal.corrupted.1");
    let foreign = quarantine_message(true, target, 10, corrupted);
    assert!(foreign.contains("set aside as foreign"), "{foreign}");
    assert!(foreign.contains("different database id"), "{foreign}");
    assert!(foreign.contains("Nothing was deleted"), "{foreign}");
    assert!(
        foreign.contains("If this store's own WAL was misattributed"),
        "the message must hedge the attribution: {foreign}"
    );
    assert!(!foreign.contains("DATA LOSS"), "{foreign}");

    let own = quarantine_message(false, target, 10, corrupted);
    assert!(
        own.contains("could not be replayed even unverified"),
        "{own}"
    );
    assert!(own.contains("DATA LOSS"), "{own}");
    assert!(!own.contains("another database"), "{own}");
}

/// `#207` P1: with retention 1, both copies `preserve_wal_pair` just
/// recorded must survive; an older artifact must still be pruned.
#[test]
fn preserve_wal_pair_keeps_both_current_copies_with_retention_one() {
    use std::time::{Duration, SystemTime};

    let _env_guard = super::tests::RETENTION_ENV_LOCK.blocking_lock();
    let previous = std::env::var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT").ok();
    unsafe {
        std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", "1");
    }

    let root = fixture("retention-one");
    let db = root.join("retention.lbug");
    std::fs::write(&db, b"db").unwrap();
    std::fs::write(WalSide::Active.path(&db), b"active-bytes").unwrap();
    std::fs::write(WalSide::Frozen.path(&db), b"frozen-bytes-longer").unwrap();

    // An older artifact that retention must still remove.
    let stale = root.join("retention.lbug.wal.unclean.100");
    std::fs::write(&stale, b"stale").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();

    let preserved = preserve_wal_pair(&db).expect("preserve both sides");
    let active = preserved.active.clone().expect("active copy path");
    let frozen = preserved.frozen.clone().expect("frozen copy path");

    assert!(
        active.exists(),
        "the active copy must survive retention=1 (the P1 regression)"
    );
    assert!(
        frozen.exists(),
        "the frozen copy must survive retention=1 (the P1 regression)"
    );
    assert_eq!(std::fs::read(&active).unwrap(), b"active-bytes".to_vec());
    assert_eq!(
        std::fs::read(&frozen).unwrap(),
        b"frozen-bytes-longer".to_vec()
    );
    assert!(
        !stale.exists(),
        "an older artifact must still be pruned under retention=1"
    );

    match previous {
        Some(value) => unsafe { std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", value) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT") },
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// `#207` P2: when the active copy succeeds and the frozen copy fails, the
/// open must refuse **before** the first engine call and keep the partial
/// active copy; the canonical WAL is untouched.
#[cfg(unix)]
#[test]
fn pair_preservation_failure_refuses_before_replay_and_keeps_the_partial_copy() {
    let root = fixture("pair-failure");
    let db = root.join("fail.lbug");
    std::fs::write(&db, b"db").unwrap();
    let active = WalSide::Active.path(&db);
    // A 40-byte checksums-off header, so the pre-flight sees a usable active
    // side and only the frozen side is unusable.
    let active_bytes = vec![0u8; 40];
    std::fs::write(&active, &active_bytes).unwrap();

    let frozen = WalSide::Frozen.path(&db);
    let short = root.join("short.bin");
    std::fs::write(&short, b"1234").unwrap();
    std::os::unix::fs::symlink(&short, &frozen).unwrap();

    let err = match LadybugStore::with_system_config(&db, 8, verifying_config()) {
        Ok(_) => panic!("a pair-preservation failure must refuse the open"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("could not preserve"),
        "the refusal must name the failure: {err}"
    );
    assert!(
        err.contains(".wal.checkpoint"),
        "the refusal must name the failed side: {err}"
    );

    let copies: Vec<std::path::PathBuf> = artifacts(&db)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with("fail.lbug.wal.unclean."))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(
        copies.len(),
        1,
        "the partial active copy must be retained: {:?}",
        copies
    );
    assert_eq!(
        std::fs::read(&copies[0]).unwrap(),
        active_bytes,
        "the partial copy holds the original active bytes"
    );
    assert!(
        err.contains(&copies[0].display().to_string()),
        "the refusal must name the kept copy: {err}"
    );

    // No engine open happened: the canonical active WAL still has its bytes.
    assert_eq!(std::fs::read(&active).unwrap(), active_bytes);
    assert!(
        !artifacts(&db)
            .iter()
            .any(|p| p.to_string_lossy().contains(".corrupted.")),
        "nothing was quarantined"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn preserve_wal_pair_reports_absent_sides() {
    let root = fixture("absent");
    let db = root.join("absent.lbug");
    std::fs::write(&db, b"db").unwrap();
    let preserved = preserve_wal_pair(&db).expect("nothing to preserve is not an error");
    assert_eq!(preserved, PreservedPair::default());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn preserve_wal_pair_refuses_a_symlinked_side() {
    let root = fixture("symlink");
    let db = root.join("sym.lbug");
    std::fs::write(&db, b"db").unwrap();
    let secret = root.join("secret.txt");
    std::fs::write(&secret, b"secret-content").unwrap();
    let active = WalSide::Active.path(&db);
    std::os::unix::fs::symlink(&secret, &active).unwrap();

    let err = preserve_wal_pair(&db).expect_err("a symlinked WAL must fail the refusal path");
    let text = err.to_string();
    assert!(
        text.contains("could not preserve"),
        "the error must name preservation: {text}"
    );
    assert!(
        text.contains(".wal"),
        "the error must name the side: {text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn preserve_unclean_wal_prunes_stale_artifacts_even_with_no_wal() {
    // Delta vs. the pre-#207 helper: it returned before pruning when the
    // active WAL was missing, so stale artifacts outlived every open.
    // The retention count is read here and again inside preserve_wal_pair;
    // the locks keep other tests from changing it in between.
    let _env_guard = super::tests::RETENTION_ENV_LOCK.blocking_lock();
    let _home_lock = crate::test_support::env_test_lock();
    let root = fixture("stale");
    let db = root.join("stale.lbug");
    std::fs::write(&db, b"db").unwrap();
    let keep = LadybugStore::configured_snapshot_retention_count();
    for ts in 0..(keep + 5) {
        std::fs::write(
            root.join(format!("stale.lbug.wal.unclean.{ts}")),
            format!("payload-{ts}"),
        )
        .unwrap();
    }
    assert_eq!(artifacts(&db).len(), keep + 5);
    let preserved = preserve_wal_pair(&db).expect("no active WAL means nothing to preserve");
    assert_eq!(preserved, PreservedPair::default());
    assert_eq!(preserved.active, None);
    let remaining = artifacts(&db).len();
    assert!(
        remaining <= keep,
        "stale artifacts must still be pruned with no WAL: {remaining} > {keep}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Delta 3 of the preservation refactor: dedupe must return the
/// *newest* identical artifact. The old code walked a newest-first list in
/// reverse and returned the oldest copy.
#[cfg(unix)]
#[test]
fn preserve_wal_pair_dedupes_to_the_newest_identical_artifact() {
    use std::time::{Duration, SystemTime};

    let root = fixture("newest");
    let db = root.join("newest.lbug");
    std::fs::write(&db, b"db").unwrap();
    std::fs::write(WalSide::Active.path(&db), b"payload").unwrap();

    let older = root.join("newest.lbug.wal.unclean.100");
    let newer = root.join("newest.lbug.wal.unclean.200");
    std::fs::write(&older, b"payload").unwrap();
    std::fs::write(&newer, b"payload").unwrap();
    let now = SystemTime::now();
    std::fs::File::options()
        .write(true)
        .open(&older)
        .unwrap()
        .set_modified(now - Duration::from_secs(3600))
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&newer)
        .unwrap()
        .set_modified(now - Duration::from_secs(10))
        .unwrap();

    let preserved = preserve_wal_pair(&db).expect("dedupe against existing artifacts");
    assert_eq!(
        preserved.active.as_deref(),
        Some(newer.as_path()),
        "dedupe must reuse the newest identical artifact, not the oldest"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn copy_primitive_refuses_an_occupied_destination() {
    // Deterministic copy failure: `create_new` cannot replace a directory.
    let root = fixture("occupied");
    let src = root.join("src");
    std::fs::write(&src, b"payload").unwrap();
    let dst = root.join("dst");
    std::fs::create_dir(&dst).unwrap();
    assert!(
        copy_regular_file_create_new_0600(&src, &dst).is_err(),
        "an occupied destination must fail rather than overwrite"
    );
    let _ = std::fs::remove_dir_all(&root);
}
