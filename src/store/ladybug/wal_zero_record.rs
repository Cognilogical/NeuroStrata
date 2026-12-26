use super::tests::{
    WAL_ENV_LOCK, allow_unverified_wal_recovery, plant_corrupted_uncheckpointed_wal,
    restore_model_env, restore_wal_env, without_model_env,
};
use super::*;
use crate::store::wal_accounting::{
    CommitEvidence, SideObservation, WalAccounting, WalPairObservation, classify_pair, scan_wal,
};
use crate::store::wal_header::{
    HeaderConflict, HeaderProbe, HeaderSource, WAL_HEADER_BYTES, WAL_HEADER_CHECKSUMMED_BYTES,
    select_header_source,
};

fn wal_of(db: &std::path::Path) -> std::path::PathBuf {
    let mut os = db.to_path_buf().into_os_string();
    os.push(".wal");
    std::path::PathBuf::from(os)
}

fn ckpt_of(db: &std::path::Path) -> std::path::PathBuf {
    let mut os = db.to_path_buf().into_os_string();
    os.push(".wal.checkpoint");
    std::path::PathBuf::from(os)
}

fn file_len(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn wal_files_in(root: &std::path::Path, prefix: &str) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(root)
        .expect("read the fixture dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with(prefix))
                .unwrap_or(false)
        })
        .collect()
}

/// A store whose `Memory` schema is checkpointed into the main DB, so the
/// recovery open reports `has_memory_table = true` for reasons unrelated to
/// the WAL (the shape `#207` was reported in).
async fn store_with_checkpointed_schema(db: &std::path::Path, root: &std::path::Path) {
    let embed = root.join("embed");
    std::fs::create_dir_all(&embed).expect("create the embed config dir");
    std::fs::write(
        embed.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":8}]",
    )
    .expect("write the fixture embedders.json");
    let creator = LadybugStore::for_testing(db, 8)
        .expect("open temp database")
        .with_embed_config_dir(&embed);
    creator.init("probe").await.expect("init");
    drop(creator);
}

fn memory_row(id: &str) -> String {
    format!(
        "CREATE (m:Memory {{id: '{id}', namespace: 'probe', content: 'row', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]}})"
    )
}

async fn memory_count(store: &LadybugStore, prefix: &str) -> i64 {
    let prefix = prefix.to_string();
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&format!(
                "MATCH (m:Memory) WHERE m.id STARTS WITH '{prefix}' RETURN count(m);"
            ))?;
            match rows.next() {
                Some(row) => match row.row_result()?.first() {
                    Some(lbug::Value::Int64(n)) => Ok(*n),
                    other => anyhow::bail!("unexpected count cell: {other:?}"),
                },
                None => Ok(0),
            }
        })
        .await
        .expect("query the Memory row count")
}

