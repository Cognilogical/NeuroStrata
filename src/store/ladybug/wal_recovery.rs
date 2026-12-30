use super::{
    LAST_RECOVERY_ARM, LadybugStore, OpenProvenance, WalSide, current_store_bytes_at,
    verifying_config, verifying_config_for, wal_pair_sizes, with_store_limits_at,
};
use anyhow::Result;
use lbug::{Connection, Database, SystemConfig};
use std::path::PathBuf;

/// Reads at most the first 25 bytes of a WAL and hands them to the header rule.
fn read_wal_header_probe(path: &std::path::Path) -> crate::store::wal_header::HeaderProbe {
    use crate::store::wal_header::HeaderProbe;
    use std::io::Read;

    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return HeaderProbe::ABSENT,
    };
    let cap = crate::store::wal_header::WAL_HEADER_CHECKSUMMED_BYTES as usize;
    let mut buf = [0u8; 25];
    let mut filled = 0usize;
    while filled < cap {
        match file.read(&mut buf[filled..cap]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return HeaderProbe::ABSENT,
        }
    }
    HeaderProbe::from_bytes(&buf[..filled])
}

/// The `enable_checksums` value [`unverified_replay_config_for`] uses.
///
/// `#207` BC-3: the flag lives at byte 16, so a 17-byte checksums-off WAL is
/// enough; 25 bytes are required only when the flag says checksums are on. The
/// old reader asked `read_exact(&mut [0u8; 25])` and defaulted to `true` on any
/// short read, which replayed a 17-24-byte checksums-off WAL as checksums-on and
/// discarded every record. A 0-byte active `.wal` no longer hides a frozen
/// `.wal.checkpoint`.
///
/// A conflict falls back to checksums-on (fail closed); the recovery pre-flight
/// refuses such a pair before a replay reads it.
pub(super) fn unverified_replay_checksums_for(local_path: &std::path::Path) -> bool {
    use crate::store::wal_header::{HeaderSource, select_header_source};

    let active = read_wal_header_probe(&WalSide::Active.path(local_path));
    let frozen = read_wal_header_probe(&WalSide::Frozen.path(local_path));
    match select_header_source(active, frozen) {
        HeaderSource::Single { checksums, .. } => checksums,
        HeaderSource::None | HeaderSource::Conflict(_) => true,
    }
}

/// Replay configuration for [`RecoveryArmId::ChecksumMismatchReplay`]: matches
/// the WAL header's `enableChecksums` flag while keeping
/// `throw_on_wal_replay_failure(true)` so any record-level corruption or
/// semantic deserialization failure hidden behind the initial `checkWALHeader`
/// mismatch still surfaces before a lenient retry can consume a frozen WAL.
fn wal_header_checksums_config_for(local_path: &std::path::Path) -> SystemConfig {
    with_store_limits_at(
        SystemConfig::default()
            .throw_on_wal_replay_failure(true)
            .enable_checksums(unverified_replay_checksums_for(local_path)),
        current_store_bytes_at(local_path),
    )
}

/// Lenient WAL replay configuration that matches the WAL header's
/// `enableChecksums` flag (byte 16 of the header) while setting
/// `throw_on_wal_replay_failure(false)` so `WALReplayer::dryReplay` replays
/// every valid committed prefix record and truncates only a corrupted tail
/// (`#189`). Using `enable_checksums(false)` on a checksummed WAL causes the
/// engine's `Deserializer` to mis-parse the 8-byte checksum framing after the
/// header and discard every record.
fn unverified_replay_config_for(local_path: &std::path::Path) -> SystemConfig {
    with_store_limits_at(
        SystemConfig::default()
            .throw_on_wal_replay_failure(false)
            .enable_checksums(unverified_replay_checksums_for(local_path)),
        current_store_bytes_at(local_path),
    )
}

/// The precedence rule for the two WAL knobs, factored out of
/// [`strict_wal_verification`] so it can be unit-tested without touching
/// this process's environment (`#82`). `NEUROSTRATA_STRICT_WAL` is
/// evaluated first: strictness is the fail-closed setting, so an explicit
/// `1` wins even over `NEUROSTRATA_ALLOW_UNVERIFIED_WAL=1` — with a
/// warning, because an operator who set both is telling two stories.
pub(super) fn strict_wal_verification_from(
    strict: Option<&str>,
    allow_unverified: Option<&str>,
) -> bool {
    if strict == Some("1") {
        if allow_unverified == Some("1") {
            crate::util::stderr_line(format_args!(
                "WARN: both NEUROSTRATA_STRICT_WAL=1 and NEUROSTRATA_ALLOW_UNVERIFIED_WAL=1 are set; NEUROSTRATA_STRICT_WAL=1 takes precedence (failing closed)."
            ));
        }
        return true;
    }
    if strict == Some("0") {
        return false;
    }
    if allow_unverified == Some("1") {
        return false;
    }
    true
}

/// Fail closed by default: an unauthenticated WAL is refused rather than
/// replayed. Set `NEUROSTRATA_STRICT_WAL=0` (or `NEUROSTRATA_ALLOW_UNVERIFIED_WAL=1`)
/// to opt into the legacy unverified recovery path. The default is strict so a
/// corrupt or tampered WAL is investigated, not silently recovered.
fn strict_wal_verification() -> bool {
    strict_wal_verification_from(
        std::env::var("NEUROSTRATA_STRICT_WAL").ok().as_deref(),
        std::env::var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL")
            .ok()
            .as_deref(),
    )
}

fn is_wal_integrity_failure(err: &str) -> bool {
    err.contains("Checksum verification failed")
        || err.contains("Corrupted wal file")
        || err.contains("invalid WAL record type")
}

/// The engine's *semantic* WAL-replay failure (`#228`).
///
/// The pinned engine throws a catalog error when a WAL record names a catalog
/// entry the database does not have: `CatalogSet::validateExistNoLock` raises
/// `"<name> does not exist in catalog."` (`catalog_set.cpp:362`), and
/// `Catalog::getTableCatalogEntry` raises the same text
/// (`catalog.cpp:149`). Such a replay is *semantic*: the bytes are intact and
/// the engine refuses to apply them.
///
/// The shape is the pinned engine's own message, not a guess. The funnel uses
/// it only to *name* the failure in the refusal: the accounting and the
/// refusal do not depend on the label, so a semantic failure and any other
/// unrecognized failure are treated the same way — accounted, restored,
/// refused. A semantic failure never reaches the lenient replay: replaying
/// the same bytes unverified would fail the same way.
fn is_wal_semantic_failure(err: &str) -> bool {
    err.contains("does not exist in catalog.")
}

fn sha256_regular_file(path: &std::path::Path) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().into())
}

pub(crate) fn copy_regular_file_create_new_0600(
    src: &std::path::Path,
    dst: &std::path::Path,
) -> std::io::Result<u64> {
    let src_meta = std::fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to copy non-regular or symlink snapshot/WAL source {:?}",
                src
            ),
        ));
    }
    if let Ok(dst_meta) = std::fs::symlink_metadata(dst) {
        if dst_meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("refusing to write through symlink destination {:?}", dst),
            ));
        }
    }

    #[cfg(unix)]
    let mut reader = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(src)?
    };
    #[cfg(not(unix))]
    let mut reader = std::fs::File::open(src)?;

    #[cfg(unix)]
    let mut writer = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dst)?
    };
    #[cfg(not(unix))]
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;

    let copied = std::io::copy(&mut reader, &mut writer)?;
    // The staged copy is installed by a later rename, so its bytes must reach
    // the filesystem before this handle closes (J-12): a crash after the
    // rename must not leave a member whose tail never landed.
    writer.sync_all()?;
    Ok(copied)
}

