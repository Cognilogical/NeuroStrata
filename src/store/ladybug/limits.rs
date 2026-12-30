use super::try_wal_pair_sizes;
use super::{edge_specs, EdgeProvenanceSource};
use crate::traits::MemoryPayload;
use lbug::SystemConfig;
use serde_json::Value;
use std::sync::Arc;

#[cfg(test)]
use super::TURN_WAIT;

/// Whether a write is sitting in the log with no checkpoint behind it yet.
///
/// `take` clears and reports in one step so a write landing mid-checkpoint is
/// not swallowed: the flag is cleared before the flush, and put back if the
/// flush fails.
#[derive(Default)]
pub(super) struct Dirty(std::sync::atomic::AtomicBool);

impl Dirty {
    pub(super) fn mark(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn is_set(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn take(&self) -> bool {
        self.0.swap(false, std::sync::atomic::Ordering::AcqRel)
    }
}

/// Byte-denominated limits resolved once from `store.*` in the config and the
/// environment (#414). 0 means no cap for `max_db_bytes` and engine sizing for
/// `buffer_pool_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoreLimits {
    pub buffer_pool_bytes: u64,
    pub max_db_bytes: u64,
}

/// Marks the store dirty when a blocking write ends, whatever the outcome.
///
/// Constructed inside the blocking task immediately before the statement runs,
/// so a caller that gives up after dispatch still leaves the flag set, while a
/// caller that gives up while still queued marks nothing: no statement was
/// started, so there is nothing a checkpoint could flush.
pub(super) struct MarkDirtyOnDrop {
    pub(super) dirty: Arc<Dirty>,
}

impl Drop for MarkDirtyOnDrop {
    fn drop(&mut self) {
        self.dirty.mark();
    }
}

/// Default pool: measured on a copy of a 739 MB store, three passes over every
/// namespace, 384 MB queries ran as fast as the engine default (within
/// run-to-run noise) and cut peak memory by about 15%; 256 MB was 15 to 30%
/// slower and 192 MB about 50% slower.
pub(crate) const DEFAULT_BUFFER_POOL_BYTES: u64 = 384 * 1024 * 1024;

/// Smallest buffer pool the daemon will run with. Measured on a copy of a
/// 705 MB store: 96 MB and up completed every query, 64 MB failed 8 of 12
/// with "Unable to allocate memory! The buffer pool is full". The floor sits
/// above the last size that worked because the largest query depends on the
/// data, which grows.
pub(crate) const MIN_BUFFER_POOL_BYTES: u64 = 128 * 1024 * 1024;

/// The pool size in force, for the error message that tells a caller what to
/// change. 0 means the engine sized it.
static BUFFER_POOL_BYTES_IN_USE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Resolve `store.buffer_pool_bytes` and `store.max_db_bytes` with the
/// environment overrides applied (#414). `NEUROSTRATA_BUFFER_POOL_BYTES` and
/// `NEUROSTRATA_MAX_DB_BYTES` win when they parse; an unparseable value warns
/// and falls back to the config. Pool 0 and cap 0 both mean "no bound".
/// The megabyte variable has no seat at this table: [`crate::config::reject_legacy_pool_env`]
/// fails closed on it before any store is opened.
pub(super) fn resolve_store_limits(
    configured_pool_bytes: Option<u64>,
    configured_max_db_bytes: Option<u64>,
    env_pool: Option<&str>,
    env_cap: Option<&str>,
) -> (StoreLimits, Vec<String>) {
    let mut notes = Vec::new();

    let configured_pool = configured_pool_bytes.unwrap_or(DEFAULT_BUFFER_POOL_BYTES);
    let mut pool = match env_pool.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => match value.parse::<u64>() {
            Ok(bytes) => bytes,
            Err(_) => {
                notes.push(format!(
                    "NEUROSTRATA_BUFFER_POOL_BYTES={value:?} is not a number of bytes; using {configured_pool} from the config"
                ));
                configured_pool
            }
        },
        None => configured_pool,
    };
    if pool != 0 && pool < MIN_BUFFER_POOL_BYTES {
        notes.push(format!(
            "a buffer pool of {pool} bytes is below the {MIN_BUFFER_POOL_BYTES} byte floor \
             (queries fail under it); using {MIN_BUFFER_POOL_BYTES} bytes"
        ));
        pool = MIN_BUFFER_POOL_BYTES;
    }