/// The `#207` reproduction: six committed rows living only in `<db>.wal`,
/// moved to the frozen `<db>.wal.checkpoint`, header intact, every record
/// byte replaced with `0xFF`. Checking this in as a *scanner* contract keeps
/// the byte-layout assumption honest against bytes the pinned engine wrote.
#[tokio::test]
async fn scanner_reads_a_real_wal_written_by_the_pinned_engine() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-scan-real-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("scan.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    for i in 0..3 {
        conn.query(&memory_row(&format!("scan-only-{i}")))
            .expect("seed a committed WAL-only row");
    }
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let bytes = std::fs::read(wal_of(&db)).expect("read the seeded WAL");
    let scan = scan_wal(&bytes);
    assert_eq!(
        scan.header,
        crate::store::wal_header::HeaderRead::Readable {
            checksums: true,
            header_bytes: 25
        },
        "the default config writes a checksummed WAL; byte 16 is the flag"
    );
    assert_eq!(scan.tail, crate::store::wal_accounting::WalTail::Clean);
    assert!(
        scan.commits >= 3,
        "three committed rows must be at least three COMMIT frames, saw {}",
        scan.commits
    );
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);

    // B1: the checksum port is verified against bytes the pinned engine
    // wrote. The header trailer and every frame trailer must match.
    assert!(
        scan.header_verified,
        "the engine-written header checksum must verify"
    );
    assert_eq!(
        scan.verified_frames, scan.frames_parsed,
        "every complete frame's trailer must verify against the engine's checksum"
    );
    assert_eq!(
        crate::store::wal_accounting::wal_checksum(&bytes[..16 + 1]),
        u64::from_ne_bytes(bytes[17..25].try_into().unwrap()),
        "header trailer = checksum(17-byte header)"
    );

    // B1: the judge's counterexample — flipping bit 4 of the final COMMIT's
    // type byte (0x02 -> 0x12, a known variable-payload type) used to be
    // accepted without a trailer check. The checksum must refuse it.
    let len = bytes.len();
    let commit_type_offset = len - 25 + 8;
    assert_eq!(
        bytes[commit_type_offset], 0x02,
        "the fixture must end with a 25-byte COMMIT frame"
    );
    let mut flipped = bytes.clone();
    flipped[commit_type_offset] ^= 0x10;
    let flipped_scan = scan_wal(&flipped);
    assert!(
        !matches!(
            flipped_scan.tail,
            crate::store::wal_accounting::WalTail::Clean
        ),
        "the flipped frame must not walk clean: {:?}",
        flipped_scan
    );
    // The walk stops at the corrupted frame; whatever committed earlier is
    // still positive evidence, and the flip itself can never read as
    // "nothing committed".
    assert_ne!(
        flipped_scan.commit_evidence(),
        CommitEvidence::None,
        "a flipped COMMIT type must never read as 'nothing committed': {:?}",
        flipped_scan
    );
    let verdict = crate::store::wal_accounting::classify_side(
        crate::store::wal_accounting::SideObservation {
            pre: len as u64,
            bytes_scanned: len as u64,
            post: 0,
            scan: Some(flipped_scan),
            foreign: false,
        },
    );
    assert!(
        matches!(
            verdict,
            crate::store::wal_accounting::SideVerdict::CommittedLost { .. }
                | crate::store::wal_accounting::SideVerdict::Unknown { .. }
        ),
        "a flipped COMMIT type must be refused, got {verdict:?}"
    );

    // B1: every single-bit flip anywhere in the record area must be refused.
    let mut refused = 0usize;
    for offset in WAL_HEADER_CHECKSUMMED_BYTES as usize..len {
        let mut mutated = bytes.clone();
        mutated[offset] ^= 0x10;
        let scan = scan_wal(&mutated);
        assert_ne!(
            scan.commit_evidence(),
            CommitEvidence::None,
            "flip 0x10 at byte {offset} claimed a verified empty WAL: {:?}",
            scan
        );
        refused += 1;
    }
    assert!(refused > 400, "the fixture must have real record bytes");

    // Header intact, records unreadable: the `#207` shape.
    let mut corrupt = bytes.clone();
    for byte in corrupt
        .iter_mut()
        .skip(WAL_HEADER_CHECKSUMMED_BYTES as usize)
    {
        *byte = 0xFF;
    }
    let scan = scan_wal(&corrupt);
    assert_eq!(
        scan.commit_evidence(),
        CommitEvidence::Unknown,
        "a WAL whose frames cannot be attributed must never be read as \
             'nothing committed'"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` B6 — arm A (the plain verified open) is **not** a classification
/// case. A WAL that verifies is replayed by the engine and the open is
/// `Verified`; routing a successful open through `classify_pair` would
/// report `Replayed` and invite an arm to "account" for a healthy open.
#[tokio::test]
async fn valid_wal_opens_verified_with_its_committed_row() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-valid-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("valid.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("valid-wal-0"))
        .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let seeded = std::fs::read(wal_of(&db)).expect("read the unclean WAL");
    assert!(seeded.len() > 25, "the fixture leaves a non-empty WAL");
    assert_eq!(
        scan_wal(&seeded).commit_evidence(),
        CommitEvidence::Some,
        "the fixture WAL holds a committed record"
    );

    // No recovery env at all: the verified open replays it.
    let store = LadybugStore::for_testing(&db, 8).expect("a valid WAL replays");
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::Verified,
        "a WAL that verifies is not a recovery case (#207 B6)"
    );
    assert_eq!(memory_count(&store, "valid-wal-").await, 1);
    drop(store);

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` BC-2 — a **clean** foreign WAL is a hard refusal today: the
/// verified `dryReplay` succeeds, `verifyDatabaseID` throws, and the DB-ID
/// text does not match `is_wal_integrity_failure`, so `with_system_config`
/// returns the engine error verbatim. Phase B learns `foreign` from that
/// failure and turns it into arm D's quarantine (an intentional relaxation:
/// a WAL that belongs to another database is not this store's data).
#[tokio::test]
async fn clean_foreign_wal_is_quarantined_and_the_store_opens() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-clean-foreign-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let previous_model = without_model_env();

    // Donor: a healthy WAL with one committed row, from another database.
    let donor_db = root.join("donor.lbug");
    store_with_checkpointed_schema(&donor_db, &root).await;
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&donor_db, cfg).expect("raw open to seed the donor WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("donor-0"))
        .expect("seed a committed donor row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);
    let donor = std::fs::read(wal_of(&donor_db)).expect("read the donor WAL");
    assert!(donor.len() > 25);
    assert_eq!(scan_wal(&donor).commit_evidence(), CommitEvidence::Some);

    // Destination: its own schema, a clean close, then the donor's WAL.
    let db = root.join("foreign.lbug");
    store_with_checkpointed_schema(&db, &root).await;
    assert_eq!(file_len(&wal_of(&db)), 0, "the destination closed cleanly");
    std::fs::write(wal_of(&db), &donor).expect("plant the foreign WAL");
    let pre_len = donor.len() as u64;

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let store = match result {
        Ok(store) => store,
        Err(e) => {
            panic!("a clean foreign WAL must be quarantined, not refused; got: {e} (#207 BC-2)")
        }
    };
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::DiscardedUnreadableWal,
        "arm D reports the discard"
    );
    let corrupted = wal_files_in(&root, "foreign.lbug.wal.corrupted.");
    assert_eq!(
        corrupted.len(),
        1,
        "exactly one .corrupted.<ts> artifact must hold the donor WAL"
    );
    assert_eq!(file_len(&corrupted[0]), pre_len);
    drop(store);

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` row 1 — a frozen-only zero-record replay must refuse and keep a
/// full pre-replay copy of `.wal.checkpoint` on disk.
///
/// Today the open succeeds, reports `UnverifiedWalReplay`, and the engine
/// deletes the canonical frozen WAL (`wal_replayer.cpp:674-679`) because
/// `pre_replay_active_wal_bytes == 0` and `has_memory_table` is true.
#[tokio::test]
async fn frozen_only_zero_record_replay_refuses_and_preserves_the_frozen_wal() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-frozen-zero-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("frozen-zero.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    for i in 0..6 {
        conn.query(&memory_row(&format!("frozen-zero-{i}")))
            .expect("seed a WAL-only row");
    }
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let wal = wal_of(&db);
    let ckpt = ckpt_of(&db);
    let seeded = std::fs::read(&wal).expect("read the seeded WAL");
    let pre_len = seeded.len() as u64;
    assert!(pre_len > WAL_HEADER_CHECKSUMMED_BYTES);
    std::fs::rename(&wal, &ckpt).expect("move .wal to .wal.checkpoint");
    assert!(!wal.exists(), "no active .wal on disk");

    // Keep the header (checksum flag) and destroy every record.
    let mut corrupt = seeded.clone();
    for byte in corrupt
        .iter_mut()
        .skip(WAL_HEADER_CHECKSUMMED_BYTES as usize)
    {
        *byte = 0xFF;
    }
    std::fs::write(&ckpt, &corrupt).expect("corrupt the frozen WAL records");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "a zero-record replay of a frozen .wal.checkpoint must be refused, \
                 not accepted as {:?} (#207)",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("WAL"),
        "the refusal must say what was refused: {err}"
    );
    assert_eq!(
        file_len(&ckpt),
        pre_len,
        "the canonical frozen .wal.checkpoint must be restored with every \
             pre-replay byte (#207)"
    );
    assert_eq!(
        std::fs::read(&ckpt).expect("read the restored frozen WAL"),
        corrupt,
        "the restored frozen WAL must be byte-identical to the pre-replay file"
    );
    let copies = wal_files_in(&root, "frozen-zero.lbug.wal.checkpoint.unclean.");
    assert_eq!(
        copies.len(),
        1,
        "the preserved .wal.checkpoint.unclean.<ts> copy must survive (#207)"
    );
    assert_eq!(file_len(&copies[0]), pre_len);
    assert_eq!(
        std::fs::read(&copies[0]).expect("read the preserved frozen copy"),
        corrupt,
        "the copy must be the pre-open bytes: the engine deletes the canonical \
             frozen WAL during the lenient attempt (#207)"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` row 2 — the checksum-mismatch arm: a `enableChecksums=false` WAL
/// whose records are unreadable must not be checkpointed as a successful
/// recovery. Before `#207` the arm went `Database::new(unverified_config())`
/// → `CHECKPOINT;` → verified reopen with no record accounting; it now
/// replays under the WAL's own flag and classifies before any checkpoint.
#[tokio::test]
async fn checksum_mismatch_arm_refuses_unreadable_records_before_checkpointing() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-checksum-arm-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("checksum-arm.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    // The main DB does not carry the checksum flag (#191): only the WAL
    // header does. Write this WAL under enableChecksums=false.
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .enable_checksums(false)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open with checksums off");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("checksum-arm-0"))
        .expect("seed a WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let wal = wal_of(&db);
    let seeded = std::fs::read(&wal).expect("read the seeded WAL");
    let pre_len = seeded.len() as u64;
    assert_eq!(
        seeded.get(16).copied(),
        Some(0),
        "the fixture WAL must carry enableChecksums=false"
    );
    let mut corrupt = seeded.clone();
    for byte in corrupt.iter_mut().skip(WAL_HEADER_BYTES as usize) {
        *byte = 0xFF;
    }
    std::fs::write(&wal, &corrupt).expect("corrupt the WAL records in place");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "the checksum-mismatch arm must not checkpoint an empty replay as {:?} (#207)",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("WAL"),
        "the refusal must say what was refused: {err}"
    );
    assert_eq!(
        file_len(&wal),
        pre_len,
        "the active .wal must be restored with every pre-replay byte (#207)"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// Seeds one committed `Memory` write in `<db>.wal`, then cuts `cut` bytes
/// off the end so the transaction's `COMMIT` record never completes.
/// Returns the torn WAL's scan so the test can state which tear shape it
/// built.
async fn torn_only_commit_fixture(
    db: &std::path::Path,
    root: &std::path::Path,
    cut: u64,
) -> crate::store::wal_accounting::WalScan {
    store_with_checkpointed_schema(db, root).await;
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("torn-only-0"))
        .expect("seed the uncommitted row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let wal = wal_of(db);
    let seeded = std::fs::read(&wal).expect("read the seeded WAL");
    let scan = scan_wal(&seeded);
    assert!(scan.commits >= 1, "the fixture must contain a COMMIT");
    assert_eq!(
        scan.last_complete_type,
        Some(crate::store::wal_accounting::COMMIT_RECORD_TYPE),
        "the tear must land on the final COMMIT record"
    );
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&wal)
        .expect("open the WAL to truncate");
    file.set_len((seeded.len() as u64) - cut)
        .expect("tear the last record");
    drop(file);
    let torn = scan_wal(&std::fs::read(&wal).expect("read the torn WAL"));
    assert_eq!(
        torn.commits,
        scan.commits - 1,
        "the tear must remove exactly the final COMMIT"
    );
    assert!(
        torn.frames_parsed >= 2,
        "a BEGIN/insert prefix must survive"
    );
    torn
}

/// `#207` row 3a — a WAL whose only COMMIT record is torn *inside its
/// payload* lost nothing that committed. At `1787f1b2` the lenient replay
/// truncates to 0 and the active-WAL guard refuses it as `DATA LOSS`.
#[tokio::test]
async fn torn_only_commit_wal_opens_without_a_data_loss_refusal() {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-torn-commit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("torn-commit.lbug");
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous_model = without_model_env();
    // A COMMIT frame is `u64 len | u8 type | u64 ownerLen | u64 checksum`
    // = 25 bytes; 9 bytes off the end cuts the payload, which is the shape
    // the `#207` probe measured as a DATA LOSS refusal.
    let torn = torn_only_commit_fixture(&db, &root, 9).await;
    assert_eq!(torn.tail, crate::store::wal_accounting::WalTail::TornTail);

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    assert_torn_commit_opens(result, &db).await;

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` row 3b — the same torn COMMIT, but the tear only removes the
/// trailing checksum. At `1787f1b2` this shape does not even reach a
/// recovery arm: `is_wal_integrity_failure` (`ladybug.rs:2240-2244`) does
/// not recognise "Reading past the end of the file", so `with_system_config`
/// returns that engine error verbatim and the database stays unopenable.
///
/// Phase B routes this by the **pre-flight scan** (readable header + a
/// validated `TornTail`), not by widening `is_wal_integrity_failure`: that
/// predicate also sees DB and shadow I/O errors, so adding the phrase there
/// would route unrelated failures into WAL recovery (#207 B9).
#[tokio::test]
async fn torn_commit_checksum_tail_opens_instead_of_an_unclassified_error() {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-torn-checksum-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("torn-checksum.lbug");
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous_model = without_model_env();
    let torn = torn_only_commit_fixture(&db, &root, 2).await;
    assert_eq!(torn.tail, crate::store::wal_accounting::WalTail::TornTail);

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    assert_torn_commit_opens(result, &db).await;

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// The strict default still refuses a WAL whose last commit lost part of
/// its checksum, and leaves the WAL as it was.
#[tokio::test]
async fn torn_commit_checksum_tail_is_refused_under_the_strict_default() {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-torn-strict-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("torn-strict.lbug");
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous_model = without_model_env();
    let torn = torn_only_commit_fixture(&db, &root, 2).await;
    assert_eq!(torn.tail, crate::store::wal_accounting::WalTail::TornTail);
    let wal = wal_of(&db);
    let before = std::fs::read(&wal).expect("the WAL");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = (
        std::env::var("NEUROSTRATA_STRICT_WAL").ok(),
        std::env::var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL").ok(),
    );
    unsafe {
        std::env::remove_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL");
    }
    unsafe {
        std::env::remove_var("NEUROSTRATA_STRICT_WAL");
    }
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let Err(refusal) = result else {
        panic!("the strict default must refuse a torn last commit");
    };
    assert!(
        refusal.to_string().contains("[accounting:"),
        "the refusal is the strict WAL one: {refusal}"
    );
    assert!(
        std::fs::read(&wal).expect("the WAL") == before,
        "the refusal leaves the WAL as it was, byte for byte"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// Shared contract for both torn-COMMIT shapes: nothing committed was lost,
/// so the store opens through the lenient arm and the torn row is absent.
async fn assert_torn_commit_opens(result: Result<LadybugStore>, db: &std::path::Path) {
    let store = match result {
        Ok(store) => store,
        Err(e) => panic!(
            "a torn-only-COMMIT WAL at {} has nothing committed to lose and \
                 must open, got: {e} (#207)",
            db.display()
        ),
    };
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::UnverifiedWalReplay,
        "the open still records that it went through the lenient replay"
    );
    assert_eq!(
        memory_count(&store, "torn-only-").await,
        0,
        "the torn transaction must not appear"
    );
}

/// `#207` row 4 — a delete-only WAL still opens. Green at baseline; this is
/// the over-refusal guard for Phase B.
#[tokio::test]
async fn delete_only_wal_still_opens() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-delete-only-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("delete-only.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    // The fixture commits a sentinel insert+delete prefix, then rows that
    // are inserted and deleted inside the same WAL, then a corrupt tail.
    plant_corrupted_uncheckpointed_wal(&db, 2, true);
    let wal = wal_of(&db);
    let pre_len = file_len(&wal);
    assert!(pre_len > 0);

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let store = result.expect("a delete-only WAL must still open (#207)");
    assert_eq!(store.open_provenance(), OpenProvenance::UnverifiedWalReplay);
    assert_eq!(memory_count(&store, "wal-only-").await, 0);
    assert_eq!(memory_count(&store, "wal-prefix-sentinel").await, 0);

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` row 5 — the no-WAL fallback still opens and is classified as
/// `NoWal`. Green at baseline; over-refusal guard for Phase B.
#[tokio::test]
async fn no_wal_store_still_opens_verified() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-none-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("no-wal.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;
    assert_eq!(file_len(&wal_of(&db)), 0, "a clean close leaves no WAL");
    assert_eq!(file_len(&ckpt_of(&db)), 0, "and no frozen WAL");

    let store = LadybugStore::for_testing(&db, 8).expect("a store with no WAL opens");
    assert_eq!(store.open_provenance(), OpenProvenance::Verified);
    let verdict = classify_pair(WalPairObservation::new(
        SideObservation::empty(),
        SideObservation::empty(),
    ));
    assert_eq!(verdict, WalAccounting::NoWal);

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` row 6 — a mixed pair that disagrees on `enableChecksums` must be
/// refused, not defaulted to the active `.wal`'s flag while the frozen WAL
/// is silently deleted.
#[tokio::test]
async fn mixed_header_pair_is_refused_and_both_wals_survive() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-mixed-header-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("mixed-header.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("mixed-header-0"))
        .expect("seed a WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let wal = wal_of(&db);
    let ckpt = ckpt_of(&db);
    let seeded = std::fs::read(&wal).expect("read the seeded WAL");
    std::fs::copy(&wal, &ckpt).expect("copy .wal to .wal.checkpoint");
    // Both files now exist; flip the active file's checksum flag so the pair
    // disagrees. This is the shape a config change between runs leaves.
    let mut flipped = seeded.clone();
    flipped[16] = 0;
    std::fs::write(&wal, &flipped).expect("flip the active WAL's checksum flag");
    assert_eq!(
        select_header_source(
            HeaderProbe::present(file_len(&wal), Some(false)),
            HeaderProbe::present(file_len(&ckpt), Some(true)),
        ),
        HeaderSource::Conflict(HeaderConflict::ChecksumsDisagree)
    );

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    match result {
        Ok(store) => panic!(
            "a mixed-enableChecksums pair must be refused, not opened as {:?} (#207)",
            store.open_provenance()
        ),
        Err(err) => assert!(
            err.to_string().contains("WAL"),
            "the refusal must say what was refused: {err}"
        ),
    }
    assert_eq!(
        file_len(&wal),
        seeded.len() as u64,
        "the active .wal must survive the refusal"
    );
    assert_eq!(
        file_len(&ckpt),
        seeded.len() as u64,
        "the frozen .wal.checkpoint must survive the refusal"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}
/// `#207` C4: a flipped database id on this store's own checksums-off WAL is
/// reported as foreign by `verifyDatabaseID`, but the scan can still
/// attribute the records. The arm quarantines with the bytes kept (and a
/// hedged message) instead of ever claiming "nothing was discarded".
#[tokio::test]
async fn a_flipped_database_id_is_quarantined_with_the_bytes_kept() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-flipped-id-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("flipped-id.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .enable_checksums(false)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open with checksums off");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("flipped-id-0"))
        .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let wal = wal_of(&db);
    let mut bytes = std::fs::read(&wal).expect("read the seeded WAL");
    assert!(bytes.len() > WAL_HEADER_BYTES as usize);
    bytes[0] ^= 0x01; // one byte of the 16-byte database id
    std::fs::write(&wal, &bytes).expect("flip the database id in place");
    let pre_len = bytes.len() as u64;
    assert_eq!(
        scan_wal(&bytes).commit_evidence(),
        CommitEvidence::Some,
        "the checksums-off records are still attributable"
    );

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let store = result.expect("an attributable foreign WAL is quarantined, not refused");
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::DiscardedUnreadableWal
    );
    let corrupted = wal_files_in(&root, "flipped-id.lbug.wal.corrupted.");
    assert_eq!(
        corrupted.len(),
        1,
        "one quarantine artifact: {:?}",
        corrupted
    );
    assert_eq!(
        std::fs::read(&corrupted[0]).expect("read the quarantine artifact"),
        bytes,
        "the flipped bytes are preserved, not discarded"
    );
    assert_eq!(file_len(&corrupted[0]), pre_len);
    drop(store);

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` C4(ii): a **checksummed** WAL with a flipped database-id byte
/// is this store's own WAL until the scan proves otherwise — and here
/// the scan cannot: flipping a header byte breaks the header checksum,
/// so the side's evidence is `Unknown`. The clean-foreign arm must not
/// quarantine it; the funnel must refuse and preserve, per the
/// accounting. (The checksums-off sibling above stays quarantined:
/// there the records are still attributable, evidence `Some`.)
#[tokio::test]
async fn a_checksummed_flipped_database_id_is_refused_not_quarantined() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-checksummed-flipped-id-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("checksummed-flipped.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    // Checksums on (the default): the seeded WAL is checksummed.
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open with checksums on");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("checksummed-flipped-0"))
        .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    // Frozen side only: the engine's database-id check names the
    // temporary file it replays the frozen WAL through, which is the
    // attribution the clean-foreign arm acts on. (An active-side flip
    // never reaches that arm — the header failure refuses earlier;
    // verified when this test was first run against the active side.)
    let wal = wal_of(&db);
    let ckpt = ckpt_of(&db);
    let mut bytes = std::fs::read(&wal).expect("read the seeded WAL");
    assert!(bytes.len() > WAL_HEADER_CHECKSUMMED_BYTES as usize);
    std::fs::rename(&wal, &ckpt).expect("move .wal to .wal.checkpoint");
    assert!(!wal.exists(), "no active .wal on disk");
    bytes[0] ^= 0x01; // one byte of the 16-byte database id
    assert_eq!(
        scan_wal(&bytes).commit_evidence(),
        CommitEvidence::Unknown,
        "a flipped id byte breaks the checksummed header, so the scan \
             cannot attribute these bytes (#207 C4)"
    );
    std::fs::write(&ckpt, &bytes).expect("flip the database id in place");
    let pre_len = bytes.len() as u64;

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "a checksummed WAL with a flipped database id and `Unknown` \
                 scan evidence must be refused, not quarantined as {:?} \
                 (#207 C4)",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("unknown"),
        "the refusal must name the `unknown` accounting verdict: {err}"
    );
    let corrupted = wal_files_in(&root, "checksummed-flipped.lbug.wal.checkpoint.corrupted.");
    assert_eq!(
        corrupted.len(),
        0,
        "no .corrupted.<ts> quarantine artifact may be created: {corrupted:?}"
    );
    assert_eq!(file_len(&ckpt), pre_len, "the frozen WAL stays in place");
    assert_eq!(
        std::fs::read(&ckpt).expect("read the refused frozen WAL"),
        bytes,
        "the refused frozen WAL must be byte-identical to the pre-open file"
    );
    let copies = wal_files_in(&root, "checksummed-flipped.lbug.wal.checkpoint.unclean.");
    assert_eq!(
        copies.len(),
        1,
        "the preserved .unclean copy must survive: {copies:?}"
    );
    assert_eq!(
        std::fs::read(&copies[0]).expect("read the preserved copy"),
        bytes,
        "the preserved copy must hold the pre-open bytes"
    );
    drop(bytes);

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` C4(ii) — the compound the clean-foreign arm actually reaches:
/// a genuinely foreign **frozen** WAL (attributable, evidence `Some`;
/// the engine names it on the verified open) paired with this store's
/// own **active** WAL whose records are destroyed (evidence `Unknown`).
/// The pair snapshot is `Unknown` — the fold ranks `Unknown` above
/// `ForeignWal` — so quarantining the foreign side on the strength of
/// the engine's attribution alone would act on a pair the accounting
/// cannot prove is only foreign. The arm must refuse and preserve
/// instead. (A single-side flipped database id never reaches this
/// arm: the checksummed header fails verification first and the
/// integrity arm refuses — see the sibling test above and the cycle's
/// RED log.)
#[tokio::test]
async fn a_foreign_frozen_wal_with_an_unknown_active_peer_is_refused_not_quarantined() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-foreign-plus-unknown-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let previous_model = without_model_env();

    // Donor: a healthy checksummed WAL with one committed row, from
    // another database (genuinely foreign, fully attributable).
    let donor_db = root.join("donor.lbug");
    store_with_checkpointed_schema(&donor_db, &root).await;
    let make_cfg = || {
        SystemConfig::default()
            .max_db_size(512 * 1024 * 1024)
            .buffer_pool_size(64 * 1024 * 1024)
            .throw_on_wal_replay_failure(true)
    };
    let raw = Database::new(&donor_db, make_cfg()).expect("raw open to seed the donor WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("donor-c4-0"))
        .expect("seed a committed donor row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);
    let donor = std::fs::read(wal_of(&donor_db)).expect("read the donor WAL");
    assert_eq!(
        scan_wal(&donor).commit_evidence(),
        CommitEvidence::Some,
        "the donor WAL is attributable"
    );

    // Destination: its own committed WAL, records destroyed (header
    // kept), planted as the active side; the donor WAL as frozen.
    let db = root.join("foreign-plus-unknown.lbug");
    store_with_checkpointed_schema(&db, &root).await;
    let raw = Database::new(&db, make_cfg()).expect("raw open to seed the own WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("own-c4-0"))
        .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);
    let wal = wal_of(&db);
    let ckpt = ckpt_of(&db);
    let seeded = std::fs::read(&wal).expect("read the seeded own WAL");
    let mut corrupt = seeded.clone();
    for byte in corrupt
        .iter_mut()
        .skip(WAL_HEADER_CHECKSUMMED_BYTES as usize)
    {
        *byte = 0xFF;
    }
    assert_eq!(
        scan_wal(&corrupt).commit_evidence(),
        CommitEvidence::Unknown,
        "destroyed records make the own side's evidence `Unknown`"
    );
    std::fs::write(&wal, &corrupt).expect("plant the corrupted own WAL");
    std::fs::write(&ckpt, &donor).expect("plant the foreign frozen WAL");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "a foreign-plus-unknown pair must be refused, not opened as \
                 {:?} (#207 C4)",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("unknown"),
        "the refusal must name the `unknown` accounting verdict: {err}"
    );
    let corrupted_active = wal_files_in(&root, "foreign-plus-unknown.lbug.wal.corrupted.");
    let corrupted_frozen =
        wal_files_in(&root, "foreign-plus-unknown.lbug.wal.checkpoint.corrupted.");
    assert_eq!(
        corrupted_active.len() + corrupted_frozen.len(),
        0,
        "no side may be quarantined on an `Unknown` pair verdict: \
             active {corrupted_active:?}, frozen {corrupted_frozen:?}"
    );
    assert_eq!(
        std::fs::read(&wal).expect("read the refused active WAL"),
        corrupt,
        "the active WAL must be byte-identical to the pre-open file"
    );
    assert_eq!(
        std::fs::read(&ckpt).expect("read the refused frozen WAL"),
        donor,
        "the frozen WAL must be byte-identical to the pre-open file"
    );
    let copies_active = wal_files_in(&root, "foreign-plus-unknown.lbug.wal.unclean.");
    let copies_frozen = wal_files_in(&root, "foreign-plus-unknown.lbug.wal.checkpoint.unclean.");
    assert_eq!(
        copies_active.len(),
        1,
        "active preserved copy: {copies_active:?}"
    );
    assert_eq!(
        copies_frozen.len(),
        1,
        "frozen preserved copy: {copies_frozen:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` BC-2 (P-1): under strict verification a clean foreign WAL stays a
/// refusal, with the accounting slug attached and the bytes untouched.
#[tokio::test]
async fn strict_clean_foreign_wal_is_still_refused() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-strict-foreign-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let previous_model = without_model_env();

    let donor_db = root.join("donor.lbug");
    store_with_checkpointed_schema(&donor_db, &root).await;
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&donor_db, cfg).expect("raw open to seed the donor WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("donor-strict-0"))
        .expect("seed a committed donor row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);
    let donor = std::fs::read(wal_of(&donor_db)).expect("read the donor WAL");

    let db = root.join("strict-foreign.lbug");
    store_with_checkpointed_schema(&db, &root).await;
    std::fs::write(wal_of(&db), &donor).expect("plant the foreign WAL");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = (
        std::env::var("NEUROSTRATA_STRICT_WAL").ok(),
        std::env::var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL").ok(),
    );
    unsafe {
        std::env::remove_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL");
    }
    unsafe {
        std::env::set_var("NEUROSTRATA_STRICT_WAL", "1");
    }
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "strict verification must refuse a clean foreign WAL, opened as {:?}",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("accounting: foreign_wal"),
        "the refusal must name the accounting verdict: {err}"
    );
    assert_eq!(
        file_len(&wal_of(&db)),
        donor.len() as u64,
        "strict mode leaves the foreign WAL in place"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` BC-2: both sides foreign — quarantine the frozen one, retry, find
/// the active one foreign too, quarantine it, and open.
#[tokio::test]
async fn foreign_active_and_frozen_are_both_quarantined() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-foreign-pair-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let previous_model = without_model_env();

    let donor_db = root.join("donor-pair.lbug");
    store_with_checkpointed_schema(&donor_db, &root).await;
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&donor_db, cfg).expect("raw open to seed the donor WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("donor-pair-0"))
        .expect("seed a committed donor row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);
    let donor = std::fs::read(wal_of(&donor_db)).expect("read the donor WAL");

    let db = root.join("foreign-pair.lbug");
    store_with_checkpointed_schema(&db, &root).await;
    std::fs::write(wal_of(&db), &donor).expect("plant the foreign active WAL");
    std::fs::write(ckpt_of(&db), &donor).expect("plant the foreign frozen WAL");
    let pre_len = donor.len() as u64;

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let store = result.expect("both foreign sides must be quarantined, not refused");
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::DiscardedUnreadableWal
    );
    let corrupted = wal_files_in(&root, "foreign-pair.lbug.wal.corrupted.");
    let corrupted_frozen = wal_files_in(&root, "foreign-pair.lbug.wal.checkpoint.corrupted.");
    assert_eq!(
        corrupted.len(),
        1,
        "exactly one active-side quarantine artifact: {:?}",
        corrupted
    );
    assert_eq!(
        corrupted_frozen.len(),
        1,
        "exactly one frozen-side quarantine artifact: {:?}",
        corrupted_frozen
    );
    for path in corrupted.iter().chain(corrupted_frozen.iter()) {
        assert_eq!(file_len(path), pre_len);
    }
    assert_eq!(file_len(&wal_of(&db)), 0, "no active WAL remains");
    assert_eq!(file_len(&ckpt_of(&db)), 0, "no frozen WAL remains");
    drop(store);

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}

/// `#207` BC-1: a WAL past the 64 MiB scan cap is not classified. When the
/// verified open fails, the arm refuses and preserves instead of letting the
/// lenient replay checkpoint it.
#[tokio::test]
async fn oversized_wal_refuses_after_a_failed_verified_open() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-oversized-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("oversized.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    // A real commit in the prefix, then zeros to 65 MiB: the verified open
    // replays the prefix and throws on the garbage, and the scan refuses the
    // file for size rather than walking it.
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&memory_row("oversized-0"))
        .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let wal = wal_of(&db);
    let seeded = std::fs::read(&wal).expect("read the seeded WAL");
    let padded = 65u64 << 20;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&wal)
        .expect("open the WAL to pad it");
    file.set_len(padded)
        .expect("pad the WAL past the 64 MiB cap");
    drop(file);
    assert_eq!(file_len(&wal), padded);
    assert!(seeded.len() as u64 > 0 && padded > crate::store::wal_accounting::MAX_SCAN_BYTES);

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "an unclassifiable WAL must not be checkpointed, opened as {:?}",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("too large") && err.contains("deferred"),
        "the refusal must name the deferral: {err}"
    );
    assert_eq!(
        file_len(&wal),
        padded,
        "the oversized WAL is left in place (nothing was consumed)"
    );
    assert_eq!(
        wal_files_in(&root, "oversized.lbug.wal.corrupted.").len(),
        0,
        "a deferred refusal does not quarantine the WAL"
    );
    assert!(
        !wal_files_in(&root, "oversized.lbug.wal.unclean.").is_empty(),
        "the pre-open copy exists"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}
/// `#207`: a refusal with **residual** bytes on the active side must not let
/// `~Database()` checkpoint the replay over the WAL. This is the mutation
/// that removes `force_checkpoint_on_close=false` from
/// `release_without_checkpoint`: without it the dropped handle rotates and
/// removes `<db>.wal`, and this assertion fails.
#[tokio::test]
async fn refusal_keeps_the_active_wal_when_it_still_has_bytes() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-refusal-residual-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("residual.lbug");
    let previous_model = without_model_env();
    store_with_checkpointed_schema(&db, &root).await;

    // A fully valid active WAL: the lenient open replays it and truncates it
    // to its own end, so `post == pre > 0`.
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    for i in 0..2 {
        conn.query(&memory_row(&format!("residual-{i}")))
            .expect("seed a committed WAL-only row");
    }
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let wal = wal_of(&db);
    let ckpt = ckpt_of(&db);
    let seeded = std::fs::read(&wal).expect("read the seeded WAL");
    let pre_active = seeded.len() as u64;
    // The frozen side is unattributable: the pair verdict is `unknown`.
    let mut corrupt = seeded.clone();
    for byte in corrupt
        .iter_mut()
        .skip(WAL_HEADER_CHECKSUMMED_BYTES as usize)
    {
        *byte = 0xFF;
    }
    std::fs::write(&ckpt, &corrupt).expect("plant an unreadable frozen WAL");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "an unreadable frozen side must refuse, opened as {:?}",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("verdict `unknown`"),
        "the refusal must name the verdict: {err}"
    );
    assert_eq!(
        file_len(&wal),
        pre_active,
        "the active .wal still holds its residual bytes: a refusing arm must \
             not checkpoint over it (#207)"
    );
    assert_eq!(
        file_len(&ckpt),
        corrupt.len() as u64,
        "the frozen side is restored from its pre-open copy"
    );

    let _ = std::fs::remove_dir_all(&root);
    restore_model_env(previous_model);
}