/// Restores one preserved WAL side over `<db>.wal` / `<db>.wal.checkpoint`
/// under the same hardened rules as preservation (`#212`).
///
/// Unlike [`copy_regular_file_create_new_0600`] the destination normally
/// exists — replacing it is the point of a restore — so it is opened with
/// `create|truncate` rather than `create_new`. Everything else matches: a
/// symlinked or non-regular source is refused, a **symlinked destination is
/// refused and never written through** (this is the `#212a` residual
/// `std::fs::copy` left open), and the destination is opened `O_NOFOLLOW`
/// with mode `0600` so a link swapped in before the open fails with `ELOOP`
/// instead of redirecting the restore. The pre-open `symlink_metadata` check
/// names the refusal; `O_NOFOLLOW` closes the final-component window that
/// remains between that check and the open.
///
/// The mode on `create` applies only to a *new* file, so an existing target
/// is tightened explicitly — `writer.set_permissions(0600)` on the open
/// handle, before the sync — because a restore must not leave the WAL at
/// whatever mode the file it replaced had. Doing it on the handle rather than
/// by path keeps the chmod and the write on one inode.
pub(super) fn restore_regular_file_no_follow(
    src: &std::path::Path,
    dst: &std::path::Path,
) -> std::io::Result<u64> {
    let src_meta = std::fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to restore from non-regular or symlink source {src:?}"),
        ));
    }
    if let Ok(dst_meta) = std::fs::symlink_metadata(dst) {
        if dst_meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to restore through symlink destination {dst:?}"),
            ));
        }
    }

    #[cfg(unix)]
    let mut reader = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(src)?
    };
    #[cfg(not(unix))]
    let mut reader = std::fs::File::open(src)?;

    #[cfg(unix)]
    let mut writer = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dst)?
    };
    #[cfg(not(unix))]
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;

    let copied = std::io::copy(&mut reader, &mut writer)?;
    // `create` granted 0600 only because the file did not exist; an existing
    // target keeps the mode it had. Tighten the mode on the open handle
    // (fchmod) before the bytes are declared durable: no path lookup, so no
    // window in which the path names a different inode than the one written
    // (#212).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        writer.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    writer.sync_all()?;
    Ok(copied)
}

fn allocate_wal_artifact_path(wal_file: &std::path::Path, kind: &str) -> std::path::PathBuf {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for seq in 0..1000u32 {
        let mut candidate_os = wal_file.to_path_buf().into_os_string();
        if seq == 0 {
            candidate_os.push(format!(".{kind}.{timestamp}"));
        } else {
            candidate_os.push(format!(".{kind}.{timestamp}.{seq}"));
        }
        let candidate = std::path::PathBuf::from(candidate_os);
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut fallback_os = wal_file.to_path_buf().into_os_string();
    fallback_os.push(format!(".{kind}.{timestamp}.{nanos}"));
    std::path::PathBuf::from(fallback_os)
}

/// Both preserved copies of a WAL pair (`#207` B8). A refusing arm restores
/// only the sides it needs from here; both are recorded so the operator message
/// can name them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PreservedPair {
    pub(super) active: Option<std::path::PathBuf>,
    pub(super) frozen: Option<std::path::PathBuf>,
}

impl PreservedPair {
    pub(super) fn get(&self, side: WalSide) -> Option<&std::path::PathBuf> {
        match side {
            WalSide::Active => self.active.as_ref(),
            WalSide::Frozen => self.frozen.as_ref(),
        }
    }
}

/// Copies one WAL side aside with the hardened primitive (`create_new`, `0600`,
/// `O_NOFOLLOW`).
///
/// A missing or empty file is `Ok(None)`. A non-regular or symlinked WAL is a
/// hard error rather than a silent skip, and an identical existing artifact is
/// reused (repeated strict-refusal startups must not grow a copy per second,
/// `#193`).
fn preserve_wal_side(
    local_path: &std::path::Path,
    side: WalSide,
) -> std::io::Result<Option<std::path::PathBuf>> {
    let wal_file = side.path(local_path);
    let meta = match std::fs::symlink_metadata(&wal_file) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to preserve non-regular or symlink WAL {:?}",
                wal_file
            ),
        ));
    }
    if meta.len() == 0 {
        return Ok(None);
    }

    let marker = side.artifact_marker();
    let existing = crate::storage::snapshot::list_wal_recovery_artifacts(local_path);
    for (candidate, _, _) in existing.iter().filter(|(p, _, _)| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().contains(marker))
    }) {
        if let (Some(src_hash), Some(prev_hash)) = (
            sha256_regular_file(&wal_file),
            sha256_regular_file(candidate),
        ) {
            if src_hash == prev_hash {
                return Ok(Some(candidate.clone()));
            }
        }
    }

    let copy_file = allocate_wal_artifact_path(&wal_file, "unclean");
    copy_regular_file_create_new_0600(&wal_file, &copy_file)?;
    Ok(Some(copy_file))
}

/// Why a pair preservation stopped, plus every copy that was still made.
///
/// A partial result must never be thrown away: the copy of the side that did
/// succeed is the only evidence a later refusal can restore from.
#[derive(Debug)]
pub(super) struct PairPreserveFailure {
    source: anyhow::Error,
    failed_path: std::path::PathBuf,
    preserved: PreservedPair,
}

impl std::fmt::Display for PairPreserveFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "could not preserve {}: {}",
            self.failed_path.display(),
            self.source
        )?;
        let kept: Vec<String> = [
            ("active", self.preserved.active.as_ref()),
            ("frozen", self.preserved.frozen.as_ref()),
        ]
        .into_iter()
        .filter_map(|(label, path)| {
            path.map(|p| format!("the {label} copy was kept at {}", p.display()))
        })
        .collect();
        if kept.is_empty() {
            write!(f, "; no copy could be kept")
        } else {
            write!(f, "; {}", kept.join("; "))
        }
    }
}

impl std::error::Error for PairPreserveFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Mandatory preservation for a refusing arm (`#207` B8).
///
/// Returns **both** preserved paths, or [`PairPreserveFailure`] carrying the
/// error *and* the copies already made. The caller must stop before the first
/// engine open on failure: continuing would let a replay empty a WAL whose only
/// backup is the partial copy.
pub(super) fn preserve_wal_pair(
    local_path: &std::path::Path,
) -> std::result::Result<PreservedPair, PairPreserveFailure> {
    let mut preserved = PreservedPair::default();
    for side in [WalSide::Active, WalSide::Frozen] {
        let path = side.path(local_path);
        let copy = match preserve_wal_side(local_path, side) {
            Ok(copy) => copy,
            Err(e) => {
                // No pruning here: the partial copies are evidence.
                return Err(PairPreserveFailure {
                    source: e.into(),
                    failed_path: path,
                    preserved,
                });
            }
        };
        match side {
            WalSide::Active => preserved.active = copy,
            WalSide::Frozen => preserved.frozen = copy,
        }
    }
    let keep = LadybugStore::configured_snapshot_retention_count();
    // The copies just recorded are the evidence a refusal restores from, so
    // retention must never delete one of them: with `keep = 1` and both sides
    // non-empty, the mtime sort would otherwise drop the older of the two
    // (#207 P1).
    let protect: Vec<std::path::PathBuf> = [preserved.active.as_ref(), preserved.frozen.as_ref()]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    let _ =
        crate::storage::snapshot::prune_wal_recovery_artifacts_except(local_path, keep, &protect);
    Ok(preserved)
}