    let configured_cap = configured_max_db_bytes.unwrap_or(0);
    let cap = match env_cap.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => match value.parse::<u64>() {
            Ok(bytes) => bytes,
            Err(_) => {
                notes.push(format!(
                    "NEUROSTRATA_MAX_DB_BYTES={value:?} is not a number of bytes; using {configured_cap} from the config"
                ));
                configured_cap
            }
        },
        None => configured_cap,
    };

    (
        StoreLimits {
            buffer_pool_bytes: pool,
            max_db_bytes: cap,
        },
        notes,
    )
}

/// The configured byte limits. A missing config file is the normal case and
/// says nothing. An unreadable config or an undeterminable config path is a
/// hard error: opening without the configured cap would be unsafe, so this
/// panics instead of silently falling back to defaults.
fn configured_store_limits() -> (Option<u64>, Option<u64>) {
    match crate::config::Config::default_path() {
        Ok(path) => store_limits_from(&path),
        Err(e) => panic!(
            "could not determine the config path for store limits, refusing to open uncapped: {e}"
        ),
    }
}

/// The byte limits in the config at `path`. One read decides: a file that is
/// not there means defaults, and any other failure refuses. A separate exists
/// check could see a file that is gone by the time it is read.
pub(super) fn store_limits_from(path: &std::path::Path) -> (Option<u64>, Option<u64>) {
    match crate::config::Config::load_from(path) {
        Ok(config) => (config.store.buffer_pool_bytes, config.store.max_db_bytes),
        Err(e) if is_not_found(&e) => (None, None),
        Err(e) => panic!(
            "could not read {} for store limits, refusing to open without the configured cap: {e}. Fix the config, or remove it to use the built-in defaults.",
            path.display()
        ),
    }
}

/// Whether a config load failed only because the file does not exist.
fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

/// Resolve the limits from config plus environment, recording the pool in use
/// for error messages and saying the effective settings once per process.
pub(super) fn resolved_store_limits() -> StoreLimits {
    static SAID: std::sync::Once = std::sync::Once::new();
    // Fail closed even when a caller bypasses config loading: the legacy
    // variable must never reach an engine config.
    crate::config::reject_legacy_pool_env()
        .expect("the buffer pool is byte-denominated only (#414)");
    let (configured_pool, configured_cap) = configured_store_limits();
    let env_pool = std::env::var("NEUROSTRATA_BUFFER_POOL_BYTES").ok();
    let env_cap = std::env::var("NEUROSTRATA_MAX_DB_BYTES").ok();
    let (limits, notes) = resolve_store_limits(
        configured_pool,
        configured_cap,
        env_pool.as_deref(),
        env_cap.as_deref(),
    );
    BUFFER_POOL_BYTES_IN_USE.store(
        limits.buffer_pool_bytes,
        std::sync::atomic::Ordering::Relaxed,
    );
    SAID.call_once(|| {
        for note in &notes {
            crate::util::stderr_line(format_args!("WARNING: {note}"));
        }
        if limits.buffer_pool_bytes == 0 {
            crate::util::stderr_line(format_args!(
                "Buffer pool: sized by the engine (store.buffer_pool_bytes = 0)"
            ));
        } else {
            crate::util::stderr_line(format_args!(
                "Buffer pool: capped at {} bytes",
                limits.buffer_pool_bytes
            ));
        }
        if limits.max_db_bytes == 0 {
            crate::util::stderr_line(format_args!(
                "Store size cap: none (store.max_db_bytes = 0)"
            ));
        } else {
            crate::util::stderr_line(format_args!(
                "Store size cap: {} bytes",
                limits.max_db_bytes
            ));
        }
    });
    limits
}

/// The engine refuses a `max_db_size` below 8 MiB, so the backstop never goes
/// under this even when the cap does.
pub(super) const ENGINE_MIN_DB_BYTES: u64 = 8 * 1024 * 1024;

/// The largest power of two a `u64` can hold. `u64::next_power_of_two` panics
/// above `1 << 63`, so the backstop's round-up saturates here.
pub(super) const MAX_POWER_OF_TWO_U64: u64 = 1 << 63;

/// The engine's `max_db_size` backstop: a store that is already above a newly
/// lowered cap must still open so it can be read, archived, and pruned. A cap
/// of 0 leaves the engine's own default alone. The engine rejects a
/// `max_db_size` that is not a power of two, so the chosen size is rounded up.
/// `next_power_of_two` panics above `1 << 63`, so the round-up saturates at
/// that largest power-of-two `u64` instead of overflowing on a wild byte count.
pub(super) fn size_cap_backstop(cap: u64, current_store_bytes: u64) -> Option<u64> {
    (cap != 0).then(|| {
        cap.max(current_store_bytes)
            .max(ENGINE_MIN_DB_BYTES)
            .checked_next_power_of_two()
            .unwrap_or(MAX_POWER_OF_TWO_U64)
    })
}

