//! Daemon-native incremental AST freshness: watcher core vocabulary, ports,
//! and pure decisions. This module owns the normalized event contract and the
//! pure debounce, flush, and backoff decisions shared by the watcher core.
//!
//! The core API is consumed by the daemon and MCP adapters composed onto this
//! module; until that composition lands, items here are intentionally public
//! even where the binary target cannot reach them.

use anyhow::{Context, Result};
use async_trait::async_trait;
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Error, Event, EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchUnwatchReq {
    pub namespace: String,
    pub dir_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchStatusQuery {
    pub namespace: Option<String>,
}

pub const QUIET_PERIOD: Duration = Duration::from_millis(300);
pub const MAX_WINDOW: Duration = Duration::from_secs(2);
pub const BACKOFF_STEPS_SECS: &[u64] = &[1, 2, 4, 8, 16, 30];
pub const MAX_RENAME_COOKIES: usize = 1024;
/// An orphaned rename cookie -- a `From` whose `To` never arrived -- is
/// pruned after this long, so the bounded map does not retain stale entries
/// for the process lifetime (P3-4).
pub const RENAME_COOKIE_TTL: Duration = Duration::from_secs(300);
// Native events are staged in a bounded channel. Duplicate paths still in
// flight are coalesced, so a burst of writes to one file cannot fill it.
pub const MAX_QUEUED_EVENTS: usize = 4096;

fn event_queue_key(event: &WatchEvent) -> (WatchEventKind, PathBuf) {
    (
        event.kind,
        event.new_path.clone().unwrap_or_else(|| event.path.clone()),
    )
}

/// Stage one native event for the core. Events whose (kind, path) is already
/// queued are coalesced: keying on the kind as well as the path keeps a queued
/// `Create` from swallowing the same path's `Remove` later in an FSEvents
/// batch (neurostrata-xhpj). A full channel drops the event, but its root is
/// recorded in `dropped_roots` so the core can re-ingest it: the "next event
/// re-ingests the whole root" premise fails when the dropped event was the
/// root's only edit.
fn enqueue_coalesced(
    tx: &tokio::sync::mpsc::Sender<WatchEvent>,
    queued: &Mutex<HashSet<(WatchEventKind, PathBuf)>>,
    dropped_roots: &Mutex<HashSet<PathBuf>>,
    watched_roots: &Mutex<HashSet<PathBuf>>,
    event: WatchEvent,
) {
    let key = event_queue_key(&event);
    let mut queued = match queued.lock() {
        Ok(queued) => queued,
        Err(_) => return,
    };
    if !queued.insert(key.clone()) {
        return;
    }
    let Err(err) = tx.try_send(event) else {
        return;
    };
    let event = err.into_inner();
    queued.remove(&key);
    drop(queued);
    // Durable overflow marker: the event loop folds these roots back in so a
    // single dropped edit cannot leave its root stale indefinitely. Resolve the
    // roots only now: overflow is rare, and canonicalization belongs neither on
    // the common path (R20) nor under the dropped-roots lock (N1).
    //
    // A rename touches both sides and they may live in different (nested)
    // watched roots, so both sides are resolved whichever one `event.root`
    // names (A-N1); one snapshot serves them. The `/` no-match sentinel is
    // never recorded as a root -- it would re-ingest nothing and hide the loss
    // (R3) -- and neither is an unregistered root.
    let registered: HashSet<PathBuf> = watched_roots
        .lock()
        .map(|roots| roots.clone())
        .unwrap_or_else(|poisoned| recover_poisoned(poisoned).clone());
    let mut overflow_roots: Vec<PathBuf> = Vec::new();
    if registered.contains(&event.root) {
        overflow_roots.push(event.root.clone());
    }
    if let Some(new_path) = event.new_path.as_ref() {
        overflow_roots.extend(
            [
                containing_watched_root_in(&event.path, &registered),
                containing_watched_root_in(new_path, &registered),
            ]
            .into_iter()
            .flatten(),
        );
    }
    if let Ok(mut roots) = dropped_roots.lock() {
        roots.extend(overflow_roots);
    }
}

/// Host default for a gone path whose kind is unlabelled/ambiguous (unlabelled
/// rename source, generic Modify translated to Remove after NotFound, or
/// RemoveKind::Any/Other). On non-Windows hosts this is `true`: a moved file
/// named `build` must drop its node, and the price is one extra ingest when a
/// skipped folder is renamed/removed unlabelled. On Windows this is `false`
/// except when the backend labels the removal as a file (`RemoveKind::File` is
/// handled explicitly, not by this default).
///
/// This is a host-default heuristic (not a backend proof): TOCTOU races and
/// unlabelled kinds mean the answer can be approximate. The tradeoff is
/// deliberate — preventing stale nodes is preferred over an occasional extra
/// ingest.
const UNLABELLED_GONE_PATH_IS_A_FILE: bool = !cfg!(windows);

/// `NotFound` and (on Unix) `ENOTDIR` both mean the path is absent: ENOTDIR
/// happens when a parent component is a file, so the named path cannot exist.
fn is_not_found_like(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ENOTDIR)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// Was a rename's old path a file? A rename moves the entry, so a regular
/// file at the destination says yes and a folder there says no. Without
/// this, moving `scripts/build` into `target/` would leave its node: the old
/// path would count as a folder and the new one is skipped.
///
/// The answer must agree with the ingest walk, which never ingests a
/// symlink (`is_regular_file` reads `symlink_metadata`): a symlink at the
/// destination means the moved object was a symlink, so there is no node to
/// drop and the old path keeps the folder rule. Classifying a link as an
/// entry would instead let a skipped-directory name through the removal
/// filter for a path the walk never ingested. A destination that is already
/// gone says nothing, so the host's default decides.
///
/// Inherent TOCTOU: the destination may be recreated/retyped between the
/// native event and this stat; we classify from observed state at translation.
fn rename_source_was_file(destination: &Path) -> bool {
    match std::fs::symlink_metadata(destination) {
        Ok(meta) => meta.is_file(),
        Err(error) if is_not_found_like(&error) => UNLABELLED_GONE_PATH_IS_A_FILE,
        // Unreadable for another reason (permissions, ELOOP, race): the answer
        // is unknown. Do not claim "file" — unknown is not proof of
        // deletion/kind, and a false file claim could retire a live node.
        // Warn, not debug: the default log level must show a path whose kind
        // could not be read, since the consequence is a possibly stale node.
        Err(error) => {
            tracing::warn!(
                "rename destination {} unreadable ({}); treating kind as unknown",
                destination.display(),
                error
            );
            false
        }
    }
}

/// Whether the unlabelled side of an FSEvents/kqueue rename is gone. Only
/// `NotFound` (or `ENOTDIR`) proves it. Any other metadata error (permissions,
/// race, ELOOP) is unknown; treat as not-gone so we do not convert a live path
/// into a removal.
fn unlabelled_rename_side_is_gone(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => false,
        Err(error) if is_not_found_like(&error) => true,
        // Warn, not debug: same reason as `rename_source_was_file` above.
        Err(error) => {
            tracing::warn!(
                "unlabelled rename path {} unreadable ({}); treating as not gone",
                path.display(),
                error
            );
            false
        }
    }
}

/// What a native removal told us about the removed entry (F0395).
///
/// `Any` and `Other` both leave file-vs-folder unknown, but they are
/// distinct backend signals: `Any` is "no label", `Other` is "a
/// backend-specific kind outside File/Folder/Any". Keeping them apart means
/// a future backend-specific rule can split them without re-deriving the
/// match, and the host default is applied knowingly to each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovalKind {
    File,
    Folder,
    /// The backend did not label the kind (Windows ReadDirectoryChangesW and
    /// kqueue commonly report this).
    Unlabelled,
    /// A backend-specific removal kind outside File/Folder/Any.
    BackendSpecific,
}

impl RemovalKind {
    fn from_native(kind: &RemoveKind) -> Self {
        match kind {
            RemoveKind::File => Self::File,
            RemoveKind::Folder => Self::Folder,
            RemoveKind::Any => Self::Unlabelled,
            RemoveKind::Other => Self::BackendSpecific,
        }
    }

    /// Was the gone path a file? A labelled kind proves it; an unlabelled or
    /// backend-specific one falls to the host default.
    fn was_file(self) -> bool {
        match self {
            Self::File => true,
            Self::Folder => false,
            Self::Unlabelled | Self::BackendSpecific => UNLABELLED_GONE_PATH_IS_A_FILE,
        }
    }
}

/// Whether a normalized event's old path was a file. One derivation feeds both
/// the paired rename path (destination known) and the main match (destination
/// may be absent), so a fix to one cannot silently miss the other.
fn removed_file_for(kind: WatchEventKind, native: &EventKind, new_path: Option<&Path>) -> bool {
    match kind {
        WatchEventKind::Remove => match native {
            EventKind::Remove(native) => RemovalKind::from_native(native).was_file(),
            // A native Create translated to Remove because the path is
            // already gone (macOS FSEvents coalesces a create-then-delete
            // into one batch): the backend's label still names the kind.
            EventKind::Create(create_kind) => match create_kind {
                CreateKind::File => true,
                CreateKind::Folder => false,
                _ => UNLABELLED_GONE_PATH_IS_A_FILE,
            },
            // The old side of a rename whose destination was never seen:
            // moved out of the watched root, or the pair was lost.
            EventKind::Modify(ModifyKind::Name(_)) => UNLABELLED_GONE_PATH_IS_A_FILE,
            // A generic Modify translated to Remove because the path stat'd as
            // NotFound (raced modify-then-delete). Host default applies.
            EventKind::Modify(_) => UNLABELLED_GONE_PATH_IS_A_FILE,
            _ => false,
        },
        WatchEventKind::Rename => new_path.is_some_and(rename_source_was_file),
        _ => false,
    }
}

/// One pending rename half, keyed by everything that identifies it: the
/// watched root it was attributed to, the tracker cookie, and the From-side
/// path. The From path in the key keeps a reused cookie from overwriting an
/// earlier pending rename in the same root (P3-1); the root is a dedicated
/// field instead of the wire-level sentinel spelling (D-P2-1).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct PendingRenameKey {
    root: PathBuf,
    cookie: usize,
    from: PathBuf,
}

/// When one pending half was inserted.
#[derive(Clone, Copy, Debug)]
struct PendingRename {
    at: tokio::time::Instant,
}

type PendingRenameMap = HashMap<PendingRenameKey, PendingRename>;

/// Least recently inserted pending key. Equal instants break on the full key
/// so eviction never depends on HashMap iteration order (P3-8).
fn oldest_pending_key(pending: &PendingRenameMap) -> Option<PendingRenameKey> {
    pending
        .iter()
        .min_by(|a, b| a.1.at.cmp(&b.1.at).then_with(|| a.0.cmp(b.0)))
        .map(|(key, _)| key.clone())
}

/// Least recently inserted pending key attributed to `root`, if that root
/// has any: the per-root victim that keeps one busy root from evicting
/// another root's fresh entry (D-P3-3).
fn oldest_pending_key_in_root(pending: &PendingRenameMap, root: &Path) -> Option<PendingRenameKey> {
    pending
        .iter()
        .filter(|(key, _)| key.root == root)
        .min_by(|a, b| a.1.at.cmp(&b.1.at).then_with(|| a.0.cmp(b.0)))
        .map(|(key, _)| key.clone())
}

/// Insert a pending rename into the bounded map, evicting the oldest entry
/// only when the key is new and the map is full (P3-9): re-inserting an
/// existing key must never evict an unrelated pending rename.
fn insert_pending_rename(
    pending: &mut PendingRenameMap,
    root: PathBuf,
    cookie: usize,
    from: PathBuf,
    at: tokio::time::Instant,
) {
    // Prune orphaned cookies first: both halves of a rename arrive together,
    // so an entry older than the TTL can no longer pair (P3-4).
    pending.retain(|_, half| at.saturating_duration_since(half.at) <= RENAME_COOKIE_TTL);
    let key = PendingRenameKey { root, cookie, from };
    if !pending.contains_key(&key) && pending.len() >= MAX_RENAME_COOKIES {
        // The cap is global, but the victim comes from the incoming key's
        // own root whenever that root has one: a busy root then recycles
        // its own oldest half instead of evicting a fresh entry another
        // root just inserted (D-P3-3). Only a root with nothing pending
        // falls back to the global oldest.
        let victim =
            oldest_pending_key_in_root(pending, &key.root).or_else(|| oldest_pending_key(pending));
        if let Some(old_key) = victim {
            pending.remove(&old_key);
        }
    }
    pending.insert(key, PendingRename { at });
}

/// The most recently inserted pending half in `root` for `cookie`: a reused
/// tracker id consumes its newest From first, and the full-key tiebreak
/// makes the choice independent of map order (P3-1).
fn newest_pending_in_root(
    pending: &PendingRenameMap,
    root: &Path,
    cookie: usize,
) -> Option<PendingRenameKey> {
    pending
        .keys()
        .filter(|key| key.root == root && key.cookie == cookie)
        .max_by(|a, b| pending[a].at.cmp(&pending[b].at).then_with(|| b.cmp(a)))
        .cloned()
}

/// Normalize a path for identity/comparison by resolving the longest existing
/// prefix and appending the missing tail lexically.
///
/// This serves watched roots (which exist) and arbitrary event paths,
/// including rename sources that are already gone (R23): a plain
/// `canonicalize` refuses a missing path and would silently compare different
/// spellings of the same location. Resolving only the existing prefix matches
/// the service layer's `check_caller_path` policy instead of diverging from it
/// on non-existent tails (R21).
fn normalize_watch_path(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(mut base) = dunce::canonicalize(&existing) {
            for component in tail.iter().rev() {
                base.push(component);
            }
            return base;
        }
        if existing.is_absolute() && existing.ends_with("..") {
            // A `..` in a missing tail is resolved lexically against the real
            // prefix: for identity comparison `/a/missing/..` and `/a` name
            // the same location, and echoing the raw spelling made the two
            // compare unequal. This helper is infallible, so it cannot mirror
            // `check_caller_path`'s refusal of a `..` remainder exactly; the
            // service refuses such a raw path before it reaches here, so this
            // branch only affects direct callers and tests (P3-4). A relative
            // `..` is left as written: it is resolved against a caller working
            // directory this helper does not know, and the service always
            // passes absolute paths.
            let Some(target) = existing.parent() else {
                return path.to_path_buf();
            };
            let mut resolved = normalize_watch_path(target);
            resolved.pop();
            for component in tail.iter().rev() {
                resolved.push(component);
            }
            return resolved;
        }
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                existing.pop();
            }
            // Relative path with no existing prefix: keep the caller's
            // spelling rather than inventing an absolute root.
            None => return path.to_path_buf(),
        }
    }
}

/// Recover a poisoned lock's data, warning once per process: a poison means a
/// holder panicked, and silently carrying on hides that from the operator
/// (N-D3). Once, because a poisoned lock stays poisoned -- every later
/// acquisition would otherwise repeat the same warning.
fn recover_poisoned<T>(poisoned: std::sync::PoisonError<T>) -> T {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(
            "recovered a poisoned lock after a holder panicked; using its last written state"
        );
    }
    poisoned.into_inner()
}

/// Wire-level root field: the containing root, or `/` as the no-match
/// sentinel. The sentinel is a display convention only -- internal decisions
/// carry `Option<PathBuf>`, so a genuinely registered `/` root is never
/// confused with "no root" (NF2, P2-7).
fn root_or_sentinel(root: Option<&PathBuf>) -> PathBuf {
    root.cloned().unwrap_or_else(|| PathBuf::from("/"))
}

/// Resolve the watched root that contains `path` from an already-snapshotted
/// set. No lock is taken here: canonicalization must never run while the
/// `watched_roots` mutex is held (N1). Returns `None` for no match; callers
/// that need the wire-level field use [`root_or_sentinel`].
///
/// Matching is the union of two arms (R4): the canonicalized path against a
/// stored canonical root, and the raw path against the stored spelling. The
/// raw arm keeps best-effort attribution for gone sources; it never widens
/// what is *registered*, only what an event is attributed to. The deepest
/// match wins -- component depth, not byte length, so a spelling cannot skew
/// identity (P3-5); on equal depth a normalized-arm match beats a raw-only one
/// (R5), then the lexicographically smallest root decides (N2). Set iteration
/// order never decides.
fn containing_watched_root_in(path: &Path, roots: &HashSet<PathBuf>) -> Option<PathBuf> {
    let normalized = normalize_watch_path(path);
    let mut best: Option<(&PathBuf, bool)> = None;
    for root in roots {
        let normalized_match = normalized.starts_with(root);
        if !(normalized_match || path.starts_with(root)) {
            continue;
        }
        let better = match best {
            None => true,
            Some((candidate, candidate_normalized)) => {
                root.components()
                    .count()
                    .cmp(&candidate.components().count())
                    // Equal depth: the canonical arm names the physical
                    // container, the raw arm only a spelling.
                    .then_with(|| normalized_match.cmp(&candidate_normalized))
                    .then_with(|| candidate.cmp(root))
                    == std::cmp::Ordering::Greater
            }
        };
        if better {
            best = Some((root, normalized_match));
        }
    }
    best.map(|(root, _)| root.clone())
}

/// Lock-taking convenience wrapper for tests and non-hot-path callers.
///
/// A poisoned lock still holds a readable set, so it is recovered rather than
/// treated as "no roots watched": the fallback is about no match, not about a
/// panic elsewhere (C-N2). Production call sites snapshot the set first and use
/// [`containing_watched_root_in`], so canonicalization never runs under the
/// lock (N1).
#[cfg(test)]
fn containing_watched_root(path: &Path, watched_roots: &Mutex<HashSet<PathBuf>>) -> PathBuf {
    let roots = watched_roots.lock().unwrap_or_else(recover_poisoned);
    let matched = containing_watched_root_in(path, &roots);
    root_or_sentinel(matched.as_ref())
}

/// True when two watched roots share a path hierarchy (one contains the
/// other). A rename that crosses an outer/nested boundary reports each side in
/// its own containing root, so the exact `(root, cookie)` key misses; pairing
/// is allowed only across overlapping roots, never between unrelated ones.
fn roots_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Total order over pending-rename candidates: larger is better. Most
/// specific root first by component depth -- a byte length is a proxy that a
/// spelling can skew, while depth is the containment property that matters
/// (P3-5) -- then most recent insertion, then the lexicographically smallest
/// root.
///
/// Extracted so every leg has a direct oracle (NF1): two distinct overlapping
/// roots can never tie on depth, so recency and lexicographic legs are
/// unreachable through the filter alone.
fn pending_candidate_cmp(
    a: (&PendingRenameKey, &PendingRename),
    b: (&PendingRenameKey, &PendingRename),
) -> std::cmp::Ordering {
    a.0.root
        .components()
        .count()
        .cmp(&b.0.root.components().count())
        .then_with(|| a.1.at.cmp(&b.1.at))
        .then_with(|| b.0.cmp(a.0))
}

/// Choose which pending rename a reused tracker id consumes when its exact
/// `(root, cookie)` key missed. Only candidates whose root overlaps the
/// destination's root are eligible, and both roots must be registered: the
/// no-match sentinel is `None` (wire-level `/`), which must not make root
/// scoping vacuous (NF2).
///
/// The choice is deterministic (NF1): see [`pending_candidate_cmp`]. HashMap
/// iteration order never decides. When several candidates remain at the same
/// most-specific depth, the rename is ambiguous and is left unpaired so the
/// destination falls back to existing upsert/remove behavior.
fn most_specific_overlapping_pending<'a, I>(
    candidates: I,
    cookie: usize,
    watch_root: Option<&Path>,
    registered: &HashSet<PathBuf>,
) -> Option<PendingRenameKey>
where
    I: IntoIterator<Item = (&'a PendingRenameKey, &'a PendingRename)>,
{
    let eligible: Vec<_> = candidates
        .into_iter()
        .filter(|(key, _)| {
            key.cookie == cookie
                && watch_root.is_some_and(|destination| {
                    roots_overlap(&key.root, destination) && registered.contains(destination)
                })
                && registered.contains(&key.root)
        })
        .collect();
    let best = eligible
        .iter()
        .copied()
        .max_by(|a, b| pending_candidate_cmp(*a, *b))?;
    let best_depth = best.0.root.components().count();
    let best_count = eligible
        .iter()
        .filter(|(k, _)| k.root.components().count() == best_depth)
        .count();
    if best_count > 1 {
        return None;
    }
    Some(best.0.clone())
}

/// Translate a native `Create` for `path` (neurostrata-xhpj). macOS FSEvents
/// coalesces a create-then-delete into one batch, so a `Create` can arrive
/// for a path that is already gone; when `check_absent` is set such a path
/// translates to `Remove` instead, mirroring the raced-delete arms for
/// `Modify` and `Any | Other`. Only a proven NotFound/ENOTDIR converts; any
/// other stat failure keeps `Create` (unknown != deleted) and is logged.
fn translate_create_for_path(path: &Path, check_absent: bool) -> WatchEventKind {
    if !check_absent {
        return WatchEventKind::Create;
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if is_not_found_like(&error) => WatchEventKind::Remove,
        Err(error) => {
            tracing::debug!(
                "create path {} unreadable ({}); keeping Create (unknown != deleted)",
                path.display(),
                error
            );
            WatchEventKind::Create
        }
        Ok(_) => WatchEventKind::Create,
    }
}

/// Translate one native notification into the normalized core event. Returns
/// `None` for read-side notifications: ingesting a root reads its files, and
/// re-enqueuing those reads would make a watched root re-ingest itself forever.
fn translate_native_event(
    event: &Event,
    pending_renames: &Mutex<PendingRenameMap>,
    watched_roots: &Mutex<HashSet<PathBuf>>,
) -> Option<WatchEvent> {
    translate_native_event_with_create_absent(
        event,
        pending_renames,
        watched_roots,
        cfg!(target_os = "macos"),
    )
}

/// [`translate_native_event`] with an explicit absent-`Create` check, so tests
/// exercise the macOS FSEvents translation on any host.
fn translate_native_event_with_create_absent(
    event: &Event,
    pending_renames: &Mutex<PendingRenameMap>,
    watched_roots: &Mutex<HashSet<PathBuf>>,
    check_absent_create: bool,
) -> Option<WatchEvent> {
    let path = event.paths.first().cloned().unwrap_or_default();
    // One snapshot for the whole event: the root attributed to the path and
    // the registered set consulted by the To fallback must agree, or a
    // concurrent registration change skews them apart (P2-6). Poisoned locks
    // still hold a readable set, so they are recovered (C-N2).
    let registered: HashSet<PathBuf> = watched_roots
        .lock()
        .map(|roots| roots.clone())
        .unwrap_or_else(|poisoned| recover_poisoned(poisoned).clone());
    let watch_root = containing_watched_root_in(&path, &registered);
    let (kind, new_path) = match &event.kind {
        EventKind::Access(_) => return None,
        EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::AccessTime)) => {
            return None;
        }
        EventKind::Create(_) => (translate_create_for_path(&path, check_absent_create), None),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            if event.paths.len() >= 2 {
                // paths[0] is the old path, paths[1] the destination.
                (WatchEventKind::Rename, Some(event.paths[1].clone()))
            } else {
                (WatchEventKind::Modify, None)
            }
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            // Only a root we actually watch may enter the pending map: the
            // no-match sentinel is not a root, and admitting it would let it
            // occupy (and evict from) the bounded map (P2-5).
            if let (Some(root), Some(cookie)) = (watch_root.as_ref(), event.tracker()) {
                let mut pending = pending_renames.lock().unwrap_or_else(recover_poisoned);
                // Bounded insertion: oldest evicted first, deterministic on a
                // tie (P3-8), a re-insert of an existing key evicts nothing
                // (P3-9), and a busy root recycles its own oldest half before
                // any other root's (D-P3-3).
                insert_pending_rename(
                    &mut pending,
                    root.clone(),
                    cookie,
                    path.clone(),
                    tokio::time::Instant::now(),
                );
            }
            (WatchEventKind::Remove, None)
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            let resolved_new = path.clone();
            let paired = {
                let mut pending = pending_renames.lock().unwrap_or_else(recover_poisoned);
                event.tracker().and_then(|cookie| {
                    // The snapshot above is authoritative for this event:
                    // `watch_root` is always a root from it, so an exact key
                    // can never name a root that is no longer registered
                    // (P2-2). Fallback candidates were inserted by earlier
                    // events, so both of their sides are re-checked (NF2).
                    // A reused cookie consumes its newest half in this root,
                    // never an older From that would mis-pair (P3-1).
                    if let Some(root) = watch_root.as_ref()
                        && let Some(key) = newest_pending_in_root(&pending, root, cookie)
                    {
                        return pending.remove(&key).map(|half| (key.from, half.at));
                    }
                    // A move across a watched-root boundary (outer <-> nested)
                    // is one rename whose two sides land in different
                    // containing roots. Pair a reused tracker id only when the
                    // roots overlap; unrelated roots must never exchange one.
                    // See `most_specific_overlapping_pending` for the order
                    // and the NF2 registration filter.
                    let related = most_specific_overlapping_pending(
                        pending.iter(),
                        cookie,
                        watch_root.as_deref(),
                        &registered,
                    );
                    related.and_then(|key| pending.remove(&key).map(|half| (key.from, half.at)))
                })
            };
            if let Some((old, _)) = paired {
                let removed_file =
                    removed_file_for(WatchEventKind::Rename, &event.kind, Some(&resolved_new));
                return Some(WatchEvent {
                    root: root_or_sentinel(watch_root.as_ref()),
                    path: old,
                    kind: WatchEventKind::Rename,
                    new_path: Some(resolved_new),
                    removed_file,
                });
            }
            // Unpaired `To` without `From`: treat as upsert at this path.
            (WatchEventKind::Create, None)
        }
        // FSEvents and kqueue report both sides of a rename as `Name(Any)`;
        // the side that is gone is the old path, so it is a removal.
        EventKind::Modify(ModifyKind::Name(RenameMode::Any))
            if unlabelled_rename_side_is_gone(&path) =>
        {
            (WatchEventKind::Remove, None)
        }
        // A raced modify-then-delete can surface as Modify for a path that is
        // already gone. Only a proven NotFound/ENOTDIR is translated to Remove;
        // other stat errors stay Modify (unknown != deleted) and are logged.
        EventKind::Modify(_) => match std::fs::symlink_metadata(&path) {
            Err(error) if is_not_found_like(&error) => (WatchEventKind::Remove, None),
            Err(error) => {
                tracing::debug!(
                    "modify path {} unreadable ({}); keeping Modify (unknown != deleted)",
                    path.display(),
                    error
                );
                (WatchEventKind::Modify, None)
            }
            Ok(_) => (WatchEventKind::Modify, None),
        },
        EventKind::Remove(_) => (WatchEventKind::Remove, None),
        // Unknown top-level kinds: apply the same NotFound translation as
        // Modify so a raced delete is not silently kept as Modify.
        EventKind::Any | EventKind::Other => match std::fs::symlink_metadata(&path) {
            Err(error) if is_not_found_like(&error) => (WatchEventKind::Remove, None),
            Err(error) => {
                tracing::debug!(
                    "unknown-kind path {} unreadable ({}); keeping Modify (unknown != deleted)",
                    path.display(),
                    error
                );
                (WatchEventKind::Modify, None)
            }
            Ok(_) => (WatchEventKind::Modify, None),
        },
    };
    // notify labels removals differently by backend: Linux/inotify may label a
    // file removal as RemoveKind::File; macOS/FSEvents may label File/Folder;
    // Windows ReadDirectoryChangesW and kqueue commonly report RemoveKind::Any.
    // The path is already gone, so kind can be unlabelled — `removed_file_for`
    // applies host-default heuristics (non-Windows: treat unlabelled gone path
    // as file to avoid stale nodes; Windows: keep folder rule). Any
    // stat/TOCTOU uncertainty is handled inside the helpers above.
    let removed_file = removed_file_for(kind, &event.kind, new_path.as_deref());
    Some(WatchEvent {
        root: root_or_sentinel(watch_root.as_ref()),
        path,
        kind,
        new_path,
        removed_file,
    })
}