/// Reads at most `cap` bytes of a WAL side. Never slurps a huge file.
fn read_wal_prefix(path: &std::path::Path, cap: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(cap as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// The pre-open observation of one WAL side (`#207`).
///
/// `pre` is the *true* file size; the scan sees at most
/// `MAX_SCAN_BYTES + 1` bytes so an oversized WAL is detected without reading
/// it whole.
pub(super) fn observe_wal_side(
    local_path: &std::path::Path,
    side: WalSide,
) -> crate::store::wal_accounting::SideObservation {
    use crate::store::wal_accounting::{MAX_SCAN_BYTES, SideObservation, scan_wal_with_cap};

    let path = side.path(local_path);
    let pre = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if pre == 0 {
        return SideObservation::empty();
    }
    let scan = match read_wal_prefix(&path, MAX_SCAN_BYTES as usize + 1) {
        Ok(bytes) => Some(scan_wal_with_cap(&bytes, MAX_SCAN_BYTES)),
        Err(e) => {
            crate::util::stderr_line(format_args!(
                "WARNING: could not read the write-ahead log at {:?} for accounting: {e}",
                path
            ));
            None
        }
    };
    SideObservation {
        pre,
        bytes_scanned: pre.min(MAX_SCAN_BYTES + 1),
        scan,
        ..SideObservation::empty()
    }
}

fn wal_side_set(side: WalSide) -> crate::store::wal_accounting::SideSet {
    match side {
        WalSide::Active => crate::store::wal_accounting::SideSet::ACTIVE,
        WalSide::Frozen => crate::store::wal_accounting::SideSet::FROZEN,
    }
}

fn wal_side_label(side: WalSide) -> &'static str {
    match side {
        WalSide::Active => "active",
        WalSide::Frozen => "frozen",
    }
}

/// Refuses before any engine call when the pair's headers cannot be served by
/// one `enable_checksums` setting (`#207` B7). No WAL at all is fine.
pub(super) fn preflight_wal_headers(local_path: &std::path::Path) -> Result<()> {
    use crate::store::wal_header::{HeaderConflict, HeaderSource, select_header_source};

    let active = read_wal_header_probe(&WalSide::Active.path(local_path));
    let frozen = read_wal_header_probe(&WalSide::Frozen.path(local_path));
    match select_header_source(active, frozen) {
        HeaderSource::Single { .. } | HeaderSource::None => Ok(()),
        HeaderSource::Conflict(HeaderConflict::ChecksumsDisagree) => Err(anyhow::anyhow!(
            "Refusing to open: the active .wal and the frozen .wal.checkpoint disagree about enableChecksums, so no single WAL configuration can replay both. Both files are left in place for inspection. See docs/runbooks/wal-recovery.md. [accounting: unknown]"
        )),
        HeaderSource::Conflict(HeaderConflict::NoUsableHeader) => Err(anyhow::anyhow!(
            "Refusing to open: a write-ahead log (WAL) is present but carries no usable header ({} bytes for .wal, {} bytes for .wal.checkpoint). The bytes are left in place for inspection. See docs/runbooks/wal-recovery.md. [accounting: unknown]",
            active.bytes,
            frozen.bytes
        )),
    }
}

/// Attributes a `verifyDatabaseID` failure to the side it names.
///
/// Only the exact phrase the engine uses for the record-replay check
/// (`Database ID for temporary file '…' does not match the current database`,
/// `storage/file_db_id_utils.cpp:4-17`) is accepted. The checkpoint-bundle
/// message (`… does not match the Database ID`) is a different failure with
/// different stakes and stays a refusal.
fn foreign_side_from_error(err_msg: &str, local_path: &std::path::Path) -> Option<WalSide> {
    if !err_msg.contains("does not match the current database") {
        return None;
    }
    let quoted_frozen = format!("'{}'", WalSide::Frozen.path(local_path).display());
    let quoted_active = format!("'{}'", WalSide::Active.path(local_path).display());
    if err_msg.contains(&quoted_frozen) {
        return Some(WalSide::Frozen);
    }
    if err_msg.contains(&quoted_active) {
        return Some(WalSide::Active);
    }
    // The engine may spell the path differently; fall back to the longest
    // suffix first so `.wal.checkpoint` is never read as `.wal`.
    if err_msg.contains(".wal.checkpoint") {
        Some(WalSide::Frozen)
    } else if err_msg.contains(".wal") {
        Some(WalSide::Active)
    } else {
        None
    }
}

/// The side a torn-tail error names, if the pre-open scan shows a *validated*
/// torn tail there (`#207` B9). "Reading past the end of the file" is also
/// raised for the DB and shadow files, so the message must name the WAL.
fn torn_tail_side(
    err_msg: &str,
    local_path: &std::path::Path,
    pre: &(
        crate::store::wal_accounting::SideObservation,
        crate::store::wal_accounting::SideObservation,
    ),
) -> Option<WalSide> {
    use crate::store::wal_accounting::WalTail;
    use crate::store::wal_header::HeaderRead;

    let names = |side: WalSide| crate::paths::text_names_path(err_msg, &side.path(local_path));
    let side = if names(WalSide::Frozen) {
        WalSide::Frozen
    } else if names(WalSide::Active) {
        WalSide::Active
    } else {
        return None;
    };
    let observation = match side {
        WalSide::Active => pre.0,
        WalSide::Frozen => pre.1,
    };
    let scan = observation.scan?;
    if matches!(scan.header, HeaderRead::Readable { .. })
        && matches!(scan.tail, WalTail::TornTail)
        && !scan.oversized
    {
        Some(side)
    } else {
        None
    }
}

/// Which sides lost all their bytes and may be restored from the preserved copy.
fn sides_to_restore(
    pre: &(
        crate::store::wal_accounting::SideObservation,
        crate::store::wal_accounting::SideObservation,
    ),
    post: (u64, u64),
) -> crate::store::wal_accounting::SideSet {
    use crate::store::wal_accounting::SideSet;

    let mut out = SideSet::EMPTY;
    if pre.0.pre > 0 && post.0 == 0 {
        out = out.union(SideSet::ACTIVE);
    }
    if pre.1.pre > 0 && post.1 == 0 {
        out = out.union(SideSet::FROZEN);
    }
    out
}

/// Builds the pair observation: the pre-replay scan, the post-open sizes, and
/// the two facts only the arm knows (foreignness, consumption).
pub(super) fn pair_observation(
    pre: &(
        crate::store::wal_accounting::SideObservation,
        crate::store::wal_accounting::SideObservation,
    ),
    post: (u64, u64),
    foreign: crate::store::wal_accounting::SideSet,
) -> crate::store::wal_accounting::WalPairObservation {
    use crate::store::wal_accounting::{SideObservation, SideSet, WalPairObservation};

    WalPairObservation::new(
        SideObservation {
            post: post.0,
            foreign: foreign.contains(SideSet::ACTIVE),
            ..pre.0
        },
        SideObservation {
            post: post.1,
            foreign: foreign.contains(SideSet::FROZEN),
            ..pre.1
        },
    )
}

/// Renames one WAL side to `<wal>.corrupted.<ts>` with `0600` permissions and
/// says what was set aside. Missing file -> `Ok(None)`.
pub(super) fn quarantine_wal_side(
    local_path: &std::path::Path,
    side: WalSide,
    foreign: bool,
) -> Result<Option<QuarantinedSide>> {
    let target = side.path(local_path);
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(anyhow::anyhow!(
                "Recovery failed: could not stat the unreadable WAL {:?}: {e}",
                target
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(anyhow::anyhow!(
            "Recovery failed: refusing to move non-regular or symlink WAL {:?}",
            target
        ));
    }
    let dropped_bytes = meta.len();
    let corrupted_file = allocate_wal_artifact_path(&target, "corrupted");
    std::fs::rename(&target, &corrupted_file).map_err(|e| {
        anyhow::anyhow!("Recovery failed: could not move the unreadable WAL file: {e}")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&corrupted_file, std::fs::Permissions::from_mode(0o600));
    }
    let message = quarantine_message(foreign, &target, dropped_bytes, &corrupted_file);
    Ok(Some(QuarantinedSide {
        artifact: corrupted_file,
        message,
    }))
}

/// One side set aside by arm D. The message is returned rather than printed so a
/// test can assert the attribution branch without a stderr sink.
pub(super) struct QuarantinedSide {
    #[allow(dead_code)] // read by tests; the caller prints `message`
    pub(super) artifact: PathBuf,
    pub(super) message: String,
}

/// Whether a quarantine starts from a foreign attribution. Only a side the
/// engine named with `verifyDatabaseID` is foreign; a same-database WAL that
/// merely cannot be replayed keeps the discard wording.
pub(super) fn quarantine_is_foreign(foreign: &crate::store::wal_accounting::SideSet) -> bool {
    !foreign.is_empty()
}

/// What the quarantine message must say. A foreign WAL is not this store's data;
/// a same-database WAL that merely cannot be replayed *is*, and the message must
/// not tell the operator otherwise.
pub(super) fn quarantine_message(
    foreign: bool,
    target: &std::path::Path,
    dropped_bytes: u64,
    corrupted: &std::path::Path,
) -> String {
    if foreign {
        format!(
            "ERROR: the write-ahead log at {:?} was set aside as foreign: the engine reports a different database id ({} bytes kept at {:?}). Nothing was deleted. If this store's own WAL was misattributed, restore it from that artifact.",
            target, dropped_bytes, corrupted
        )
    } else {
        format!(
            "ERROR: DATA LOSS. {} bytes of un-checkpointed writes could not be replayed even unverified, and were discarded to reopen the database. They were kept at {:?} -- do not delete it if those writes mattered.",
            dropped_bytes, corrupted
        )
    }
}

/// The arm-D target when the engine did not name a foreign side: the active
/// WAL if it exists, else the frozen one.
fn arm_d_target(local_path: &std::path::Path) -> crate::store::wal_accounting::SideSet {
    use crate::store::wal_accounting::SideSet;

    for side in [WalSide::Active, WalSide::Frozen] {
        if side.path(local_path).exists() {
            return wal_side_set(side);
        }
    }
    SideSet::EMPTY
}

/// Quarantines the given sides, then reopens verified. If the reopen fails on
/// another foreign side, that side is quarantined too (at most two rounds).
fn open_after_quarantine(
    local_path: &std::path::Path,
    initial: crate::store::wal_accounting::SideSet,
    initial_foreign: bool,
) -> Result<Database> {
    let mut pending = initial;
    let mut pending_foreign = initial_foreign;
    let mut quarantined: Vec<std::path::PathBuf> = Vec::new();
    for attempt in 0..3 {
        let mut moved = false;
        for side in [WalSide::Active, WalSide::Frozen] {
            if pending.contains(wal_side_set(side)) {
                if let Some(set_aside) = quarantine_wal_side(local_path, side, pending_foreign)? {
                    crate::util::stderr_line(format_args!("{}", set_aside.message));
                    quarantined.push(set_aside.artifact);
                    moved = true;
                }
            }
        }
        if !moved && attempt > 0 {
            break;
        }
        match run_recovery_arm(
            RecoveryArmId::QuarantineReopen,
            &ArmRequest {
                local_path,
                initial_config: None,
            },
        ) {
            Ok(db) => {
                // Same rule as `preserve_wal_pair`: the artifacts this arm just
                // wrote are the operator's only copy, so they are exempt.
                let keep = LadybugStore::configured_snapshot_retention_count();
                let _ = crate::storage::snapshot::prune_wal_recovery_artifacts_except(
                    local_path,
                    keep,
                    &quarantined,
                );
                return Ok(db);
            }
            Err(e) => {
                let msg = e.to_string();
                if let Some(side) = foreign_side_from_error(&msg, local_path) {
                    if pending.contains(wal_side_set(side)) {
                        break;
                    }
                    // A side the engine names on the retry is foreign by
                    // definition, whatever the initial attribution was.
                    pending = wal_side_set(side);
                    pending_foreign = true;
                    continue;
                }
                return Err(e);
            }
        }
    }
    Err(anyhow::anyhow!(
        "Recovery failed: the write-ahead log still does not belong to this database after quarantine."
    ))
}

/// Runs the post-recovery `CHECKPOINT` on the lenient handle.
///
/// Takes the handle by value and returns it on success, so the failure
/// path owns the release decision: when the `CHECKPOINT` fails, the
/// handle is released through [`release_handle`] — dropped only when
/// `force_checkpoint_on_close=false` is known to have been applied,
/// leaked otherwise — instead of being dropped by the caller with the
/// flag's result discarded (`#207` C5, second call site).
/// The checkpoint outcome is also persisted to the store-state sidecar
/// (`#212`), so a fresh process reports the last real checkpoint.
fn run_recovery_checkpoint(
    local_path: &std::path::Path,
    unverified_db: Database,
) -> Result<Database> {
    let ckpt_started = std::time::Instant::now();
    run_recovery_checkpoint_with(
        unverified_db,
        |conn| {
            let ckpt_res = conn.query("CHECKPOINT;");
            crate::storage::snapshot::record_checkpoint_outcome(
                local_path,
                ckpt_started.elapsed().as_millis() as u64,
                ckpt_res.is_ok(),
            );
            ckpt_res.map(|_| ()).map_err(|e| e.to_string())
        },
        |conn| conn.query("CALL force_checkpoint_on_close=false").is_ok(),
    )
}

/// The testable core of [`run_recovery_checkpoint`]: the checkpoint and
/// flag operations are injected so a test can drive a `CHECKPOINT`
/// failure deterministically (a real engine failure cannot be forced
/// reliably), in the style of [`release_handle`]'s own tests.
pub(super) fn run_recovery_checkpoint_with(
    unverified_db: Database,
    checkpoint: impl FnOnce(&Connection) -> std::result::Result<(), String>,
    apply_flag: impl FnOnce(&Connection) -> bool,
) -> Result<Database> {
    // The connection borrows the handle, so the checkpoint outcome is
    // computed in a scope that ends before the handle can move.
    enum CheckpointStep {
        OpenFailed(String),
        Done(std::result::Result<(), String>),
    }
    let step = match Connection::new(&unverified_db) {
        Ok(conn) => {
            let ckpt_res = checkpoint(&conn);
            drop(conn);
            CheckpointStep::Done(ckpt_res)
        }
        Err(e) => CheckpointStep::OpenFailed(e.to_string()),
    };
    match step {
        CheckpointStep::OpenFailed(e) => {
            // No connection, no checkpoint — and no known flag either:
            // the handle leaves through the same release discipline.
            release_handle(unverified_db, apply_flag);
            Err(anyhow::anyhow!(
                "Failed to open connection for post-recovery CHECKPOINT: {e}"
            ))
        }
        CheckpointStep::Done(Ok(())) => Ok(unverified_db),
        CheckpointStep::Done(Err(e)) => {
            release_handle(unverified_db, apply_flag);
            Err(anyhow::anyhow!("WAL recovery CHECKPOINT failed: {e}"))
        }
    }
}

/// Drops a lenient handle without letting `~Database()` checkpoint over the
/// WAL being preserved.
///
/// `force_checkpoint_on_close` is the only supported switch and it needs a
/// connection. If that connection cannot be opened, the handle is leaked: a
/// leaked lock is recoverable, a checkpoint over the preserved bytes is not.
#[cfg(test)]
pub(super) static LEAKED_RECOVERY_HANDLES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Serializes the tests that read `LEAKED_RECOVERY_HANDLES`: the counter is
/// process-global, so a concurrent leak from another flag-discipline test used
/// to race the drop-side assertions under full-suite parallelism.
#[cfg(test)]
pub(super) static RECOVERY_HANDLE_FLAG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Drops a lenient handle only when `force_checkpoint_on_close=false` is known
/// to have been applied; otherwise the handle is leaked, because `~Database()`
/// would checkpoint over the WAL a refusal is trying to preserve.
///
/// The query result matters: ignoring it would make a failed `CALL` look like a
/// successful one and drop the handle anyway (`#207` C5).
pub(super) fn release_handle(
    unverified_db: Database,
    apply_flag: impl FnOnce(&Connection) -> bool,
) {
    let applied = match Connection::new(&unverified_db) {
        Ok(conn) => {
            let applied = apply_flag(&conn);
            drop(conn);
            applied
        }
        Err(e) => {
            crate::util::stderr_line(format_args!(
                "WARNING: could not open a connection to disable checkpoint-on-close ({e})."
            ));
            false
        }
    };
    if !applied {
        crate::util::stderr_line(format_args!(
            "WARNING: could not disable checkpoint-on-close; leaking the recovery handle so ~Database() cannot checkpoint over the preserved WAL (#207)."
        ));
        #[cfg(test)]
        LEAKED_RECOVERY_HANDLES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::mem::forget(unverified_db);
    }
}

fn release_without_checkpoint(unverified_db: Database) {
    release_handle(unverified_db, |conn| {
        conn.query("CALL force_checkpoint_on_close=false").is_ok()
    });
}

/// The strict-mode refusal, unchanged in substance plus the accounting slug.
fn strict_wal_refusal(
    err_msg: &str,
    checksum_mismatch: bool,
    integrity_failure: bool,
    verdict: crate::store::wal_accounting::WalAccounting,
) -> anyhow::Error {
    let slug = verdict.slug();
    if checksum_mismatch {
        anyhow::anyhow!(
            "Refusing to open: DB checksum config mismatch ({}) with a write-ahead log present under strict WAL verification. To open without checksum verification, set NEUROSTRATA_STRICT_WAL=0 (or NEUROSTRATA_ALLOW_UNVERIFIED_WAL=1). See docs/runbooks/wal-recovery.md. [accounting: {slug}]",
            err_msg
        )
    } else if integrity_failure {
        anyhow::anyhow!(
            "Refusing to open: the write-ahead log did not verify. The log has been left in place for inspection. To recover the writes without verification, set NEUROSTRATA_STRICT_WAL=0 (or NEUROSTRATA_ALLOW_UNVERIFIED_WAL=1). See docs/runbooks/wal-recovery.md. [accounting: {slug}]"
        )
    } else {
        anyhow::anyhow!("Refusing to open: {} [accounting: {slug}]", err_msg)
    }
}

/// The refusal headline for a verdict (`#228`).
///
/// The headline names the WAL and says *which* claim failed: a proven loss of
/// committed records is not a replay that merely could not be verified, and
/// the operator must be able to tell the two apart. The `#189` contract (the
/// word `zero`) and the `#207` contract (the literal `WAL`) hold for every
/// headline.
fn refusal_headline(verdict: &crate::store::wal_accounting::WalAccounting) -> &'static str {
    use crate::store::wal_accounting::WalAccounting;

    match verdict {
        WalAccounting::CommittedLost { .. } => {
            "Refusing to open: the WAL held committed records that the replay did not apply, so the engine removed the WAL with zero committed records recovered"
        }
        WalAccounting::Unknown { .. } => {
            "Refusing to open: the WAL's replay could not be verified, so it is unknown whether a committed record was applied; the accounting cannot prove the replay recovered zero committed records"
        }
        _ => {
            "Unverified WAL replay recovered zero committed records where the write-ahead log accounting cannot prove the replay was empty"
        }
    }
}

/// Restores the sides that lost every byte from their preserved copies.
///
/// Returns what was restored and what could not be restored, so every refusal
/// names the preserved bytes (`#207`).
fn restore_lost_sides(
    local_path: &std::path::Path,
    restore: crate::store::wal_accounting::SideSet,
    preserved: &PreservedPair,
) -> (Vec<String>, Vec<String>) {
    let mut restored = Vec::new();
    let mut unrestored = Vec::new();
    for side in [WalSide::Active, WalSide::Frozen] {
        if !restore.contains(wal_side_set(side)) {
            continue;
        }
        let label = wal_side_label(side);
        match preserved.get(side) {
            Some(copy) => {
                let target = side.path(local_path);
                match restore_regular_file_no_follow(copy, &target) {
                    Ok(_) => restored.push(format!(
                        "the {label} WAL was restored from {}",
                        copy.display()
                    )),
                    Err(e) => unrestored.push(format!(
                        "the {label} WAL could not be restored ({e}); its bytes are at {}",
                        copy.display()
                    )),
                }
            }
            None => unrestored.push(format!("the {label} WAL has no preserved copy")),
        }
    }
    (restored, unrestored)
}

/// The preservation tail every refusal carries: what was restored, where the
/// preserved copies are, and where to read more (`#207`).
fn preservation_tail(
    restored: &[String],
    unrestored: &[String],
    preserved: &PreservedPair,
    local_path: &std::path::Path,
) -> String {
    let preserved_display = preserved
        .active
        .as_ref()
        .or(preserved.frozen.as_ref())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| format!("{}.wal.unclean.<none>", local_path.display()));
    let preservation_note = format!(
        "preserved copies: active {}, frozen {}",
        preserved
            .active
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<none>".to_string()),
        preserved
            .frozen
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<none>".to_string())
    );

    let mut tail = String::new();
    if !restored.is_empty() {
        tail.push(' ');
        tail.push_str(&restored.join("; "));
        tail.push('.');
    }
    if !unrestored.is_empty() {
        tail.push(' ');
        tail.push_str(&unrestored.join("; "));
        tail.push('.');
    }
    tail.push_str(&format!(" {preservation_note}."));
    tail.push_str(&format!(" Preserved WAL copy: {preserved_display}."));
    tail.push_str(" See docs/runbooks/wal-recovery.md.");
    tail
}