/// Apply the resolved limits to a `SystemConfig`. Separation from
/// [`resolved_store_limits`] keeps the policy testable without touching the
/// process environment.
pub(super) fn with_limits_on(
    mut cfg: SystemConfig,
    limits: StoreLimits,
    current_store_bytes: u64,
) -> SystemConfig {
    if limits.buffer_pool_bytes > 0 {
        cfg = cfg.buffer_pool_size(limits.buffer_pool_bytes);
    }
    if let Some(backstop) = size_cap_backstop(limits.max_db_bytes, current_store_bytes) {
        cfg = cfg.max_db_size(backstop);
    }
    cfg
}

/// Normal open: checksums on, and replay failures throw. The throw is the whole
/// point -- with it off the engine swallows a failed verification, opens anyway
/// and silently drops every record it could not authenticate, which is exactly
/// the outcome this code exists to make visible.
pub(super) fn verifying_config() -> SystemConfig {
    engine_config_for(resolved_store_limits(), 0)
}

/// The production open's config: like [`verifying_config`], but the size-cap
/// backstop knows the store's current bytes so an over-cap store still opens.
pub(super) fn verifying_config_for(local_path: &std::path::Path) -> SystemConfig {
    engine_config_for(resolved_store_limits(), current_store_bytes_at(local_path))
}

pub(super) fn with_store_limits_at(cfg: SystemConfig, current_store_bytes: u64) -> SystemConfig {
    with_limits_on(cfg, resolved_store_limits(), current_store_bytes)
}

/// The engine config a store is opened with for explicit [`StoreLimits`].
/// Production passes the resolved limits; tests pass explicit ones so the two
/// enforcement layers can be exercised without process-global config or
/// environment.
pub(super) fn engine_config_for(limits: StoreLimits, current_store_bytes: u64) -> SystemConfig {
    with_limits_on(
        SystemConfig::default().throw_on_wal_replay_failure(true),
        limits,
        current_store_bytes,
    )
}

/// The store's current on-disk footprint: the database plus both write-ahead
/// log sides, measured from the filesystem so an uncheckpointed write counts.
/// Errors are returned, never read as zero: on the admission path a failed
/// measurement must refuse a capped write, not admit it (#453 review).
pub(super) fn measure_store_bytes_at(local_path: &std::path::Path) -> std::io::Result<u64> {
    let db_bytes = match std::fs::metadata(local_path) {
        Ok(metadata) => metadata.len(),
        // A fresh store has no database file yet; that is a real zero.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let (active, frozen) = try_wal_pair_sizes(local_path)?;
    Ok(db_bytes.saturating_add(active).saturating_add(frozen))
}

/// Lenient measurement for open/config and tests: an unmeasurable store is
/// reported as empty there because those paths do not admit writes. The
/// admission path uses [`measure_store_bytes_at`] and fails closed.
pub(super) fn current_store_bytes_at(local_path: &std::path::Path) -> u64 {
    measure_store_bytes_at(local_path).unwrap_or(0)
}

/// Inclusive boundary: a write that lands exactly on the cap fits; one byte
/// past it does not. A cap of 0 never refuses.
pub(super) fn would_exceed_cap(current: u64, incoming: u64, cap: u64) -> bool {
    cap != 0 && current.saturating_add(incoming) > cap
}

/// Sidecar lock for the byte-cap admission. The in-process writer turn only
/// orders clones of one `LadybugStore`; a second handle (or a second process)
/// has its own turn, so the check needs an OS-held file lock to be
/// authoritative across handles too (#453 review).
pub(super) fn cap_lock_path_for(local_path: &std::path::Path) -> std::path::PathBuf {
    canonical_store_path(local_path).with_extension("store-cap.lock")
}

/// The deadline a caller anchored for a cap-lock wait. `Instant` arithmetic
/// panics on overflow for extreme budgets (e.g. a huge
/// `NEUROSTRATA_WRITE_TIMEOUT_SECS`), so a requested wait too large for
/// `Instant` saturates at [`MAX_CAP_LOCK_WAIT`] -- the same one-year ceiling the
/// write budget is read with -- rather than silently shrinking to a day that
/// the caller never asked for (P3-4).
pub(super) fn compute_cap_lock_deadline(timeout: std::time::Duration) -> std::time::Instant {
    let now = std::time::Instant::now();
    now.checked_add(timeout.min(MAX_CAP_LOCK_WAIT))
        .unwrap_or_else(|| now + MAX_CAP_LOCK_WAIT)
}

/// Whether a lock error is contention (someone else holds the lock) rather
/// than a real I/O failure. A permission error, a vanished directory or a full
/// disk must surface as itself: reporting it as "busy" sends the caller to
/// retry a condition retrying cannot fix. The rule is shared in `util`.
fn is_lock_contention(error: &std::io::Error) -> bool {
    crate::util::is_lock_contention(error)
}

/// Acquire the cross-process cap lock before `deadline`. Uses a try-lock loop
/// so a bounded caller cannot leak a stuck blocking thread when the lock is
/// held by another process/handle (#515). The deadline is anchored by the
/// caller, before any blocking task is spawned, so the wait cannot outlive the
/// outer write budget.
pub(super) fn acquire_cap_lock_exclusive(
    lock_path: &std::path::Path,
    deadline: std::time::Instant,
) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The sidecar sits beside the database in a directory an attacker may
        // share; following a planted symlink would take the lock on an
        // arbitrary file instead.
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(lock_path)?;
    // `O_NOFOLLOW` refuses a symlink, but a planted FIFO or device would still
    // open; only a regular file can carry a lock.
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("cap lock path {:?} is not a regular file", lock_path),
        ));
    }
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(e) if is_lock_contention(&e) => {
                // Retrying after the deadline would turn a bounded wait into
                // an unbounded one; a zero budget therefore fails on the
                // first contended try.
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out waiting for the cross-process cap lock",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Resolve symlinks and `..` components before deriving a shared sidecar
/// path. A database that does not exist yet has no canonical form, so the
/// nearest existing ancestor is resolved and the missing tail appended; two
/// aliases of a fresh store then still agree on one lock.
fn canonical_store_path(local_path: &std::path::Path) -> std::path::PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(local_path) {
        return canonical;
    }
    let mut ancestor = local_path.parent();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(dir) = ancestor {
        if let Ok(base) = std::fs::canonicalize(dir) {
            let mut resolved = base;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        if let Some(name) = dir.file_name() {
            tail.push(name.to_os_string());
        }
        ancestor = dir.parent();
    }
    local_path.to_path_buf()
}

/// Refuse before any write, naming both the current size and the cap. The only
/// supported remedies are raising the cap or deleting one hallucinated id via
/// the CLI; bulk deletion and DB removal are never suggested (#453 review).
pub(super) fn store_full_error(current: u64, incoming: u64, cap: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "ERROR [STORE_FULL]: the store holds {current} bytes and this write needs about \
         {incoming} more, past the {cap} byte max_db_bytes cap; raise store.max_db_bytes \
         (NEUROSTRATA_MAX_DB_BYTES) and restart. If a specific row is a known hallucination, \
         delete only that single id with `neurostrata-mcp delete`; bulk deletion and removing \
         the store are not supported"
    )
}

