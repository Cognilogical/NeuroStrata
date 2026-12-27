use super::tests::{
    allow_unverified_wal_recovery, restore_model_env, restore_wal_env, without_model_env,
    WAL_ENV_LOCK,
};
use super::*;
use crate::store::wal_accounting::{scan_wal, CommitEvidence};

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

/// One `serializeWithLength` frame with a real checksum trailer.
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u64).to_ne_bytes().to_vec();
    out.extend_from_slice(payload);
    let crc = crate::store::wal_accounting::wal_checksum(&out);
    out.extend_from_slice(&crc.to_ne_bytes());
    out
}

/// A frozen WAL the *scanner* reads as committed and the *engine* cannot
/// read past its first record.
///
/// The first frame is a `COPY_TABLE_RECORD` (type 13) whose owner-name
/// length overflows the record boundary: the engine throws "Corrupted
/// wal file. Owner catalog name length overflows the record boundary."
/// (`wal_record.cpp:123`). The second frame is a `COMMIT_RECORD`, so the
/// scanner proves a committed record while the engine's `dryReplay`
/// stops at offset 0 and the frozen WAL is deleted.
fn semantic_loss_wal(header: &[u8]) -> Vec<u8> {
    let mut out = header.to_vec();
    let mut payload = vec![13u8];
    payload.extend_from_slice(&0u64.to_ne_bytes());
    payload.extend_from_slice(&u64::MAX.to_ne_bytes());
    out.extend_from_slice(&frame(&payload));
    let mut payload = vec![2u8];
    payload.extend_from_slice(&0u64.to_ne_bytes());
    out.extend_from_slice(&frame(&payload));
    out
}

/// Serializes `NEUROSTRATA_MODEL` mutation for a test's whole lifetime and
/// restores the previous value on drop, including on panic.
struct ModelEnvGuard {
    previous: Option<String>,
    _held: tokio::sync::MutexGuard<'static, ()>,
}

impl ModelEnvGuard {
    async fn acquire() -> Self {
        let held = crate::model_choice::model_env_test_lock().await;
        let previous = without_model_env();
        Self {
            previous,
            _held: held,
        }
    }
}

impl Drop for ModelEnvGuard {
    fn drop(&mut self) {
        restore_model_env(self.previous.take());
    }
}