/// Refuses with the accounting verdict, restores the sides that lost every
/// byte, and keeps the `#189` message contract (the word `zero`, the real
/// preserved path).
pub(super) fn wal_refusal(
    local_path: &std::path::Path,
    verdict: crate::store::wal_accounting::WalAccounting,
    pre: &(
        crate::store::wal_accounting::SideObservation,
        crate::store::wal_accounting::SideObservation,
    ),
    post: (u64, u64),
    preserved: &PreservedPair,
    restore: crate::store::wal_accounting::SideSet,
    headline: &str,
) -> anyhow::Error {
    let pre_total = pre.0.pre.saturating_add(pre.1.pre);
    let scanned_total = pre.0.bytes_scanned.saturating_add(pre.1.bytes_scanned);
    let post_total = post.0.saturating_add(post.1);

    let (restored, unrestored) = restore_lost_sides(local_path, restore, preserved);

    let mut message = format!(
        "{headline}: verdict `{}` on {} ({pre_total} bytes before, {post_total} after the replay, {scanned_total} bytes scanned). Refusing to checkpoint over the WAL.",
        verdict.slug(),
        verdict.sides().label()
    );
    message.push_str(&preservation_tail(
        &restored,
        &unrestored,
        preserved,
        local_path,
    ));
    crate::util::stderr_line(format_args!("ERROR: DATA LOSS. {message}"));
    anyhow::anyhow!(message)
}