/// One database page of headroom per row (#453): a fixed 256-byte allowance
/// under-counted page, index and WAL growth, so an estimate that fit could
/// still push the exact byte boundary past the cap.
pub(super) const ROW_OVERHEAD_BYTES: u64 = 4096;
/// Embedding index bookkeeping in addition to the four stored bytes per float.
const VECTOR_INDEX_BYTES_PER_FLOAT: u64 = 8;
/// One graph edge row plus its provenance columns.
pub(super) const EDGE_ROW_OVERHEAD_BYTES: u64 = 256;

/// Conservative row-size estimate for the pre-write check: the vector's floats
/// and index entry, every persisted text field, serialized metadata, and a
/// full page of engine bookkeeping.
pub(super) fn estimate_memory_write_bytes(
    vector_len: usize,
    id: &str,
    namespace: &str,
    payload: &MemoryPayload,
) -> u64 {
    let vector = (vector_len as u64).saturating_mul(4 + VECTOR_INDEX_BYTES_PER_FLOAT);
    let id = id.len() as u64;
    let namespace = namespace.len() as u64;
    let content = payload.content.len() as u64;
    let user_id = payload.user_id.len() as u64;
    let memory_type = payload.memory_type.len() as u64;
    let agent_name = payload
        .agent_name
        .as_deref()
        .map_or(0, |name| name.len() as u64);
    let location = payload.location.len() as u64 + payload.location_lines.len() as u64;
    let metadata = serde_json::to_vec(&payload.metadata)
        .map(|bytes| bytes.len() as u64)
        .unwrap_or(0);
    vector
        .saturating_add(id)
        .saturating_add(namespace)
        .saturating_add(content)
        .saturating_add(user_id)
        .saturating_add(memory_type)
        .saturating_add(agent_name)
        .saturating_add(location)
        .saturating_add(metadata)
        .saturating_add(ROW_OVERHEAD_BYTES)
}

