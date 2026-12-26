use super::*;

/// #209: a no-open export of a crashed checkpoint copies the frozen WAL
/// under the role it holds, plus the shadow the engine needs to replay
/// that checkpoint, and records that it was taken uncoordinated.
#[test]
fn no_open_export_preserves_the_frozen_wal_role_and_the_checkpoint_shadow() {
    let root = std::env::temp_dir().join(format!(
        "lbug-no-open-export-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("crashed.lbug");
    std::fs::write(&db, b"db-image").unwrap();
    std::fs::write(append_suffix(&db, ".wal.checkpoint"), b"frozen-wal").unwrap();
    std::fs::write(append_suffix(&db, ".shadow"), b"shadow-pages").unwrap();
    std::fs::write(append_suffix(&db, ".pinned.tmp"), b"pinned-marker").unwrap();
    let out = root.join("snap");

    LadybugStore::export_database_files(&db, &out).expect("no-open export");

    assert_eq!(
        std::fs::read(out.join("ladybug.store.wal")).unwrap(),
        b"frozen-wal",
        "the frozen checkpoint WAL rides along"
    );
    assert_eq!(
        std::fs::read(out.join("ladybug.store.shadow")).unwrap(),
        b"shadow-pages",
        "the checkpoint shadow rides along (#209)"
    );
    assert_eq!(
        std::fs::read(out.join("ladybug.store.pinned.tmp")).unwrap(),
        b"pinned-marker",
        "the pinned-checkpoint marker rides along (#209)"
    );

    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(
        manifest["wal_kind"], "frozen",
        "the manifest records which WAL role was captured"
    );
    assert_eq!(
        manifest["coordinated"], false,
        "a --no-open export is not coordinated"
    );
    assert_eq!(manifest["provenance"], "unverified");

    let report = crate::storage::verify_snapshot(&out).expect("integrity checks");
    assert!(report.integrity_ok);
    assert!(
        !report.valid,
        "a --no-open export must not verify as fully valid (#209)"
    );
    assert_eq!(report.wal_kind.as_deref(), Some("frozen"));

    let _ = std::fs::remove_dir_all(&root);
}

/// #209 (V5): a mixed WAL pair preflights as a usable single store, so it
/// must not be silently reduced to its active side. Both byte streams are
/// exported, the frozen side under the checkpoint member, and the manifest
/// records `wal_kind: both`.
#[test]
fn a_mixed_wal_pair_exports_both_sides() {
    let root = std::env::temp_dir().join(format!(
        "lbug-mixed-wal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("mixed.lbug");
    std::fs::write(&db, b"db-image").unwrap();
    std::fs::write(append_suffix(&db, ".wal"), b"active-bytes").unwrap();
    std::fs::write(append_suffix(&db, ".wal.checkpoint"), b"frozen-bytes").unwrap();
    let out = root.join("snap");

    LadybugStore::export_database_files(&db, &out).expect("no-open export of a mixed pair");

    assert_eq!(
        std::fs::read(out.join("ladybug.store.wal")).unwrap(),
        b"active-bytes",
        "the active side keeps the wal member"
    );
    assert_eq!(
        std::fs::read(out.join("ladybug.store.wal.checkpoint")).unwrap(),
        b"frozen-bytes",
        "the frozen side is a snapshot member, never dropped (#209)"
    );

    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["wal_kind"], "both");
    assert_eq!(
        manifest["version"],
        crate::storage::snapshot::SNAPSHOT_VERSION,
        "a new export writes the current snapshot format version (#209, J7)"
    );

    let checksums: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("checksums.json")).unwrap())
            .unwrap();
    assert!(
        checksums["wal_checkpoint_sha256"].is_string(),
        "the frozen side is checksummed: {checksums}"
    );

    let report = crate::storage::verify_snapshot(&out).expect("mixed pair verifies");
    assert!(report.integrity_ok);
    assert!(!report.valid, "a --no-open export is uncoordinated (#209)");
    assert_eq!(report.wal_kind.as_deref(), Some("both"));

    let _ = std::fs::remove_dir_all(&root);
}

/// #241: a WAL side that is a symlink is not a WAL side the snapshot may
/// copy. `Path::exists` follows links, so a linked `.wal` used to be
/// copied -- following the link to whatever it pointed at -- and a broken
/// link used to read as "no WAL at all", so the manifest claimed a role
/// the store did not have. Both are refused now.
#[cfg(unix)]
#[test]
fn a_symlinked_wal_side_is_refused_rather_than_copied() {
    let root = std::env::temp_dir().join(format!(
        "lbug-symlinked-wal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("linked.lbug");
    std::fs::write(&db, b"db-image").unwrap();
    // The link points at a file that has nothing to do with this store.
    let outside = root.join("outside-secret");
    std::fs::write(&outside, b"not-a-wal").unwrap();
    std::os::unix::fs::symlink(&outside, append_suffix(&db, ".wal")).unwrap();
    let out = root.join("snap");

    let err = LadybugStore::export_database_files(&db, &out)
        .expect_err("a symlinked WAL side is refused (#241)");
    let message = err.to_string();
    assert!(
        message.contains("symlink"),
        "the refusal names the symlink: {message}"
    );
    assert!(
        !out.join("ladybug.store.wal").exists(),
        "no WAL is copied out of a symlink (#241)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// #241: a broken symlink is still a symlink. Reading it as "there is no
/// WAL here" would write a manifest claiming a role the store does not
/// have, so it is refused instead.
#[cfg(unix)]
#[test]
fn a_broken_symlinked_wal_side_is_refused() {
    let root = std::env::temp_dir().join(format!(
        "lbug-broken-symlinked-wal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("broken.lbug");
    std::fs::write(&db, b"db-image").unwrap();
    std::os::unix::fs::symlink(root.join("nowhere"), append_suffix(&db, ".wal")).unwrap();
    let out = root.join("snap");

    let err = LadybugStore::export_database_files(&db, &out)
        .expect_err("a broken symlinked WAL side is refused (#241)");
    let message = err.to_string();
    assert!(
        message.contains("symlink"),
        "the refusal names the symlink: {message}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// #241: only a regular file is a WAL side. A directory in its place is
/// refused, not copied and not reported as absent.
#[test]
fn a_wal_side_that_is_a_directory_is_refused() {
    let root = std::env::temp_dir().join(format!(
        "lbug-dir-wal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("dirish.lbug");
    std::fs::write(&db, b"db-image").unwrap();
    std::fs::create_dir_all(append_suffix(&db, ".wal")).unwrap();
    let out = root.join("snap");

    let err = LadybugStore::export_database_files(&db, &out)
        .expect_err("a WAL side that is a directory is refused (#241)");
    let message = err.to_string();
    assert!(
        message.contains("not a regular file"),
        "the refusal names the shape it found: {message}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// #209: the WAL copy is bracketed by `(len, mtime)` exactly like the DB
/// copy. A writer that appends throughout must make the export abort
/// rather than pair a database image with a WAL from a different instant.
#[test]
fn a_wal_that_keeps_changing_aborts_the_export() {
    use std::io::Write as _;

    let root = std::env::temp_dir().join(format!(
        "lbug-wal-bracket-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("live.lbug");
    std::fs::write(&db, vec![7u8; 4096]).unwrap();
    let wal = append_suffix(&db, ".wal");
    std::fs::write(&wal, vec![1u8; 16 * 1024 * 1024]).unwrap();

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_stop = Arc::clone(&stop);
    let writer_writing = Arc::clone(&writing);
    let writer_path = wal.clone();
    let writer = std::thread::spawn(move || {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&writer_path)
            .expect("open the WAL for the writer");
        let buffer = [2u8; 256 * 1024];
        let mut wrote = false;
        while !writer_stop.load(std::sync::atomic::Ordering::Relaxed) {
            file.write_all(&buffer).expect("append to the WAL");
            if !wrote {
                wrote = true;
                writer_writing.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            // Paced: the WAL keeps changing through every copy attempt
            // without growing faster than the copy can read it.
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    while !writing.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::yield_now();
    }

    let out = root.join("snap");
    let result = LadybugStore::export_database_files(&db, &out);

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().expect("the writer thread joins");

    let err = result
        .expect_err("a WAL that changes during every copy attempt must abort the export (#209)");
    assert!(
        err.to_string().to_lowercase().contains("write-ahead log"),
        "the abort names the WAL rather than the store: {err}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// #209: the bracket is one helper for the DB and the WAL. A single
/// observed change is retried; a second change aborts the snapshot.
#[test]
fn copy_file_bracketed_retries_once_and_aborts_on_a_second_change() {
    let root = std::env::temp_dir().join(format!(
        "lbug-bracket-helper-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("source");
    std::fs::write(&source, b"first-generation").unwrap();

    let converged = root.join("converged");
    let mut changes = 0;
    copy_file_bracketed_with(&source, &converged, "test member", |path| {
        if changes == 0 {
            changes += 1;
            std::fs::write(path, b"second-generation").unwrap();
        }
    })
    .expect("one observed change is retried");
    assert_eq!(std::fs::read(&converged).unwrap(), b"second-generation");

    let aborted = root.join("aborted");
    let mut changes = 0;
    let err = copy_file_bracketed_with(&source, &aborted, "test member", |path| {
        changes += 1;
        // Every injected change also changes the length: on Windows the
        // mtime only moves on a coarse clock tick, so two back-to-back
        // same-length writes can leave `(len, mtime)` identical.
        std::fs::write(path, format!("generation-{}", "!".repeat(changes))).unwrap();
    })
    .expect_err("a second observed change aborts the snapshot");
    assert!(
        err.to_string().contains("test member"),
        "the abort names the member that never settled: {err}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