/// Refuses a failed verified open whose failure the recovery funnel does not
/// recognize (`#228`).
///
/// Fail-closed: the accounting runs on the pair as it stands after the failed
/// open, the sides that lost every byte are restored from their preserved
/// copies, and the refusal names the engine's own error. Nothing is replayed
/// here — the lenient replay is only safe for the recognized failure classes
/// (the checksum-config mismatch, a WAL integrity failure, a foreign WAL, a
/// torn tail), and an unrecognized database error must never reach it.
///
/// The refusal never claims a replay: the accounting verdict and the engine's
/// error are the whole story.
fn refuse_unrecognized_wal_failure(
    local_path: &std::path::Path,
    err_msg: &str,
    pre: &(
        crate::store::wal_accounting::SideObservation,
        crate::store::wal_accounting::SideObservation,
    ),
    preserved: &PreservedPair,
) -> anyhow::Error {
    use crate::store::wal_accounting::{
        AppliedRecords, SideSet, WalAccounting, classify_pair_after_failed_open,
    };

    let post = wal_pair_sizes(local_path);
    // A failed open reports no applied-record count, so the removed-WAL truth
    // table sees `Unavailable`: absence of a signal is not evidence of a
    // replay.
    let verdict = classify_pair_after_failed_open(
        pair_observation(pre, post, SideSet::EMPTY),
        AppliedRecords::Unavailable,
    );
    let restore = sides_to_restore(pre, post);
    let (restored, unrestored) = restore_lost_sides(local_path, restore, preserved);

    let pre_total = pre.0.pre.saturating_add(pre.1.pre);
    let scanned_total = pre.0.bytes_scanned.saturating_add(pre.1.bytes_scanned);
    let post_total = post.0.saturating_add(post.1);
    let kind = if is_wal_semantic_failure(err_msg) {
        "a semantic catalog failure of the pinned engine"
    } else {
        "an error the write-ahead log recovery funnel does not recognize"
    };
    // The accounting, phrased so that it never claims a replay: the failed
    // open replayed nothing, and the verdict says what the bytes prove. Only a
    // loss verdict carries its slug; the no-loss case never names a replay.
    let accounting = match verdict {
        WalAccounting::CommittedLost { .. } => format!(
            "The accounting proved a committed loss (verdict `{}`) on {}",
            verdict.slug(),
            verdict.sides().label()
        ),
        WalAccounting::Unknown { .. } => format!(
            "The accounting cannot attribute the bytes (verdict `{}`) on {}",
            verdict.slug(),
            verdict.sides().label()
        ),
        WalAccounting::Deferred { .. } => format!(
            "The write-ahead log is too large to classify (verdict `{}`) on {}",
            verdict.slug(),
            verdict.sides().label()
        ),
        WalAccounting::ForeignWal { .. } => format!(
            "The write-ahead log was attributed to another database (verdict `{}`) on {}",
            verdict.slug(),
            verdict.sides().label()
        ),
        WalAccounting::Replayed { .. } => {
            "The accounting found no committed loss: the write-ahead log's bytes survived the \
             failed open, or the engine applied a completed checkpoint"
                .to_string()
        }
        WalAccounting::NothingCommitted { .. } => {
            "The accounting found no committed loss: the write-ahead log held no committed \
             record"
                .to_string()
        }
        WalAccounting::NoWal => {
            "The accounting found no committed loss: there was no write-ahead log".to_string()
        }
    };

    let mut message = format!(
        "Refusing to open: the verified open failed with {kind} ({err_msg}), so the write-ahead log accounting cannot prove that zero committed records were recovered. {accounting} ({pre_total} bytes before the failed open, {post_total} bytes after it, {scanned_total} bytes scanned). Refusing to checkpoint over the WAL."
    );
    message.push_str(&preservation_tail(
        &restored,
        &unrestored,
        preserved,
        local_path,
    ));
    let prefix = match verdict {
        WalAccounting::CommittedLost { .. } | WalAccounting::Unknown { .. } => "ERROR: DATA LOSS.",
        _ => "ERROR: refusing to open.",
    };
    crate::util::stderr_line(format_args!("{prefix} {message}"));
    anyhow::anyhow!(message)
}