/// Estimate for an ordinary row write whose fields are known as plain strings
/// (counters, access counts, metric samples, intake receipts).
pub(super) fn estimate_field_row_bytes(fields: &[&str]) -> u64 {
    fields.iter().fold(ROW_OVERHEAD_BYTES, |total, field| {
        total.saturating_add(field.len() as u64)
    })
}

/// Conservative WAL growth for a mutation that deletes or rewrites existing
/// rows: every touched row gets a page, plus the identifier strings the
/// statement carries. Used by maintenance admission and by the rollback
/// backfill; only writes that must survive an already-over-cap store use the
/// exempt recovery path (#453 re-review).
pub(super) fn estimate_maintenance_wal_bytes(fields: &[&str], rows: usize) -> u64 {
    fields.iter().fold(
        ROW_OVERHEAD_BYTES.saturating_mul(rows.max(1) as u64),
        |total, field| total.saturating_add(field.len() as u64),
    )
}

/// A bulk delete pays for every row it removes and every edge detached from
/// those rows, not for one nominal row (#453 re-review).
pub(super) fn estimate_bulk_delete_bytes(fields: &[&str], rows: u64, edges: u64) -> u64 {
    estimate_maintenance_wal_bytes(fields, rows.saturating_add(edges).max(1) as usize)
}

/// Conservative cost of replaying `targets` edge rows plus the metadata
/// rewrite that carries their provenance. Used before relinking, rebinding
/// and reconciliation so a growing write cannot pass admission on the cost
/// of the declarer row alone (#453 follow-up).
pub(super) fn estimate_edge_targets_bytes<'a>(
    rel_type: &str,
    source: &str,
    targets: impl Iterator<Item = &'a str>,
) -> u64 {
    // The leading allowance is the metadata row rewritten to carry the
    // provenance; each target then gets its own edge row and full page.
    targets.fold(ROW_OVERHEAD_BYTES, |total, target| {
        total
            .saturating_add(rel_type.len() as u64)
            .saturating_add(source.len() as u64)
            .saturating_add(target.len() as u64)
            .saturating_add(EDGE_ROW_OVERHEAD_BYTES)
            .saturating_add(ROW_OVERHEAD_BYTES)
    })
}

/// Relink replays edges whose source is a real memory id, not a constant.
/// Counting only the target under-counts long source ids (#453 re-review).
pub(super) fn estimate_edge_pairs_bytes<'a>(
    rel_type: &str,
    edges: impl Iterator<Item = (&'a str, &'a str)>,
) -> u64 {
    edges.fold(ROW_OVERHEAD_BYTES, |total, (source, target)| {
        total
            .saturating_add(rel_type.len() as u64)
            .saturating_add(source.len() as u64)
            .saturating_add(target.len() as u64)
            .saturating_add(EDGE_ROW_OVERHEAD_BYTES)
            .saturating_add(ROW_OVERHEAD_BYTES)
    })
}

/// A `governs` stub is a full Memory row with a zero embedding, not just an
/// edge: account for it before the write, not after (#453 review).
pub(super) fn estimate_stub_row_bytes(dimensions: usize, namespace: &str, declared: &str) -> u64 {
    let path = crate::parser::ingest::normalize_node_path(declared);
    let stub_id = crate::parser::ingest::qualified_id(namespace, &path);
    let metadata = serde_json::json!({ "stub": true, "absolute_path": path });
    let metadata_len = serde_json::to_vec(&metadata)
        .map(|bytes| bytes.len() as u64)
        .unwrap_or(0);
    (dimensions as u64)
        .saturating_mul(4 + VECTOR_INDEX_BYTES_PER_FLOAT)
        .saturating_add(stub_id.len() as u64)
        .saturating_add(namespace.len() as u64)
        .saturating_add(declared.len() as u64)
        .saturating_add(metadata_len)
        .saturating_add(ROW_OVERHEAD_BYTES)
}

