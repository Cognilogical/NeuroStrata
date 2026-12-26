use super::*;
use crate::store::ladybug::tests::common::RETENTION_ENV_LOCK;

/// Isolation probe for the EXPORT DATABASE segfault (guinea-pig BUG-3):
/// if this dies with SIGSEGV the engine's export is broken on EVERY store,
/// not just on one damaged by an incident. A crash here is the diagnosis.
#[tokio::test]
async fn export_database_survives_a_fresh_store() {
    let root = std::env::temp_dir().join(format!("lbug-export-fresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("fresh.lbug");
    let store = LadybugStore::for_testing(db.to_string_lossy().to_string(), 4).unwrap();
    store.init("ExportProbe").await.unwrap();
    let out = root.join("out");
    store
        .export_database(&out.to_string_lossy())
        .await
        .expect("EXPORT snapshot on a fresh store");
    assert!(
        out.join("ladybug.store").exists(),
        "the store file is in the snapshot"
    );
    assert!(
        out.join("manifest.json").exists(),
        "the snapshot carries a manifest"
    );
}

#[test]
fn configured_snapshot_retention_count_honors_small_and_zero_values() {
    let _env_guard = RETENTION_ENV_LOCK.blocking_lock();
    // The retention lookup falls back to `Config::from_default_path`, which
    // writes a default config when none exists. A home of its own, with a
    // config already in it, keeps that from landing in another test's home.
    let _home_lock = crate::test_support::env_test_lock();
    let home = crate::rebac::tests::HomeGuard::empty();
    // Seven differs from the built-in default of five, so the fallback
    // assertions below prove the config was read.
    home.publish_config(
        r#"{"db_path":"test.db","storage_hygiene":{"snapshot_retention_count":7}}"#,
    );
    let previous = std::env::var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT").ok();
    let configured_keep = 7;

    unsafe {
        std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", "2");
    }
    assert_eq!(
        LadybugStore::configured_snapshot_retention_count(),
        2,
        "a configured retention below five is honoured, not raised to it"
    );
    unsafe {
        std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", "0");
    }
    assert_eq!(
        LadybugStore::configured_snapshot_retention_count(),
        1,
        "zero is floored at one snapshot"
    );
    unsafe {
        std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", "not-a-number");
    }
    assert_eq!(
        LadybugStore::configured_snapshot_retention_count(),
        configured_keep,
        "an unparseable override falls back to the hygiene config"
    );
    unsafe {
        std::env::remove_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT");
    }
    assert_eq!(
        LadybugStore::configured_snapshot_retention_count(),
        configured_keep,
        "without an override the hygiene config applies"
    );

    if let Some(value) = previous {
        unsafe {
            std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", value);
        }
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn export_database_prunes_to_the_configured_retention_count() {
    // Issue #89: the operator-configured retention must reach the
    // prune step even when it is below the five the old code clamped
    // to, so the oldest snapshots expire at the configured count.
    let _env_guard = RETENTION_ENV_LOCK.lock().await;
    let previous_retention = std::env::var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT").ok();
    let previous_prune = std::env::var("NEUROSTRATA_PRUNE_SNAPSHOTS").ok();
    unsafe {
        std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", "2");
    }
    unsafe {
        std::env::set_var("NEUROSTRATA_PRUNE_SNAPSHOTS", "1");
    }

    let root = std::env::temp_dir().join(format!("lbug-export-retention-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("store.db");
    let store =
        LadybugStore::for_testing(db.to_string_lossy().to_string(), 4).expect("open temp database");
    store.init("retention-probe").await.expect("init");

    // Three planted snapshots, ordered oldest to newest by created_at;
    // each is prune-eligible in the select step (name + manifest).
    for (index, created_at) in [
        "2000-01-01T00:00:00Z",
        "2000-01-02T00:00:00Z",
        "2000-01-03T00:00:00Z",
    ]
    .iter()
    .enumerate()
    {
        let planted = root.join(format!("snapshot-planted-{index}"));
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(
                planted.join("manifest.json"),
                format!(
                    r#"{{"format":"neurostrata-snapshot","version":1,"created_at":"{created_at}","source":"fixture","bytes":1}}"#
                ),
            )
            .unwrap();
    }

    let out = root.join("snapshot-exported");
    store
        .export_database(&out.to_string_lossy())
        .await
        .expect("export into the planted snapshot directory");
    drop(store);

    let mut remaining: Vec<String> = std::fs::read_dir(&root)
        .expect("read the snapshot root")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("snapshot-"))
        .collect();
    remaining.sort();
    assert_eq!(
        remaining,
        vec![
            "snapshot-exported".to_string(),
            "snapshot-planted-2".to_string()
        ],
        "retention 2 keeps the fresh export and the newest planted snapshot"
    );

    match previous_retention {
        Some(value) => unsafe { std::env::set_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT", value) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT") },
    }
    match previous_prune {
        Some(value) => unsafe { std::env::set_var("NEUROSTRATA_PRUNE_SNAPSHOTS", value) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_PRUNE_SNAPSHOTS") },
    }
    let _ = std::fs::remove_dir_all(&root);
}