/// What a lenient open that failed even unverified must do with the verdict it
/// already computed (`#207` C3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LenientFailure {
    /// Committed records may have been lost, or the bytes cannot be attributed.
    Refuse,
    /// The engine attributed the WAL to another database.
    Quarantine,
    /// No proven loss and no foreign side: arm D's rename is the only way to
    /// reopen, and the bytes are preserved.
    ArmD,
}

/// What the clean-foreign arm may do with the pair snapshot it already
/// computed (`#207` C4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CleanForeignAction {
    /// The pair's bytes cannot be attributed, or a committed loss is
    /// proven: refuse with the accounting verdict instead of quarantining
    /// on the engine's foreign attribution alone.
    Refuse,
    /// The pair is attributable and no loss is proven: arm D's quarantine
    /// of the foreign side stands.
    Quarantine,
}

pub(super) fn clean_foreign_action(
    verdict: crate::store::wal_accounting::WalAccounting,
) -> CleanForeignAction {
    use crate::store::wal_accounting::WalAccounting;

    match verdict {
        // `Deferred` is refused by the funnel before this arm is reached;
        // it maps to `Refuse` here too so no future call site can turn an
        // unclassifiable pair into a quarantine by reaching this function
        // first.
        WalAccounting::CommittedLost { .. }
        | WalAccounting::Unknown { .. }
        | WalAccounting::Deferred { .. } => CleanForeignAction::Refuse,
        WalAccounting::ForeignWal { .. }
        | WalAccounting::NoWal
        | WalAccounting::NothingCommitted { .. }
        | WalAccounting::Replayed { .. } => CleanForeignAction::Quarantine,
    }
}

pub(super) fn lenient_failure_action(
    verdict: crate::store::wal_accounting::WalAccounting,
) -> LenientFailure {
    use crate::store::wal_accounting::WalAccounting;

    match verdict {
        WalAccounting::CommittedLost { .. }
        | WalAccounting::Unknown { .. }
        | WalAccounting::Deferred { .. } => LenientFailure::Refuse,
        WalAccounting::ForeignWal { .. } => LenientFailure::Quarantine,
        WalAccounting::NoWal
        | WalAccounting::NothingCommitted { .. }
        | WalAccounting::Replayed { .. } => LenientFailure::ArmD,
    }
}

/// The recovery arms of the WAL funnel (`#228` C2).
///
/// The arm list is a **dispatch table**, not documentation. The funnel opens
/// through it and the census test walks it, so a comment can neither add an
/// arm nor satisfy one: an arm exists only as a row of [`RECOVERY_ARMS`], and
/// its opener is a real function that the census executes against a real
/// database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryArmId {
    /// The verified open that starts the funnel.
    VerifiedOpen,
    /// The replay of a WAL whose checksum flag disagrees with the database
    /// configuration, under the WAL's own checksum setting.
    ChecksumMismatchReplay,
    /// The unverified replay of a WAL that failed verification.
    LenientReplay,
    /// The verified reopen after the recovery checkpoint.
    VerifiedReopen,
    /// The reopen after an unreadable WAL was renamed aside.
    QuarantineReopen,
}

/// What an arm is asked to open.
pub struct ArmRequest<'a> {
    /// The database the arm opens.
    pub local_path: &'a std::path::Path,
    /// The configuration the caller asked for on the initial open. Only the
    /// [`RecoveryArmId::VerifiedOpen`] arm reads it; the recovery arms open
    /// with their own configuration.
    pub initial_config: Option<SystemConfig>,
}

/// One recovery arm: its identity, its operator-facing name, and the opener
/// the funnel dispatches to.
pub struct RecoveryArm {
    /// The arm's identity.
    pub id: RecoveryArmId,
    /// The arm's operator-facing name. Only the census test reads it.
    #[cfg(test)]
    pub name: &'static str,
    /// The opener the funnel calls for this arm.
    pub opener: fn(&ArmRequest) -> Result<Database>,
}

/// The recovery arms, in funnel order (`#228` C2).
///
/// This table is the *only* list of arms: the funnel dispatches through it
/// and the census test asserts against it.
pub const RECOVERY_ARMS: [RecoveryArm; 5] = [
    RecoveryArm {
        id: RecoveryArmId::VerifiedOpen,
        #[cfg(test)]
        name: "verified-open",
        opener: open_verified,
    },
    RecoveryArm {
        id: RecoveryArmId::ChecksumMismatchReplay,
        #[cfg(test)]
        name: "checksum-mismatch-replay",
        opener: open_with_wal_header_checksums,
    },
    RecoveryArm {
        id: RecoveryArmId::LenientReplay,
        #[cfg(test)]
        name: "lenient-replay",
        opener: open_lenient_replay,
    },
    RecoveryArm {
        id: RecoveryArmId::VerifiedReopen,
        #[cfg(test)]
        name: "verified-reopen",
        opener: open_verified_reopen,
    },
    RecoveryArm {
        id: RecoveryArmId::QuarantineReopen,
        #[cfg(test)]
        name: "quarantine-reopen",
        opener: open_quarantine_reopen,
    },
];

/// The arm with this identity.
pub fn recovery_arm(id: RecoveryArmId) -> &'static RecoveryArm {
    RECOVERY_ARMS
        .iter()
        .find(|arm| arm.id == id)
        .expect("every recovery arm id has a row in RECOVERY_ARMS")
}

/// Opens through an arm of [`RECOVERY_ARMS`].
///
/// The funnel never calls `Database::new` itself: every production open goes
/// through this dispatch, so the census can prove that each arm is reachable
/// and that no arm opens the database behind the table's back.
pub(super) fn run_recovery_arm(id: RecoveryArmId, request: &ArmRequest) -> Result<Database> {
    (recovery_arm(id).opener)(request)
}