/// Full byte cost of one upsert: the row after canonicalization/enrichment,
/// every declared edge row with its `edge_sources` provenance, every mention
/// edge the enriched payload creates, and every stub node it may materialize
/// (#453 review, #453 re-review).
pub(super) fn estimate_upsert_write_bytes(
    vector_len: usize,
    id: &str,
    namespace: &str,
    payload: &MemoryPayload,
    dimensions: usize,
    mentions: &[String],
) -> u64 {
    let mut total = estimate_memory_write_bytes(vector_len, id, namespace, payload);
    let provenance_source = EdgeProvenanceSource::from_row(
        &payload.metadata,
        &payload.location,
        &payload.location_lines,
        &payload.content,
    );
    for spec in edge_specs(&payload.metadata) {
        total = total
            .saturating_add(spec.rel_type.len() as u64)
            .saturating_add(spec.target_id.len() as u64)
            .saturating_add(id.len() as u64)
            .saturating_add(namespace.len() as u64)
            .saturating_add(EDGE_ROW_OVERHEAD_BYTES);
        // The write repeats the declaration and resolution strings (and the
        // source path and hash) in `metadata.edge_sources` on the declarer.
        let (_, entry) = edge_provenance_entry(
            id,
            spec.rel_type,
            spec.declaration_index,
            &spec.target_id,
            &spec.target_id,
            "self_to_target",
            &provenance_source,
        );
        total = total.saturating_add(
            serde_json::to_vec(&entry)
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0),
        );
        if spec.rel_type == "GOVERNS"
            && payload.memory_type == "rule"
            && !spec
                .target_id
                .contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
        {
            total = total.saturating_add(estimate_stub_row_bytes(
                dimensions,
                namespace,
                &spec.target_id,
            ));
        }
    }
    // The mention pass creates one RELATES_TO row per enriched mention. Each
    // edge also persists its `source` (the namespace) and `evidence_id` (the
    // declaring id), so both strings belong in the estimate (#453 re-review).
    total
        .saturating_add(estimate_edge_targets_bytes(
            "RELATES_TO",
            id,
            mentions.iter().map(String::as_str),
        ))
        .saturating_add(namespace.len() as u64 * mentions.len() as u64)
}

pub(super) fn estimate_action_write_bytes(
    writes: &[crate::rdf::action::StagedMemoryWrite],
    edge_deltas: &[crate::rdf::action::EdgeDelta],
    namespace: &str,
) -> u64 {
    let rows = writes.iter().fold(0u64, |total, write| {
        total.saturating_add(estimate_memory_write_bytes(
            write.vector.len(),
            &write.id,
            namespace,
            &write.payload,
        ))
    });
    let with_deltas = edge_deltas.iter().fold(rows, |total, edge| {
        total
            .saturating_add(edge.source.len() as u64)
            .saturating_add(edge.relation.len() as u64)
            .saturating_add(edge.target.len() as u64)
            .saturating_add(namespace.len() as u64)
            .saturating_add(EDGE_ROW_OVERHEAD_BYTES)
            // A materialized edge row costs a full page like every other
            // edge estimate in this module, not only the edge allowance.
            .saturating_add(ROW_OVERHEAD_BYTES)
    });
    // Every payload-declared edge whose target already exists is materialized
    // by `conn_upsert_action_row`. At admission we cannot yet know which
    // targets resolve, so count all of them (#453 re-review).
    writes.iter().fold(with_deltas, |total, write| {
        let provenance_source = EdgeProvenanceSource::from_row(
            &write.payload.metadata,
            &write.payload.location,
            &write.payload.location_lines,
            &write.payload.content,
        );
        edge_specs(&write.payload.metadata)
            .into_iter()
            .fold(total, |total, spec| {
                let (_, entry) = edge_provenance_entry(
                    &write.id,
                    spec.rel_type,
                    spec.declaration_index,
                    &spec.target_id,
                    &spec.target_id,
                    "self_to_target",
                    &provenance_source,
                );
                total
                    .saturating_add(spec.rel_type.len() as u64)
                    .saturating_add(spec.target_id.len() as u64)
                    .saturating_add(write.id.len() as u64)
                    .saturating_add(namespace.len() as u64)
                    .saturating_add(ROW_OVERHEAD_BYTES)
                    .saturating_add(EDGE_ROW_OVERHEAD_BYTES)
                    .saturating_add(
                        serde_json::to_vec(&entry)
                            .map(|bytes| bytes.len() as u64)
                            .unwrap_or(0),
                    )
            })
    })
}

/// An engine error that says the buffer pool was too small, with what to do
/// about it. Any other error passes through unchanged.
pub(super) fn explain_engine_error(e: anyhow::Error) -> anyhow::Error {
    let text = e.to_string();
    if !text.contains("buffer pool is full") {
        return e;
    }
    let bytes = BUFFER_POOL_BYTES_IN_USE.load(std::sync::atomic::Ordering::Relaxed);
    let in_use = if bytes == 0 {
        "engine-sized".to_string()
    } else {
        format!("{bytes} bytes")
    };
    anyhow::anyhow!(
        "{text} -- the database engine's buffer pool ({in_use}) is too small for this query. \
         Raise store.buffer_pool_bytes in ~/.config/neurostrata/config.json, or set \
         NEUROSTRATA_BUFFER_POOL_BYTES; 0 lets the engine size it, at the cost of memory."
    )
}