// Test-only fake source; shared by this module's tests and the MCP shim tests.
#[cfg(test)]
pub struct TestEventSource {
    // Held so the channel stays open while run() awaits recv() in loop tests.
    #[allow(dead_code)]
    pub tx: tokio::sync::mpsc::UnboundedSender<WatchEvent>,
    rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<WatchEvent>>,
    watched: std::sync::Mutex<Vec<PathBuf>>,
    unwatched: std::sync::Mutex<Vec<PathBuf>>,
}

#[cfg(test)]
impl TestEventSource {
    pub fn channel() -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            tx,
            rx: tokio::sync::Mutex::new(rx),
            watched: std::sync::Mutex::new(Vec::new()),
            unwatched: std::sync::Mutex::new(Vec::new()),
        }
    }
}
#[cfg(test)]
#[async_trait]
impl WatchEventSource for TestEventSource {
    async fn recv(&self) -> Option<WatchEvent> {
        self.rx.lock().await.recv().await
    }

    fn watch_root(&self, root: &Path) -> Result<(), String> {
        self.watched.lock().unwrap().push(root.to_path_buf());
        Ok(())
    }

    fn unwatch_root(&self, root: &Path) -> Result<(), String> {
        self.unwatched.lock().unwrap().push(root.to_path_buf());
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Registration {
    pub namespace: String,
    pub canonical_path: PathBuf,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

impl Registration {
    pub fn key(&self) -> (String, PathBuf) {
        (self.namespace.clone(), self.canonical_path.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WatchEventKind {
    Create,
    Modify,
    Remove,
    Rename,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WatchEvent {
    pub root: PathBuf,
    pub path: PathBuf,
    pub kind: WatchEventKind,
    pub new_path: Option<PathBuf>,
    /// True when the old path should be treated as a removed file (not a
    /// folder): a `Remove` labelled as a file; an unlabelled remove/rename
    /// side on non-Windows hosts (host default heuristic); a `Rename` whose
    /// destination is a regular file; or a raced Modify->NotFound.
    /// False for folder removals, unknown stat errors (not proof), and
    /// Windows unlabelled removals. This is intentionally a narrow bool
    /// (known-file vs unknown/folder), not a full epistemic enum.
    pub removed_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PathEffect {
    pub path: PathBuf,
    pub upsert: bool,
    /// Carried from `WatchEvent::removed_file` for the removed path (a
    /// rename's old path); never set on an upsert.
    pub removed_file: bool,
}

#[async_trait]
pub trait WatchEventSource: Send + Sync {
    async fn recv(&self) -> Option<WatchEvent>;
    fn watch_root(&self, root: &Path) -> Result<(), String>;
    fn unwatch_root(&self, root: &Path) -> Result<(), String>;
    /// Roots whose events were dropped because the staging channel was full.
    /// Draining the returned set transfers the overflow marker to the core.
    /// Sources without bounded staging have no overflow to report.
    fn take_dropped_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

pub trait WatchRegistrationStore: Send + Sync {
    fn load(&self) -> anyhow::Result<Vec<Registration>>;
    fn save(&self, regs: &[Registration]) -> anyhow::Result<()>;
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TriggerOutcome {
    pub state: TriggerState,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TriggerState {
    Finished,
    Failed,
}

#[async_trait]
pub trait IngestTrigger: Send + Sync {
    async fn trigger(
        &self,
        namespace: &str,
        canonical_path: &str,
    ) -> anyhow::Result<TriggerOutcome>;
}

/// A rename whose destination is a symlink moved a link, not a regular file:
/// the walk never ingests a symlink, so `removed_file` is false. A
/// skipped-name old path can still hold a stale graph node from when it was a
/// regular file (for example after an unreconciled replacement on Windows),
/// and the ordinary filter rejects both the gone skipped-name path and the
/// symlink destination. Let the old side use the removed-file filter as a
/// reconciliation trigger so the root still re-ingests and clears it.
fn rename_symlink_source_needs_reconcile(event: &WatchEvent, effect: &PathEffect) -> bool {
    event.kind == WatchEventKind::Rename
        && !effect.upsert
        && event.new_path.as_deref().is_some_and(|destination| {
            std::fs::symlink_metadata(destination).is_ok_and(|meta| meta.file_type().is_symlink())
        })
}

/// Normalize one watch event into the pending path effects it implies.
///
/// Create/Modify upsert the path; Remove drops it; Rename is a remove-old
/// followed by an upsert-new, expressed as two effects in that order.
pub fn normalize_event(event: WatchEvent) -> Vec<PathEffect> {
    match event.kind {
        WatchEventKind::Create | WatchEventKind::Modify => vec![PathEffect {
            path: event.path,
            upsert: true,
            removed_file: false,
        }],
        WatchEventKind::Remove => vec![PathEffect {
            path: event.path,
            upsert: false,
            removed_file: event.removed_file,
        }],
        WatchEventKind::Rename => {
            let new_path = event.new_path.clone().unwrap_or_else(|| event.path.clone());
            vec![
                PathEffect {
                    path: event.path,
                    upsert: false,
                    removed_file: event.removed_file,
                },
                PathEffect {
                    path: new_path,
                    upsert: true,
                    removed_file: false,
                },
            ]
        }
    }
}

/// Flush decision: fire when the quiet period since the last event elapsed, or
/// when the max window since the burst started elapsed (continuous storms).
pub fn should_flush(quiet_elapsed: Duration, window_elapsed: Duration) -> bool {
    quiet_elapsed >= QUIET_PERIOD || window_elapsed >= MAX_WINDOW
}

/// Deadline decision for one burst: flush after the quiet period since the
/// latest event, or at the max window since the first event (event storms).
/// Uses monotonic `Instant`s so it can be tested with synthetic clocks.
pub fn flush_due(
    first: tokio::time::Instant,
    last: tokio::time::Instant,
    now: tokio::time::Instant,
) -> bool {
    let quiet_elapsed = now.saturating_duration_since(last);
    let window_elapsed = now.saturating_duration_since(first);
    should_flush(quiet_elapsed, window_elapsed)
}

/// Next backoff delay for a failed trigger attempt, progressing through the
/// backoff ladder and capping at the last step.
pub fn next_backoff(attempt: usize) -> Duration {
    let idx = attempt.min(BACKOFF_STEPS_SECS.len() - 1);
    Duration::from_secs(BACKOFF_STEPS_SECS[idx])
}

/// Concrete `WatchEventSource` backed by the `notify` crate.
///
/// The watcher callback translates `notify::Event`s into normalized
/// `WatchEvent`s and forwards them into an unbounded channel that `recv`
/// drains. Renames (`ModifyKind::Name(RenameMode::From/To)`) are paired
/// via the notify tracker cookie into a single `WatchEventKind::Rename`
/// with `new_path` set. `watch_root`/`unwatch_root` record intent and
/// delegate to the underlying `notify::RecommendedWatcher` where supported.
pub struct NotifyEventSource {
    // `recv` and (un)watch are independently synchronized inside the source,
    // so the daemon loop can await events without blocking request-path root
    // registration.
    watcher: Mutex<RecommendedWatcher>,
    // Retained so the callback's sender stays alive for the source's lifetime.
    #[allow(dead_code)]
    tx: tokio::sync::mpsc::Sender<WatchEvent>,
    rx: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<WatchEvent>>,
    queued_paths: Arc<Mutex<HashSet<(WatchEventKind, PathBuf)>>>,
    // Roots of events dropped on channel overflow; drained by the core so a
    // dropped event can still force its root to be re-ingested.
    dropped_roots: Arc<Mutex<HashSet<PathBuf>>>,
    watched_roots: Arc<Mutex<HashSet<PathBuf>>>,
    // Submitted spellings mapped to the canonical root actually watched, so
    // an unwatch can still name its registration after an alias path is
    // deleted (R6).
    watch_aliases: Mutex<HashMap<PathBuf, PathBuf>>,
    // Shared with the notify callback; the field itself is never re-read here.
    #[allow(dead_code)]
    pending_renames: Arc<Mutex<PendingRenameMap>>,
}

impl NotifyEventSource {
    /// Create a new `NotifyEventSource`. Starts the underlying `notify`
    /// watcher with a background task that forwards events into the channel.
    pub fn new() -> anyhow::Result<Self> {
        let (tx, rx) = tokio::sync::mpsc::channel(MAX_QUEUED_EVENTS);
        let pending_renames: Arc<Mutex<PendingRenameMap>> = Arc::new(Mutex::new(HashMap::new()));
        let watched_roots: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
        let queued_paths: Arc<Mutex<HashSet<(WatchEventKind, PathBuf)>>> =
            Arc::new(Mutex::new(HashSet::new()));
        let dropped_roots: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
        let pending_renames_clone = Arc::clone(&pending_renames);
        let watched_roots_clone = Arc::clone(&watched_roots);
        let queued_paths_clone = Arc::clone(&queued_paths);
        let dropped_roots_clone = Arc::clone(&dropped_roots);
        let tx_clone = tx.clone();
        let watcher = notify::recommended_watcher(move |res: Result<Event, Error>| {
            if let Ok(ev) = res
                && let Some(watch_event) =
                    translate_native_event(&ev, &pending_renames_clone, &watched_roots_clone)
            {
                enqueue_coalesced(
                    &tx_clone,
                    &queued_paths_clone,
                    &dropped_roots_clone,
                    &watched_roots_clone,
                    watch_event,
                );
            }
        })?;
        Ok(NotifyEventSource {
            watcher: Mutex::new(watcher),
            tx,
            rx: tokio::sync::Mutex::new(rx),
            queued_paths,
            dropped_roots,
            watched_roots,
            watch_aliases: Mutex::new(HashMap::new()),
            pending_renames,
        })
    }
}

#[async_trait]
impl WatchEventSource for NotifyEventSource {
    async fn recv(&self) -> Option<WatchEvent> {
        let event = self.rx.lock().await.recv().await?;
        let key = event_queue_key(&event);
        if let Ok(mut queued) = self.queued_paths.lock() {
            queued.remove(&key);
        }
        Some(event)
    }

    fn take_dropped_roots(&self) -> Vec<PathBuf> {
        self.dropped_roots
            .lock()
            .map(|mut roots| roots.drain().collect())
            .unwrap_or_default()
    }

    fn watch_root(&self, root: &Path) -> Result<(), String> {
        // Fail closed: a root we cannot actually watch must not be recorded
        // as active. Recursive mode covers nested source files. Never nest
        // the watcher and root-set guards — lock one at a time.
        //
        // Canonicalize first and hand the canonical path to the watcher (R9):
        // watching the raw spelling and recording the canonical one let a
        // pathname swap between the two name different objects.
        let normalized = normalize_watch_path(root);
        // Register before watching, not after (P3-19): an event delivered the
        // instant the watch starts must already find its root, or it is
        // attributed to the no-match sentinel and lost. A root we cannot
        // watch is rolled back, so the fail-closed invariant holds: only a
        // successfully watched root stays recorded. The watcher and root-set
        // guards are still never nested.
        let newly_registered = {
            let mut roots = self
                .watched_roots
                .lock()
                .map_err(|_| "watch roots mutex poisoned".to_string())?;
            roots.insert(normalized.clone())
        };
        let watch_result = (|| {
            let mut watcher = self
                .watcher
                .lock()
                .map_err(|_| "watch watcher mutex poisoned".to_string())?;
            watcher
                .watch(&normalized, notify::RecursiveMode::Recursive)
                .map_err(|err| format!("could not watch {}: {err}", normalized.display()))
        })();
        if let Err(err) = watch_result {
            if newly_registered && let Ok(mut roots) = self.watched_roots.lock() {
                roots.remove(&normalized);
            }
            return Err(err);
        }
        let alias_result = (|| {
            let mut aliases = self
                .watch_aliases
                .lock()
                .map_err(|_| "watch aliases mutex poisoned".to_string())?;
            aliases.insert(normalized.clone(), normalized.clone());
            aliases.insert(root.to_path_buf(), normalized.clone());
            Ok::<(), String>(())
        })();
        if let Err(err) = alias_result {
            // Roll back only a watch this call installed. For an already-
            // registered root (re-arm / retry), tearing down the live watch
            // would leave the root registered but unwatched; keep the existing
            // watch+registration intact and report the alias failure.
            if newly_registered {
                if let Ok(mut watcher) = self.watcher.lock() {
                    let _ = watcher.unwatch(&normalized);
                }
                if let Ok(mut roots) = self.watched_roots.lock() {
                    roots.remove(&normalized);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    fn unwatch_root(&self, root: &Path) -> Result<(), String> {
        let normalized = normalize_watch_path(root);
        // A deleted root cannot canonicalize back to the identity recorded at
        // registration; the alias map remembers the submitted spelling so the
        // entry is still found and removed instead of leaking (R6).
        let alias_targets: HashSet<PathBuf> = {
            let aliases = self
                .watch_aliases
                .lock()
                .map_err(|_| "watch aliases mutex poisoned".to_string())?;
            [normalized.clone(), root.to_path_buf()]
                .iter()
                .filter_map(|spelling| aliases.get(spelling).cloned())
                .collect()
        };
        let targets: Vec<PathBuf> = {
            let roots = self
                .watched_roots
                .lock()
                .map_err(|_| "watch roots mutex poisoned".to_string())?;
            roots
                .iter()
                .filter(|stored| {
                    **stored == normalized
                        || stored.as_path() == root
                        || alias_targets.contains(*stored)
                })
                .cloned()
                .collect()
        };
        if targets.is_empty() {
            return Ok(());
        }
        {
            let mut watcher = self
                .watcher
                .lock()
                .map_err(|_| "watch watcher mutex poisoned".to_string())?;
            for target in &targets {
                match watcher.unwatch(target) {
                    Ok(()) => {}
                    // The root is already gone: there is no watch left to
                    // remove, so the bookkeeping below is the whole cleanup.
                    // Backends report this as PathNotFound (poll) or
                    // WatchNotFound (a kernel-invalidated inotify watch, or a
                    // kqueue watch the backend no longer tracks -- notify 9's
                    // kqueue `unwatch` returns WatchNotFound for it). A
                    // Generic error is not swallowed: it can hide a real
                    // backend failure (P3-4).
                    Err(err)
                        if matches!(
                            err.kind,
                            notify::ErrorKind::PathNotFound | notify::ErrorKind::WatchNotFound
                        ) => {}
                    Err(err) => {
                        return Err(format!("could not unwatch {}: {err}", target.display()));
                    }
                }
            }
        }
        {
            let mut roots = self
                .watched_roots
                .lock()
                .map_err(|_| "watch roots mutex poisoned".to_string())?;
            for target in &targets {
                roots.remove(target);
            }
        }
        let mut aliases = self
            .watch_aliases
            .lock()
            .map_err(|_| "watch aliases mutex poisoned".to_string())?;
        aliases.retain(|_, target| !targets.contains(target));
        Ok(())
    }
}

/// Concrete `IngestTrigger` backed by the existing `IngestJobs::run` seam.
pub struct IngestJobsTrigger {
    pub ingests: Arc<crate::ingest_jobs::IngestJobs>,
    pub schema: crate::parser::schema::ParserSchema,
    pub embedder: Arc<dyn crate::traits::Embedder>,
    pub vector_store: Arc<dyn crate::traits::VectorStore>,
}

impl IngestJobsTrigger {
    pub fn new(
        ingests: Arc<crate::ingest_jobs::IngestJobs>,
        schema: crate::parser::schema::ParserSchema,
        embedder: Arc<dyn crate::traits::Embedder>,
        vector_store: Arc<dyn crate::traits::VectorStore>,
    ) -> Self {
        Self {
            ingests,
            schema,
            embedder,
            vector_store,
        }
    }
}

#[async_trait]
impl IngestTrigger for IngestJobsTrigger {
    async fn trigger(
        &self,
        namespace: &str,
        canonical_path: &str,
    ) -> anyhow::Result<TriggerOutcome> {
        let progress = crate::ingest_jobs::IngestJobs::run(
            &self.ingests,
            namespace,
            canonical_path,
            self.schema.clone(),
            Arc::clone(&self.embedder),
            Arc::clone(&self.vector_store),
        )
        .await?;
        Ok(TriggerOutcome {
            state: match progress.state {
                crate::ingest_jobs::IngestState::Finished => TriggerState::Finished,
                crate::ingest_jobs::IngestState::Failed => TriggerState::Failed,
                // run() only returns Ok on Finished (Failed returns Err), so Running
                // is unreachable here; map defensively to Finished.
                crate::ingest_jobs::IngestState::Running => TriggerState::Finished,
            },
            error: progress.error,
        })
    }
}

/// Versioned strict-JSON shape of the on-disk watch registry document.
/// `deny_unknown_fields` plus required fields mirror the normative JSON
/// schema; serde rejects unknown or missing keys, which the store maps to
/// fail-closed load behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchRegistrationsFile {
    schema_version: u64,
    registrations: Vec<WatchRegistrationEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchRegistrationEntry {
    namespace: String,
    canonical_path: String,
    created_at_unix: u64,
    updated_at_unix: u64,
}

/// Strict-JSON registration store persisted at
/// `<config-dir>/watch_registrations.json`. Missing file ⇒ empty registry;
/// corrupt or malformed document or wrong schema version ⇒ load fails closed;
/// invalid or duplicate entries are rejected with a traced reason and skipped.
#[derive(Debug, Clone)]
pub struct JsonFileRegistrationStore {
    pub path: PathBuf,
}

impl JsonFileRegistrationStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn write_registry(&self, regs: &[Registration]) -> Result<()> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("Could not create registry directory {}", parent.display())
            })?;
        }
        let file_name = self
            .path
            .file_name()
            .context("Registry path must name a file")?
            .to_string_lossy();
        let temp_path = self
            .path
            .with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
        let existing_permissions = match fs::metadata(&self.path) {
            Ok(metadata) => Some(metadata.permissions()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Could not inspect registry permissions at {}",
                        self.path.display()
                    )
                });
            }
        };
        let result = (|| -> Result<()> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp_path).with_context(|| {
                format!(
                    "Could not create temporary registry {}",
                    temp_path.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))
                    .context("Could not restrict temporary registry permissions")?;
            }
            let entries = regs
                .iter()
                .map(|r| WatchRegistrationEntry {
                    namespace: r.namespace.clone(),
                    canonical_path: r.canonical_path.to_string_lossy().into_owned(),
                    created_at_unix: r.created_at_unix,
                    updated_at_unix: r.updated_at_unix,
                })
                .collect();
            serde_json::to_writer_pretty(
                &mut file,
                &WatchRegistrationsFile {
                    schema_version: 1,
                    registrations: entries,
                },
            )?;
            file.write_all(b"\n")?;
            if let Some(permissions) = existing_permissions {
                file.set_permissions(permissions).with_context(|| {
                    format!(
                        "Could not preserve registry permissions at {}",
                        self.path.display()
                    )
                })?;
            }
            file.sync_all()?;
            fs::rename(&temp_path, &self.path).with_context(|| {
                format!("Could not replace registry at {}", self.path.display())
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }
}

impl WatchRegistrationStore for JsonFileRegistrationStore {
    fn load(&self) -> anyhow::Result<Vec<Registration>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let content = fs::read_to_string(&self.path)
            .with_context(|| format!("Could not read watch registry at {}", self.path.display()))?;
        let doc: serde_json::Value = serde_json::from_str(&content).map_err(|err| {
            tracing::warn!(
                "watch registry at {} is not valid strict JSON: {err}",
                self.path.display()
            );
            anyhow::anyhow!(
                "watch registry at {} is not valid strict JSON: {err}",
                self.path.display()
            )
        })?;
        let obj = doc.as_object().ok_or_else(|| {
            tracing::warn!(
                "watch registry at {} must be a JSON object",
                self.path.display()
            );
            anyhow::anyhow!(
                "watch registry at {} must be a JSON object",
                self.path.display()
            )
        })?;
        if obj.len() != 2
            || !obj.contains_key("schema_version")
            || !obj.contains_key("registrations")
        {
            tracing::warn!(
                "watch registry at {} must contain exactly schema_version and registrations",
                self.path.display()
            );
            return Err(anyhow::anyhow!(
                "watch registry at {} must contain exactly schema_version and registrations",
                self.path.display()
            ));
        }
        let schema_version = obj
            .get("schema_version")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| {
                tracing::warn!(
                    "watch registry at {} must carry an integer schema_version",
                    self.path.display()
                );
                anyhow::anyhow!(
                    "watch registry at {} must carry an integer schema_version",
                    self.path.display()
                )
            })?;
        if schema_version != 1 {
            tracing::warn!(
                "watch registry at {} has unsupported schema_version {}",
                self.path.display(),
                schema_version
            );
            return Err(anyhow::anyhow!(
                "watch registry at {} has unsupported schema_version {}",
                self.path.display(),
                schema_version
            ));
        }
        let entries = obj
            .get("registrations")
            .and_then(|value| value.as_array())
            .ok_or_else(|| {
                tracing::warn!(
                    "watch registry at {} must carry a registrations array",
                    self.path.display()
                );
                anyhow::anyhow!(
                    "watch registry at {} must carry a registrations array",
                    self.path.display()
                )
            })?;
        let mut loaded: Vec<Registration> = Vec::new();
        for entry_value in entries {
            let entry = match serde_json::from_value::<WatchRegistrationEntry>(entry_value.clone())
            {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::warn!(
                        "watch registry at {} rejected entry {:?}: {err}",
                        self.path.display(),
                        entry_value
                    );
                    continue;
                }
            };
            let registration = Registration {
                namespace: entry.namespace,
                canonical_path: PathBuf::from(entry.canonical_path.as_str()),
                created_at_unix: entry.created_at_unix,
                updated_at_unix: entry.updated_at_unix,
            };
            if registration.namespace.trim().is_empty()
                || registration.canonical_path.as_os_str().is_empty()
            {
                tracing::warn!(
                    "watch registry at {} rejected entry with empty namespace or canonical_path",
                    self.path.display()
                );
                continue;
            }
            if loaded.iter().any(|r| r.key() == registration.key()) {
                tracing::warn!(
                    "watch registry at {} rejected duplicate {:?}",
                    self.path.display(),
                    registration.key()
                );
                continue;
            }
            loaded.push(registration);
        }
        Ok(loaded)
    }

    fn save(&self, regs: &[Registration]) -> anyhow::Result<()> {
        self.write_registry(regs)
    }
}

/// Per-root runtime state owned by the watcher core.
#[derive(Debug, Default)]
pub struct CoreState {
    roots: HashMap<(String, PathBuf), RootRuntime>,
}

#[derive(Debug, Clone)]
pub struct RootRuntime {
    pub registration: Registration,
    pub dirty: bool,
    pub pending: HashSet<PathBuf>,
    pub last_event_unix: Option<u64>,
    pub last_trigger_unix: Option<u64>,
    pub last_outcome: Option<TriggerOutcome>,
    pub backoff_attempt: usize,
    pub next_retry_unix: Option<u64>,
    pub watch_active: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RootStatus {
    pub namespace: String,
    pub canonical_path: PathBuf,
    pub dirty: bool,
    pub pending_paths_count: usize,
    pub last_event_unix: Option<u64>,
    pub last_trigger_unix: Option<u64>,
    pub last_ingest_state: Option<TriggerState>,
    pub last_ingest_finished_unix: Option<u64>,
    pub backoff_attempt: usize,
    pub next_retry_unix: Option<u64>,
    pub watch_active: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WatchStatusReport {
    pub roots: Vec<RootStatus>,
}

type RootKey = (String, PathBuf);

/// Timing of one in-flight event burst. Monotonic instants avoid the
/// whole-second truncation that made the previous debounce ineffective.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BurstState {
    first: tokio::time::Instant,
    last: tokio::time::Instant,
}

/// Canonical acquisition order for the mutexes a scheduling snapshot touches:
/// `state` -> `active` -> `retry_at` -> `bursts`. A total order is what rules
/// out a lock cycle, so every acquisition goes through the `lock_*` helpers on
/// [`IngestWatchService`]; a new nested site cannot silently invert it.
/// `retry_at` precedes `bursts` because that is the order `fire`, `unregister`
/// and `reconcile` already use. Test builds record the held ranks per thread
/// and panic on the first inversion instead of deadlocking under contention.
const RANK_STATE: u8 = 0;
const RANK_ACTIVE: u8 = 1;
const RANK_RETRY_AT: u8 = 2;
const RANK_BURSTS: u8 = 3;

/// Guard returned by the ranked lock helpers: dereferences to the payload and
/// releases the recorded rank on drop. Guards are dropped LIFO in this module,
/// so the rank stack stays balanced.
struct OrderedGuard<'a, T> {
    guard: std::sync::MutexGuard<'a, T>,
}

impl<T> std::ops::Deref for OrderedGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> std::ops::DerefMut for OrderedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<T> Drop for OrderedGuard<'_, T> {
    fn drop(&mut self) {
        #[cfg(test)]
        lock_order::release();
    }
}

fn lock_ordered<'a, T>(
    mutex: &'a Mutex<T>,
    _rank: u8,
) -> std::sync::LockResult<OrderedGuard<'a, T>> {
    #[cfg(test)]
    lock_order::acquire(_rank);
    match mutex.lock() {
        Ok(guard) => Ok(OrderedGuard { guard }),
        // The poison error still owns the recovered guard, so its rank is
        // released when the caller either recovers or drops it.
        Err(poisoned) => Err(std::sync::PoisonError::new(OrderedGuard {
            guard: poisoned.into_inner(),
        })),
    }
}

#[cfg(test)]
mod lock_order {
    use std::cell::RefCell;

    thread_local! {
        static HELD_RANKS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    fn rank_name(rank: u8) -> &'static str {
        match rank {
            super::RANK_STATE => "state",
            super::RANK_ACTIVE => "active",
            super::RANK_RETRY_AT => "retry_at",
            super::RANK_BURSTS => "bursts",
            _ => "unknown",
        }
    }

    pub(super) fn acquire(rank: u8) {
        HELD_RANKS.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(&outer) = held.last() {
                assert!(
                    rank >= outer,
                    "lock order inversion: {} requested while holding {}",
                    rank_name(rank),
                    rank_name(outer)
                );
            }
            held.push(rank);
        });
    }

    pub(super) fn release() {
        HELD_RANKS.with(|held| {
            held.borrow_mut().pop();
        });
    }
}

/// Client-agnostic watcher core: owns registrations, runtime state, and
/// status behind the event source / store / trigger ports. Concrete adapters
/// are wired only at the composition root.
pub struct IngestWatchService {
    // The source synchronizes recv and (un)watch internally; no outer mutex,
    // so the event loop never blocks request-path registration.
    events: Box<dyn WatchEventSource>,
    store: Arc<dyn WatchRegistrationStore>,
    trigger: Arc<dyn IngestTrigger>,
    startup_root: PathBuf,
    allowed_external_dirs: Vec<PathBuf>,
    state: Mutex<CoreState>,
    bursts: Mutex<HashMap<RootKey, BurstState>>,
    active: Mutex<HashSet<RootKey>>,
    retry_at: Mutex<HashMap<RootKey, tokio::time::Instant>>,
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

impl IngestWatchService {
    pub fn new(
        events: Box<dyn WatchEventSource>,
        store: Arc<dyn WatchRegistrationStore>,
        trigger: Arc<dyn IngestTrigger>,
        startup_root: PathBuf,
        allowed_external_dirs: Vec<PathBuf>,
    ) -> Self {
        Self {
            events,
            store,
            trigger,
            startup_root,
            allowed_external_dirs,
            state: Mutex::new(CoreState::default()),
            bursts: Mutex::new(HashMap::new()),
            active: Mutex::new(HashSet::new()),
            retry_at: Mutex::new(HashMap::new()),
        }
    }