/// The open modes the arms dispatch to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArmMode {
    /// The verified open under the caller's configuration.
    Verified,
    /// A replay under the WAL header's own checksum setting.
    WalHeaderChecksums,
    /// A replay under the WAL header's own checksum setting that tolerates a
    /// corrupt tail.
    LenientTail,
    /// A verified reopen after the recovery checkpoint.
    VerifiedReopen,
    /// A verified reopen after a quarantine rename.
    QuarantineReopen,
}

/// The single `Database::new` of the recovery funnel.
///
/// Every arm shares this one call, so the census can prove that no arm opens
/// the database behind the dispatch table's back.
fn open_in_mode(mode: ArmMode, request: &ArmRequest) -> Result<Database> {
    let config = match mode {
        ArmMode::Verified => request
            .initial_config
            .clone()
            .unwrap_or_else(verifying_config),
        ArmMode::WalHeaderChecksums => wal_header_checksums_config_for(request.local_path),
        ArmMode::LenientTail => unverified_replay_config_for(request.local_path),
        // The reopen must know the store's real current bytes, not 0: an
        // over-cap store still has to open so it can be read and pruned, and
        // a backstop sized from 0 would refuse it (#414 Fix 2A).
        ArmMode::VerifiedReopen | ArmMode::QuarantineReopen => {
            verifying_config_for(request.local_path)
        }
    };
    Ok(Database::new(request.local_path, config)?)
}

/// Arm 1 — the verified open that starts the funnel.
fn open_verified(request: &ArmRequest) -> Result<Database> {
    LAST_RECOVERY_ARM.with(|slot| slot.set(Some(RecoveryArmId::VerifiedOpen)));
    open_in_mode(ArmMode::Verified, request)
}

/// Arm 2 — the checksum-config mismatch replay: the WAL is replayed under the
/// WAL header's own checksum setting (`#207` BC-1).
fn open_with_wal_header_checksums(request: &ArmRequest) -> Result<Database> {
    LAST_RECOVERY_ARM.with(|slot| slot.set(Some(RecoveryArmId::ChecksumMismatchReplay)));
    open_in_mode(ArmMode::WalHeaderChecksums, request)
}

/// Arm 3 — the unverified replay of a WAL that failed verification: the same
/// framing as the WAL header, but the replay tolerates a corrupt tail.
fn open_lenient_replay(request: &ArmRequest) -> Result<Database> {
    LAST_RECOVERY_ARM.with(|slot| slot.set(Some(RecoveryArmId::LenientReplay)));
    open_in_mode(ArmMode::LenientTail, request)
}

/// Arm 4 — the verified reopen after the recovery checkpoint.
fn open_verified_reopen(request: &ArmRequest) -> Result<Database> {
    LAST_RECOVERY_ARM.with(|slot| slot.set(Some(RecoveryArmId::VerifiedReopen)));
    open_in_mode(ArmMode::VerifiedReopen, request)
}

/// Arm 5 — the reopen after an unreadable WAL was renamed aside.
fn open_quarantine_reopen(request: &ArmRequest) -> Result<Database> {
    LAST_RECOVERY_ARM.with(|slot| slot.set(Some(RecoveryArmId::QuarantineReopen)));
    open_in_mode(ArmMode::QuarantineReopen, request)
}