/// Build one `metadata.edge_sources` entry and the evidence id that names it.
///
/// Every writer of a declaration edge must call this: the relationship and its
/// citation are one fact, so their evidence ids cannot drift.
pub(super) fn edge_provenance_entry(
    declaring_id: &str,
    rel_type: &str,
    declaration_index: usize,
    declared_target: &str,
    resolved_target: &str,
    orientation: &str,
    source: &EdgeProvenanceSource,
) -> (String, Value) {
    let evidence_id = match (&source.file, &source.content_hash) {
        (Some(f), Some(h)) => format!(
            "{}:{}:{}",
            f,
            source.line_label,
            &h[..h.floor_char_boundary(12)]
        ),
        (Some(f), None) => format!("{}:{}", f, source.line_label),
        _ => declaring_id.to_string(),
    };
    let entry = serde_json::json!({
        "declaring_id": declaring_id,
        "rel_type": rel_type,
        "declaration_index": declaration_index,
        "declared_target": declared_target,
        "resolved_target": resolved_target,
        "logical_target": crate::parser::generation::logical_path_of(resolved_target),
        "orientation": orientation,
        "file": source.file,
        "content_hash": source.content_hash,
        "line_start": source.line_start,
        "line_end": source.line_end,
        "evidence_id": evidence_id,
        "extractor": "upsert",
    });
    (evidence_id, entry)
}

/// Serializes the process-wide write-timeout override used by tests. Without
/// this lock one test's `NEUROSTRATA_WRITE_TIMEOUT_SECS` changes another
/// test's write budget, and restoring a previously observed value can leave a
/// stale budget behind when two tests overlap.
#[cfg(test)]
pub(crate) static WRITE_TIMEOUT_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct WriteTimeoutEnvGuard {
    previous: Option<String>,
    _held: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl WriteTimeoutEnvGuard {
    pub(crate) fn set(secs: &str) -> Self {
        let held = WRITE_TIMEOUT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var("NEUROSTRATA_WRITE_TIMEOUT_SECS").ok();
        unsafe { std::env::set_var("NEUROSTRATA_WRITE_TIMEOUT_SECS", secs) };
        Self {
            previous,
            _held: held,
        }
    }
}

#[cfg(test)]
impl Drop for WriteTimeoutEnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe { std::env::set_var("NEUROSTRATA_WRITE_TIMEOUT_SECS", value) },
            None => unsafe { std::env::remove_var("NEUROSTRATA_WRITE_TIMEOUT_SECS") },
        }
    }
}

/// How long a write may wait for the turn and run its statement. One budget
/// covers both, so a caller cannot spend the whole deadline queueing and then
/// be told the statement is fine.
pub(super) fn write_turn_budget() -> std::time::Duration {
    write_timeout()
}

/// The most a write budget may be: one year. Named once because the
/// environment budget is clamped to it and an unrepresentable `Instant`
/// deadline saturates to it, so both ends agree instead of one silently
/// shrinking to a day (P3-4).
pub(super) const MAX_WRITE_BUDGET_SECS: u64 = 86_400 * 365;

/// [`MAX_WRITE_BUDGET_SECS`] as a duration: the ceiling a cap-lock deadline
/// saturates at when the requested wait is not representable.
pub(super) const MAX_CAP_LOCK_WAIT: std::time::Duration =
    std::time::Duration::from_secs(MAX_WRITE_BUDGET_SECS);