#[tokio::test]
async fn a_semantic_early_failure_is_a_committed_loss_and_never_a_replay() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = ModelEnvGuard::acquire().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-semantic-loss-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("semantic-loss.lbug");

    // A store with a checkpointed schema, so the recovery open's
    // `has_memory_table` is true for reasons unrelated to the WAL.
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

    // A real, checksummed WAL header written by the pinned engine.
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query("CREATE (m:Memory {id: 'semantic-0', namespace: 'probe', content: 'row', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})")
            .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let seeded = std::fs::read(wal_of(&db)).expect("read the seeded WAL");
    let header = &seeded[..crate::store::wal_header::WAL_HEADER_CHECKSUMMED_BYTES as usize];
    let crafted = semantic_loss_wal(header);

    // The scanner's contract on the crafted bytes: a *proven* commit.
    let scan = scan_wal(&crafted);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
    assert!(
        scan.proved_commit(),
        "the crafted WAL must prove a committed record"
    );
    assert!(
        !scan.ended_in_checkpoint(),
        "the crafted WAL must not end in a CHECKPOINT record: that would be \
             positive evidence of a replay"
    );

    // The frozen side only: the active WAL is gone.
    std::fs::remove_file(wal_of(&db)).expect("remove the active WAL");
    std::fs::write(ckpt_of(&db), &crafted).expect("write the crafted frozen WAL");

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::for_testing(&db, 8);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "a semantic early failure must refuse, not open as {:?} (#228)",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("committed_lost"),
        "the verdict must be a committed loss: {err}"
    );
    assert!(err.contains("WAL"), "the refusal must name the WAL: {err}");
    assert!(
        !err.contains("successful replay"),
        "the refusal must never claim a replay: {err}"
    );
    assert!(
        !err.contains("Recovered by replaying"),
        "the refusal must never claim a recovery: {err}"
    );

    // The frozen WAL survives, byte for byte.
    assert_eq!(
        std::fs::read(ckpt_of(&db)).expect("read the frozen WAL"),
        crafted,
        "the frozen WAL must be restored with every pre-replay byte (#228)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_checksum_mismatch_does_not_mask_a_semantic_early_failure_on_frozen_wal() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = ModelEnvGuard::acquire().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-checksum-mismatch-semantic-loss-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("checksum-semantic-loss.lbug");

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

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query("CREATE (m:Memory {id: 'semantic-mismatch-0', namespace: 'probe', content: 'row', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})")
            .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let seeded = std::fs::read(wal_of(&db)).expect("read the seeded WAL");
    let header = &seeded[..crate::store::wal_header::WAL_HEADER_CHECKSUMMED_BYTES as usize];
    let crafted = semantic_loss_wal(header);
    std::fs::remove_file(wal_of(&db)).expect("remove the active WAL");
    std::fs::write(ckpt_of(&db), &crafted).expect("write the crafted frozen WAL");

    // Open with enable_checksums(false) against a checksummed frozen WAL so
    // the verified open fails in checkWALHeader with an enableChecksums
    // mismatch before reading the corrupt COPY_TABLE_RECORD.
    let mismatch_cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true)
        .enable_checksums(false);
    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = LadybugStore::with_system_config(&db, 8, mismatch_cfg);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok(store) => panic!(
            "an enableChecksums mismatch must not mask a bad frozen record and open as {:?} (#228)",
            store.open_provenance()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("committed_lost"),
        "the verdict must be a committed loss even after an enableChecksums mismatch: {err}"
    );
    assert_eq!(
        std::fs::read(ckpt_of(&db)).expect("read the frozen WAL"),
        crafted,
        "the frozen WAL must be restored with every pre-replay byte (#228)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A checksummed WAL header, as the pinned engine writes it: a 16-byte
/// database id, the `enableChecksums` flag, and the header's own checksum
/// (`storage/wal/wal.cpp:394-402`).
fn checksummed_header() -> Vec<u8> {
    let mut header = vec![0u8; 16];
    header.push(1u8); // `enableChecksums` = true
    let crc = crate::store::wal_accounting::wal_checksum(&header);
    header.extend_from_slice(&crc.to_ne_bytes());
    header
}

/// A frozen WAL whose walk **proves** a committed record: a `BEGIN` frame
/// and a `COMMIT` frame, both with a real checksum trailer.
fn committed_wal() -> Vec<u8> {
    let mut out = checksummed_header();
    let mut begin = vec![crate::store::wal_accounting::BEGIN_TRANSACTION_RECORD_TYPE];
    begin.extend_from_slice(&0u64.to_ne_bytes());
    out.extend_from_slice(&frame(&begin));
    let mut commit = vec![crate::store::wal_accounting::COMMIT_RECORD_TYPE];
    commit.extend_from_slice(&0u64.to_ne_bytes());
    out.extend_from_slice(&frame(&commit));
    out
}

/// `#228` IMPORTANT 1: an unrecognized engine failure is accounted for,
/// the side that lost every byte is restored, and the refusal never claims
/// a replay.
///
/// The pinned engine's *semantic* replay failure — a WAL record naming a
/// catalog entry the database does not have — is not a WAL integrity
/// failure, so the lenient replay must not run: replaying the same bytes
/// unverified fails the same way. The funnel therefore accounts for the
/// pair, restores the frozen WAL from its preserved copy, and refuses with
/// the verdict and the engine's own error.
#[test]
fn an_unrecognized_engine_failure_is_accounted_restored_and_never_replayed() {
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-unrecognized-failure-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("unrecognized-failure.lbug");

    let crafted = committed_wal();

    // The scanner's contract on the crafted bytes: a *proven* commit.
    let scan = scan_wal(&crafted);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
    assert!(
        scan.proved_commit(),
        "the crafted WAL must prove a committed record"
    );
    assert!(
        !scan.ended_in_checkpoint(),
        "the crafted WAL must not end in a CHECKPOINT record: that would be \
             positive evidence of a replay"
    );

    // The frozen side only: the active WAL is gone.
    std::fs::write(ckpt_of(&db), &crafted).expect("write the crafted frozen WAL");

    // What the funnel observed before the failed open.
    let pre = (
        observe_wal_side(&db, WalSide::Active),
        observe_wal_side(&db, WalSide::Frozen),
    );
    assert!(pre.0.pre == 0, "the active side is empty");
    assert!(pre.1.pre > 0, "the frozen side holds the crafted WAL");

    // The mandatory pair preservation the refusing arm takes.
    let preserved = preserve_wal_pair(&db).expect("preserve the WAL pair");
    assert!(
        preserved.frozen.is_some(),
        "the frozen WAL must have a preserved copy"
    );

    // The failed open removed the frozen WAL: the engine retires it when
    // it cannot apply the records.
    std::fs::remove_file(ckpt_of(&db)).expect("remove the frozen WAL");

    let err = match recover_from_wal_failure(
        &db,
        anyhow::anyhow!("Ghost does not exist in catalog."),
        &pre,
        &preserved,
    ) {
        Ok((_db, provenance)) => panic!(
            "an unrecognized failure must refuse, not open as {:?} (#228)",
            provenance
        ),
        Err(e) => e.to_string(),
    };

    assert!(
        err.contains("committed_lost"),
        "the verdict must be a committed loss: {err}"
    );
    assert!(
        err.contains("does not exist in catalog."),
        "the refusal must name the engine's own error: {err}"
    );
    assert!(
        err.contains("zero"),
        "the refusal must keep the #189 message contract: {err}"
    );
    assert!(
        !err.contains("successful replay"),
        "the refusal must never claim a replay: {err}"
    );
    assert!(
        !err.contains("Recovered by replaying"),
        "the refusal must never claim a recovery: {err}"
    );
    assert!(
        !err.contains("replayed"),
        "the refusal must never name a replay: {err}"
    );

    // The frozen WAL survives, byte for byte.
    assert_eq!(
        std::fs::read(ckpt_of(&db)).expect("read the frozen WAL"),
        crafted,
        "the frozen WAL must be restored with every pre-replay byte (#228)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Seeds a store with one committed WAL-only row and returns its real,
/// checksummed WAL header bytes.
async fn seed_committed_wal_header(
    root: &std::path::Path,
    db: &std::path::Path,
    id: &str,
) -> Vec<u8> {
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

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query(&format!(
        "CREATE (m:Memory {{id: '{id}', namespace: 'probe', content: 'row', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]}})"
    ))
    .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let seeded = std::fs::read(wal_of(db)).expect("read the seeded WAL");
    seeded[..crate::store::wal_header::WAL_HEADER_CHECKSUMMED_BYTES as usize].to_vec()
}

/// A semantic-loss WAL plus a validated truncated `BEGIN` frame: the walk
/// proves the commit and ends in `WalTail::TornTail`.
fn crafted_torn_lenient_wal(header: &[u8]) -> Vec<u8> {
    let mut out = semantic_loss_wal(header);
    out.extend_from_slice(&9u64.to_ne_bytes());
    out.push(crate::store::wal_accounting::BEGIN_TRANSACTION_RECORD_TYPE);
    out
}

/// Asserts the fixture directory holds no `.corrupted.<ts>` artifact.
fn assert_no_quarantine(root: &std::path::Path) {
    let corrupted: Vec<std::path::PathBuf> = std::fs::read_dir(root)
        .expect("read the fixture dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().contains(".corrupted."))
                .unwrap_or(false)
        })
        .collect();
    assert!(
        corrupted.is_empty(),
        "no .corrupted.<ts> quarantine artifact may be created: {corrupted:?}"
    );
}

/// `#1030` F2: a torn-tail error with `integrity_failure == false` must not
/// let a frozen proven commit turn into a replay through the old
/// pair-level applied emulation. The lenient replay fails on the corrupt
/// first record and keeps the WAL, so the funnel must refuse
/// `committed_lost` with zero quarantine.
#[tokio::test]
async fn a_torn_tail_lenient_failure_on_frozen_wal_is_a_committed_loss() {
    let _model_env = ModelEnvGuard::acquire().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-torn-lenient-frozen-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("torn-lenient-frozen.lbug");
    let header = seed_committed_wal_header(&root, &db, "torn-frozen-0").await;
    let crafted = crafted_torn_lenient_wal(&header);

    let scan = scan_wal(&crafted);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
    assert!(
        scan.proved_commit(),
        "the crafted WAL must prove a committed record"
    );
    assert_eq!(scan.tail, crate::store::wal_accounting::WalTail::TornTail);
    assert!(!scan.ended_in_checkpoint());

    std::fs::remove_file(wal_of(&db)).expect("remove the active WAL");
    std::fs::write(ckpt_of(&db), &crafted).expect("write the crafted frozen WAL");

    let pre = (
        observe_wal_side(&db, WalSide::Active),
        observe_wal_side(&db, WalSide::Frozen),
    );
    assert!(pre.0.pre == 0, "the active side is empty");
    assert_eq!(pre.1.pre, crafted.len() as u64);
    assert!(
        pre.1.scan.map(|s| s.proved_commit()).unwrap_or(false),
        "the frozen side's own scan must prove the commit"
    );
    let preserved = preserve_wal_pair(&db).expect("preserve the WAL pair");

    let torn_error = anyhow::anyhow!(
        "Reading past the end of the file '{}'",
        ckpt_of(&db).display()
    );
    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = recover_from_wal_failure(&db, torn_error, &pre, &preserved);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok((_db, provenance)) => panic!(
            "a kept proven commit after a torn-tail lenient failure must refuse, not open as {provenance:?}"
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("committed_lost"),
        "the verdict must be a committed loss: {err}"
    );
    assert!(
        !err.contains("successful replay"),
        "the refusal must never claim a replay: {err}"
    );
    assert!(
        !err.contains("Recovered by replaying"),
        "the refusal must never claim a recovery: {err}"
    );
    assert_eq!(
        std::fs::read(ckpt_of(&db)).expect("read the frozen WAL"),
        crafted,
        "the kept frozen WAL must retain every pre-replay byte (#1030)"
    );
    assert_no_quarantine(&root);

    let _ = std::fs::remove_dir_all(&root);
}

/// `#1030` F2 active-side twin: a kept active WAL whose walk proves a commit
/// and ends in a torn tail must also refuse `committed_lost` with zero
/// quarantine after the lenient replay fails.
#[tokio::test]
async fn a_torn_tail_lenient_failure_on_active_wal_is_a_committed_loss() {
    let _model_env = ModelEnvGuard::acquire().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-torn-lenient-active-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("torn-lenient-active.lbug");
    let header = seed_committed_wal_header(&root, &db, "torn-active-0").await;
    let crafted = crafted_torn_lenient_wal(&header);

    let scan = scan_wal(&crafted);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
    assert!(
        scan.proved_commit(),
        "the crafted WAL must prove a committed record"
    );
    assert_eq!(scan.tail, crate::store::wal_accounting::WalTail::TornTail);
    assert!(!scan.ended_in_checkpoint());

    std::fs::write(wal_of(&db), &crafted).expect("write the crafted active WAL");
    if ckpt_of(&db).exists() {
        std::fs::remove_file(ckpt_of(&db)).expect("remove the stale frozen WAL");
    }

    let pre = (
        observe_wal_side(&db, WalSide::Active),
        observe_wal_side(&db, WalSide::Frozen),
    );
    assert_eq!(pre.0.pre, crafted.len() as u64);
    assert!(
        pre.0.scan.map(|s| s.proved_commit()).unwrap_or(false),
        "the active side's own scan must prove the commit"
    );
    assert!(pre.1.pre == 0, "the frozen side is empty");
    let preserved = preserve_wal_pair(&db).expect("preserve the WAL pair");

    let torn_error = anyhow::anyhow!(
        "Reading past the end of the file '{}'",
        wal_of(&db).display()
    );
    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = recover_from_wal_failure(&db, torn_error, &pre, &preserved);
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok((_db, provenance)) => panic!(
            "a kept active proven commit after a torn-tail lenient failure must refuse, not open as {provenance:?}"
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("committed_lost"),
        "the verdict must be a committed loss: {err}"
    );
    assert!(
        !err.contains("successful replay"),
        "the refusal must never claim a replay: {err}"
    );
    assert_eq!(
        std::fs::read(wal_of(&db)).expect("read the active WAL"),
        crafted,
        "the kept active WAL must retain every pre-replay byte (#1030)"
    );
    assert_no_quarantine(&root);

    let _ = std::fs::remove_dir_all(&root);
}

/// A lenient replay that *failed* and kept a WAL whose scan proves a
/// commit is a committed loss, not a replay (fork #234, upstream #1030
/// Phase A).
///
/// Under lbug 0.24 the lenient replay of the semantic-loss fixture is
/// refused by the engine and the WAL is kept on disk. Survival of the
/// bytes after a *failed* replay is not evidence of a replay: the funnel
/// must refuse with `committed_lost`, leave the frozen WAL byte-exact,
/// and create no `.corrupted.<ts>` quarantine artifact. This drives
/// [`recover_from_wal_failure`] directly with the recognized integrity
/// error the verified open produced, so the funnel takes the main
/// integrity path into the lenient arm against the real engine.
#[tokio::test]
async fn a_kept_wal_after_a_failed_lenient_replay_is_a_committed_loss() {
    // Other tests set NEUROSTRATA_MODEL too; hold their lock until it is restored.
    let _model_env = ModelEnvGuard::acquire().await;
    let root = std::env::temp_dir().join(format!(
        "lbug-wal-kept-lenient-refusal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("kept-lenient-refusal.lbug");

    // A store with a checkpointed schema, so the recovery open's
    // `has_memory_table` is true for reasons unrelated to the WAL.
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

    // A real, checksummed WAL header written by the pinned engine.
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(&db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    conn.query("CREATE (m:Memory {id: 'kept-lenient-0', namespace: 'probe', content: 'row', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})")
        .expect("seed a committed WAL-only row");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let seeded = std::fs::read(wal_of(&db)).expect("read the seeded WAL");
    let header = &seeded[..crate::store::wal_header::WAL_HEADER_CHECKSUMMED_BYTES as usize];
    let crafted = semantic_loss_wal(header);

    // The scanner's contract on the crafted bytes: a *proven* commit.
    let scan = scan_wal(&crafted);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
    assert!(
        scan.proved_commit(),
        "the crafted WAL must prove a committed record"
    );
    assert!(
        !scan.ended_in_checkpoint(),
        "the crafted WAL must not end in a CHECKPOINT record: that would be \
         positive evidence of a replay"
    );

    // The frozen side only: the active WAL is gone.
    std::fs::remove_file(wal_of(&db)).expect("remove the active WAL");
    std::fs::write(ckpt_of(&db), &crafted).expect("write the crafted frozen WAL");

    // What the funnel observed before the failed open.
    let pre = (
        observe_wal_side(&db, WalSide::Active),
        observe_wal_side(&db, WalSide::Frozen),
    );
    assert!(pre.0.pre == 0, "the active side is empty");
    assert_eq!(
        pre.1.pre,
        crafted.len() as u64,
        "the frozen side holds the crafted WAL"
    );
    assert!(
        pre.1.scan.map(|s| s.proved_commit()).unwrap_or(false),
        "the frozen side's own scan must prove the commit"
    );

    // The mandatory pair preservation the refusing arm takes.
    let preserved = preserve_wal_pair(&db).expect("preserve the WAL pair");
    assert!(
        preserved.frozen.is_some(),
        "the frozen WAL must have a preserved copy"
    );

    let _wal_env_serial = WAL_ENV_LOCK.lock().await;
    let previous_wal = allow_unverified_wal_recovery();
    let result = recover_from_wal_failure(
        &db,
        anyhow::anyhow!(
            "Corrupted wal file. Owner catalog name length overflows the record boundary."
        ),
        &pre,
        &preserved,
    );
    restore_wal_env(previous_wal);
    drop(_wal_env_serial);

    let err = match result {
        Ok((_db, provenance)) => panic!(
            "a failed lenient replay that kept a proven commit must refuse, not open as {provenance:?}"
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("committed_lost"),
        "the verdict must be a committed loss: {err}"
    );
    assert!(
        !err.contains("successful replay"),
        "the refusal must never claim a replay: {err}"
    );
    assert!(
        !err.contains("Recovered by replaying"),
        "the refusal must never claim a recovery: {err}"
    );

    // The frozen WAL survives, byte for byte: it was kept, never moved,
    // and the refusal's restore set is empty for a kept side.
    assert_eq!(
        std::fs::read(ckpt_of(&db)).expect("read the frozen WAL"),
        crafted,
        "the kept frozen WAL must retain every pre-replay byte (#228)"
    );

    // No quarantine artifact: a refusal never renames the WAL aside.
    let corrupted: Vec<std::path::PathBuf> = std::fs::read_dir(&root)
        .expect("read the fixture dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().contains(".corrupted."))
                .unwrap_or(false)
        })
        .collect();
    assert!(
        corrupted.is_empty(),
        "no .corrupted.<ts> quarantine artifact may be created: {corrupted:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