/// The recovery funnel after the verified open failed (`#207`).
pub(super) fn recover_from_wal_failure(
    local_path: &std::path::Path,
    error: anyhow::Error,
    pre: &(
        crate::store::wal_accounting::SideObservation,
        crate::store::wal_accounting::SideObservation,
    ),
    preserved: &PreservedPair,
) -> Result<(Database, OpenProvenance)> {
    use crate::store::wal_accounting::{
        Disposition, SideSet, WalAccounting, WalPairBytes, classify_pair,
        classify_pair_after_failed_lenient_replay, classify_pair_with_applied, consumed_sides,
        disposition, emulated_applied_records,
    };

    let err_msg = error.to_string();
    let checksum_mismatch = err_msg.contains("enableChecksums");
    let mut integrity_failure = is_wal_integrity_failure(&err_msg);
    let arm_a_foreign = foreign_side_from_error(&err_msg, local_path);
    let torn_tail = torn_tail_side(&err_msg, local_path, pre);
    let pre_total = pre.0.pre.saturating_add(pre.1.pre);

    if !checksum_mismatch && !integrity_failure && arm_a_foreign.is_none() && torn_tail.is_none() {
        // `#228`: fail closed. The lenient replay is only safe for the failure
        // classes the funnel recognizes (the checksum-config mismatch, a WAL
        // integrity failure, a foreign WAL, a torn tail). Any other failure
        // with a WAL on disk still gets the accounting and the restoration,
        // and refuses with the verdict — the engine's own error is embedded
        // in the refusal so the operator still sees the cause.
        //
        // With no WAL on either side there is nothing to account for and
        // nothing to preserve, so the engine's error is the whole truth.
        if pre_total == 0 {
            return Err(error);
        }
        return Err(refuse_unrecognized_wal_failure(
            local_path, &err_msg, pre, preserved,
        ));
    }

    let post = wal_pair_sizes(local_path);
    let mut foreign = SideSet::EMPTY;
    if let Some(side) = arm_a_foreign {
        foreign = foreign.union(wal_side_set(side));
    }

    if strict_wal_verification() {
        let verdict = classify_pair(pair_observation(pre, post, foreign));
        return Err(strict_wal_refusal(
            &err_msg,
            checksum_mismatch,
            integrity_failure,
            verdict,
        ));
    }

    // Too large to classify: the verified open already failed, so refuse before
    // any lenient replay could checkpoint an unaccounted WAL.
    let snapshot = classify_pair(pair_observation(pre, post, foreign));
    if matches!(snapshot, WalAccounting::Deferred { .. }) {
        let restore = sides_to_restore(pre, post);
        return Err(wal_refusal(
            local_path,
            snapshot,
            pre,
            post,
            preserved,
            restore,
            "Refusing to open: the write-ahead log is too large to classify and the verified open failed",
        ));
    }

    // A clean foreign WAL fails the verified open on the database id and never
    // reaches a replay: quarantine it and reopen (arm D; `#207` BC-2). But the
    // engine's attribution alone is not enough: when the pair snapshot the
    // funnel already computed cannot attribute the bytes (`Unknown`) or
    // proves a committed loss (`CommittedLost`), the named side's scan
    // evidence outranks the attribution — the same gate `classify_side_with`
    // applies per side — and the arm refuses instead of quarantining
    // (`#207` C4).
    if arm_a_foreign.is_some() && !checksum_mismatch && !integrity_failure {
        match clean_foreign_action(snapshot) {
            CleanForeignAction::Refuse => {
                let restore = sides_to_restore(pre, post);
                return Err(wal_refusal(
                    local_path,
                    snapshot,
                    pre,
                    post,
                    preserved,
                    restore,
                    "Refusing to open: the write-ahead log was attributed to another database, but the accounting cannot prove the pair is only foreign",
                ));
            }
            CleanForeignAction::Quarantine => {
                let db = open_after_quarantine(local_path, foreign, true)?;
                return Ok((db, OpenProvenance::DiscardedUnreadableWal));
            }
        }
    }

    let mut lenient_provenance = if checksum_mismatch {
        OpenProvenance::ChecksumConfigMismatch
    } else {
        OpenProvenance::UnverifiedWalReplay
    };
    if checksum_mismatch {
        crate::util::stderr_line(format_args!(
            "WARN: DB checksum config mismatch; replaying with the WAL header's checksum setting to checkpoint and drain the WAL."
        ));
    } else if torn_tail.is_some() {
        crate::util::stderr_line(format_args!(
            "ERROR: the write-ahead log ends in a torn record; retrying with lenient tail truncation."
        ));
    } else {
        crate::util::stderr_line(format_args!(
            "ERROR: the write-ahead log failed verification: {}",
            err_msg
        ));
        crate::util::stderr_line(format_args!(
            "ERROR: retrying WITHOUT strict WAL verification to recover those writes. The records replayed this way are NOT fully authenticated -- if this database may have been tampered with, stop and inspect the preserved copy instead. Set NEUROSTRATA_STRICT_WAL=1 to refuse this fallback."
        ));
    }

    let lenient = if checksum_mismatch {
        match run_recovery_arm(
            RecoveryArmId::ChecksumMismatchReplay,
            &ArmRequest {
                local_path,
                initial_config: None,
            },
        ) {
            Ok(handle) => Ok(handle),
            Err(mismatch_e) => {
                let mismatch_msg = mismatch_e.to_string();
                let post_mismatch = wal_pair_sizes(local_path);
                let frozen_survived_mismatch = pre.1.pre == 0 || post_mismatch.1 > 0;
                let mismatch_integrity = is_wal_integrity_failure(&mismatch_msg);
                let mismatch_foreign = foreign_side_from_error(&mismatch_msg, local_path);
                let mismatch_torn = torn_tail_side(&mismatch_msg, local_path, pre);
                if let Some(side) = mismatch_foreign {
                    foreign = foreign.union(wal_side_set(side));
                }
                if !mismatch_integrity && mismatch_foreign.is_none() && mismatch_torn.is_none() {
                    return Err(refuse_unrecognized_wal_failure(
                        local_path,
                        &mismatch_msg,
                        pre,
                        preserved,
                    ));
                }
                if frozen_survived_mismatch {
                    integrity_failure |= mismatch_integrity;
                }
                if mismatch_integrity || mismatch_torn.is_some() {
                    lenient_provenance = OpenProvenance::UnverifiedWalReplay;
                    run_recovery_arm(
                        RecoveryArmId::LenientReplay,
                        &ArmRequest {
                            local_path,
                            initial_config: None,
                        },
                    )
                } else {
                    Err(mismatch_e)
                }
            }
        }
    } else {
        run_recovery_arm(
            RecoveryArmId::LenientReplay,
            &ArmRequest {
                local_path,
                initial_config: None,
            },
        )
    };
    // Captured immediately after the open and before any CHECKPOINT/reopen/rename.
    let post = wal_pair_sizes(local_path);
    if let Err(e) = &lenient {
        if let Some(side) = foreign_side_from_error(&e.to_string(), local_path) {
            foreign = foreign.union(wal_side_set(side));
        }
    }
    // A frozen WAL that a successful open removed was consumed by the engine;
    // the active side never is (`consumed_sides` owns that rule).
    let consumed = consumed_sides(
        &WalPairBytes {
            active: pre.0.pre,
            frozen: pre.1.pre,
        },
        &WalPairBytes {
            active: post.0,
            frozen: post.1,
        },
        lenient.is_ok(),
    );
    let pair = pair_observation(pre, post, foreign).consumed(consumed);
    let unverified_db = match lenient {
        Ok(handle) => handle,
        Err(retry_e) => {
            crate::util::stderr_line(format_args!(
                "ERROR: the write-ahead log could not be replayed even unverified: {retry_e}"
            ));
            // The verdict was computed from the pre-replay scan and the sizes
            // measured right after the attempt; a failed lenient open does not
            // make it irrelevant (`#207` C3).
            //
            // The disposition of a *failed* lenient replay is computed with
            // the failed-replay classification (`#1030`): the success-shaped
            // verdict cannot represent "the replay failed, applied nothing,
            // and kept a WAL whose scan proves a commit", and classifying
            // that shape as a replay would discard a proven commit.
            let failed_verdict = classify_pair_after_failed_lenient_replay(pair);
            return match lenient_failure_action(failed_verdict) {
                LenientFailure::Refuse => {
                    let restore = sides_to_restore(pre, post);
                    Err(wal_refusal(
                        local_path,
                        failed_verdict,
                        pre,
                        post,
                        preserved,
                        restore,
                        "Refusing to open: the write-ahead log could not be replayed even unverified and accounting cannot prove nothing was lost",
                    ))
                }
                LenientFailure::Quarantine => {
                    let db = open_after_quarantine(local_path, foreign, true)?;
                    Ok((db, OpenProvenance::DiscardedUnreadableWal))
                }
                LenientFailure::ArmD => {
                    // No handle and no proven loss: arm D's rename is still the
                    // only way to reopen, and the bytes are preserved.
                    let initial_foreign = quarantine_is_foreign(&foreign);
                    let initial = if initial_foreign {
                        foreign
                    } else {
                        arm_d_target(local_path)
                    };
                    let db = open_after_quarantine(local_path, initial, initial_foreign)?;
                    Ok((db, OpenProvenance::DiscardedUnreadableWal))
                }
            };
        }
    };

    // The engine's replay result is not exposed by the binding
    // (`neurostrata-5lam`), so the accounting emulates it from what the
    // successful open proved about the WAL (`#228`):
    //
    // * a record-level failure means the lenient replay stops at the same
    //   record and applies nothing, so the engine removes the frozen WAL
    //   without applying a thing;
    // * a header-level failure (the checksum-config mismatch) or a torn tail
    //   leaves the records themselves intact, so the engine replays them
    //   under the WAL header's own checksum setting and only then retires the
    //   file.
    //
    // The emulation is built on **committed work**, never on "the WAL held
    // some frames": a lone `BEGIN` frame commits nothing, so the engine
    // applies nothing and retires the file (`#228`).
    let applied = emulated_applied_records(integrity_failure, pre.1.scan);
    let verdict = classify_pair_with_applied(pair, applied);

    match disposition(verdict, pair) {
        Disposition::Proceed => {
            let recovered_line = match verdict {
                WalAccounting::Replayed { .. } => {
                    "Recovered by replaying the write-ahead log with lenient tail truncation."
                }
                _ => {
                    "Recovered from the write-ahead log with lenient tail truncation; it held no committed records."
                }
            };
            let unverified_db = run_recovery_checkpoint(local_path, unverified_db)?;
            drop(unverified_db);
            if pre_total > 0 {
                let preserved_display = preserved
                    .get(WalSide::Active)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| format!("{}.wal.unclean.<none>", local_path.display()));
                crate::util::stderr_line(format_args!(
                    "The pre-replay write-ahead log was {pre_total} bytes. The preserved copy is kept at {preserved_display} in case any tail records were truncated."
                ));
            }
            let db = run_recovery_arm(
                RecoveryArmId::VerifiedReopen,
                &ArmRequest {
                    local_path,
                    initial_config: None,
                },
            )
            .map_err(|e| anyhow::anyhow!("Recovery reopen with verification failed: {e}"))?;
            // The recovery claim is printed only after the verified reopen
            // succeeded: a failed reopen must never leave an operator with a
            // "recovered" message for a database that did not open (`#228`).
            crate::util::stderr_line(format_args!("{recovered_line}"));
            if let Some(note) = verdict.checkpoint_label() {
                crate::util::stderr_line(format_args!("WAL accounting: {note}."));
            }
            Ok((db, lenient_provenance))
        }
        Disposition::Refuse { restore } => {
            release_without_checkpoint(unverified_db);
            Err(wal_refusal(
                local_path,
                verdict,
                pre,
                post,
                preserved,
                restore,
                refusal_headline(&verdict),
            ))
        }
        Disposition::Quarantine { sides } => {
            release_without_checkpoint(unverified_db);
            let db = open_after_quarantine(local_path, sides, true)?;
            Ok((db, OpenProvenance::DiscardedUnreadableWal))
        }
        Disposition::DeferToVerifiedOpen { .. } => {
            release_without_checkpoint(unverified_db);
            let restore = sides_to_restore(pre, post);
            Err(wal_refusal(
                local_path,
                verdict,
                pre,
                post,
                preserved,
                restore,
                "Refusing to open: the write-ahead log is too large to classify",
            ))
        }
    }
}