/// How long a write may wait before the caller is told the database is busy.
/// Override with NEUROSTRATA_WRITE_TIMEOUT_SECS where an unusually large
/// database makes the default too tight.
pub(super) fn write_timeout() -> std::time::Duration {
    let secs = std::env::var("NEUROSTRATA_WRITE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(30);
    // MEDIUM 4822961571: cap at one year so downstream `Instant` arithmetic
    // (compute_cap_lock_deadline) never sees an absurd budget; the helper still
    // guards overflow for any other caller.
    std::time::Duration::from_secs(secs.min(MAX_WRITE_BUDGET_SECS))
}

/// How long a full-store migration may wait. A migration runs the whole store
/// through one write turn — a row-by-row rewrite that is bounded by the store's
/// row count, not by a single statement — so it legitimately outlasts the
/// per-write budget (`write_timeout`). The per-write budget is a defence against
/// one stuck statement; a migration is not "stuck" just because it is still
/// walking thousands of rows. Override with NEUROSTRATA_MIGRATION_TIMEOUT_SECS.
pub(super) fn migration_write_budget() -> std::time::Duration {
    let secs = std::env::var("NEUROSTRATA_MIGRATION_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(600);
    std::time::Duration::from_secs(secs.min(u32::MAX as u64))
}

/// The queue-wait default, and the hard cap on any configured value.
const WRITE_QUEUE_WAIT_DEFAULT_MS: u64 = 250;
const WRITE_QUEUE_WAIT_CAP_MS: u64 = 60_000;

/// Parse one `NEUROSTRATA_WRITE_QUEUE_WAIT_MS` value (milliseconds). A
/// malformed, zero, or negative value falls back to the default with a
/// warning instead of silently changing the contract; a huge value is capped.
/// Split out so a test can exercise every shape without touching the process
/// environment.
pub(super) fn parse_write_queue_wait_ms(raw: Option<&str>) -> u64 {
    match raw {
        None => WRITE_QUEUE_WAIT_DEFAULT_MS,
        Some(value) => match value.trim().parse::<u64>() {
            Ok(ms) if ms > 0 => ms.min(WRITE_QUEUE_WAIT_CAP_MS),
            _ => {
                tracing::warn!(
                    value,
                    "NEUROSTRATA_WRITE_QUEUE_WAIT_MS must be a positive integer of milliseconds; using the default"
                );
                WRITE_QUEUE_WAIT_DEFAULT_MS
            }
        },
    }
}

/// How long a writer may wait for the write turn before reporting store-busy.
/// Read once per process. The wait is independent of the execution budget: a
/// migration queued behind a stuck holder must fail promptly, not after the
/// full 600 s migration budget. Any configured value is capped at 60 s, so one
/// admitted write waits at most 60 s for the turn plus its own execution
/// budget -- up to 660 s for a migration, since the two phases are budgeted
/// separately on purpose (F0578).
///
/// Owner decision F0568 keeps this short fail-fast queue wait global for ALL
/// admitted writes, not only migrations: ordinary writes, recovery writes and
/// migrations all report store-busy within the same queue bound while leaving
/// the execution deadline to start fresh after turn acquisition. A caller
/// queued behind a stuck holder therefore cannot consume its whole execution
/// budget waiting for the turn; the bound is configurable through
/// `NEUROSTRATA_WRITE_QUEUE_WAIT_MS` and capped at 60 s.
pub(super) fn write_queue_wait_budget() -> std::time::Duration {
    #[cfg(test)]
    if let Ok(wait) = TURN_WAIT.try_with(|wait| *wait) {
        return wait;
    }
    static BUDGET: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        let raw = std::env::var("NEUROSTRATA_WRITE_QUEUE_WAIT_MS").ok();
        std::time::Duration::from_millis(parse_write_queue_wait_ms(raw.as_deref()))
    })
}

/// Diagnostic counters for work handed to the engine.
///
/// Process-wide on purpose: there is one store per process, and the question
/// they exist to answer -- does blocking work pile up and never come back -- is
/// about the process, not about any one call.
///
/// `STARTED` minus `FINISHED` is how many engine calls are inside lbug right
/// now. If that number climbs and does not come down, a deadline that could not
/// cancel its statement has left the work running, which is the hypothesis these
/// were added to test.
pub static ENGINE_CALLS_STARTED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub static ENGINE_CALLS_FINISHED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Writes whose caller gave up. The statement may still be running.
pub static WRITES_ABANDONED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Times the engine refused a second write transaction.
pub static WRITE_COLLISIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Reads that gave up waiting for the store turn before an engine call began.
pub static READ_TURNS_BUSY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Held by every test that makes a read give up busy, so the test that
/// counts [`READ_TURNS_BUSY`] sees only its own increment. Async-aware, so
/// a guard may be held across awaits: each `#[tokio::test]` runs on its own
/// runtime and thread, and a waiter yields instead of blocking that runtime.
#[cfg(test)]
pub(crate) static READ_TURNS_BUSY_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// How many engine calls are inside lbug right now.
pub fn engine_in_flight() -> u64 {
    ENGINE_CALLS_STARTED
        .load(std::sync::atomic::Ordering::Relaxed)
        .saturating_sub(ENGINE_CALLS_FINISHED.load(std::sync::atomic::Ordering::Relaxed))
}

/// The counters as a line worth logging.
pub fn engine_stats() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "{} in flight ({} started, {} finished), {} abandoned, {} collisions, {} read-turns busy",
        engine_in_flight(),
        ENGINE_CALLS_STARTED.load(Relaxed),
        ENGINE_CALLS_FINISHED.load(Relaxed),
        WRITES_ABANDONED.load(Relaxed),
        WRITE_COLLISIONS.load(Relaxed),
        READ_TURNS_BUSY.load(Relaxed)
    )
}

/// How many times a write retries after being refused the write transaction.
/// Waits are 25ms, 50ms and so on, and the caller's deadline caps the total
/// regardless, so this only decides how patient a single attempt is.
pub(super) const WRITE_COLLISION_RETRIES: u32 = 6;
