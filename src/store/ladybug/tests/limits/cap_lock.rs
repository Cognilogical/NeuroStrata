use super::*;
use crate::store::ladybug::tests::common::capped_test_store;

/// PR #453 re-review: the stat failure must be exercised through the
/// admission path, not only through the measurement helper. A stat that
/// fails has to refuse the write with STORE_FULL, never read as zero.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_stat_refuses_a_capped_write_through_admission() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stat-failure.lbug");
    let store = capped_test_store(&path, 100 * 1024 * 1024).await;
    std::fs::remove_file(&path).unwrap();
    symlink("stat-failure.lbug", &path).unwrap();

    let err = store
        .write_with_deadline_within_cap("write with broken stats", Some(1), |_| Ok(()))
        .await
        .expect_err("a failed measurement must refuse the capped write");
    assert!(err.to_string().contains("STORE_FULL"), "{err}");
}

/// #515: a contended cap lock must not block past the acquisition bound.
/// The old blocking lock_exclusive() inside spawn_blocking could not be
/// cancelled by bounded(), leaking a stuck blocking thread on contention.
#[test]
fn held_cap_lock_does_not_block_past_bound() {
    let root = tempfile::tempdir().unwrap();
    let lock_path = root.path().join("cap.store-cap.lock");
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    fs2::FileExt::lock_exclusive(&holder).unwrap();

    let budget = std::time::Duration::from_millis(100);
    let start = std::time::Instant::now();
    let err = acquire_cap_lock_exclusive(&lock_path, compute_cap_lock_deadline(budget))
        .expect_err("contended cap lock must time out");
    let elapsed = start.elapsed();

    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
    assert!(
        elapsed >= budget,
        "should wait until the deadline: {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "must not block far past the bound (old bug: indefinite): {elapsed:?}"
    );
}

/// P3-4: an unrepresentable wait saturates at the named one-year ceiling,
/// never silently at one day, and a normal budget is honoured as given.
#[test]
fn a_huge_budget_saturates_at_the_named_ceiling_not_one_day() {
    let start = std::time::Instant::now();
    let deadline = compute_cap_lock_deadline(std::time::Duration::from_secs(u64::MAX));
    let waited = deadline.saturating_duration_since(start);
    assert!(
        waited >= std::time::Duration::from_secs(MAX_WRITE_BUDGET_SECS / 2),
        "a huge budget must not shrink to a day: {waited:?}"
    );
    assert!(
        waited <= MAX_CAP_LOCK_WAIT + std::time::Duration::from_secs(1),
        "saturated at the named ceiling: {waited:?}"
    );
    let small = compute_cap_lock_deadline(std::time::Duration::from_millis(50));
    assert!(small.saturating_duration_since(start) >= std::time::Duration::from_millis(50));
}

/// A zero budget must fail on the first contended try, not spin for one
/// sleep interval or wait indefinitely.
#[test]
fn a_zero_budget_fails_immediately_on_contention() {
    let root = tempfile::tempdir().unwrap();
    let lock_path = root.path().join("cap.store-cap.lock");
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    fs2::FileExt::lock_exclusive(&holder).unwrap();

    let start = std::time::Instant::now();
    let err = acquire_cap_lock_exclusive(
        &lock_path,
        compute_cap_lock_deadline(std::time::Duration::ZERO),
    )
    .expect_err("a contended zero-budget lock must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
    assert!(
        start.elapsed() < std::time::Duration::from_millis(500),
        "a zero budget must not wait: {:?}",
        start.elapsed()
    );
}

/// P3-7: the sidecar is opened with `O_NOFOLLOW`. A symlink planted at the
/// predictable lock path must be refused, not followed onto its target.
#[cfg(unix)]
#[test]
fn a_symlinked_cap_lock_is_refused() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let lock_path = root.path().join("cap.store-cap.lock");
    let victim = root.path().join("victim");
    std::fs::write(&victim, b"not a lock").unwrap();
    symlink(&victim, &lock_path).unwrap();

    let err = acquire_cap_lock_exclusive(
        &lock_path,
        compute_cap_lock_deadline(std::time::Duration::from_millis(50)),
    )
    .expect_err("a symlinked sidecar must be refused");
    assert_ne!(
        err.kind(),
        std::io::ErrorKind::TimedOut,
        "a symlink is an I/O refusal, not contention: {err}"
    );
}

/// P2-3: only lock contention is reported as a timeout. A path that cannot
/// be a lock (a directory) must surface as itself so the caller does not
/// retry a condition that can never succeed.
#[test]
fn a_non_lock_io_error_is_not_reported_as_contention() {
    let root = tempfile::tempdir().unwrap();
    let dir_path = root.path().join("cap.store-cap.lock");
    std::fs::create_dir(&dir_path).unwrap();

    let err = acquire_cap_lock_exclusive(
        &dir_path,
        compute_cap_lock_deadline(std::time::Duration::from_millis(50)),
    )
    .expect_err("a directory cannot be a lock file");
    assert_ne!(
        err.kind(),
        std::io::ErrorKind::TimedOut,
        "a non-lock I/O error must not be labelled busy: {err}"
    );
}

/// PR #453 re-review: the sidecar lock must be derived from the canonical
/// database path. Two aliases of one file that produce different lock
/// paths let both processes pass the size check before either writes.
#[test]
fn cap_lock_is_shared_across_path_aliases() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("sub");
    std::fs::create_dir_all(&dir).unwrap();
    let real = root.path().join("aliased.lbug");
    std::fs::write(&real, b"").unwrap();
    let dotted = dir.join("..").join("aliased.lbug");
    assert_eq!(
        cap_lock_path_for(&real),
        cap_lock_path_for(&dotted),
        "a .. alias must not get a second cap lock"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link = root.path().join("link.lbug");
        symlink(&real, &link).unwrap();
        assert_eq!(
            cap_lock_path_for(&real),
            cap_lock_path_for(&link),
            "a symlink alias must not get a second cap lock"
        );
    }
}