    fn canonical_or_err(&self, raw: &Path) -> anyhow::Result<PathBuf> {
        crate::daemon::check_caller_path(raw, &self.startup_root, &self.allowed_external_dirs)
            .map_err(|err| anyhow::anyhow!("{err}"))
    }

    fn lock_state(&self) -> anyhow::Result<OrderedGuard<'_, CoreState>> {
        lock_ordered(&self.state, RANK_STATE)
            .map_err(|_| anyhow::anyhow!("watch state mutex poisoned"))
    }

    fn lock_active(&self) -> std::sync::LockResult<OrderedGuard<'_, HashSet<RootKey>>> {
        lock_ordered(&self.active, RANK_ACTIVE)
    }

    fn lock_retry_at(
        &self,
    ) -> std::sync::LockResult<OrderedGuard<'_, HashMap<RootKey, tokio::time::Instant>>> {
        lock_ordered(&self.retry_at, RANK_RETRY_AT)
    }

    fn lock_bursts(&self) -> std::sync::LockResult<OrderedGuard<'_, HashMap<RootKey, BurstState>>> {
        lock_ordered(&self.bursts, RANK_BURSTS)
    }

    fn activate(&self, canonical: &Path) -> anyhow::Result<()> {
        self.events
            .watch_root(canonical)
            .map_err(|err| anyhow::anyhow!("{err}"))
    }

    fn deactivate(&self, canonical: &Path) -> anyhow::Result<()> {
        self.events
            .unwatch_root(canonical)
            .map_err(|err| anyhow::anyhow!("{err}"))
    }

    /// Registrations as the durable registry stores them: sorted by
    /// `namespace/canonical_path` so the file is stable, minus `skip`.
    fn registration_rows(state: &CoreState, skip: Option<&RootKey>) -> Vec<Registration> {
        let mut regs: Vec<Registration> = state
            .roots
            .iter()
            .filter(|(key, _)| skip != Some(*key))
            .map(|(_, runtime)| runtime.registration.clone())
            .collect();
        regs.sort_by(|a, b| {
            format!("{}/{}", a.namespace, a.canonical_path.display()).cmp(&format!(
                "{}/{}",
                b.namespace,
                b.canonical_path.display()
            ))
        });
        regs
    }

    /// After an ancestor root's OS watch is removed, re-arm every registered
    /// descendant: a backend may reset or drop watches inherited from a
    /// recursive ancestor (notify 9 preserves nested user watches, but that is
    /// the backend's guarantee, not ours). A failed re-arm marks the
    /// descendant inactive so `ensure_runtime` retries it.
    fn rearm_nested_roots(&self, state: &mut CoreState, ancestor: &Path) {
        let nested: Vec<RootKey> = state
            .roots
            .keys()
            .filter(|key| {
                let path = &key.1;
                path.as_path() != ancestor && path.starts_with(ancestor)
            })
            .cloned()
            .collect();
        for key in nested {
            let path = key.1.clone();
            let active = match self.activate(&path) {
                Ok(()) => true,
                Err(err) => {
                    // The re-arm refusal is handled: the descendant stays registered
                    // but is marked inactive so ensure_runtime retries it on the next
                    // registration or ingest success. Keep at warn because no retry
                    // is queued until then, and say the retry state plainly.
                    tracing::warn!(
                        "nested watch {} could not be re-armed after unwatching {} (marked inactive for retry): {err}",
                        path.display(),
                        ancestor.display()
                    );
                    false
                }
            };
            if let Some(runtime) = state.roots.get_mut(&key) {
                runtime.watch_active = active;
            }
        }
    }

    fn mark_watch_active(&self, key: &(String, PathBuf), active: bool) -> anyhow::Result<()> {
        let mut state = self.lock_state()?;
        if let Some(runtime) = state.roots.get_mut(key) {
            runtime.watch_active = active;
        }
        Ok(())
    }

    fn persist_state(&self) -> anyhow::Result<()> {
        let regs = {
            let state = self.lock_state()?;
            Self::registration_rows(&state, None)
        };
        self.store.save(&regs)?;
        Ok(())
    }

    fn ensure_runtime(&self, namespace: &str, canonical: &Path) -> anyhow::Result<Registration> {
        let key = (namespace.to_string(), canonical.to_path_buf());
        let existing = {
            let state = self.lock_state()?;
            state
                .roots
                .get(&key)
                .map(|runtime| (runtime.registration.clone(), !runtime.watch_active))
        };
        if let Some((registration, retry_activation)) = existing {
            if retry_activation {
                // A stored-but-inactive row is a previously failed activation;
                // retry before handing the runtime back.
                self.activate(canonical)?;
                self.mark_watch_active(&key, true)?;
            }
            return Ok(registration);
        }
        let registration = Registration {
            namespace: namespace.to_string(),
            canonical_path: canonical.to_path_buf(),
            created_at_unix: unix_now_secs(),
            updated_at_unix: unix_now_secs(),
        };
        {
            let mut state = self.lock_state()?;
            state.roots.insert(
                key.clone(),
                RootRuntime {
                    registration: registration.clone(),
                    dirty: false,
                    pending: HashSet::new(),
                    last_event_unix: None,
                    last_trigger_unix: None,
                    last_outcome: None,
                    backoff_attempt: 0,
                    next_retry_unix: None,
                    watch_active: false,
                },
            );
        }
        self.persist_state()?;
        self.activate(canonical)?;
        self.mark_watch_active(&key, true)?;
        Ok(registration)
    }

    // Core registration port; the daemon auto-registers via on_ingest_success
    // and callers/tests use this directly. Kept as public surface.
    #[allow(dead_code)]
    pub fn register(&self, namespace: &str, raw: &Path) -> anyhow::Result<Registration> {
        let canonical = self.canonical_or_err(raw)?;
        self.ensure_runtime(namespace, &canonical)
    }

    /// Resolve a caller path with the same J6 policy the core applies to
    /// registration/unregistration. Adapters that echo a canonical path must
    /// use this rather than re-canonicalizing: `resolve_caller_path` can return
    /// a resolved path with a non-existent tail, which a plain `canonicalize`
    /// would refuse, producing a divergent echo.
    pub fn resolve_path(&self, raw: &Path) -> anyhow::Result<PathBuf> {
        self.canonical_or_err(raw)
    }

    pub fn unregister(&self, namespace: &str, raw: &Path) -> anyhow::Result<bool> {
        let canonical = self.canonical_or_err(raw)?;
        let key = (namespace.to_string(), canonical.clone());
        // Hold `state` across the watcher change, the durable save and the
        // in-memory removal: events cannot observe a root that is gone from
        // memory but still in the registry (or the reverse), and a concurrent
        // re-registration cannot interleave with the failure path (P3-3).
        // Kernel-level events that arrive while the watch is removed are
        // dropped by the backend, not by this core; on a failed persist the
        // root is re-armed and its pending set and scheduling survive, so only
        // events landing inside that window are lost.
        //
        // The hold is deliberate and bounded: no await runs under the guard,
        // the event-source callback and the registration store never re-enter
        // this service, and the total lock order
        // (state -> active -> retry_at -> bursts) is enforced in test builds,
        // so it cannot deadlock. The only cost is event-folding/status latency
        // during a rare administrative unregister.
        let mut state = self.lock_state()?;
        if !state.roots.contains_key(&key) {
            return Ok(false);
        }
        // Another namespace may still own the same path; unwatch only when
        // this was the last registration for it.
        let still_referenced = state.roots.iter().any(|(other, runtime)| {
            other != &key && runtime.registration.canonical_path == canonical
        });
        if !still_referenced {
            // Deactivate before the durable removal (R10): a leaked watch must
            // not outlive a removed registration. On failure nothing has been
            // removed from memory or from the registry yet, so the runtime and
            // its pending scheduling stay intact for the retry.
            let deactivated = self.deactivate(&canonical);
            // An ancestor unwatch can reset or drop watches inherited by a
            // registered descendant, so re-arm them -- but only once the
            // ancestor watch is really gone. A failed unwatch leaves the
            // ancestor armed, so descendant watch state must stay untouched
            // for the retry.
            if deactivated.is_ok() {
                self.rearm_nested_roots(&mut state, &canonical);
            }
            deactivated?;
        }
        let registrations = Self::registration_rows(&state, Some(&key));
        if let Err(err) = self.store.save(&registrations) {
            if !still_referenced {
                match self.activate(&canonical) {
                    Ok(()) => {
                        if let Some(runtime) = state.roots.get_mut(&key) {
                            runtime.watch_active = true;
                        }
                        // Re-adding the ancestor watch can reset or drop
                        // watches inherited by registered descendants, just
                        // as removing it did on the forward path. The
                        // rollback is only complete once they are re-armed;
                        // a refused descendant stays inactive so
                        // `ensure_runtime` retries it, and the original
                        // persist error is still what the caller sees.
                        self.rearm_nested_roots(&mut state, &canonical);
                    }
                    Err(reactivate_err) => {
                        // The watch is gone, so a true flag would make status
                        // lie and make ensure_runtime skip the activation
                        // retry (P3-3).
                        if let Some(runtime) = state.roots.get_mut(&key) {
                            runtime.watch_active = false;
                        }
                        return Err(anyhow::anyhow!(
                            "{err}; could not re-activate watch after failed persist: {reactivate_err}"
                        ));
                    }
                }
            }
            return Err(err);
        }
        state.roots.remove(&key);
        // Clear scheduling only after the durable removal: every failure
        // above returns with the runtime and its debounce/retry state intact
        // (P3-3). `state` is still held so a concurrent re-registration of the
        // same key cannot slot fresh scheduling under this removal. A poisoned
        // lock still holds readable data, so recover it. The canonical order
        // (retry_at, then bursts) is shared with `fire` and checked by the
        // ranked guards.
        self.lock_retry_at()
            .unwrap_or_else(recover_poisoned)
            .remove(&key);
        self.lock_bursts()
            .unwrap_or_else(recover_poisoned)
            .remove(&key);
        drop(state);
        Ok(true)
    }

    pub fn on_ingest_success(&self, namespace: &str, canonical: &Path) -> anyhow::Result<()> {
        let canonical = self.canonical_or_err(canonical)?;
        self.ensure_runtime(namespace, &canonical).map(|_| ())
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        let regs = match self.store.load() {
            Ok(regs) => regs,
            Err(err) => {
                tracing::warn!("watch registry failed closed, activating no registrations: {err}");
                Vec::new()
            }
        };
        {
            let mut state = self.lock_state()?;
            for mut reg in regs {
                let canonical = match crate::daemon::check_caller_path(
                    &reg.canonical_path,
                    &self.startup_root,
                    &self.allowed_external_dirs,
                ) {
                    Ok(canonical) => {
                        let raw = reg.canonical_path.clone();
                        reg.canonical_path = canonical.clone();
                        if raw != canonical {
                            tracing::warn!(
                                "watch registry entry J6-canonicalized at load: {} -> {}",
                                raw.display(),
                                canonical.display()
                            );
                        }
                        canonical
                    }
                    Err(err) => {
                        tracing::warn!(
                            "watch registry entry refused at load (J6): {} -> {err}",
                            reg.canonical_path.display()
                        );
                        continue;
                    }
                };
                state.roots.insert(
                    (reg.namespace.clone(), canonical.clone()),
                    RootRuntime {
                        registration: reg,
                        dirty: false,
                        pending: HashSet::new(),
                        last_event_unix: None,
                        last_trigger_unix: None,
                        last_outcome: None,
                        backoff_attempt: 0,
                        next_retry_unix: None,
                        watch_active: false,
                    },
                );
            }
        }
        let keys: Vec<(String, PathBuf)> = {
            let state = self.lock_state()?;
            state
                .roots
                .keys()
                .map(|(namespace, path)| (namespace.clone(), path.clone()))
                .collect()
        };
        for (namespace, path) in keys {
            let key = (namespace.clone(), path.clone());
            match self.activate(&path) {
                Ok(()) => self.mark_watch_active(&key, true)?,
                Err(err) => {
                    // A stale/unavailable persisted root must not abort daemon
                    // startup. Retain it as an inactive entry; reconcile/skip
                    // handles it until the registration is repaired.
                    tracing::warn!(
                        "watch activation failed for {} ({}), leaving root inactive: {err}",
                        path.display(),
                        namespace
                    );
                }
            }
        }
        Ok(())
    }

    pub fn status(&self, namespace: Option<&str>) -> WatchStatusReport {
        let state = match self.lock_state() {
            Ok(state) => state,
            Err(_) => return WatchStatusReport { roots: Vec::new() },
        };
        let mut entries: Vec<(String, PathBuf)> = state
            .roots
            .keys()
            .map(|(namespace, path)| (namespace.clone(), path.clone()))
            .collect();
        entries.sort();
        let mut roots = Vec::new();
        for (entry_namespace, entry_path) in entries {
            if let Some(filter) = namespace
                && entry_namespace != filter
            {
                continue;
            }
            let runtime = state
                .roots
                .get(&(entry_namespace.clone(), entry_path.clone()));
            if runtime.is_none() {
                continue;
            }
            let finished = runtime
                .as_ref()
                .unwrap()
                .last_outcome
                .as_ref()
                .map(|outcome| outcome.state == TriggerState::Finished)
                .unwrap_or(false);
            roots.push(RootStatus {
                namespace: entry_namespace.clone(),
                canonical_path: entry_path.clone(),
                dirty: runtime.as_ref().unwrap().dirty,
                pending_paths_count: runtime.as_ref().unwrap().pending.len(),
                last_event_unix: runtime.as_ref().unwrap().last_event_unix,
                last_trigger_unix: runtime.as_ref().unwrap().last_trigger_unix,
                last_ingest_state: runtime
                    .as_ref()
                    .unwrap()
                    .last_outcome
                    .as_ref()
                    .map(|o| o.state),
                last_ingest_finished_unix: if finished {
                    runtime.as_ref().unwrap().last_trigger_unix
                } else {
                    None
                },
                backoff_attempt: runtime.as_ref().unwrap().backoff_attempt,
                next_retry_unix: runtime.as_ref().unwrap().next_retry_unix,
                watch_active: runtime.as_ref().unwrap().watch_active,
            });
        }
        WatchStatusReport { roots }
    }

    /// Event loop for the daemon: receives watch events, coalesces them
    /// per‑root, debounces per the pure `should_flush`, triggers ingest via
    /// the `IngestTrigger` port, updates runtime/status, and honours shutdown.
    /// Fold one normalized watch event into every active root it touches.
    /// Testable seam: callers supply a monotonic `now` so debounce timing is
    /// deterministic without real-time sleeps.
    pub fn ingest_event(&self, ev: WatchEvent, now: tokio::time::Instant) -> anyhow::Result<()> {
        let effects = normalize_event(ev.clone());
        let mut matched_keys: Vec<RootKey> = Vec::new();
        {
            // Hold only `state` here; burst state is updated after releasing
            // it so no two locks are ever nested (deadlock-free ordering).
            let mut state = self.lock_state()?;
            let keys: Vec<RootKey> = state.roots.keys().cloned().collect();
            for key in keys {
                let canonical = &key.1;
                let eligible_effects: Vec<&PathEffect> = effects
                    .iter()
                    .filter(|effect| {
                        if effect.removed_file || rename_symlink_source_needs_reconcile(&ev, effect)
                        {
                            crate::parser::ingest::is_ingest_eligible_removed_file(
                                &effect.path,
                                canonical,
                            )
                        } else {
                            crate::parser::ingest::is_ingest_eligible_path(&effect.path, canonical)
                        }
                    })
                    .collect();
                if eligible_effects.is_empty() {
                    continue;
                }
                matched_keys.push(key.clone());
                if let Some(runtime) = state.roots.get_mut(&key) {
                    for effect in eligible_effects {
                        runtime.pending.insert(effect.path.clone());
                    }
                    runtime.dirty = true;
                    runtime.last_event_unix = Some(unix_now_secs());
                }
            }
        }
        let no_match = matched_keys.is_empty();
        {
            let mut bursts = self
                .lock_bursts()
                .map_err(|_| anyhow::anyhow!("burst mutex poisoned"))?;
            for key in matched_keys {
                match bursts.get_mut(&key) {
                    Some(burst) => burst.last = now,
                    None => {
                        bursts.insert(
                            key,
                            BurstState {
                                first: now,
                                last: now,
                            },
                        );
                    }
                }
            }
        }
        if no_match {
            tracing::debug!("watch event filtered as ineligible: {}", ev.path.display());
        }
        Ok(())
    }

    /// Roots whose debounce window or backoff retry is ready to fire.
    /// A root with an in-flight trigger is never returned (no overlap).
    pub fn due_keys(&self, now: tokio::time::Instant) -> Vec<RootKey> {
        let active = match self.lock_active() {
            Ok(a) => a,
            Err(_) => return Vec::new(),
        };
        // Canonical order: retry_at before bursts. Taking bursts first here
        // was the one nesting in this module that could close a lock cycle
        // with `fire`/`unregister`/`reconcile`.
        let retries = match self.lock_retry_at() {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let bursts = match self.lock_bursts() {
            Ok(b) => b,
            Err(_) => return Vec::new(),
        };
        let mut due: Vec<RootKey> = Vec::new();
        for (key, burst) in bursts.iter() {
            if active.contains(key) {
                continue;
            }
            if retries.get(key).map(|at| now < *at).unwrap_or(false) {
                continue;
            }
            if flush_due(burst.first, burst.last, now) {
                due.push(key.clone());
            }
        }
        for (key, at) in retries.iter() {
            if active.contains(key) || now < *at || due.contains(key) {
                continue;
            }
            if let Some(burst) = bursts.get(key)
                && !flush_due(burst.first, burst.last, now)
            {
                continue;
            }
            due.push(key.clone());
        }
        due.sort();
        due
    }

    /// Earliest wake-up instant for the run loop: next flush deadline,
    /// next backoff retry, or a far-future bound when nothing is pending.
    fn next_deadline(&self) -> tokio::time::Instant {
        self.next_deadline_from(tokio::time::Instant::now())
    }

    fn next_deadline_from(&self, now: tokio::time::Instant) -> tokio::time::Instant {
        let far_future = now + MAX_WINDOW + QUIET_PERIOD;
        let active = match self.lock_active() {
            Ok(active) => active,
            Err(_) => return far_future,
        };
        // Same canonical order as `due_keys`: retry_at, then bursts.
        let retries = match self.lock_retry_at() {
            Ok(retries) => retries,
            Err(_) => return far_future,
        };
        let snapshots: Vec<(RootKey, tokio::time::Instant, tokio::time::Instant)> =
            match self.lock_bursts() {
                Ok(bursts) => bursts
                    .iter()
                    .map(|(key, burst)| (key.clone(), burst.first, burst.last))
                    .collect(),
                Err(_) => return far_future,
            };
        let mut earliest = far_future;
        for (key, first, last) in snapshots {
            // An in-flight root is driven by its firing task, not by a timer.
            if active.contains(&key) {
                continue;
            }
            // Only future deadlines wake the loop. An elapsed retry paired
            // with a fresh burst must defer to the burst's real deadline;
            // returning `now` here would spin sleep_until until the quiet
            // window expires.
            for candidate in [last + QUIET_PERIOD, first + MAX_WINDOW] {
                if candidate > now && candidate < earliest {
                    earliest = candidate;
                }
            }
            if let Some(retry) = retries.get(&key)
                && *retry > now
                && *retry < earliest
            {
                earliest = *retry;
            }
        }
        earliest
    }

    /// Fire one due root. Marks it active for the trigger duration so runs
    /// never overlap, then reconciles dirty state: a clean success clears
    /// dirty; events arriving during the run re-arm exactly one follow-up.
    pub async fn fire(&self, key: &RootKey) -> anyhow::Result<()> {
        {
            let mut active = self
                .lock_active()
                .map_err(|_| anyhow::anyhow!("active mutex poisoned"))?;
            if !active.insert(key.clone()) {
                return Ok(());
            }
        }
        let started = tokio::time::Instant::now();
        {
            let mut retries = self
                .lock_retry_at()
                .map_err(|_| anyhow::anyhow!("retry mutex poisoned"))?;
            retries.remove(key);
        }
        let (namespace, canonical) = (key.0.clone(), key.1.clone());
        // Re-validate the stored registration-time root at fire time: a root
        // swapped for an out-of-bound path while events were pending must not
        // reach ingestion.
        let outcome = match self.canonical_or_err(&canonical) {
            Ok(path) => {
                let path_str = path.to_string_lossy().to_string();
                match self.trigger.trigger(&namespace, &path_str).await {
                    Ok(outcome) => outcome,
                    Err(err) => TriggerOutcome {
                        state: TriggerState::Failed,
                        error: Some(err.to_string()),
                    },
                }
            }
            Err(err) => TriggerOutcome {
                state: TriggerState::Failed,
                error: Some(err.to_string()),
            },
        };
        let finished = tokio::time::Instant::now();
        let mut retry_at: Option<tokio::time::Instant> = None;
        {
            let mut state = self.lock_state()?;
            if let Some(runtime) = state.roots.get_mut(key) {
                runtime.last_trigger_unix = Some(unix_now_secs());
                runtime.last_outcome = Some(outcome.clone());
                if outcome.state == TriggerState::Finished {
                    runtime.backoff_attempt = 0;
                    runtime.next_retry_unix = None;
                } else {
                    // Derive the delay from the pre-increment attempt: the
                    // first failure waits 1 s (BACKOFF_STEPS_SECS[0]).
                    let delay = next_backoff(runtime.backoff_attempt);
                    runtime.backoff_attempt += 1;
                    runtime.next_retry_unix = Some(unix_now_secs() + delay.as_secs());
                    retry_at = Some(finished + delay);
                }
            }
        }
        {
            let mut active = self
                .lock_active()
                .map_err(|_| anyhow::anyhow!("active mutex poisoned"))?;
            active.remove(key);
        }
        {
            // Re-read the runtime under the state lock: an unregister may have
            // landed while the trigger was in flight. Deciding burst removal
            // from a stale existence read either deleted a restored burst or
            // re-created one for a root that is already gone (P3-3).
            let mut state = self.lock_state()?;
            let root_exists = state.roots.contains_key(key);
            if root_exists && let Some(at) = retry_at {
                self.lock_retry_at()
                    .map_err(|_| anyhow::anyhow!("retry mutex poisoned"))?
                    .insert(key.clone(), at);
            }
            let mut bursts = self
                .lock_bursts()
                .map_err(|_| anyhow::anyhow!("burst mutex poisoned"))?;
            let during = bursts
                .get(key)
                .map(|burst| burst.last >= started)
                .unwrap_or(false);
            if !root_exists || (outcome.state == TriggerState::Finished && !during) {
                bursts.remove(key);
            } else {
                // One follow-up burst, armed from completion time. More
                // events coalesce into it; no second follow-up is scheduled.
                bursts.insert(
                    key.clone(),
                    BurstState {
                        first: finished,
                        last: finished,
                    },
                );
            }
            drop(bursts);
            if let Some(runtime) = state.roots.get_mut(key) {
                runtime.dirty = outcome.state == TriggerState::Failed || during;
                runtime.pending.clear();
            }
        };
        Ok(())
    }

    /// Re-arm roots whose events were dropped on channel overflow. A dropped
    /// event never reaches `ingest_event`, so without this the root stays stale
    /// until an unrelated event happens to arrive for it.
    pub fn fold_dropped_roots(
        &self,
        roots: Vec<PathBuf>,
        now: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        for root in roots {
            let synthetic = WatchEvent {
                root: root.clone(),
                path: root,
                kind: WatchEventKind::Modify,
                new_path: None,
                removed_file: false,
            };
            self.ingest_event(synthetic, now)?;
        }
        Ok(())
    }

    /// Daemon event loop: receive events, fold them into bursts, fire due
    /// roots, honor backoff deadlines, and stop promptly on shutdown.
    pub async fn run(self: Arc<Self>, mut shutdown: oneshot::Receiver<()>) -> anyhow::Result<()> {
        self.reconcile().await?;
        loop {
            // Overflow drops never reached ingest_event; fold their roots back
            // in so the root is re-ingested once capacity returns.
            let dropped = self.events.take_dropped_roots();
            if !dropped.is_empty() {
                self.fold_dropped_roots(dropped, tokio::time::Instant::now())?;
            }
            let due = self.due_keys(tokio::time::Instant::now());
            for key in due {
                self.fire(&key).await?;
            }
            let deadline = self.next_deadline();
            tokio::select! {
                ev = self.events.recv() => {
                    if let Some(ev) = ev {
                        self.ingest_event(ev, tokio::time::Instant::now())?;
                    } else {
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {}
                _ = &mut shutdown => {
                    tracing::debug!("watch service shutting down");
                    return Ok(());
                }
            }
        }
    }

    pub async fn reconcile(&self) -> anyhow::Result<()> {
        let keys: Vec<(String, PathBuf)> = {
            let state = self.lock_state()?;
            state
                .roots
                .iter()
                .filter(|(_, rt)| rt.watch_active)
                .map(|((ns, path), _)| (ns.clone(), path.clone()))
                .collect()
        };
        for (namespace, canonical) in keys {
            let path_str = canonical.to_string_lossy().to_string();
            let key = (namespace.clone(), canonical.clone());
            let retry_delay = match self.trigger.trigger(&namespace, &path_str).await {
                Ok(outcome) => {
                    let now = unix_now_secs();
                    let mut state = self.lock_state()?;
                    let mut delay = None;
                    if let Some(rt) = state.roots.get_mut(&key) {
                        rt.last_trigger_unix = Some(now);
                        rt.last_outcome = Some(outcome.clone());
                        if outcome.state == TriggerState::Finished {
                            rt.backoff_attempt = 0;
                            rt.next_retry_unix = None;
                            rt.pending.clear();
                        } else {
                            rt.dirty = true;
                            let next = next_backoff(rt.backoff_attempt);
                            rt.backoff_attempt += 1;
                            rt.next_retry_unix = Some(now + next.as_secs());
                            delay = Some(next);
                        }
                    }
                    delay
                }
                Err(err) => {
                    tracing::error!("reconcile trigger failed for {}: {}", path_str, err);
                    let now = unix_now_secs();
                    let mut state = self.lock_state()?;
                    let mut delay = None;
                    if let Some(rt) = state.roots.get_mut(&key) {
                        rt.dirty = true;
                        let next = next_backoff(rt.backoff_attempt);
                        rt.backoff_attempt += 1;
                        rt.next_retry_unix = Some(now + next.as_secs());
                        delay = Some(next);
                    }
                    delay
                }
            };
            // Arm the run loop's backoff path so a failed reconcile is retried
            // with the same delay it records for status.
            if let Some(delay) = retry_delay {
                let finished = tokio::time::Instant::now();
                {
                    let mut retries = self
                        .lock_retry_at()
                        .map_err(|_| anyhow::anyhow!("retry mutex poisoned"))?;
                    retries.insert(key.clone(), finished + delay);
                }
                {
                    let mut bursts = self
                        .lock_bursts()
                        .map_err(|_| anyhow::anyhow!("burst mutex poisoned"))?;
                    bursts.insert(
                        key,
                        BurstState {
                            first: finished,
                            last: finished,
                        },
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_event(kind: WatchEventKind) -> WatchEvent {
        WatchEvent {
            root: PathBuf::from("/tmp/fresh-root"),
            path: PathBuf::from("/tmp/fresh-root/src/lib.rs"),
            kind,
            new_path: None,
            removed_file: false,
        }
    }

    /// #746 P2: a watcher-lock failure must not leave the root registered as
    /// active (fail closed), and must not nest the root-set lock under the
    /// watcher guard.
    #[test]
    fn watch_root_rolls_back_registration_when_watcher_lock_is_poisoned() {
        let src = NotifyEventSource::new().expect("source");
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = src.watcher.lock().unwrap();
            panic!("poison watcher mutex");
        }));

        let err = src.watch_root(&root).unwrap_err();
        assert!(err.contains("poisoned"), "{err}");
        let roots = src.watched_roots.lock().unwrap();
        assert!(
            !roots.contains(&normalize_watch_path(&root)),
            "failed watch must not leave root registered: {roots:?}"
        );
    }

    /// #746 P2: an alias-map lock failure after a successful watch must roll
    /// the registration back so a stale root cannot misattribute events.
    #[test]
    fn watch_root_rolls_back_registration_when_alias_lock_is_poisoned() {
        let src = NotifyEventSource::new().expect("source");
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = src.watch_aliases.lock().unwrap();
            panic!("poison alias mutex");
        }));

        let err = src.watch_root(&root).unwrap_err();
        assert!(err.contains("poisoned"), "{err}");
        let roots = src.watched_roots.lock().unwrap();
        assert!(
            !roots.contains(&normalize_watch_path(&root)),
            "alias-lock failure must not leave root registered: {roots:?}"
        );
    }

    /// #746 P3: alias-lock poison for an already-registered root must not
    /// unwind the existing watch/registration (only a watch this call
    /// installed is rolled back).
    #[test]
    fn watch_root_keeps_existing_registration_when_alias_lock_is_poisoned() {
        let src = NotifyEventSource::new().expect("source");
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();

        src.watch_root(&root).expect("initial watch");
        let normalized = normalize_watch_path(&root);
        assert!(src.watched_roots.lock().unwrap().contains(&normalized));

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = src.watch_aliases.lock().unwrap();
            panic!("poison alias mutex");
        }));

        let err = src.watch_root(&root).unwrap_err();
        assert!(err.contains("poisoned"), "{err}");
        let roots = src.watched_roots.lock().unwrap();
        assert!(
            roots.contains(&normalized),
            "existing watch registration must remain on alias-lock failure: {roots:?}"
        );
    }

    /// Regression for #384: a channel-full drop must leave a durable marker for
    /// the dropped event's root instead of silently discarding it.
    #[test]
    fn overflow_drop_records_the_dropped_root() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let queued = Mutex::new(HashSet::new());
        let dropped = Mutex::new(HashSet::new());
        let root_a = PathBuf::from("/tmp/root-a");
        let root_b = PathBuf::from("/tmp/root-b");
        let watched = Mutex::new(HashSet::from([root_a.clone(), root_b.clone()]));

        // Fill the single slot with a distinct event from root A.
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            WatchEvent {
                root: root_a.clone(),
                path: root_a.join("one.rs"),
                kind: WatchEventKind::Modify,
                new_path: None,
                removed_file: false,
            },
        );
        // The next distinct event (root B) is dropped on overflow.
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            WatchEvent {
                root: root_b.clone(),
                path: root_b.join("two.rs"),
                kind: WatchEventKind::Modify,
                new_path: None,
                removed_file: false,
            },
        );

        let marked = dropped.lock().unwrap();
        assert!(
            marked.contains(&root_b),
            "dropped root must be marked dirty"
        );
        assert!(
            !marked.contains(&root_a),
            "enqueued root must not be marked"
        );
    }

    /// R3/P2-5: the `/` no-match sentinel is never a root. An overflow drop of
    /// an event outside every watched root must not record it (it would
    /// re-ingest nothing and hide the loss), while a registered root still is.
    #[test]
    fn overflow_drop_never_records_the_unmatched_root_sentinel() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let queued = Mutex::new(HashSet::new());
        let dropped = Mutex::new(HashSet::new());
        let root = PathBuf::from("/tmp/watch-real");
        let watched = Mutex::new(HashSet::from([root.clone()]));

        // Fill the single slot.
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            WatchEvent {
                root: root.clone(),
                path: root.join("filler.rs"),
                kind: WatchEventKind::Modify,
                new_path: None,
                removed_file: false,
            },
        );
        // Outside every watched root: root field is the sentinel.
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            WatchEvent {
                root: PathBuf::from("/"),
                path: PathBuf::from("/elsewhere/outside.rs"),
                kind: WatchEventKind::Modify,
                new_path: None,
                removed_file: false,
            },
        );
        assert!(
            dropped.lock().unwrap().is_empty(),
            "the sentinel must never be recorded as a dropped root"
        );

        // A genuinely registered root is still recorded.
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            WatchEvent {
                root: root.clone(),
                path: root.join("dropped.rs"),
                kind: WatchEventKind::Modify,
                new_path: None,
                removed_file: false,
            },
        );
        assert_eq!(*dropped.lock().unwrap(), HashSet::from([root]));
    }

    /// A-N1: a rename spanning an outer and a nested watched root has two
    /// sides. When it is dropped on overflow both roots must be re-armed; the
    /// event carries one root, so both sides are resolved from their paths.
    #[test]
    fn overflow_drop_of_cross_root_rename_rearms_both_roots() {
        let outer = PathBuf::from("/tmp/rename-outer");
        let inner = outer.join("nested");
        let watched = Mutex::new(HashSet::from([outer.clone(), inner.clone()]));

        // `event.root` names the destination for a paired From/To rename and
        // the source for RenameMode::Both; both directions must mark both
        // roots.
        for (path, new_path) in [
            (inner.join("moved.rs"), outer.join("moved.rs")),
            (outer.join("moved.rs"), inner.join("moved.rs")),
        ] {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let queued = Mutex::new(HashSet::new());
            let dropped = Mutex::new(HashSet::new());

            // Fill the single slot.
            enqueue_coalesced(
                &tx,
                &queued,
                &dropped,
                &watched,
                WatchEvent {
                    root: outer.clone(),
                    path: outer.join("filler.rs"),
                    kind: WatchEventKind::Modify,
                    new_path: None,
                    removed_file: false,
                },
            );
            enqueue_coalesced(
                &tx,
                &queued,
                &dropped,
                &watched,
                WatchEvent {
                    root: outer.clone(),
                    path: path.clone(),
                    kind: WatchEventKind::Rename,
                    new_path: Some(new_path.clone()),
                    removed_file: false,
                },
            );

            let marked = dropped.lock().unwrap();
            assert!(
                marked.contains(&outer),
                "outer root must be marked for {path:?} -> {new_path:?}"
            );
            assert!(
                marked.contains(&inner),
                "nested root must be marked for {path:?} -> {new_path:?}"
            );
        }
    }

    /// neurostrata-xhpj: a macOS FSEvents `Create` for an already-absent path
    /// (coalesced create-then-delete) translates to `Remove`, and coalescing
    /// keys on `(kind, path)` so a queued `Create` cannot swallow the batch's
    /// `Remove` for the same path -- while duplicate `(kind, path)` pairs
    /// still coalesce.
    #[test]
    fn macos_create_for_absent_path_translates_to_remove_and_coalescing_keeps_remove() {
        let dir = tempfile::tempdir().unwrap();
        // A deleted file is absent the same way a never-created path is.
        let deleted = dir.path().join("deleted.txt");
        std::fs::write(&deleted, b"x").unwrap();
        std::fs::remove_file(&deleted).unwrap();
        let existing = dir.path().join("here.txt");
        std::fs::write(&existing, b"x").unwrap();

        let pending_renames = Mutex::new(HashMap::new());
        let watched_roots = Mutex::new(HashSet::new());

        // A macOS FSEvents Create for an already-absent path (coalesced
        // create-then-delete) translates to Remove; without the absent check
        // the kind stays Create.
        let deleted_file_event =
            Event::new(EventKind::Create(CreateKind::File)).add_path(deleted.clone());
        let ev = translate_native_event_with_create_absent(
            &deleted_file_event,
            &pending_renames,
            &watched_roots,
            true,
        )
        .expect("a Create must translate");
        assert_eq!(
            ev.kind,
            WatchEventKind::Remove,
            "deleted file Create must translate to Remove"
        );
        assert!(ev.removed_file);

        let ev = translate_native_event_with_create_absent(
            &deleted_file_event,
            &pending_renames,
            &watched_roots,
            false,
        )
        .expect("a Create must translate");
        assert_eq!(ev.kind, WatchEventKind::Create);

        // The backend's Create label still names the removed kind.
        let deleted_folder_event =
            Event::new(EventKind::Create(CreateKind::Folder)).add_path(deleted.clone());
        let ev = translate_native_event_with_create_absent(
            &deleted_folder_event,
            &pending_renames,
            &watched_roots,
            true,
        )
        .expect("a Create must translate");
        assert_eq!(ev.kind, WatchEventKind::Remove);
        assert!(!ev.removed_file);

        let existing_file_event =
            Event::new(EventKind::Create(CreateKind::File)).add_path(existing.clone());
        let ev = translate_native_event_with_create_absent(
            &existing_file_event,
            &pending_renames,
            &watched_roots,
            true,
        )
        .expect("a Create must translate");
        assert_eq!(ev.kind, WatchEventKind::Create);
        assert!(!ev.removed_file);

        // The production entry point wires the platform default.
        let ev = translate_native_event(&existing_file_event, &pending_renames, &watched_roots)
            .expect("a Create must translate");
        assert_eq!(ev.kind, WatchEventKind::Create);
        #[cfg(target_os = "macos")]
        {
            let ev = translate_native_event(&deleted_file_event, &pending_renames, &watched_roots)
                .expect("a Create must translate");
            assert_eq!(ev.kind, WatchEventKind::Remove);
            assert!(ev.removed_file);
        }

        // A Remove behind a queued Create for the same path is staged, not
        // dropped; a second identical Remove coalesces.
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let queued = Mutex::new(HashSet::new());
        let dropped = Mutex::new(HashSet::new());
        let watched = Mutex::new(HashSet::new());
        let root = PathBuf::from("/tmp/coalesce-root");
        let event = |kind| WatchEvent {
            root: root.clone(),
            path: root.join("file.rs"),
            kind,
            new_path: None,
            removed_file: false,
        };
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            event(WatchEventKind::Create),
        );
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            event(WatchEventKind::Remove),
        );
        assert_eq!(rx.try_recv().unwrap().kind, WatchEventKind::Create);
        assert_eq!(
            rx.try_recv().unwrap().kind,
            WatchEventKind::Remove,
            "a Remove behind a queued Create for the same path must not be dropped"
        );
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            event(WatchEventKind::Remove),
        );
        assert!(
            rx.try_recv().is_err(),
            "a duplicate (kind, path) must still coalesce"
        );
    }

    /// Regression for #384: folding a dropped root back into the core marks it
    /// dirty and arms a burst, so it is re-ingested even with no further events.
    #[test]
    fn folded_dropped_root_is_marked_dirty_and_armed() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let service = service_for(&dir, base.clone());
        let root = base.join("src");
        service.register("NeuroStrata", &root).unwrap();
        assert!(!service.status(None).roots[0].dirty);

        service
            .fold_dropped_roots(vec![root.clone()], tokio::time::Instant::now())
            .unwrap();

        let report = service.status(None);
        assert!(report.roots[0].dirty, "dropped root must be marked dirty");
        assert_eq!(report.roots[0].pending_paths_count, 1);
        let key = ("NeuroStrata".to_string(), root.clone());
        assert!(
            service.bursts.lock().unwrap().contains_key(&key),
            "dropped root must arm a re-ingest burst"
        );
        assert!(
            service
                .due_keys(tokio::time::Instant::now() + QUIET_PERIOD + Duration::from_millis(1))
                .contains(&key)
        );
    }

    #[test]
    fn ingest_read_events_are_not_translated_into_watch_events() {
        let pending = Mutex::new(HashMap::new());
        let roots = Mutex::new(HashSet::new());
        let path = PathBuf::from("/tmp/fresh-root/src/lib.rs");
        let ignored = [
            EventKind::Access(notify::event::AccessKind::Read),
            EventKind::Access(notify::event::AccessKind::Open(
                notify::event::AccessMode::Read,
            )),
            EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Write,
            )),
            EventKind::Modify(ModifyKind::Metadata(
                notify::event::MetadataKind::AccessTime,
            )),
        ];
        for kind in ignored {
            let ev = Event {
                kind,
                paths: vec![path.clone()],
                attrs: Default::default(),
            };
            assert!(
                translate_native_event(&ev, &pending, &roots).is_none(),
                "read-side native event must not re-trigger ingest: {kind:?}"
            );
        }
        let write = Event {
            kind: EventKind::Any,
            paths: vec![path],
            attrs: Default::default(),
        };
        assert!(translate_native_event(&write, &pending, &roots).is_some());
    }

    /// A file-labelled removal is always a file; a folder is never one; the
    /// two unlabelled kinds stay distinct even though both follow the host
    /// default (file on non-Windows).
    #[test]
    fn translate_native_remove_keeps_only_a_known_file_kind() {
        assert_eq!(
            RemovalKind::from_native(&RemoveKind::Any),
            RemovalKind::Unlabelled
        );
        assert_eq!(
            RemovalKind::from_native(&RemoveKind::Other),
            RemovalKind::BackendSpecific
        );
        assert_ne!(
            RemovalKind::from_native(&RemoveKind::Any),
            RemovalKind::from_native(&RemoveKind::Other),
            "an unlabelled removal is not a backend-specific one"
        );
        let pending = Mutex::new(HashMap::new());
        let roots = Mutex::new(HashSet::new());
        let path = PathBuf::from("/tmp/fresh-root/scripts/build");
        for (kind, expected) in [
            (RemoveKind::File, true),
            (RemoveKind::Folder, false),
            (RemoveKind::Any, cfg!(not(windows))),
            (RemoveKind::Other, cfg!(not(windows))),
        ] {
            let ev = Event {
                kind: EventKind::Remove(kind),
                paths: vec![path.clone()],
                attrs: Default::default(),
            };
            let translated = translate_native_event(&ev, &pending, &roots).unwrap();
            assert_eq!(translated.kind, WatchEventKind::Remove);
            assert_eq!(translated.removed_file, expected, "{kind:?}");
        }
    }

    /// An unknown top-level kind still goes through the NotFound translation
    /// (F0396): a gone path is a removal, a present one stays Modify.
    #[test]
    fn unknown_top_level_kinds_translate_a_gone_path_to_remove() {
        let pending = Mutex::new(HashMap::new());
        let roots = Mutex::new(HashSet::new());
        let base = tempfile::tempdir().unwrap();
        let gone = base.path().join("gone.rs");
        let present = base.path().join("present.rs");
        std::fs::write(&present, "x").unwrap();
        for kind in [EventKind::Any, EventKind::Other] {
            let ev = Event {
                kind,
                paths: vec![gone.clone()],
                attrs: Default::default(),
            };
            let translated = translate_native_event(&ev, &pending, &roots).unwrap();
            assert_eq!(
                translated.kind,
                WatchEventKind::Remove,
                "{kind:?} on a missing path"
            );
            let ev = Event {
                kind,
                paths: vec![present.clone()],
                attrs: Default::default(),
            };
            let translated = translate_native_event(&ev, &pending, &roots).unwrap();
            assert_eq!(
                translated.kind,
                WatchEventKind::Modify,
                "a present path is an upsert, not a removal"
            );
        }
    }

    /// A rename whose destination is a regular file marks the old path as a
    /// removed file, so moving `scripts/build` into `target/` drops its node.
    /// A folder destination, or one that is already gone, keeps the folder rule.
    #[test]
    fn translate_native_rename_marks_the_old_path_a_file_when_the_destination_is_one() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("scripts").join("build");
        let file_dest = dir.path().join("target").join("build");
        let folder_dest = dir.path().join("target").join("build-dir");
        std::fs::create_dir_all(file_dest.parent().unwrap()).unwrap();
        std::fs::write(&file_dest, "#!/bin/sh\n").unwrap();
        std::fs::create_dir_all(&folder_dest).unwrap();
        let gone_dest = dir.path().join("target").join("gone");
        let roots = Mutex::new(HashSet::from([dir.path().to_path_buf()]));
        for (dest, expected) in [
            (&file_dest, true),
            (&folder_dest, false),
            (&gone_dest, cfg!(not(windows))),
        ] {
            let both = Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                paths: vec![old.clone(), dest.clone()],
                attrs: Default::default(),
            };
            let pending = Mutex::new(HashMap::new());
            let translated = translate_native_event(&both, &pending, &roots).unwrap();
            assert_eq!(translated.kind, WatchEventKind::Rename);
            assert_eq!(translated.removed_file, expected, "{dest:?}");

            let from = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                .add_path(old.clone())
                .set_tracker(7);
            let to = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(dest.clone())
                .set_tracker(7);
            assert!(translate_native_event(&from, &pending, &roots).is_some());
            let paired = translate_native_event(&to, &pending, &roots).unwrap();
            assert_eq!(paired.kind, WatchEventKind::Rename);
            assert_eq!(paired.path, old);
            assert_eq!(paired.removed_file, expected, "paired {dest:?}");
        }
    }

    /// A symlink destination is not an entry: the ingest walk never ingests a
    /// symlink (`is_regular_file` reads `symlink_metadata`), so a rename whose
    /// destination is a link moved a link and there is no node to drop. A
    /// link to a directory and a dangling link both keep the folder rule.
    ///
    /// Both unified call sites are covered (C18): `RenameMode::Both` (the
    /// destination is known) and the paired `From`/`To` path (the destination
    /// may be absent). The fixture creates the old path, as a real rename
    /// moves an existing entry, and registers a real watched root instead of
    /// passing an empty set (N-Q1).
    #[cfg(unix)]
    #[test]
    fn translate_native_rename_classifies_a_symlink_destination_as_not_an_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let old_dir = root.join("scripts");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old = old_dir.join("build");
        std::fs::write(&old, "#!/bin/sh\n").unwrap();
        let target_dir = root.join("target");
        std::fs::create_dir_all(&target_dir).unwrap();
        let link_to_dir = target_dir.join("link-dir");
        std::os::unix::fs::symlink(&target_dir, &link_to_dir).unwrap();
        let dangling = target_dir.join("dangling");
        std::os::unix::fs::symlink(root.join("missing"), &dangling).unwrap();
        // The paired path can arrive after the destination is gone; the
        // host-default rule then applies (file on non-Windows).
        let absent = target_dir.join("absent");
        let roots = Mutex::new(HashSet::from([root.clone()]));
        for (dest, expected) in [
            (&link_to_dir, false),
            (&dangling, false),
            (&absent, cfg!(not(windows))),
        ] {
            // The classification agrees with the walk's own rule for the
            // destination: a symlink is never a regular file, so it is never
            // an ingestible entry.
            if dest != &absent {
                assert!(
                    !crate::parser::ingest::is_regular_file(dest),
                    "the walk never ingests a symlink: {dest:?}"
                );
            }
            let both = Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                paths: vec![old.clone(), dest.clone()],
                attrs: Default::default(),
            };
            let pending = Mutex::new(HashMap::new());
            let translated = translate_native_event(&both, &pending, &roots).unwrap();
            assert_eq!(translated.kind, WatchEventKind::Rename);
            assert_eq!(translated.new_path, Some(dest.clone()));
            assert_eq!(
                translated.removed_file, expected,
                "destination file classification (Both): {dest:?}"
            );

            let from = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                .add_path(old.clone())
                .set_tracker(3);
            let to = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(dest.clone())
                .set_tracker(3);
            let from_translated = translate_native_event(&from, &pending, &roots).unwrap();
            assert_eq!(from_translated.kind, WatchEventKind::Remove);
            assert_eq!(from_translated.path, old);
            let paired = translate_native_event(&to, &pending, &roots).unwrap();
            assert_eq!(paired.kind, WatchEventKind::Rename);
            assert_eq!(paired.path, old);
            assert_eq!(paired.new_path, Some(dest.clone()));
            assert_eq!(
                paired.removed_file, expected,
                "destination file classification (paired): {dest:?}"
            );
        }
    }

    #[test]
    fn translate_native_rename_cookies_are_scoped_to_watched_root() {
        let root_a = PathBuf::from("/tmp/watch-root-a");
        let root_b = PathBuf::from("/tmp/watch-root-b");
        let roots = Mutex::new(HashSet::from([root_a.clone(), root_b.clone()]));
        let pending = Mutex::new(HashMap::new());

        let from_a = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(root_a.join("src/a_old.rs"))
            .set_tracker(42);
        let to_b = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(root_b.join("src/b_new.rs"))
            .set_tracker(42);
        let to_a = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(root_a.join("src/a_new.rs"))
            .set_tracker(42);

        assert!(translate_native_event(&from_a, &pending, &roots).is_some());
        // A To event in root_b with the same tracker ID must not steal root_a's From cookie.
        let unpaired_b = translate_native_event(&to_b, &pending, &roots).unwrap();
        assert_eq!(unpaired_b.kind, WatchEventKind::Create);
        assert_eq!(unpaired_b.path, root_b.join("src/b_new.rs"));
        assert!(unpaired_b.new_path.is_none());
        assert_eq!(unpaired_b.root, root_b);

        // root_a's To event still pairs cleanly with root_a's From event.
        let paired_a = translate_native_event(&to_a, &pending, &roots).unwrap();
        assert_eq!(paired_a.kind, WatchEventKind::Rename);
        assert_eq!(paired_a.path, root_a.join("src/a_old.rs"));
        assert_eq!(paired_a.new_path, Some(root_a.join("src/a_new.rs")));
        assert_eq!(paired_a.root, root_a);
    }

    /// F3: one rename may cross an outer/nested root boundary. Each side is then
    /// reported in its own containing root, so pairing must look across
    /// overlapping roots in both directions (while the sibling-root guard above
    /// still refuses unrelated ones).
    #[test]
    fn translate_native_rename_pairs_across_nested_watched_roots() {
        let outer = PathBuf::from("/tmp/watch-outer");
        let inner = outer.join("nested");
        let roots = Mutex::new(HashSet::from([outer.clone(), inner.clone()]));

        for (old, new, expected_root) in [
            (
                inner.join("src/moved.rs"),
                outer.join("src/moved.rs"),
                outer.clone(),
            ),
            (
                outer.join("src/moved.rs"),
                inner.join("src/moved.rs"),
                inner.clone(),
            ),
        ] {
            let pending = Mutex::new(HashMap::new());
            let from = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                .add_path(old.clone())
                .set_tracker(11);
            let to = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(new.clone())
                .set_tracker(11);
            assert!(translate_native_event(&from, &pending, &roots).is_some());
            let paired = translate_native_event(&to, &pending, &roots).unwrap();
            assert_eq!(paired.kind, WatchEventKind::Rename, "{old:?} -> {new:?}");
            assert_eq!(paired.path, old);
            assert_eq!(paired.new_path, Some(new.clone()));
            assert_eq!(paired.root, expected_root, "{old:?} -> {new:?}");
        }
    }

    /// NF1: a reused tracker id with candidates in several overlapping roots
    /// must resolve deterministically to the most specific root, never to
    /// whichever candidate happens to be visited first.
    #[test]
    fn cross_root_pending_selection_prefers_the_most_specific_root_in_any_order() {
        let outer = PathBuf::from("/tmp/watch-outer");
        let inner = outer.join("nested");
        let deeper = inner.join("deep");
        let registered = HashSet::from([outer.clone(), inner.clone(), deeper.clone()]);
        let at = tokio::time::Instant::now();
        let half = PendingRename { at };
        let candidates = [
            (
                PendingRenameKey {
                    root: outer.clone(),
                    cookie: 7,
                    from: outer.join("old-outer.rs"),
                },
                half,
            ),
            (
                PendingRenameKey {
                    root: inner.clone(),
                    cookie: 7,
                    from: inner.join("old-inner.rs"),
                },
                half,
            ),
            (
                PendingRenameKey {
                    root: deeper.clone(),
                    cookie: 7,
                    from: deeper.join("old-deep.rs"),
                },
                half,
            ),
        ];
        let expected = Some(PendingRenameKey {
            root: deeper.clone(),
            cookie: 7,
            from: deeper.join("old-deep.rs"),
        });
        // Every visitation order must agree; least-specific-first is the one a
        // first-match implementation would fail.
        for order in [[0usize, 1, 2], [2, 1, 0], [1, 0, 2], [0, 2, 1]] {
            let view: Vec<_> = order
                .iter()
                .map(|&i| (&candidates[i].0, &candidates[i].1))
                .collect();
            assert_eq!(
                most_specific_overlapping_pending(view, 7, Some(&outer), &registered),
                expected.clone(),
                "order {order:?}"
            );
        }
    }

    /// NF2: "/" is the no-match sentinel from `containing_watched_root`, not a
    /// root that contains every path. A side outside all watched roots must
    /// not pair with a side inside one.
    #[test]
    fn translate_native_rename_does_not_pair_across_the_unmatched_root_sentinel() {
        let root = PathBuf::from("/tmp/watch-real");
        let outside = PathBuf::from("/elsewhere/outside");
        let roots = Mutex::new(HashSet::from([root.clone()]));

        // From outside, To inside: the To event is a create, not a rename.
        let pending = Mutex::new(HashMap::new());
        let from_outside = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(outside.join("old.rs"))
            .set_tracker(31);
        assert!(translate_native_event(&from_outside, &pending, &roots).is_some());
        let to_inside = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(root.join("new.rs"))
            .set_tracker(31);
        let translated = translate_native_event(&to_inside, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Create);
        assert!(translated.new_path.is_none());

        // From inside, To outside: likewise a create at the outside path.
        let pending = Mutex::new(HashMap::new());
        let from_inside = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(root.join("old.rs"))
            .set_tracker(32);
        assert!(translate_native_event(&from_inside, &pending, &roots).is_some());
        let to_outside = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(outside.join("new.rs"))
            .set_tracker(32);
        let translated = translate_native_event(&to_outside, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Create);
    }

    /// NF2 (outside -> outside): neither side is inside a watched root, so the
    /// no-match sentinel must not be admitted to the pending map (P2-5) nor
    /// pair two unrelated outside paths.
    #[test]
    fn translate_native_rename_from_outside_does_not_enter_pending_map() {
        let roots = Mutex::new(HashSet::from([PathBuf::from("/tmp/watch-real")]));
        let outside = PathBuf::from("/elsewhere/outside");
        let pending = Mutex::new(HashMap::new());
        let from = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(outside.join("old.rs"))
            .set_tracker(33);
        assert!(translate_native_event(&from, &pending, &roots).is_some());
        assert!(
            pending.lock().unwrap().is_empty(),
            "the sentinel must never occupy the bounded pending map"
        );
        let to = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(outside.join("new.rs"))
            .set_tracker(33);
        let translated = translate_native_event(&to, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Create);
    }

    /// P2-2: a From recorded while its root was registered must not pair a To
    /// that arrives after the root was unregistered -- the exact-key fast path
    /// is a cross-root pairing too and consults the registered snapshot.
    #[test]
    fn translate_native_rename_to_after_unregister_does_not_pair() {
        let root = PathBuf::from("/tmp/watch-race");
        let roots = Mutex::new(HashSet::from([root.clone()]));
        let pending = Mutex::new(HashMap::new());
        let from = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(root.join("old.rs"))
            .set_tracker(41);
        assert!(translate_native_event(&from, &pending, &roots).is_some());
        assert!(pending.lock().unwrap().contains_key(&pending_key(
            "/tmp/watch-race",
            41,
            "/tmp/watch-race/old.rs"
        )));

        roots.lock().unwrap().clear();
        let to = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(root.join("new.rs"))
            .set_tracker(41);
        let translated = translate_native_event(&to, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Create);

        // The same rule at the sentinel: with no registered root, a From
        // outside every root must not occupy the pending map, so a matching
        // To outside cannot pair through the exact `/` key. The base admitted
        // the sentinel and paired these two unrelated paths (P2-1/P2-5).
        let outside = PathBuf::from("/elsewhere/outside");
        let from_outside = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(outside.join("old.rs"))
            .set_tracker(42);
        assert!(translate_native_event(&from_outside, &pending, &roots).is_some());
        assert!(
            !pending.lock().unwrap().keys().any(|key| key.cookie == 42),
            "the no-match sentinel must not enter the pending map"
        );
        let to_outside = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(outside.join("new.rs"))
            .set_tracker(42);
        let translated = translate_native_event(&to_outside, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Create);
    }

    /// R5: on equal root depth the canonical arm beats a raw-only spelling,
    /// even though the raw root sorts first lexicographically. Without the arm
    /// tie-break the lexicographic leg would pick the link spelling.
    #[cfg(unix)]
    #[test]
    fn containing_watched_root_prefers_the_normalized_arm_on_equal_depth() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path = link.join("file.rs");
        assert_eq!(
            real.components().count(),
            link.components().count(),
            "fixture must tie on depth"
        );
        let roots = HashSet::from([real.clone(), link.clone()]);
        assert_eq!(containing_watched_root_in(&path, &roots), Some(real));
    }

    /// N-D3: a poisoned lock is recovered with its last written state (the
    /// same policy on every lock), not treated as empty or as a hard error.
    #[test]
    fn a_poisoned_lock_recovers_its_last_written_state() {
        let lock = std::sync::Arc::new(Mutex::new(41));
        let held = std::sync::Arc::clone(&lock);
        let _ = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            panic!("holder panics");
        })
        .join();
        assert!(lock.lock().is_err(), "the lock is poisoned");
        assert_eq!(*lock.lock().unwrap_or_else(recover_poisoned), 41);
    }

    /// P3-19: the root is registered before the watch starts, so no event can
    /// land in the window between; a failed watch rolls that registration
    /// back and records nothing.
    #[test]
    fn a_failed_watch_records_no_root() {
        let source = NotifyEventSource::new().expect("watcher");
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(source.watch_root(&missing).is_err());
        assert!(
            !source
                .watched_roots
                .lock()
                .unwrap()
                .contains(&normalize_watch_path(&missing)),
            "a root we cannot watch must never be recorded as active"
        );
        source.watch_root(dir.path()).expect("a real root watches");
        assert!(
            source
                .watched_roots
                .lock()
                .unwrap()
                .contains(&normalize_watch_path(dir.path()))
        );
        source.unwatch_root(dir.path()).expect("unwatch");
    }

    fn pending_key(root: &str, cookie: usize, from: &str) -> PendingRenameKey {
        PendingRenameKey {
            root: PathBuf::from(root),
            cookie,
            from: PathBuf::from(from),
        }
    }

    /// P3-8: equal insertion instants are broken by the full key, never by
    /// HashMap iteration order.
    #[test]
    fn oldest_pending_key_breaks_instant_ties_on_the_key() {
        let at = tokio::time::Instant::now();
        let mut pending: PendingRenameMap = HashMap::new();
        pending.insert(pending_key("/b", 2, "/b/x"), PendingRename { at });
        pending.insert(pending_key("/a", 9, "/a/x"), PendingRename { at });
        assert_eq!(
            oldest_pending_key(&pending),
            Some(pending_key("/a", 9, "/a/x"))
        );
        let later = at + Duration::from_millis(1);
        pending.insert(pending_key("/0", 1, "/0/x"), PendingRename { at: later });
        assert_eq!(
            oldest_pending_key(&pending),
            Some(pending_key("/a", 9, "/a/x"))
        );
    }

    /// D-P3-3: the cap is global, but a busy root recycles its own oldest
    /// pending half; another root's newer entry is never the victim.
    #[test]
    fn insert_pending_rename_evicts_within_the_busy_root_first() {
        let at = tokio::time::Instant::now();
        let mut pending: PendingRenameMap = HashMap::new();
        pending.insert(
            pending_key("/busy", 1, "/busy/old"),
            PendingRename {
                at: at + Duration::from_millis(1),
            },
        );
        pending.insert(
            pending_key("/quiet", 2, "/quiet/fresh"),
            PendingRename {
                at: at + Duration::from_millis(2),
            },
        );
        // Fill the rest of the map with the busy root, so the global oldest
        // is the quiet root's entry while the busy root has its own victim.
        for i in 0..MAX_RENAME_COOKIES - 2 {
            pending.insert(
                pending_key("/busy", 100 + i, "/busy/filler"),
                PendingRename {
                    at: at + Duration::from_millis(10 + i as u64),
                },
            );
        }
        assert_eq!(pending.len(), MAX_RENAME_COOKIES);
        insert_pending_rename(
            &mut pending,
            PathBuf::from("/busy"),
            999,
            PathBuf::from("/busy/new"),
            at + Duration::from_secs(1),
        );
        assert_eq!(pending.len(), MAX_RENAME_COOKIES);
        assert!(
            pending.contains_key(&pending_key("/quiet", 2, "/quiet/fresh")),
            "another root's fresh entry survives a busy root's insert"
        );
        assert!(
            !pending.contains_key(&pending_key("/busy", 1, "/busy/old")),
            "the busy root evicted its own oldest"
        );
    }

    /// P3-9: at capacity, re-inserting an existing key evicts nothing.
    #[test]
    fn insert_pending_rename_reinserting_a_key_at_capacity_evicts_nothing() {
        let at = tokio::time::Instant::now();
        // Distinct, increasing insertion instants: the key under test is
        // provably not the oldest, so a buggy evict-on-reinsert removes a
        // different key and the set assertion is deterministic (P3-2).
        let mut pending: PendingRenameMap = (0..MAX_RENAME_COOKIES)
            .map(|i| {
                (
                    pending_key(&format!("/r{i}"), i, "/p"),
                    PendingRename {
                        at: at + Duration::from_millis(i as u64),
                    },
                )
            })
            .collect();
        let original: HashSet<PendingRenameKey> = pending.keys().cloned().collect();
        insert_pending_rename(
            &mut pending,
            PathBuf::from("/r5"),
            5,
            PathBuf::from("/p"),
            at + Duration::from_millis(MAX_RENAME_COOKIES as u64),
        );
        assert_eq!(pending.len(), MAX_RENAME_COOKIES);
        assert_eq!(
            pending.keys().cloned().collect::<HashSet<_>>(),
            original,
            "an existing key must not evict another pending rename"
        );
    }

    /// P3-4: an orphaned cookie (a `From` with no `To`) expires instead of
    /// occupying the bounded pending map forever.
    #[test]
    fn insert_pending_rename_prunes_orphaned_cookies() {
        let at = tokio::time::Instant::now();
        let mut pending: PendingRenameMap = HashMap::new();
        pending.insert(pending_key("/old", 1, "/old/x"), PendingRename { at });
        pending.insert(
            pending_key("/fresh", 2, "/fresh/x"),
            PendingRename {
                at: at + RENAME_COOKIE_TTL,
            },
        );
        insert_pending_rename(
            &mut pending,
            PathBuf::from("/new"),
            3,
            PathBuf::from("/new/x"),
            at + RENAME_COOKIE_TTL + Duration::from_millis(1),
        );
        assert!(
            !pending.contains_key(&pending_key("/old", 1, "/old/x")),
            "an entry past the TTL must be pruned"
        );
        assert!(pending.contains_key(&pending_key("/fresh", 2, "/fresh/x")));
        assert!(pending.contains_key(&pending_key("/new", 3, "/new/x")));
    }

    /// P3-1: a reused tracker id in one root keeps both pending halves, and
    /// the `To` consumes the newest deterministically -- the older From is
    /// never overwritten and never mis-paired.
    #[test]
    fn a_reused_cookie_in_one_root_pairs_the_newest_and_keeps_the_older() {
        let at = tokio::time::Instant::now();
        let mut pending: PendingRenameMap = HashMap::new();
        insert_pending_rename(
            &mut pending,
            PathBuf::from("/root"),
            7,
            PathBuf::from("/root/first"),
            at,
        );
        insert_pending_rename(
            &mut pending,
            PathBuf::from("/root"),
            7,
            PathBuf::from("/root/second"),
            at + Duration::from_millis(1),
        );
        assert_eq!(
            pending.len(),
            2,
            "the reused cookie must not overwrite the first half"
        );
        let newest = newest_pending_in_root(&pending, Path::new("/root"), 7)
            .expect("a pending half for the cookie");
        assert_eq!(newest.from, PathBuf::from("/root/second"));
        pending.remove(&newest);
        assert_eq!(
            newest_pending_in_root(&pending, Path::new("/root"), 7).map(|key| key.from),
            Some(PathBuf::from("/root/first")),
            "the older half is still pairable"
        );
    }

    /// NF1 direct oracle: every leg of the pending-candidate order is decided
    /// on its own -- length first, then recency, then the lexicographically
    /// smallest root. Reaching recency/lexicographic through the filter alone
    /// is impossible with distinct-length overlapping roots.
    #[test]
    fn pending_candidate_order_decides_each_leg() {
        use std::cmp::Ordering;
        let at = tokio::time::Instant::now();
        let later = at + Duration::from_millis(1);
        let short = PathBuf::from("/tmp/a");
        let long = PathBuf::from("/tmp/a/b");
        let left = PathBuf::from("/tmp/r-left");

        let cmp = |(k_a, v_a): (&PendingRenameKey, &PendingRename),
                   (k_b, v_b): (&PendingRenameKey, &PendingRename)| {
            pending_candidate_cmp((k_a, v_a), (k_b, v_b))
        };
        let entry = |root: &PathBuf, cookie: usize, time| {
            (
                PendingRenameKey {
                    root: root.clone(),
                    cookie,
                    from: root.join("old.rs"),
                },
                PendingRename { at: time },
            )
        };

        // Length dominates recency: the older, more specific root wins.
        let older_long = entry(&long, 7, at);
        let newer_short = entry(&short, 7, later);
        assert_eq!(
            cmp(
                (&older_long.0, &older_long.1),
                (&newer_short.0, &newer_short.1)
            ),
            Ordering::Greater
        );

        // Equal length: the more recent insertion wins.
        let older_left = entry(&left, 7, at);
        let newer_left = entry(&left, 7, later);
        assert_eq!(
            cmp(
                (&newer_left.0, &newer_left.1),
                (&older_left.0, &older_left.1)
            ),
            Ordering::Greater
        );

        // Equal length and instant: the lexicographically smallest root wins.
        let small = PathBuf::from("/tmp/r-aa");
        let large = PathBuf::from("/tmp/r-bb");
        let entry_small = entry(&small, 7, at);
        let entry_large = entry(&large, 7, at);
        assert_eq!(
            cmp(
                (&entry_small.0, &entry_small.1),
                (&entry_large.0, &entry_large.1)
            ),
            Ordering::Greater
        );
    }

    /// P2-7: a genuinely registered "/" root is a match, not the no-match
    /// sentinel; the internal decision is `Option`, so the two stay distinct.
    #[test]
    fn containing_watched_root_distinguishes_registered_root_from_sentinel() {
        let path = PathBuf::from("/tmp/anything/file.rs");
        let registered = HashSet::from([PathBuf::from("/")]);
        assert_eq!(
            containing_watched_root_in(&path, &registered),
            Some(PathBuf::from("/"))
        );
        assert_eq!(containing_watched_root_in(&path, &HashSet::new()), None);
    }

    /// R23: a path with a missing tail still normalizes through its existing
    /// prefix, so a gone rename source and an existing spelling agree.
    #[test]
    fn normalize_watch_path_resolves_existing_prefix_for_missing_tail() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let gone = base.join("missing").join("file.rs");
        assert_eq!(normalize_watch_path(&gone), gone);
        let spelled = base.join(".").join("missing").join("file.rs");
        assert_eq!(normalize_watch_path(&spelled), gone);
        // The existing prefix must actually resolve, not just be echoed: a
        // symlinked prefix canonicalizes to its target while the tail is kept.
        // A plain-canonicalize-or-raw fallback returns the raw link spelling
        // and fails here (R21/R23).
        #[cfg(unix)]
        {
            let real = base.join("real");
            std::fs::create_dir_all(&real).unwrap();
            let link = base.join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let through_link = link.join("missing").join("file.rs");
            assert_eq!(
                normalize_watch_path(&through_link),
                real.join("missing").join("file.rs")
            );
        }
    }

    /// P3-4: a `..` in a missing absolute tail is resolved against the real
    /// prefix instead of echoing the raw spelling, matching the kernel and
    /// the service's caller-path policy.
    #[test]
    fn normalize_watch_path_resolves_dotdot_in_a_missing_tail() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let missing = base.join("missing");
        assert_eq!(normalize_watch_path(&missing.join("..")), base);
        assert_eq!(
            normalize_watch_path(&missing.join("..").join("file.rs")),
            base.join("file.rs")
        );
        assert_eq!(
            normalize_watch_path(&missing.join("..").join("..")),
            base.parent().unwrap().to_path_buf()
        );
    }

    /// F4: a translated cross-root rename must reach the core with both roots
    /// armed, not just the destination's.
    #[test]
    fn translated_cross_root_rename_arms_both_registered_roots() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dunce::canonicalize(dir.path()).unwrap();
        let inner = outer.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let service = service_for(&dir, outer.clone());
        service.register("NeuroStrata", &outer).unwrap();
        service.register("NeuroStrata", &inner).unwrap();

        let roots = Mutex::new(HashSet::from([outer.clone(), inner.clone()]));
        let pending = Mutex::new(HashMap::new());
        let old = inner.join("old.rs");
        let new = outer.join("new.rs");
        let from = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(old.clone())
            .set_tracker(5);
        let to = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(new.clone())
            .set_tracker(5);
        assert!(translate_native_event(&from, &pending, &roots).is_some());
        let translated = translate_native_event(&to, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Rename);
        assert_eq!(translated.root, outer);

        let now = tokio::time::Instant::now();
        service.ingest_event(translated, now).unwrap();
        let due = service.due_keys(now + QUIET_PERIOD);
        let armed: HashSet<PathBuf> = due.into_iter().map(|(_, path)| path).collect();
        assert!(
            armed.contains(&outer),
            "destination root must be armed: {armed:?}"
        );
        assert!(
            armed.contains(&inner),
            "source root must be armed: {armed:?}"
        );
    }

    /// Ambiguous cross-root fallback: two same-depth child roots both match the
    /// parent destination. Keep exact matches only; leave the destination
    /// unpaired (Create) instead of guessing a source. Each From was already
    /// emitted as a removal.
    #[test]
    fn translated_cross_root_rename_ambiguous_same_depth_falls_back_to_create() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dunce::canonicalize(dir.path()).unwrap();
        let a = repo.join("a");
        let b = repo.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        for (first, second) in [(&a, &b), (&b, &a)] {
            let roots = Mutex::new(HashSet::from([repo.clone(), a.clone(), b.clone()]));
            let pending = Mutex::new(HashMap::new());
            let from_first = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                .add_path(first.join("old.rs"))
                .set_tracker(11);
            let from_second = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                .add_path(second.join("old.rs"))
                .set_tracker(11);
            let to = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(repo.join("new.rs"))
                .set_tracker(11);

            let first_ev = translate_native_event(&from_first, &pending, &roots).unwrap();
            let second_ev = translate_native_event(&from_second, &pending, &roots).unwrap();
            assert_eq!(first_ev.kind, WatchEventKind::Remove);
            assert_eq!(second_ev.kind, WatchEventKind::Remove);

            let translated = translate_native_event(&to, &pending, &roots).unwrap();
            assert_eq!(
                translated.kind,
                WatchEventKind::Create,
                "ambiguous fallback must not pair for order {first:?} then {second:?}"
            );
            assert!(translated.new_path.is_none());
        }
    }

    /// The root an event is attributed to is the longest watched root that
    /// contains it; the "/" fallback is only for no match, and a poisoned
    /// lock still yields the real roots (C-N2).
    #[test]
    fn containing_watched_root_picks_longest_match_and_recovers_poisoned_lock() {
        let outer = PathBuf::from("/tmp/watch-outer");
        let inner = outer.join("nested");
        let path = inner.join("src/lib.rs");
        let roots = Mutex::new(HashSet::from([outer.clone(), inner.clone()]));
        assert_eq!(containing_watched_root(&path, &roots), inner);

        // A panicking holder poisons the lock; the set is still readable.
        let shared = std::sync::Arc::new(Mutex::new(HashSet::from([outer.clone()])));
        let clone = std::sync::Arc::clone(&shared);
        let _ = std::thread::spawn(move || {
            let _guard = clone.lock().unwrap();
            panic!("poison the watched-roots lock");
        })
        .join();
        assert!(shared.is_poisoned());
        assert_eq!(
            containing_watched_root(&outer.join("src/lib.rs"), &shared),
            outer
        );

        // No roots at all: the documented fallback.
        let empty = Mutex::new(HashSet::new());
        assert_eq!(containing_watched_root(&path, &empty), PathBuf::from("/"));
    }
    /// P2-2a: a raced modify-then-delete of a skipped-name file (scripts/build)
    /// surfaces as Modify but the path is already gone. Only NotFound is
    /// translated to Remove; host default marks removed_file.
    #[test]
    fn translate_native_modify_not_found_becomes_remove_for_skipped_name_file() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("scripts").join("build");
        // Path does not exist.
        let roots = Mutex::new(HashSet::from([dir.path().to_path_buf()]));
        let pending = Mutex::new(HashMap::new());
        let ev = Event {
            kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            paths: vec![gone.clone()],
            attrs: Default::default(),
        };
        let translated = translate_native_event(&ev, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Remove);
        assert_eq!(translated.removed_file, cfg!(not(windows)));
    }

    /// P2-2a negative: a Modify for an existing path stays Modify (no stat-based
    /// deletion guess when the path is present).
    #[test]
    fn translate_native_modify_existing_path_stays_modify() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scripts").join("build");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        let roots = Mutex::new(HashSet::from([dir.path().to_path_buf()]));
        let pending = Mutex::new(HashMap::new());
        let ev = Event {
            kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            paths: vec![path],
            attrs: Default::default(),
        };
        let translated = translate_native_event(&ev, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Modify);
        assert!(!translated.removed_file);
    }

    /// A path whose ancestor is a symlink loop: `symlink_metadata` fails with
    /// ELOOP, an error that proves nothing about existence.
    #[cfg(unix)]
    fn eloop_path(dir: &Path) -> PathBuf {
        use std::os::unix::fs::symlink;
        let a = dir.join("a");
        let b = dir.join("b");
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();
        a.join("child")
    }

    /// P3-2a: a stat error that is neither `NotFound` nor `ENOTDIR` (here
    /// ELOOP) is unknown, not proof of a file, so the answer is false.
    #[cfg(unix)]
    #[test]
    fn rename_source_was_file_unknown_error_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let looped = eloop_path(dir.path());
        let logs = crate::util::CapturedLogs::default();
        let out = tracing::dispatcher::with_default(&logs.warn_dispatch(), || {
            rename_source_was_file(&looped)
        });
        assert!(!out);
        let text = logs.text();
        assert!(
            text.contains("treating kind as unknown"),
            "the unreadable destination is warned about, not only debugged: {text}"
        );
    }

    /// P3-2b/c: a non-`NotFound`/`ENOTDIR` stat error is unknown, so an
    /// unlabelled rename side must not be read as gone (which would turn a
    /// live path into a removal).
    #[cfg(unix)]
    #[test]
    fn unlabelled_rename_side_unknown_error_is_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let looped = eloop_path(dir.path());
        let logs = crate::util::CapturedLogs::default();
        let out = tracing::dispatcher::with_default(&logs.warn_dispatch(), || {
            unlabelled_rename_side_is_gone(&looped)
        });
        assert!(!out);
        let text = logs.text();
        assert!(
            text.contains("treating as not gone"),
            "the unreadable path is warned about, not only debugged: {text}"
        );
    }

    /// P3-2c at the translation boundary: a `Modify` whose stat fails for a
    /// reason other than `NotFound`/`ENOTDIR` stays a `Modify` upsert, not a
    /// removal.
    #[cfg(unix)]
    #[test]
    fn translate_native_modify_unknown_error_stays_modify() {
        let dir = tempfile::tempdir().unwrap();
        let looped = eloop_path(dir.path());
        let roots = Mutex::new(HashSet::from([dir.path().to_path_buf()]));
        let pending = Mutex::new(HashMap::new());
        let ev = Event {
            kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            paths: vec![looped],
            attrs: Default::default(),
        };
        let translated = translate_native_event(&ev, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Modify);
        assert!(!translated.removed_file);
    }

    /// `ENOTDIR` is absence, not an unknown error: a path through a regular
    /// file cannot exist, so it is judged gone exactly like `NotFound`.
    #[cfg(unix)]
    #[test]
    fn enotdir_path_is_judged_gone_like_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let through_file = file.join("child");
        assert!(rename_source_was_file(&through_file));
        assert!(unlabelled_rename_side_is_gone(&through_file));
        let roots = Mutex::new(HashSet::from([dir.path().to_path_buf()]));
        let pending = Mutex::new(HashMap::new());
        let ev = Event {
            kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            paths: vec![through_file],
            attrs: Default::default(),
        };
        let translated = translate_native_event(&ev, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Remove);
        assert!(translated.removed_file);
    }

    /// A rename's old side seen alone (moved out of the root, or the pair was
    /// lost, or FSEvents' `Name(Any)` for a gone path) is a removal, and it
    /// counts as a file on non-Windows hosts; Windows keeps the folder rule.
    #[test]
    fn translate_native_unpaired_rename_source_follows_the_host_rule() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("scripts").join("build");
        let roots = Mutex::new(HashSet::new());
        let gone_expected = cfg!(not(windows));
        for kind in [RenameMode::From, RenameMode::Any] {
            let event = Event::new(EventKind::Modify(ModifyKind::Name(kind))).add_path(old.clone());
            let pending = Mutex::new(HashMap::new());
            let translated = translate_native_event(&event, &pending, &roots).unwrap();
            assert_eq!(translated.kind, WatchEventKind::Remove, "{kind:?}");
            assert_eq!(translated.removed_file, gone_expected, "{kind:?}");
        }
        // `Name(Any)` for a path that still exists is the new side.
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "x").unwrap();
        let event =
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any))).add_path(old.clone());
        let pending = Mutex::new(HashMap::new());
        let translated = translate_native_event(&event, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Modify);
        assert!(!translated.removed_file);
    }

    #[test]
    fn normalize_event_create_and_modify_upsert_the_path() {
        for kind in [WatchEventKind::Create, WatchEventKind::Modify] {
            let effects = normalize_event(watch_event(kind));
            assert_eq!(effects.len(), 1);
            assert_eq!(effects[0].path, PathBuf::from("/tmp/fresh-root/src/lib.rs"));
            assert!(effects[0].upsert);
        }
    }

    #[test]
    fn normalize_event_remove_drops_the_path() {
        let effects = normalize_event(watch_event(WatchEventKind::Remove));
        assert_eq!(effects.len(), 1);
        assert!(!effects[0].upsert);
    }

    #[test]
    fn normalize_event_rename_yields_remove_then_upsert() {
        let event = WatchEvent {
            root: PathBuf::from("/tmp/fresh-root"),
            path: PathBuf::from("/tmp/fresh-root/src/lib.rs"),
            kind: WatchEventKind::Rename,
            new_path: Some(PathBuf::from("/tmp/fresh-root/src/lib_v2.rs")),
            removed_file: false,
        };
        let effects = normalize_event(event.clone());
        assert_eq!(effects.len(), 2);
        assert!(!effects[0].upsert);
        assert!(!effects[0].removed_file);
        assert_eq!(effects[0].path, PathBuf::from("/tmp/fresh-root/src/lib.rs"));
        let file_rename = normalize_event(WatchEvent {
            removed_file: true,
            ..event
        });
        assert!(
            file_rename[0].removed_file,
            "old side carries the file kind"
        );
        assert!(!file_rename[1].removed_file, "an upsert never does");
        assert!(effects[1].upsert);
        assert_eq!(
            effects[1].path,
            PathBuf::from("/tmp/fresh-root/src/lib_v2.rs")
        );
        assert_ne!(effects[0].path, effects[1].path);
    }

    #[test]
    fn should_flush_stays_quiet_below_thresholds() {
        assert!(!should_flush(
            Duration::from_millis(200),
            Duration::from_secs(1)
        ));
        assert!(!should_flush(
            Duration::from_millis(200),
            Duration::from_millis(1500)
        ));
    }

    #[test]
    fn should_flush_fires_on_quiet_period_or_max_window() {
        assert!(should_flush(
            Duration::from_millis(300),
            Duration::from_secs(2)
        ));
        assert!(should_flush(
            Duration::from_millis(50),
            Duration::from_secs(2)
        ));
    }

    #[test]
    fn next_backoff_progresses_then_caps_at_30s() {
        assert_eq!(next_backoff(0), Duration::from_secs(1));
        assert_eq!(next_backoff(1), Duration::from_secs(2));
        assert_eq!(next_backoff(2), Duration::from_secs(4));
        assert_eq!(next_backoff(3), Duration::from_secs(8));
        assert_eq!(next_backoff(4), Duration::from_secs(16));
        assert_eq!(next_backoff(5), Duration::from_secs(30));
        assert_eq!(next_backoff(6), Duration::from_secs(30));
    }

    struct NoopTrigger;

    #[async_trait]
    impl IngestTrigger for NoopTrigger {
        async fn trigger(
            &self,
            _namespace: &str,
            _canonical_path: &str,
        ) -> anyhow::Result<TriggerOutcome> {
            Ok(TriggerOutcome {
                state: TriggerState::Finished,
                error: None,
            })
        }
    }

    // Source whose activation fails for one path, modelling a persisted root
    // that was deleted/moved since registration.
    struct RefusingWatchSource {
        inner: TestEventSource,
        refuse: PathBuf,
    }

    #[async_trait]
    impl WatchEventSource for RefusingWatchSource {
        async fn recv(&self) -> Option<WatchEvent> {
            self.inner.recv().await
        }
        fn watch_root(&self, root: &Path) -> Result<(), String> {
            if root == self.refuse {
                return Err("stale root unavailable".to_string());
            }
            self.inner.watch_root(root)
        }
        fn unwatch_root(&self, root: &Path) -> Result<(), String> {
            self.inner.unwatch_root(root)
        }
    }

    // Source whose deactivation fails while armed, modelling a watcher
    // backend error during unregister. Attempts are logged so a test can
    // prove a watch was re-armed after a failed persist.
    struct RefusingUnwatchSource {
        inner: TestEventSource,
        refuse: Arc<Mutex<Option<PathBuf>>>,
        watched: Arc<Mutex<Vec<PathBuf>>>,
        unwatched: Arc<Mutex<Vec<PathBuf>>>,
    }

    #[async_trait]
    impl WatchEventSource for RefusingUnwatchSource {
        async fn recv(&self) -> Option<WatchEvent> {
            self.inner.recv().await
        }
        fn watch_root(&self, root: &Path) -> Result<(), String> {
            self.watched.lock().unwrap().push(root.to_path_buf());
            self.inner.watch_root(root)
        }
        fn unwatch_root(&self, root: &Path) -> Result<(), String> {
            self.unwatched.lock().unwrap().push(root.to_path_buf());
            if self.refuse.lock().unwrap().as_deref() == Some(root) {
                return Err("unwatch refused by test".to_string());
            }
            self.inner.unwatch_root(root)
        }
    }

    // Source whose `watch_root` can refuse a re-arm, modelling a watcher
    // backend error during unregister rollback.
    struct RefusingRewatchSource {
        inner: TestEventSource,
        allow_watch: Arc<Mutex<usize>>,
        watched: Arc<Mutex<Vec<PathBuf>>>,
    }

    #[async_trait]
    impl WatchEventSource for RefusingRewatchSource {
        async fn recv(&self) -> Option<WatchEvent> {
            self.inner.recv().await
        }
        fn watch_root(&self, root: &Path) -> Result<(), String> {
            self.watched.lock().unwrap().push(root.to_path_buf());
            let mut allow = self.allow_watch.lock().unwrap();
            if *allow == 0 {
                return Err("rewatch refused by test".to_string());
            }
            *allow -= 1;
            self.inner.watch_root(root)
        }
        fn unwatch_root(&self, root: &Path) -> Result<(), String> {
            self.inner.unwatch_root(root)
        }
    }

    // Source that refuses an ancestor's unwatch and a descendant's re-arm:
    // a failed unregister must not touch the descendant's watch state.
    struct RefusingAncestorSource {
        inner: TestEventSource,
        refuse_unwatch: Arc<Mutex<Option<PathBuf>>>,
        refuse_watch: Arc<Mutex<Option<PathBuf>>>,
        watched: Arc<Mutex<Vec<PathBuf>>>,
    }

    #[async_trait]
    impl WatchEventSource for RefusingAncestorSource {
        async fn recv(&self) -> Option<WatchEvent> {
            self.inner.recv().await
        }
        fn watch_root(&self, root: &Path) -> Result<(), String> {
            self.watched.lock().unwrap().push(root.to_path_buf());
            if self.refuse_watch.lock().unwrap().as_deref() == Some(root) {
                return Err("rewatch refused by test".to_string());
            }
            self.inner.watch_root(root)
        }
        fn unwatch_root(&self, root: &Path) -> Result<(), String> {
            if self.refuse_unwatch.lock().unwrap().as_deref() == Some(root) {
                return Err("unwatch refused by test".to_string());
            }
            self.inner.unwatch_root(root)
        }
    }

    // Source that models a recursive-watch backend: arming a root supersedes
    // inherited descendant watches, unwatching it drops them, and a descendant
    // re-arm can be refused on demand. `armed` is the backend's real watch set,
    // so a `watch_active` flag that disagrees with it is a lie a test can see.
    struct NestedRearmSource {
        inner: TestEventSource,
        armed: Arc<Mutex<HashSet<PathBuf>>>,
        watch_calls: Arc<Mutex<Vec<PathBuf>>>,
        refuse_rearm: Arc<Mutex<Option<PathBuf>>>,
    }

    impl NestedRearmSource {
        fn new(
            armed: Arc<Mutex<HashSet<PathBuf>>>,
            watch_calls: Arc<Mutex<Vec<PathBuf>>>,
            refuse_rearm: Arc<Mutex<Option<PathBuf>>>,
        ) -> Self {
            Self {
                inner: TestEventSource::channel(),
                armed,
                watch_calls,
                refuse_rearm,
            }
        }
    }

    #[async_trait]
    impl WatchEventSource for NestedRearmSource {
        async fn recv(&self) -> Option<WatchEvent> {
            self.inner.recv().await
        }

        fn watch_root(&self, root: &Path) -> Result<(), String> {
            self.watch_calls.lock().unwrap().push(root.to_path_buf());
            let mut armed = self.armed.lock().unwrap();
            // A descendant re-arm while its ancestor is armed is the rollback
            // path: the forward path re-arms only after unwatching the
            // ancestor.
            let restoring_ancestor = armed
                .iter()
                .any(|held| held != root && root.starts_with(held));
            if restoring_ancestor && self.refuse_rearm.lock().unwrap().as_deref() == Some(root) {
                return Err("nested re-arm refused by test".to_string());
            }
            // A recursive watch supersedes inherited descendant watches.
            armed.retain(|held| held == root || !held.starts_with(root));
            armed.insert(root.to_path_buf());
            Ok(())
        }

        fn unwatch_root(&self, root: &Path) -> Result<(), String> {
            // Removing a recursive ancestor watch removes its descendants too.
            self.armed
                .lock()
                .unwrap()
                .retain(|held| !held.starts_with(root));
            Ok(())
        }
    }

    // Store whose next save fails once, modelling a transient registry write
    // error during unregister.
    struct FailOnceStore {
        inner: Arc<dyn WatchRegistrationStore>,
        fail_next_save: Mutex<bool>,
    }

    impl WatchRegistrationStore for FailOnceStore {
        fn load(&self) -> anyhow::Result<Vec<Registration>> {
            self.inner.load()
        }
        fn save(&self, regs: &[Registration]) -> anyhow::Result<()> {
            let mut fail = self.fail_next_save.lock().unwrap();
            if *fail {
                *fail = false;
                anyhow::bail!("injected registry save failure");
            }
            self.inner.save(regs)
        }
    }

    fn store_for(dir: &tempfile::TempDir) -> Arc<JsonFileRegistrationStore> {
        Arc::new(JsonFileRegistrationStore::new(
            dir.path().join("watch_registrations.json"),
        ))
    }

    /// A path spelled for a hand-written JSON string: Windows backslashes
    /// are escapes in JSON.
    fn json_escape_path(path: &Path) -> String {
        path.display().to_string().replace('\\', "\\\\")
    }

    fn service_for(dir: &tempfile::TempDir, startup_root: PathBuf) -> IngestWatchService {
        let store: Arc<dyn WatchRegistrationStore> = Arc::new(JsonFileRegistrationStore::new(
            dir.path().join("watch_registrations.json"),
        ));
        IngestWatchService::new(
            Box::new(TestEventSource::channel()),
            store,
            Arc::new(NoopTrigger),
            startup_root,
            Vec::new(),
        )
    }

    #[test]
    fn save_and_load_round_trip_preserves_strict_shape() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_for(&dir);
        let registration = Registration {
            namespace: "NeuroStrata".to_string(),
            canonical_path: dir.path().join("src"),
            created_at_unix: 1763596800,
            updated_at_unix: 1763596800,
        };
        store.save(std::slice::from_ref(&registration)).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded, vec![registration]);
    }

    #[test]
    fn load_rejects_wrong_schema_version_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch_registrations.json");
        std::fs::write(&path, r#"{"schema_version":2,"registrations":[]}"#).unwrap();
        let store = Arc::new(JsonFileRegistrationStore::new(path));
        assert!(store.load().is_err());
    }

    #[test]
    fn load_rejects_entry_missing_updated_at_unix_keeps_valid_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch_registrations.json");
        std::fs::write(
            &path,
            r#"{
                "schema_version": 1,
                "registrations": [
                    { "namespace": "NeuroStrata", "canonical_path": "/tmp/valid-root", "created_at_unix": 1763596800 },
                    { "namespace": "NeuroStrata", "canonical_path": "/tmp/also-valid", "created_at_unix": 1763596800, "updated_at_unix": 1763596800 }
                ]
            }"#,
        )
        .unwrap();
        let store = Arc::new(JsonFileRegistrationStore::new(path));
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].canonical_path, PathBuf::from("/tmp/also-valid"));
    }

    #[test]
    fn load_dedupes_duplicate_keys_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_for(&dir);
        let first = Registration {
            namespace: "NeuroStrata".to_string(),
            canonical_path: dir.path().join("src"),
            created_at_unix: 10,
            updated_at_unix: 10,
        };
        let second = Registration {
            namespace: "NeuroStrata".to_string(),
            canonical_path: dir.path().join("src"),
            created_at_unix: 20,
            updated_at_unix: 20,
        };
        store.save(&[first, second]).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].created_at_unix, 10);
    }

    #[test]
    fn corrupt_registry_fails_closed_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch_registrations.json");
        std::fs::write(&path, "not-json").unwrap();
        let store = Arc::new(JsonFileRegistrationStore::new(path));
        assert!(store.load().is_err());
    }

    #[test]
    fn register_refuses_paths_outside_startup_root() {
        let dir = tempfile::tempdir().unwrap();
        // The OS may hand out a short (8.3) temp path; the service stores the
        // canonical spelling, so compare against that.
        let base = dunce::canonicalize(dir.path()).unwrap();
        let service = service_for(&dir, base.clone());
        let inside = base.join("src");
        let registration = service.register("NeuroStrata", &inside).unwrap();
        assert_eq!(registration.canonical_path, inside);
        assert!(
            service
                .register("NeuroStrata", &PathBuf::from("/tmp"))
                .is_err()
        );
    }

    #[test]
    fn status_reports_clean_root_after_register() {
        let dir = tempfile::tempdir().unwrap();
        // The OS may hand out a short (8.3) temp path; the service stores the
        // canonical spelling, so compare against that.
        let base = dunce::canonicalize(dir.path()).unwrap();
        let service = service_for(&dir, base.clone());
        let root = base.join("src");
        service.register("NeuroStrata", &root).unwrap();
        let report = service.status(None);
        assert_eq!(report.roots.len(), 1);
        let status = &report.roots[0];
        assert_eq!(status.namespace, "NeuroStrata");
        assert_eq!(status.canonical_path, root);
        assert!(!status.dirty);
        assert_eq!(status.pending_paths_count, 0);
        assert!(status.watch_active);
    }

    #[tokio::test]
    async fn on_ingest_success_twice_yields_single_registration() {
        let dir = tempfile::tempdir().unwrap();
        let service = service_for(&dir, dir.path().to_path_buf());
        let root = dir.path().join("src");
        service.on_ingest_success("NeuroStrata", &root).unwrap();
        service.on_ingest_success("NeuroStrata", &root).unwrap();
        let report = service.status(None);
        assert_eq!(report.roots.len(), 1);
        assert_eq!(service.store.load().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn start_activates_only_j6_authorized_persisted_registrations() {
        let dir = tempfile::tempdir().unwrap();
        // The OS may hand out a short (8.3) temp path; the service stores the
        // canonical spelling, so compare against that.
        let base = dunce::canonicalize(dir.path()).unwrap();
        let path = dir.path().join("watch_registrations.json");
        let in_root = base.join("src");
        let doc = format!(
            r#"{{"schema_version":1,"registrations":[{{"namespace":"NeuroStrata","canonical_path":"{}","created_at_unix":1763596800,"updated_at_unix":1763596800}},{{"namespace":"NeuroStrata","canonical_path":"/tmp","created_at_unix":1763596800,"updated_at_unix":1763596800}}]}}"#,
            json_escape_path(&in_root)
        );
        std::fs::write(&path, doc).unwrap();
        let service = service_for(&dir, base.clone());
        service.start().await.unwrap();
        let report = service.status(None);
        assert_eq!(report.roots.len(), 1);
        assert_eq!(report.roots[0].canonical_path, in_root);
        assert!(report.roots[0].watch_active);
    }

    #[tokio::test]
    async fn start_fails_closed_on_corrupt_registry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch_registrations.json");
        std::fs::write(&path, "not-json").unwrap();
        let service = service_for(&dir, dir.path().to_path_buf());
        service.start().await.unwrap();
        assert!(service.status(None).roots.is_empty());
    }

    #[tokio::test]
    async fn start_canonicalizes_loaded_registration_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch_registrations.json");
        let in_root = dir.path().join("src");
        std::fs::create_dir_all(&in_root).unwrap();
        let resolved = dunce::canonicalize(&in_root).unwrap();
        let raw = format!("{}/src/../src", json_escape_path(dir.path()));
        let doc = format!(
            r#"{{"schema_version":1,"registrations":[{{"namespace":"NeuroStrata","canonical_path":"{}","created_at_unix":1763596800,"updated_at_unix":1763596800}}]}}"#,
            raw
        );
        std::fs::write(&path, doc).unwrap();
        let service = service_for(&dir, dir.path().to_path_buf());
        service.start().await.unwrap();
        let report = service.status(None);
        assert_eq!(report.roots.len(), 1);
        assert_eq!(report.roots[0].canonical_path, resolved);
        // start() is read-only; disk registry retains raw path — canonicalization held in memory only
        // assert_eq!(service.store.load().unwrap()[0].canonical_path, resolved);
    }

    /// R22: registration and unregistration normalize the same spelling, and a
    /// root deleted after registration is still cleaned up through the
    /// recorded alias instead of leaking (R6).
    #[test]
    fn notify_event_source_unwatch_normalizes_and_survives_deleted_root() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let source = NotifyEventSource::new().expect("notify watcher available");
        source.watch_root(&base).expect("watch temp dir");
        assert_eq!(source.watched_roots.lock().unwrap().len(), 1);
        // A different spelling of the same directory unwatches it.
        source
            .unwatch_root(&base.join("."))
            .expect("unwatch via alias spelling");
        assert!(source.watched_roots.lock().unwrap().is_empty());

        // A root deleted after registration cannot canonicalize back to the
        // recorded identity; the alias map still finds it.
        let gone = base.join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        source.watch_root(&gone).expect("watch subdir");
        std::fs::remove_dir_all(&gone).unwrap();
        source.unwatch_root(&gone).expect("unwatch deleted root");
        assert!(source.watched_roots.lock().unwrap().is_empty());
        assert!(source.watch_aliases.lock().unwrap().is_empty());

        // A deleted symlink cannot canonicalize back to the target recorded
        // at registration; only the alias map still names the identity. This
        // leg fails if `unwatch_root` matches stored roots by normalized path
        // alone (P3-2).
        #[cfg(unix)]
        {
            let real = base.join("real");
            std::fs::create_dir_all(&real).unwrap();
            let link = base.join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            source.watch_root(&link).expect("watch through link");
            assert!(source.watched_roots.lock().unwrap().contains(&real));
            std::fs::remove_file(&link).unwrap();
            source
                .unwatch_root(&link)
                .expect("unwatch a deleted link spelling");
            assert!(source.watched_roots.lock().unwrap().is_empty());
            assert!(source.watch_aliases.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn notify_event_source_real_watcher_reports_events() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();

        // Every operation gets a distinct path, and all but the Create target
        // exist BEFORE the watcher starts. The source coalesces by path while an
        // event is queued, so a fresh Create for the same path could swallow
        // the Modify/Remove/Rename that follows it. Pre-creating those paths
        // leaves their queue keys free for the operation under test. Events for
        // other paths are discarded by correlation — no quiet-interval "settle"
        // is treated as proof that a late delivery cannot arrive (review #389).
        let modified = base.join("modified.txt");
        let removed = base.join("removed.txt");
        let old = base.join("old.txt");
        let new = base.join("new.txt");
        std::fs::write(&modified, b"first").unwrap();
        std::fs::write(&removed, b"gone soon").unwrap();
        std::fs::write(&old, b"old").unwrap();

        let source = NotifyEventSource::new().expect("notify watcher available");
        source.watch_root(&base).expect("watch temp dir");

        // Wait for an event whose kind AND path match this operation. A late
        // delivery from an earlier operation has a different path and is
        // discarded instead of being mistaken for the current step's result.
        async fn recv_for(
            source: &NotifyEventSource,
            kinds: &[WatchEventKind],
            path: &std::path::Path,
        ) -> WatchEvent {
            let mut discarded: Vec<(WatchEventKind, std::path::PathBuf)> = Vec::new();
            loop {
                let ev = match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    source.recv(),
                )
                .await
                {
                    Ok(Some(ev)) => ev,
                    Ok(None) => {
                        panic!("event channel closed waiting for {kinds:?} on {path:?}")
                    }
                    Err(_) => panic!(
                        "event timeout waiting for {kinds:?} on {path:?}; discarded: {discarded:?}"
                    ),
                };
                if kinds.contains(&ev.kind) && ev.path == path {
                    return ev;
                }
                discarded.push((ev.kind, ev.path));
            }
        }

        // Create.
        let created = base.join("created.txt");
        std::fs::write(&created, b"hello").unwrap();
        let ev = recv_for(&source, &[WatchEventKind::Create], &created).await;
        assert_eq!(ev.kind, WatchEventKind::Create);
        assert_eq!(ev.path, created);

        // Modify — exact kind may vary by platform/backend; accept any that
        // indicates a change to this path.
        std::fs::write(&modified, b"second").unwrap();
        let ev = recv_for(
            &source,
            &[
                WatchEventKind::Modify,
                WatchEventKind::Create,
                WatchEventKind::Remove,
            ],
            &modified,
        )
        .await;
        assert_eq!(ev.path, modified);

        // Remove.
        std::fs::remove_file(&removed).unwrap();
        let ev = recv_for(&source, &[WatchEventKind::Remove], &removed).await;
        assert_eq!(ev.path, removed);

        // Rename old -> new.
        std::fs::rename(&old, &new).unwrap();
        if cfg!(windows) {
            // The Windows backend reports a rename as From/To events with no
            // tracker cookie, so it arrives as Remove(old) then Create(new).
            let ev = recv_for(&source, &[WatchEventKind::Remove], &old).await;
            assert_eq!(ev.path, old);
            let ev = recv_for(&source, &[WatchEventKind::Create], &new).await;
            assert_eq!(ev.path, new);
        } else if cfg!(target_os = "macos") {
            // FSEvents reports both sides of a rename as unlabelled
            // `Name(Any)`: the gone old path translates to Remove and the
            // existing new path translates to Modify (Create if the backend
            // labels it as a creation).
            let ev = recv_for(&source, &[WatchEventKind::Remove], &old).await;
            assert_eq!(ev.path, old);
            let ev = recv_for(
                &source,
                &[WatchEventKind::Create, WatchEventKind::Modify],
                &new,
            )
            .await;
            assert_eq!(ev.path, new);
        } else {
            let ev = recv_for(&source, &[WatchEventKind::Rename], &old).await;
            assert_eq!(ev.kind, WatchEventKind::Rename);
            assert_eq!(ev.path, old);
            assert_eq!(ev.new_path, Some(new.clone()));
        }

        // Verify new file exists with content
        let content = std::fs::read_to_string(&new).unwrap();
        assert_eq!(content, "old");
    }

    /// Scriptable trigger stub: records calls and pops canned outcomes.
    #[derive(Default)]
    struct RecordingTrigger {
        calls: Mutex<Vec<(String, String)>>,
        outcomes: Mutex<std::collections::VecDeque<anyhow::Result<TriggerOutcome>>>,
    }

    impl RecordingTrigger {
        fn with_outcomes(outcomes: Vec<anyhow::Result<TriggerOutcome>>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                outcomes: Mutex::new(outcomes.into()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl IngestTrigger for RecordingTrigger {
        async fn trigger(
            &self,
            namespace: &str,
            canonical_path: &str,
        ) -> anyhow::Result<TriggerOutcome> {
            self.calls
                .lock()
                .unwrap()
                .push((namespace.to_string(), canonical_path.to_string()));
            match self.outcomes.lock().unwrap().pop_front() {
                Some(result) => result,
                None => Ok(TriggerOutcome {
                    state: TriggerState::Finished,
                    error: None,
                }),
            }
        }
    }

    /// Trigger that blocks until released, so a test can inject an event
    /// while a run is in flight and prove there is no overlap.
    struct GatedTrigger {
        entered: Arc<tokio::sync::Notify>,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl IngestTrigger for GatedTrigger {
        async fn trigger(
            &self,
            _namespace: &str,
            _canonical_path: &str,
        ) -> anyhow::Result<TriggerOutcome> {
            *self.calls.lock().unwrap() += 1;
            self.entered.notify_one();
            let gate = self.gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            Ok(TriggerOutcome {
                state: TriggerState::Finished,
                error: None,
            })
        }
    }

    // Trigger that blocks inside trigger() and always reports failure, so a
    // test can unregister a root while a fire is in flight.
    struct GatedFailTrigger {
        entered: Arc<tokio::sync::Notify>,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl IngestTrigger for GatedFailTrigger {
        async fn trigger(
            &self,
            _namespace: &str,
            _canonical_path: &str,
        ) -> anyhow::Result<TriggerOutcome> {
            self.entered.notify_one();
            let gate = self.gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            Ok(TriggerOutcome {
                state: TriggerState::Failed,
                error: Some("injected failure".to_string()),
            })
        }
    }

    fn service_with(
        dir: &tempfile::TempDir,
        trigger: Arc<dyn IngestTrigger>,
    ) -> (IngestWatchService, PathBuf) {
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let store: Arc<dyn WatchRegistrationStore> = Arc::new(JsonFileRegistrationStore::new(
            dir.path().join("watch_registrations.json"),
        ));
        let service = IngestWatchService::new(
            Box::new(TestEventSource::channel()),
            store,
            trigger,
            canonical.clone(),
            Vec::new(),
        );
        (service, canonical)
    }

    fn root_key(canonical: &Path) -> RootKey {
        ("NeuroStrata".to_string(), canonical.to_path_buf())
    }

    fn source_event(canonical: &Path, path: PathBuf, kind: WatchEventKind) -> WatchEvent {
        WatchEvent {
            root: canonical.to_path_buf(),
            path,
            kind,
            new_path: None,
            removed_file: false,
        }
    }

    fn failed_outcome(error: &str) -> anyhow::Result<TriggerOutcome> {
        Ok(TriggerOutcome {
            state: TriggerState::Failed,
            error: Some(error.to_string()),
        })
    }

    #[tokio::test]
    async fn loop_a_two_events_coalesce_into_one_flush() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let t0 = tokio::time::Instant::now();
        service
            .ingest_event(
                source_event(&canonical, canonical.join("a.rs"), WatchEventKind::Create),
                t0,
            )
            .unwrap();
        service
            .ingest_event(
                source_event(&canonical, canonical.join("b.rs"), WatchEventKind::Modify),
                t0 + Duration::from_millis(100),
            )
            .unwrap();
        assert!(service.due_keys(t0 + Duration::from_millis(100)).is_empty());
        assert_eq!(service.status(None).roots[0].pending_paths_count, 2);
        assert_eq!(
            service.due_keys(t0 + Duration::from_millis(400)),
            vec![root_key(&canonical)]
        );
    }

    #[tokio::test]
    async fn loop_b_continuous_events_force_flush_at_max_window() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let t0 = tokio::time::Instant::now();
        for i in 0..25 {
            service
                .ingest_event(
                    source_event(
                        &canonical,
                        canonical.join(format!("{i}.rs")),
                        WatchEventKind::Modify,
                    ),
                    t0 + Duration::from_millis(i * 100),
                )
                .unwrap();
        }
        // The most recent event is only ~200 ms old, but the burst started
        // 2.1 s ago, so the max window must force a flush.
        assert_eq!(
            service.due_keys(t0 + Duration::from_millis(2100)),
            vec![root_key(&canonical)]
        );
    }

    /// A deleted file named like a skipped folder wakes the watcher when the
    /// backend says it was a file; a folder or unknown removal does not.
    #[tokio::test]
    async fn removed_file_named_like_a_skipped_folder_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let gone = canonical.join("scripts").join("build");
        let t0 = tokio::time::Instant::now();
        let mut folder_or_unknown = source_event(&canonical, gone.clone(), WatchEventKind::Remove);
        service.ingest_event(folder_or_unknown.clone(), t0).unwrap();
        assert_eq!(service.status(None).roots[0].pending_paths_count, 0);
        folder_or_unknown.removed_file = true;
        service.ingest_event(folder_or_unknown, t0).unwrap();
        assert_eq!(service.status(None).roots[0].pending_paths_count, 1);
    }

    /// A rename from a skipped-name path to a symlink destination still wakes
    /// the root: the destination is not an entry (`removed_file` is false),
    /// but the old path may hold a stale graph node from when it was a regular
    /// file (for example an unreconciled replacement on Windows), and the root
    /// ingest is what clears it.
    #[cfg(unix)]
    #[tokio::test]
    async fn rename_to_symlink_from_skipped_name_triggers_root_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let scripts = canonical.join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let old = scripts.join("build");
        let new = scripts.join("out");
        std::os::unix::fs::symlink(canonical.join("missing"), &old).unwrap();
        std::fs::rename(&old, &new).unwrap();
        let roots = Mutex::new(HashSet::from([canonical.clone()]));
        let pending_renames = Mutex::new(HashMap::new());
        let native = Event {
            kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            paths: vec![old.clone(), new.clone()],
            attrs: Default::default(),
        };
        let translated = translate_native_event(&native, &pending_renames, &roots).unwrap();
        assert!(
            !translated.removed_file,
            "a symlink destination is not an ingestible entry"
        );
        let t0 = tokio::time::Instant::now();
        service.ingest_event(translated, t0).unwrap();
        let runtime = service.lock_state().unwrap();
        let pending = &runtime.roots[&root_key(&canonical)].pending;
        assert!(
            pending.contains(&old),
            "the old skipped-name path must wake the root to clear a stale node: {pending:?}"
        );
        assert!(
            !pending.contains(&new),
            "the symlink destination itself is not ingestible: {pending:?}"
        );
        drop(runtime);
        assert_eq!(
            service.due_keys(t0 + QUIET_PERIOD),
            vec![root_key(&canonical)]
        );
    }

    /// Negative side of the stale-node reconciliation: a folder destination
    /// keeps the folder rule, so renaming a skipped-name folder does not wake
    /// the root through the removed-file filter.
    #[tokio::test]
    async fn rename_to_folder_from_skipped_name_keeps_folder_rule() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let old = canonical.join("scripts").join("build");
        let new = canonical.join("scripts").join("out");
        std::fs::create_dir_all(&new).unwrap();
        let t0 = tokio::time::Instant::now();
        service
            .ingest_event(
                WatchEvent {
                    root: canonical.clone(),
                    path: old,
                    kind: WatchEventKind::Rename,
                    new_path: Some(new),
                    removed_file: false,
                },
                t0,
            )
            .unwrap();
        assert_eq!(service.status(None).roots[0].pending_paths_count, 0);
        assert!(service.due_keys(t0 + QUIET_PERIOD).is_empty());
    }

    /// P2-2a/P2-3 discriminating: a Modify event for a deleted scripts/build
    /// (modify-then-delete race) is translated to Remove+removed_file and
    /// becomes remove-pending through the real service ingest_event path.
    #[tokio::test]
    async fn modify_not_found_for_skipped_name_file_becomes_remove_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let gone = canonical.join("scripts").join("build");
        let t0 = tokio::time::Instant::now();
        let roots = Mutex::new(HashSet::from([canonical.clone()]));
        let pending = Mutex::new(HashMap::new());
        let ev = Event {
            kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            paths: vec![gone.clone()],
            attrs: Default::default(),
        };
        let translated = translate_native_event(&ev, &pending, &roots).unwrap();
        assert_eq!(translated.kind, WatchEventKind::Remove);
        assert_eq!(translated.removed_file, cfg!(not(windows)));
        service.ingest_event(translated, t0).unwrap();
        // Windows reports removed_file=false here, so the gone
        // scripts/build is rejected by ordinary eligibility and nothing
        // goes pending; elsewhere removed_file=true bypasses the
        // skipped-name check and the path goes remove-pending.
        let expected_pending = if cfg!(windows) { 0 } else { 1 };
        assert_eq!(
            service.status(None).roots[0].pending_paths_count,
            expected_pending
        );
    }

    /// F0397: a removal is not just a pending-count decrement. Fire the real
    /// ingest trigger over a temp store and assert the removed file's graph
    /// node is gone, not merely that the path left `pending`.
    #[tokio::test]
    async fn removing_a_file_drops_its_graph_node_end_to_end() {
        use crate::parser::generation::generation_scoped_id;
        use crate::parser::ingest::{ingest_directory, source_key_for};
        use crate::parser::schema::ParserSchema;

        struct ZeroEmbedder;

        #[async_trait]
        impl crate::traits::Embedder for ZeroEmbedder {
            async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
                Ok(vec![0.0; 4])
            }

            fn dimensions(&self) -> usize {
                4
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.rs"), "pub fn a() {}\n").unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(dir.path().join("db"), 4)
                .expect("open temp database"),
        );
        store.init("ns").await.unwrap();
        let schema = ParserSchema::load(include_str!("schema.json")).expect("schema parses");
        let embedder: Arc<dyn crate::traits::Embedder> = Arc::new(ZeroEmbedder);
        ingest_directory(
            &canonical,
            &schema,
            embedder.clone(),
            store.clone(),
            "ns",
            None,
            &[],
        )
        .await
        .expect("seed ingest");
        let source = source_key_for(&canonical);
        let seed_generation = store.active_generation("ns", &source).await.unwrap();
        let node = generation_scoped_id("ns", seed_generation, "a.rs");
        assert!(
            store.get("ns", &node).await.unwrap().is_some(),
            "seed node exists"
        );
        let reg_store: Arc<dyn WatchRegistrationStore> = Arc::new(JsonFileRegistrationStore::new(
            dir.path().join("watch_registrations.json"),
        ));
        let trigger = Arc::new(IngestJobsTrigger::new(
            Arc::new(crate::ingest_jobs::IngestJobs::new()),
            schema,
            embedder,
            store.clone(),
        ));
        let service = IngestWatchService::new(
            Box::new(TestEventSource::channel()),
            reg_store,
            trigger.clone(),
            canonical.clone(),
            Vec::new(),
        );
        service.register("ns", &canonical).unwrap();
        std::fs::remove_file(root.join("a.rs")).unwrap();
        service
            .ingest_event(
                source_event(&canonical, canonical.join("a.rs"), WatchEventKind::Remove),
                tokio::time::Instant::now(),
            )
            .unwrap();
        assert_eq!(
            service.status(None).roots[0].pending_paths_count,
            1,
            "the watcher accepted the removal"
        );
        let outcome = trigger
            .trigger("ns", canonical.to_str().unwrap())
            .await
            .expect("removal ingest runs");
        assert_eq!(outcome.state, TriggerState::Finished, "{outcome:?}");
        let after_generation = store.active_generation("ns", &source).await.unwrap();
        assert!(
            after_generation > seed_generation,
            "the removal published a new generation: {seed_generation} -> {after_generation}"
        );
        assert!(
            store
                .get("ns", &generation_scoped_id("ns", after_generation, "a.rs"))
                .await
                .unwrap()
                .is_none(),
            "the removed file's node is gone from the active generation"
        );
    }

    #[tokio::test]
    async fn loop_c_ineligible_paths_never_enter_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let t0 = tokio::time::Instant::now();
        let ineligible = [
            canonical.join(".git/config"),
            canonical.join("target/debug/x.rs"),
            canonical.join("data.db"),
            canonical.join("data.db.wal"),
            canonical.join(".lock"),
        ];
        for path in ineligible {
            service
                .ingest_event(source_event(&canonical, path, WatchEventKind::Create), t0)
                .unwrap();
        }
        assert_eq!(service.status(None).roots[0].pending_paths_count, 0);
        assert!(service.due_keys(t0 + QUIET_PERIOD).is_empty());
    }

    #[tokio::test]
    async fn loop_c_mixed_rename_filters_each_effect_path_individually() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let eligible = canonical.join("old.rs");
        let ineligible = canonical.join("dest.db");
        // normalize_event emits Remove(old.rs) + Upsert(dest.db); only the
        // eligible side may enter pending even though both share one event.
        service
            .ingest_event(
                WatchEvent {
                    root: canonical.clone(),
                    path: eligible.clone(),
                    kind: WatchEventKind::Rename,
                    new_path: Some(ineligible.clone()),
                    removed_file: false,
                },
                tokio::time::Instant::now(),
            )
            .unwrap();
        let runtime = service.lock_state().unwrap();
        let pending = &runtime.roots[&root_key(&canonical)].pending;
        assert!(pending.contains(&eligible));
        assert!(!pending.contains(&ineligible));
        assert_eq!(pending.len(), 1);
    }

    #[tokio::test]
    async fn loop_d_rename_contributes_remove_and_upsert_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let old = canonical.join("old.rs");
        let new = canonical.join("new.rs");
        service
            .ingest_event(
                WatchEvent {
                    root: canonical.clone(),
                    path: old.clone(),
                    kind: WatchEventKind::Rename,
                    new_path: Some(new.clone()),
                    removed_file: false,
                },
                tokio::time::Instant::now(),
            )
            .unwrap();
        let runtime = service.lock_state().unwrap();
        let pending = &runtime.roots[&root_key(&canonical)].pending;
        assert!(pending.contains(&old));
        assert!(pending.contains(&new));
        assert_eq!(pending.len(), 2);
    }

    #[tokio::test]
    async fn loop_e_backoff_advances_then_resets_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let trigger = Arc::new(RecordingTrigger::with_outcomes(vec![
            failed_outcome("first"),
            failed_outcome("second"),
            Ok(TriggerOutcome {
                state: TriggerState::Finished,
                error: None,
            }),
        ]));
        let (service, canonical) = service_with(&dir, trigger.clone());
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        let t0 = tokio::time::Instant::now();
        service
            .ingest_event(
                source_event(&canonical, canonical.join("a.rs"), WatchEventKind::Create),
                t0,
            )
            .unwrap();

        service.fire(&key).await.unwrap();
        assert_eq!(service.status(None).roots[0].backoff_attempt, 1);
        assert!(service.due_keys(t0 + Duration::from_millis(500)).is_empty());
        assert_eq!(
            service.due_keys(t0 + Duration::from_secs(1) + Duration::from_millis(50)),
            vec![key.clone()]
        );

        service.fire(&key).await.unwrap();
        assert_eq!(service.status(None).roots[0].backoff_attempt, 2);
        service.fire(&key).await.unwrap();
        assert_eq!(service.status(None).roots[0].backoff_attempt, 0);
        assert_eq!(trigger.call_count(), 3);
    }

    #[tokio::test]
    async fn loop_f_event_during_run_schedules_exactly_one_follow_up() {
        let dir = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = oneshot::channel();
        let trigger = Arc::new(GatedTrigger {
            entered: entered.clone(),
            gate: Mutex::new(Some(release_rx)),
            calls: Mutex::new(0),
        });
        let (service, canonical) = service_with(&dir, trigger.clone());
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        service
            .ingest_event(
                source_event(&canonical, canonical.join("a.rs"), WatchEventKind::Create),
                tokio::time::Instant::now(),
            )
            .unwrap();
        let service = Arc::new(service);

        let fired = {
            let service = Arc::clone(&service);
            let key = key.clone();
            tokio::spawn(async move { service.fire(&key).await })
        };
        entered.notified().await;
        service
            .ingest_event(
                source_event(&canonical, canonical.join("b.rs"), WatchEventKind::Modify),
                tokio::time::Instant::now(),
            )
            .unwrap();
        release_tx.send(()).unwrap();
        fired.await.unwrap().unwrap();

        assert!(service.active.lock().unwrap().is_empty());
        assert_eq!(
            service.due_keys(tokio::time::Instant::now() + QUIET_PERIOD),
            vec![key]
        );
        assert_eq!(trigger.calls.lock().unwrap().clone(), 1);
    }

    #[tokio::test]
    async fn loop_g_reconcile_triggers_once_per_active_root() {
        let dir = tempfile::tempdir().unwrap();
        let trigger = Arc::new(RecordingTrigger::default());
        let (service, canonical) = service_with(&dir, trigger.clone());
        let first = canonical.clone();
        let second = canonical.join("other");
        std::fs::create_dir_all(&second).unwrap();
        let second = dunce::canonicalize(&second).unwrap();
        service.register("NsA", &first).unwrap();
        service.register("NsB", &second).unwrap();
        service.reconcile().await.unwrap();
        assert_eq!(trigger.call_count(), 2);
    }

    #[tokio::test]
    async fn loop_h_shutdown_with_pending_events_leaves_registry_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        service
            .ingest_event(
                source_event(&canonical, canonical.join("a.rs"), WatchEventKind::Create),
                tokio::time::Instant::now(),
            )
            .unwrap();
        let registry_path = dir.path().join("watch_registrations.json");
        let before = std::fs::read(&registry_path).unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        shutdown_tx.send(()).unwrap();
        let service = Arc::new(service);
        let handle = {
            let service = Arc::clone(&service);
            tokio::spawn(async move { service.run(shutdown_rx).await })
        };
        handle.await.unwrap().unwrap();
        assert_eq!(std::fs::read(&registry_path).unwrap(), before);
    }

    #[tokio::test]
    async fn loop_register_and_unregister_succeed_while_event_loop_is_active() {
        // Regression for the live-path concurrency bug: the daemon's run()
        // loop awaits the event source. Request-path (un)registration must
        // never block on that loop or try_lock a mutex it holds across recv().
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(NoopTrigger));
        let service = Arc::new(service);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let handle = {
            let service = Arc::clone(&service);
            tokio::spawn(async move { service.run(shutdown_rx).await })
        };
        // Let the loop reach its recv() await before touching registration.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        service
            .register("NeuroStrata", &canonical)
            .expect("register succeeds while the event loop is active");
        assert!(service.status(None).roots[0].watch_active);
        assert!(
            service
                .unregister("NeuroStrata", &canonical)
                .expect("unwatch succeeds while the event loop is active")
        );
        assert!(service.status(None).roots.is_empty());
        let _ = shutdown_tx.send(());
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loop_next_deadline_ignores_elapsed_retry_and_never_spins() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(RecordingTrigger::default()));
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        let t0 = tokio::time::Instant::now();
        service.bursts.lock().unwrap().insert(
            key.clone(),
            BurstState {
                first: t0 - Duration::from_millis(500),
                last: t0 - Duration::from_millis(100),
            },
        );
        service
            .retry_at
            .lock()
            .unwrap()
            .insert(key, t0 - Duration::from_secs(1));
        // Retry is a second elapsed; burst is only 100 ms old and 500 ms into
        // its window, so this is exactly the no-due / would-spin case.
        assert!(service.due_keys(t0).is_empty());
        let expected = t0 - Duration::from_millis(100) + QUIET_PERIOD;
        assert_eq!(service.next_deadline_from(t0), expected);
    }

    /// Lock-order contract: a scheduling snapshot takes `active`, then
    /// `retry_at`, then `bursts`. `due_keys`/`next_deadline_from` used to take
    /// bursts before retry_at, the only nesting in this module that could
    /// close a lock cycle with `fire`/`unregister`/`reconcile`, which already
    /// take retry_at first. The ranked guards assert the order in test builds,
    /// so an inversion fails here deterministically -- one thread, no timing.
    #[tokio::test]
    async fn scheduling_snapshots_keep_the_canonical_lock_order() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(NoopTrigger));
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        let now = tokio::time::Instant::now();
        service.bursts.lock().unwrap().insert(
            key.clone(),
            BurstState {
                first: now,
                last: now,
            },
        );
        service
            .retry_at
            .lock()
            .unwrap()
            .insert(key, now + Duration::from_secs(1));
        // Both paths take all three locks even when nothing is due.
        assert!(service.due_keys(now).is_empty());
        let _ = service.next_deadline_from(now);
    }

    #[tokio::test]
    async fn start_continues_when_a_persisted_root_cannot_be_activated() {
        let dir = tempfile::tempdir().unwrap();
        // The OS may hand out a short (8.3) temp path; the service stores the
        // canonical spelling, so compare against that.
        let base = dunce::canonicalize(dir.path()).unwrap();
        let registry = dir.path().join("watch_registrations.json");
        let good = base.join("good");
        let stale = base.join("stale");
        let doc = format!(
            r#"{{"schema_version":1,"registrations":[{{"namespace":"NeuroStrata","canonical_path":"{}","created_at_unix":1763596800,"updated_at_unix":1763596800}},{{"namespace":"NeuroStrata","canonical_path":"{}","created_at_unix":1763596800,"updated_at_unix":1763596800}}]}}"#,
            json_escape_path(&good),
            json_escape_path(&stale)
        );
        std::fs::write(&registry, doc).unwrap();
        let store: Arc<dyn WatchRegistrationStore> =
            Arc::new(JsonFileRegistrationStore::new(registry));
        let service = IngestWatchService::new(
            Box::new(RefusingWatchSource {
                inner: TestEventSource::channel(),
                refuse: stale.clone(),
            }),
            store,
            Arc::new(NoopTrigger),
            base.clone(),
            Vec::new(),
        );
        service
            .start()
            .await
            .expect("one stale root must not abort start");
        let report = service.status(None);
        assert_eq!(report.roots.len(), 2);
        let good_status = report
            .roots
            .iter()
            .find(|r| r.canonical_path == good)
            .expect("good root loaded");
        assert!(good_status.watch_active);
        let stale_status = report
            .roots
            .iter()
            .find(|r| r.canonical_path == stale)
            .expect("stale root retained as inactive");
        assert!(!stale_status.watch_active);
    }

    #[tokio::test]
    async fn unregister_clears_pending_burst_and_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(NoopTrigger));
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        let now = tokio::time::Instant::now();
        service
            .ingest_event(
                source_event(
                    &canonical,
                    canonical.join("src/lib.rs"),
                    WatchEventKind::Modify,
                ),
                now,
            )
            .unwrap();
        assert!(service.bursts.lock().unwrap().contains_key(&key));
        service
            .retry_at
            .lock()
            .unwrap()
            .insert(key.clone(), now + Duration::from_secs(30));
        assert!(
            service
                .unregister("NeuroStrata", &canonical)
                .expect("unregister succeeds")
        );
        assert!(!service.bursts.lock().unwrap().contains_key(&key));
        assert!(!service.retry_at.lock().unwrap().contains_key(&key));
        assert!(service.due_keys(now + Duration::from_secs(60)).is_empty());
    }

    #[tokio::test]
    async fn fire_does_not_rearm_a_root_unregistered_during_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (gate_tx, gate_rx) = oneshot::channel();
        let trigger = GatedFailTrigger {
            entered: Arc::clone(&entered),
            gate: Mutex::new(Some(gate_rx)),
        };
        let (service, canonical) = service_with(&dir, Arc::new(trigger));
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        service
            .ingest_event(
                source_event(
                    &canonical,
                    canonical.join("src/lib.rs"),
                    WatchEventKind::Modify,
                ),
                tokio::time::Instant::now(),
            )
            .unwrap();
        let fire_service = Arc::new(service);
        let handle = {
            let service = Arc::clone(&fire_service);
            let key = key.clone();
            tokio::spawn(async move { service.fire(&key).await })
        };
        entered.notified().await;
        assert!(
            fire_service
                .unregister("NeuroStrata", &canonical)
                .expect("unregister while fire in flight")
        );
        let _ = gate_tx.send(());
        handle.await.unwrap().expect("fire completes");
        assert!(!fire_service.bursts.lock().unwrap().contains_key(&key));
        assert!(!fire_service.retry_at.lock().unwrap().contains_key(&key));
        assert!(
            fire_service
                .due_keys(tokio::time::Instant::now() + Duration::from_secs(60))
                .is_empty()
        );
    }

    /// R10: a failed unwatch must not leave the watch leaked with the
    /// registration already gone. The runtime is restored and the durable
    /// registry still holds the row, so a retry can succeed.
    #[tokio::test]
    async fn unregister_restores_runtime_when_unwatch_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let refuse = Arc::new(Mutex::new(None));
        let watched = Arc::new(Mutex::new(Vec::new()));
        let unwatched = Arc::new(Mutex::new(Vec::new()));
        let service = IngestWatchService::new(
            Box::new(RefusingUnwatchSource {
                inner: TestEventSource::channel(),
                refuse: refuse.clone(),
                watched: watched.clone(),
                unwatched: unwatched.clone(),
            }),
            store_for(&dir),
            Arc::new(NoopTrigger),
            canonical.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &canonical).unwrap();
        *refuse.lock().unwrap() = Some(canonical.clone());

        let err = service
            .unregister("NeuroStrata", &canonical)
            .expect_err("unwatch refusal must surface");
        assert!(err.to_string().contains("unwatch refused"), "{err}");

        let key = root_key(&canonical);
        assert!(
            service.lock_state().unwrap().roots.contains_key(&key),
            "runtime must be restored after a failed unwatch"
        );
        assert_eq!(*unwatched.lock().unwrap(), vec![canonical.clone()]);
        assert_eq!(
            service.store.load().unwrap().len(),
            1,
            "durable registry must still hold the row"
        );

        // Retry with the backend healthy: the restored runtime is removable.
        *refuse.lock().unwrap() = None;
        assert!(service.unregister("NeuroStrata", &canonical).unwrap());
        assert!(service.lock_state().unwrap().roots.is_empty());
        assert!(service.store.load().unwrap().is_empty());
    }

    /// R10: a failed registry persist after a successful unwatch must re-arm
    /// the watch and restore the runtime in memory, so memory and the durable
    /// registry agree again.
    #[tokio::test]
    async fn unregister_rearms_watch_and_restores_runtime_when_persist_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let watched = Arc::new(Mutex::new(Vec::new()));
        let unwatched = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(FailOnceStore {
            inner: store_for(&dir),
            fail_next_save: Mutex::new(false),
        });
        let service = IngestWatchService::new(
            Box::new(RefusingUnwatchSource {
                inner: TestEventSource::channel(),
                refuse: Arc::new(Mutex::new(None)),
                watched: watched.clone(),
                unwatched: unwatched.clone(),
            }),
            store.clone(),
            Arc::new(NoopTrigger),
            canonical.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &canonical).unwrap();
        assert_eq!(watched.lock().unwrap().len(), 1);

        // Pending debounce and backoff work must survive the failed unregister
        // (P3-2): the runtime is never dropped before the durable removal.
        let key = root_key(&canonical);
        let now = tokio::time::Instant::now();
        service
            .ingest_event(
                source_event(
                    &canonical,
                    canonical.join("src/lib.rs"),
                    WatchEventKind::Modify,
                ),
                now,
            )
            .unwrap();
        service
            .retry_at
            .lock()
            .unwrap()
            .insert(key.clone(), now + Duration::from_secs(30));

        *store.fail_next_save.lock().unwrap() = true;
        let err = service
            .unregister("NeuroStrata", &canonical)
            .expect_err("persist failure must surface");
        assert!(err.to_string().contains("injected registry save failure"));

        assert!(
            service.lock_state().unwrap().roots.contains_key(&key),
            "runtime must be restored after a failed persist"
        );
        assert_eq!(
            watched.lock().unwrap().len(),
            2,
            "the watch must be re-armed after a failed persist"
        );
        assert!(
            service.bursts.lock().unwrap().contains_key(&key),
            "the pending debounce burst must survive a failed persist"
        );
        assert!(
            service.retry_at.lock().unwrap().contains_key(&key),
            "the retry deadline must survive a failed persist"
        );
        assert!(
            !service.due_keys(now + Duration::from_secs(60)).is_empty(),
            "restored scheduling must still be due"
        );

        // The durable registry still holds the row, and a retry now agrees.
        assert_eq!(service.store.load().unwrap().len(), 1);
        assert!(service.unregister("NeuroStrata", &canonical).unwrap());
        assert!(service.lock_state().unwrap().roots.is_empty());
        assert!(service.store.load().unwrap().is_empty());
        assert_eq!(unwatched.lock().unwrap().len(), 2);
    }

    /// A failed unregister must preserve pending scheduling: if the durable
    /// removal never committed, a cleared debounce burst or retry deadline
    /// would leave the still-registered root waiting for an unrelated
    /// filesystem event.
    #[tokio::test]
    async fn unregister_restores_pending_scheduling_when_unwatch_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let refuse = Arc::new(Mutex::new(None));
        let service = IngestWatchService::new(
            Box::new(RefusingUnwatchSource {
                inner: TestEventSource::channel(),
                refuse: refuse.clone(),
                watched: Arc::new(Mutex::new(Vec::new())),
                unwatched: Arc::new(Mutex::new(Vec::new())),
            }),
            store_for(&dir),
            Arc::new(NoopTrigger),
            canonical.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        let now = tokio::time::Instant::now();
        service
            .ingest_event(
                source_event(
                    &canonical,
                    canonical.join("src/lib.rs"),
                    WatchEventKind::Modify,
                ),
                now,
            )
            .unwrap();
        service
            .retry_at
            .lock()
            .unwrap()
            .insert(key.clone(), now + Duration::from_secs(30));
        *refuse.lock().unwrap() = Some(canonical.clone());

        service
            .unregister("NeuroStrata", &canonical)
            .expect_err("unwatch refusal must surface");

        assert!(
            service.bursts.lock().unwrap().contains_key(&key),
            "pending debounce burst must survive a rollback"
        );
        assert!(
            service.retry_at.lock().unwrap().contains_key(&key),
            "retry deadline must survive a rollback"
        );
        assert!(
            !service.due_keys(now + Duration::from_secs(60)).is_empty(),
            "restored scheduling must still be due"
        );
    }

    /// A runtime restored after a failed persist whose rewatch also failed must
    /// be inactive: `watch_active: true` without a watch makes status lie and
    /// makes ensure_runtime skip the activation retry.
    #[tokio::test]
    async fn unregister_restores_runtime_inactive_when_reactivation_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let allow_watch = Arc::new(Mutex::new(1));
        let watched = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(FailOnceStore {
            inner: store_for(&dir),
            fail_next_save: Mutex::new(false),
        });
        let service = IngestWatchService::new(
            Box::new(RefusingRewatchSource {
                inner: TestEventSource::channel(),
                allow_watch: allow_watch.clone(),
                watched: watched.clone(),
            }),
            store.clone(),
            Arc::new(NoopTrigger),
            canonical.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &canonical).unwrap();
        assert_eq!(watched.lock().unwrap().len(), 1);
        *store.fail_next_save.lock().unwrap() = true;
        *allow_watch.lock().unwrap() = 0;

        let err = service
            .unregister("NeuroStrata", &canonical)
            .expect_err("rewatch refusal must surface");
        assert!(err.to_string().contains("could not re-activate"), "{err}");

        let key = root_key(&canonical);
        let watch_active = {
            let state = service.lock_state().unwrap();
            let runtime = state.roots.get(&key).expect("runtime restored");
            runtime.watch_active
        };
        assert!(
            !watch_active,
            "restored runtime must be inactive when the watch was not re-armed"
        );
        assert_eq!(watched.lock().unwrap().len(), 2);
        assert!(!service.status(None).roots[0].watch_active);

        // The inactive flag is what makes the retry possible: a later
        // ensure_runtime must re-arm this root instead of returning it as
        // active (P3-2).
        *allow_watch.lock().unwrap() = 1;
        service.ensure_runtime("NeuroStrata", &canonical).unwrap();
        assert!(service.status(None).roots[0].watch_active);
        assert_eq!(watched.lock().unwrap().len(), 3);
    }

    /// P3-3: a runtime that was already inactive (its activation never
    /// succeeded) must be marked active when the persist-failure rollback
    /// successfully re-arms the watch. Keeping the stale false flag would make
    /// status lie and make ensure_runtime activate the root a second time.
    #[tokio::test]
    async fn unregister_marks_reactivated_inactive_runtime_active() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let allow_watch = Arc::new(Mutex::new(0));
        let watched = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(FailOnceStore {
            inner: store_for(&dir),
            fail_next_save: Mutex::new(false),
        });
        let service = IngestWatchService::new(
            Box::new(RefusingRewatchSource {
                inner: TestEventSource::channel(),
                allow_watch: allow_watch.clone(),
                watched: watched.clone(),
            }),
            store.clone(),
            Arc::new(NoopTrigger),
            canonical.clone(),
            Vec::new(),
        );
        // Registration persists the row but leaves the runtime inactive
        // because the watch could not be armed.
        assert!(service.register("NeuroStrata", &canonical).is_err());
        let key = root_key(&canonical);
        assert!(!service.lock_state().unwrap().roots[&key].watch_active);

        *allow_watch.lock().unwrap() = 1;
        *store.fail_next_save.lock().unwrap() = true;
        let err = service
            .unregister("NeuroStrata", &canonical)
            .expect_err("persist failure must surface");
        assert!(
            err.to_string().contains("injected registry save failure"),
            "{err}"
        );

        assert!(
            service.lock_state().unwrap().roots[&key].watch_active,
            "a successfully re-armed runtime must not keep the stale inactive flag"
        );
        assert!(service.status(None).roots[0].watch_active);
    }

    /// Poison a mutex by panicking while its guard is held.
    fn poison<T>(mutex: &std::sync::Mutex<T>) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("intentional test poison");
        }));
    }

    /// P3-3: a poisoned scheduling lock must not abort unregister after the
    /// durable removal (the old code took the locks before removal and
    /// returned early, leaving memory and registry disagreeing).
    #[tokio::test]
    async fn unregister_recovers_poisoned_scheduling_locks() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(NoopTrigger));
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        poison(&service.bursts);
        poison(&service.retry_at);

        assert!(service.unregister("NeuroStrata", &canonical).unwrap());
        assert!(!service.lock_state().unwrap().roots.contains_key(&key));
        assert!(
            service
                .bursts
                .lock()
                .unwrap_or_else(recover_poisoned)
                .is_empty()
        );
        assert!(
            service
                .retry_at
                .lock()
                .unwrap_or_else(recover_poisoned)
                .is_empty()
        );
    }

    /// A path shared by two namespaces keeps its OS watch until the last
    /// registration goes away.
    #[tokio::test]
    async fn unregister_keeps_shared_path_watch_until_last_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let unwatched = Arc::new(Mutex::new(Vec::new()));
        let service = IngestWatchService::new(
            Box::new(RefusingUnwatchSource {
                inner: TestEventSource::channel(),
                refuse: Arc::new(Mutex::new(None)),
                watched: Arc::new(Mutex::new(Vec::new())),
                unwatched: unwatched.clone(),
            }),
            store_for(&dir),
            Arc::new(NoopTrigger),
            canonical.clone(),
            Vec::new(),
        );
        service.register("A", &canonical).unwrap();
        service.register("B", &canonical).unwrap();

        assert!(service.unregister("A", &canonical).unwrap());
        assert!(
            unwatched.lock().unwrap().is_empty(),
            "a path another namespace still owns must stay watched"
        );
        assert!(
            service
                .lock_state()
                .unwrap()
                .roots
                .contains_key(&("B".to_string(), canonical.clone()))
        );

        assert!(service.unregister("B", &canonical).unwrap());
        assert_eq!(*unwatched.lock().unwrap(), vec![canonical.clone()]);
        assert!(service.store.load().unwrap().is_empty());
    }

    /// Unwatching an ancestor must not leave a registered descendant without
    /// a working watch: the descendant is re-armed (and stays active).
    #[tokio::test]
    async fn unregister_ancestor_rearms_nested_root() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dunce::canonicalize(dir.path()).unwrap();
        let inner = outer.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let watched = Arc::new(Mutex::new(Vec::new()));
        let unwatched = Arc::new(Mutex::new(Vec::new()));
        let service = IngestWatchService::new(
            Box::new(RefusingUnwatchSource {
                inner: TestEventSource::channel(),
                refuse: Arc::new(Mutex::new(None)),
                watched: watched.clone(),
                unwatched: unwatched.clone(),
            }),
            store_for(&dir),
            Arc::new(NoopTrigger),
            outer.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &outer).unwrap();
        service.register("NeuroStrata", &inner).unwrap();
        assert_eq!(*watched.lock().unwrap(), vec![outer.clone(), inner.clone()]);

        assert!(service.unregister("NeuroStrata", &outer).unwrap());
        assert_eq!(*unwatched.lock().unwrap(), vec![outer.clone()]);
        assert_eq!(
            watched.lock().unwrap().last(),
            Some(&inner),
            "the nested root must be re-armed after its ancestor is unwatched"
        );
        assert!(
            service
                .lock_state()
                .unwrap()
                .roots
                .get(&root_key(&inner))
                .unwrap()
                .watch_active
        );

        assert!(service.unregister("NeuroStrata", &inner).unwrap());
        assert!(service.store.load().unwrap().is_empty());
    }

    /// A persist failure after the ancestor unwatch rolls the ancestor watch
    /// back, and re-adding it resets inherited descendant watches. The
    /// rollback must therefore re-arm registered descendants too: flipping
    /// only the ancestor flag would leave a descendant unwatched while status
    /// claims it is active.
    #[tokio::test]
    async fn unregister_persist_failure_rollback_rearms_nested_root() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dunce::canonicalize(dir.path()).unwrap();
        let inner = outer.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let inner = dunce::canonicalize(&inner).unwrap();
        let armed = Arc::new(Mutex::new(HashSet::new()));
        let watch_calls = Arc::new(Mutex::new(Vec::new()));
        let refuse_rearm = Arc::new(Mutex::new(None));
        let store = Arc::new(FailOnceStore {
            inner: store_for(&dir),
            fail_next_save: Mutex::new(false),
        });
        let service = IngestWatchService::new(
            Box::new(NestedRearmSource::new(
                armed.clone(),
                watch_calls.clone(),
                refuse_rearm.clone(),
            )),
            store.clone(),
            Arc::new(NoopTrigger),
            outer.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &outer).unwrap();
        service.register("NeuroStrata", &inner).unwrap();
        watch_calls.lock().unwrap().clear();
        *store.fail_next_save.lock().unwrap() = true;

        let err = service
            .unregister("NeuroStrata", &outer)
            .expect_err("persist failure must surface");
        assert!(
            err.to_string().contains("injected registry save failure"),
            "{err}"
        );

        let calls = watch_calls.lock().unwrap().clone();
        assert!(
            calls.iter().filter(|path| *path == &inner).count() >= 1,
            "the rollback must re-arm the nested root: {calls:?}"
        );
        assert!(
            armed.lock().unwrap().contains(&inner),
            "the backend must really hold the descendant watch after rollback"
        );
        let state = service.lock_state().unwrap();
        assert!(state.roots[&root_key(&outer)].watch_active);
        assert!(
            state.roots[&root_key(&inner)].watch_active,
            "a re-armed descendant must be reported active"
        );
        drop(state);
        assert_eq!(service.store.load().unwrap().len(), 2);
    }

    /// The rollback's descendant re-arm can itself be refused. The descendant
    /// must then be left inactive so `ensure_runtime` retries it, and the
    /// caller still sees the original persist error.
    #[tokio::test]
    async fn unregister_persist_failure_rollback_marks_nested_root_inactive_when_rearm_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dunce::canonicalize(dir.path()).unwrap();
        let inner = outer.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let inner = dunce::canonicalize(&inner).unwrap();
        let armed = Arc::new(Mutex::new(HashSet::new()));
        let watch_calls = Arc::new(Mutex::new(Vec::new()));
        let refuse_rearm = Arc::new(Mutex::new(None));
        let store = Arc::new(FailOnceStore {
            inner: store_for(&dir),
            fail_next_save: Mutex::new(false),
        });
        let service = IngestWatchService::new(
            Box::new(NestedRearmSource::new(
                armed.clone(),
                watch_calls.clone(),
                refuse_rearm.clone(),
            )),
            store.clone(),
            Arc::new(NoopTrigger),
            outer.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &outer).unwrap();
        service.register("NeuroStrata", &inner).unwrap();
        *store.fail_next_save.lock().unwrap() = true;
        *refuse_rearm.lock().unwrap() = Some(inner.clone());

        let err = service
            .unregister("NeuroStrata", &outer)
            .expect_err("persist failure must surface");
        assert!(
            err.to_string().contains("injected registry save failure"),
            "the original persist error must win: {err}"
        );

        let state = service.lock_state().unwrap();
        assert!(state.roots[&root_key(&outer)].watch_active);
        assert!(
            !state.roots[&root_key(&inner)].watch_active,
            "a refused re-arm must not be reported active"
        );
        drop(state);
        assert!(!armed.lock().unwrap().contains(&inner));

        // The inactive flag is the retry: a later ensure_runtime re-arms it.
        *refuse_rearm.lock().unwrap() = None;
        service.ensure_runtime("NeuroStrata", &inner).unwrap();
        assert!(
            service
                .status(None)
                .roots
                .iter()
                .all(|root| root.watch_active)
        );
        assert!(armed.lock().unwrap().contains(&inner));
    }

    /// P3: re-arming nested roots is only valid once the ancestor watch is
    /// really gone. A failed ancestor unwatch must leave the descendant's
    /// watch state untouched: no re-arm attempt, no inactive flag.
    #[tokio::test]
    async fn failed_ancestor_unwatch_leaves_descendant_watch_state_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dunce::canonicalize(dir.path()).unwrap();
        let inner = outer.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let inner = dunce::canonicalize(&inner).unwrap();
        let refuse_unwatch = Arc::new(Mutex::new(None));
        let refuse_watch = Arc::new(Mutex::new(None));
        let watched = Arc::new(Mutex::new(Vec::new()));
        let service = IngestWatchService::new(
            Box::new(RefusingAncestorSource {
                inner: TestEventSource::channel(),
                refuse_unwatch: refuse_unwatch.clone(),
                refuse_watch: refuse_watch.clone(),
                watched: watched.clone(),
            }),
            store_for(&dir),
            Arc::new(NoopTrigger),
            outer.clone(),
            Vec::new(),
        );
        service.register("NeuroStrata", &outer).unwrap();
        service.register("NeuroStrata", &inner).unwrap();
        watched.lock().unwrap().clear();

        *refuse_unwatch.lock().unwrap() = Some(outer.clone());
        *refuse_watch.lock().unwrap() = Some(inner.clone());
        let err = service
            .unregister("NeuroStrata", &outer)
            .expect_err("unwatch refusal must surface");
        assert!(err.to_string().contains("unwatch refused"), "{err}");

        let rearmed: Vec<PathBuf> = watched.lock().unwrap().clone();
        assert!(
            rearmed.is_empty(),
            "a failed ancestor unwatch must not re-arm descendants: {rearmed:?}"
        );
        let state = service.lock_state().unwrap();
        assert!(state.roots.contains_key(&root_key(&outer)));
        assert!(
            state.roots[&root_key(&inner)].watch_active,
            "the descendant watch state must stay untouched"
        );
    }

    #[tokio::test]
    async fn native_event_queue_is_bounded_and_coalesces_duplicate_paths() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let queued = Mutex::new(HashSet::new());
        let dropped = Mutex::new(HashSet::new());
        let watched = Mutex::new(HashSet::from([PathBuf::from("/tmp/fresh-root")]));
        let ev = |path: &str| WatchEvent {
            root: PathBuf::from("/tmp/fresh-root"),
            path: PathBuf::from(path),
            kind: WatchEventKind::Modify,
            new_path: None,
            removed_file: false,
        };
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            ev("/tmp/fresh-root/src/a.rs"),
        );
        enqueue_coalesced(
            &tx,
            &queued,
            &dropped,
            &watched,
            ev("/tmp/fresh-root/src/a.rs"),
        );
        assert_eq!(rx.len(), 1, "duplicate path coalesced");
        for i in 0..32 {
            enqueue_coalesced(
                &tx,
                &queued,
                &dropped,
                &watched,
                ev(&format!("/tmp/fresh-root/src/{i}.rs")),
            );
        }
        assert!(rx.len() <= 4, "native event queue is bounded");
        assert!(
            !dropped.lock().unwrap().is_empty(),
            "overflow drops must mark their root"
        );
    }

    /// Regression for #396: the J6 caller-path check is applied at
    /// registration/registry load, but must also be re-applied when a pending
    /// root fires, so a root swapped for an out-of-bound path is never ingested.
    #[cfg(unix)]
    #[tokio::test]
    async fn fire_reresolves_j6_caller_path_before_ingesting() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        let canonical = dunce::canonicalize(&root).unwrap();
        let store: Arc<dyn WatchRegistrationStore> = Arc::new(JsonFileRegistrationStore::new(
            dir.path().join("watch_registrations.json"),
        ));
        let trigger = Arc::new(RecordingTrigger::default());
        let service = IngestWatchService::new(
            Box::new(TestEventSource::channel()),
            store,
            trigger.clone(),
            dunce::canonicalize(dir.path()).unwrap(),
            Vec::new(),
        );
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        let t0 = tokio::time::Instant::now();
        service
            .ingest_event(
                source_event(&canonical, canonical.join("a.rs"), WatchEventKind::Create),
                t0,
            )
            .unwrap();
        assert!(service.status(None).roots[0].dirty);

        // Swap the registered root for an out-of-bound symlink while pending.
        std::fs::remove_dir_all(&canonical).unwrap();
        std::os::unix::fs::symlink(outside.path(), &canonical).unwrap();

        service.fire(&key).await.unwrap();
        assert_eq!(
            trigger.call_count(),
            0,
            "out-of-bound root must not reach the trigger"
        );
        let status = service.status(None).roots[0].clone();
        assert!(
            status.dirty,
            "refused fire must leave the root dirty for retry"
        );
        assert!(
            service
                .retry_at
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .is_some(),
            "refused fire must arm a backoff retry"
        );
    }

    // Trigger that fails after a delay longer than the first backoff step, so a
    // retry armed from the pre-trigger start instant is already elapsed once the
    // failure is known.
    struct SlowFailTrigger;

    #[async_trait]
    impl IngestTrigger for SlowFailTrigger {
        async fn trigger(
            &self,
            _namespace: &str,
            _canonical_path: &str,
        ) -> anyhow::Result<TriggerOutcome> {
            tokio::time::sleep(Duration::from_millis(2000)).await;
            Err(anyhow::anyhow!("injected failure"))
        }
    }

    /// Regression for #397: a failed fire must arm the retry from completion
    /// time, not from the pre-trigger start time.
    #[tokio::test]
    async fn fire_failed_retry_schedules_from_completion_not_start() {
        let dir = tempfile::tempdir().unwrap();
        let (service, canonical) = service_with(&dir, Arc::new(SlowFailTrigger));
        service.register("NeuroStrata", &canonical).unwrap();
        let key = root_key(&canonical);
        service
            .ingest_event(
                source_event(&canonical, canonical.join("a.rs"), WatchEventKind::Create),
                tokio::time::Instant::now(),
            )
            .unwrap();

        service.fire(&key).await.unwrap();
        let retry_at = service.retry_at.lock().unwrap().get(&key).cloned();
        assert!(retry_at.is_some(), "failed fire must arm a retry");
        let retry_at = retry_at.expect("failed fire must arm a retry");
        assert!(
            retry_at > tokio::time::Instant::now(),
            "retry must be scheduled from completion time, got {retry_at:?}"
        );
    }

    struct RecoveringWatchSource {
        inner: TestEventSource,
        remaining_refusals: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl WatchEventSource for RecoveringWatchSource {
        async fn recv(&self) -> Option<WatchEvent> {
            self.inner.recv().await
        }
        fn watch_root(&self, root: &Path) -> Result<(), String> {
            if self
                .remaining_refusals
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
                > 0
            {
                return Err("stale root unavailable".to_string());
            }
            self.inner.watch_root(root)
        }
        fn unwatch_root(&self, root: &Path) -> Result<(), String> {
            self.inner.unwatch_root(root)
        }
    }

    /// Regression for #398: ensure_runtime must retry activation of a
    /// stored-but-inactive root instead of returning it as-is.
    #[tokio::test]
    async fn ensure_runtime_retries_inactive_stored_root_activation() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let root = base.join("src");
        std::fs::create_dir_all(&root).unwrap();
        let registry = dir.path().join("watch_registrations.json");
        let doc = format!(
            r#"{{"schema_version":1,"registrations":[{{"namespace":"NeuroStrata","canonical_path":"{}","created_at_unix":1763596800,"updated_at_unix":1763596800}}]}}"#,
            json_escape_path(&root)
        );
        std::fs::write(&registry, doc).unwrap();
        let store: Arc<dyn WatchRegistrationStore> =
            Arc::new(JsonFileRegistrationStore::new(registry));
        let source = RecoveringWatchSource {
            inner: TestEventSource::channel(),
            remaining_refusals: std::sync::atomic::AtomicUsize::new(1),
        };
        let service = IngestWatchService::new(
            Box::new(source),
            store,
            Arc::new(NoopTrigger),
            base.clone(),
            Vec::new(),
        );
        service.start().await.unwrap();
        assert!(!service.status(None).roots[0].watch_active);

        service.ensure_runtime("NeuroStrata", &root).unwrap();
        assert!(service.status(None).roots[0].watch_active);
    }
}
