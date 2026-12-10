//! Session lifecycle reports, served as `POST /session/event`.
//!
//! A harness plugin reports that a session started (perhaps replacing an
//! earlier session in the same harness process, as `/clear` does), ended, or
//! compacted. The daemon ends an ending session's live claims, moves the
//! claims that end closed to the session that replaces it, and writes a
//! handoff note on each task the session held. Session ids are used as given,
//! as on every other route (one daemon serves every session; the harness
//! plugin stamps the real id): exclusivity is what protects a live claim, so
//! a start never moves a claim whose session the daemon has not seen end. Session ids, agent ids and reasons are opaque
//! strings: the daemon knows nothing about the harness that sent them.

use super::claim::{self, EndReason, Holder};
use super::machine::{annotate, Ctx, Status, Task};
use super::{claim_lock, gate, load_task, redact_into, save_task, task_obj_mut};
use crate::formal_kernel::{handover_allowed, KernelClaimState};
use crate::traits::{SearchResult, VectorStore};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;

/// How long after a session's own end its claim may still be handed over:
/// on `/clear` the old session's end arrives just before the new start.
pub const HANDOVER_GRACE_SECS: i64 = 60;
/// The longest last-message excerpt a handoff note keeps (the plugin caps too).
pub const EXCERPT_MAX_CHARS: usize = 600;
/// The most looked-up paths a handoff note lists.
pub const HANDOFF_MAX_PATHS: usize = 20;
/// A reason is a short opaque label; a longer one is cut, not refused.
const REASON_MAX_CHARS: usize = 64;
/// The `skipped` reason of a report whose folder the namespace does not own;
/// the route answers it with HTTP 403.
pub const FOLDER_NOT_AUTHORIZED: &str = "folder not authorized";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEventKind {
    Start,
    End,
    Compact,
}

impl SessionEventKind {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "start" => Some(Self::Start),
            "end" => Some(Self::End),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::End => "end",
            Self::Compact => "compact",
        }
    }
}

/// One lifecycle report. Every field is optional on the wire: a report that
/// lacks what its kind needs is skipped with a reason, never refused, so a
/// hook is never blocked by its own report.
#[derive(Debug, Clone, Default)]
pub struct SessionEvent {
    pub namespace: Option<String>,
    pub session_id: Option<String>,
    pub folder: Option<String>,
    pub kind: Option<SessionEventKind>,
    pub reason: Option<String>,
    pub replaces: Option<String>,
    pub replaced_ended: bool,
    pub excerpt: Option<String>,
}

impl SessionEvent {
    /// Reads a report from JSON. A field of the wrong type reads as missing
    /// and unknown fields are ignored, so a newer plugin's report still lands.
    pub fn from_json(v: &Value) -> Self {
        let text = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            namespace: text("namespace"),
            session_id: text("session_id"),
            folder: text("folder"),
            kind: text("kind").as_deref().and_then(SessionEventKind::parse),
            reason: text("reason"),
            replaces: text("replaces"),
            replaced_ended: v
                .get("replaced_ended")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            excerpt: text("excerpt"),
        }
    }
}

/// Starts the session's file-touch recall epoch over when the report says
/// its context was emptied: a start after `startup`, `clear` or `compact`,
/// or a compaction. Everything delivered before is then sent again. A
/// `resume` start, a start without a reason (a new session id has nothing
/// delivered yet) and an end keep it. Applied before the report's folder
/// is checked: it only causes a resend, never suppresses recall.
/// `namespace` is the report's namespace as the store resolves it, the
/// form a file touch keys its session by.
pub fn begin_recall_epoch(
    ev: &SessionEvent,
    namespace: &str,
    ledger: &crate::context::delivered::DeliveredLedger,
) {
    use crate::context::delivered::{EpochStart, SessionScope};
    let start = match ev.kind {
        Some(SessionEventKind::Compact) => EpochStart::Compact,
        Some(SessionEventKind::Start) => match ev.reason.as_deref().and_then(EpochStart::parse) {
            Some(start) if start != EpochStart::Resume => start,
            _ => return,
        },
        _ => return,
    };
    let Some(session_id) = &ev.session_id else {
        return;
    };
    let scope = SessionScope::new(namespace, session_id, None);
    // The report names no agent: its subagents' scopes start over too.
    ledger.begin_session_epoch(&scope, start);
}

/// The HTTP status for a reply of [`handle_session_event`]: 403 for a folder
/// the namespace does not own; 503 when the store failed a read or a write,
/// so the plugin keeps the report and sends it again (a replay of what did
/// land is a no-op); else 200 (a skipped report is still accepted, so the
/// plugin does not retry what can never succeed).
pub fn http_status(reply: &Value) -> u16 {
    if reply.get("skipped").and_then(Value::as_str) == Some(FOLDER_NOT_AUTHORIZED) {
        403
    } else if reply.get("error").is_some_and(|e| !e.is_null()) {
        503
    } else {
        200
    }
}

fn reply(did: Vec<Value>, skipped: Option<&str>) -> Value {
    json!({
        "ok": skipped != Some(FOLDER_NOT_AUTHORIZED),
        "did": did,
        "skipped": skipped,
    })
}

/// What a report did, and the store failures that kept it from finishing.
#[derive(Default)]
struct Outcome {
    did: Vec<Value>,
    failed: Vec<String>,
}

impl Outcome {
    fn into_reply(self) -> Value {
        let mut out = reply(self.did, None);
        if !self.failed.is_empty() {
            out["ok"] = json!(false);
            out["error"] = json!(self.failed.join("; "));
        }
        out
    }
}

fn cut(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn utc(now: i64) -> String {
    chrono::DateTime::from_timestamp(now, 0)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(super::machine::timestamp)
}

/// The reporting folder names this session in its own session file. This is
/// the only proof a lifecycle report carries that the session actually ran
/// here: the folder-authorization gate proves the folder belongs to the
/// namespace, not that the caller may act on an arbitrary session id.
fn session_evidenced_in_root(root: &Path, session: &str) -> bool {
    let Some(obj) = std::fs::read_to_string(root.join(".NeuroStrata").join("active_session.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
    else {
        return false;
    };
    if obj.get("session_id").and_then(Value::as_str) == Some(session) {
        return true;
    }
    obj.get("sessions")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(session))
}

/// A session may end/compact only when the reporting folder evidences it or
/// the session actually holds an in-progress claim in this namespace. The
/// folder-authorization gate already proved the caller owns a namespace
/// folder; requiring a real held claim prevents ending an arbitrary unrelated
/// session id with no claims (#672 P1-2) while preserving cross-worktree
/// ends where the reporting folder is not the claim's folder.
async fn session_authorized_for_mutation(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    root: &Path,
    session: &str,
) -> Result<bool, String> {
    if session_evidenced_in_root(root, session) {
        return Ok(true);
    }
    // Propagate scan failures so the caller returns a retryable store error
    // (503) instead of a skipped 200 that would discard the report.
    let rows = in_progress_tasks(store, namespace).await?;
    // The folder is already authorized for the namespace. Require that the
    // named session actually holds an in-progress claim in this namespace so
    // a random session id cannot be ended; cross-worktree claims are still
    // allowed because end is namespace-wide by design.
    Ok(rows
        .into_iter()
        .any(|row| held_claim(&row_task(&row), session).is_some()))
}

/// Applies one lifecycle report. Replies
/// `{"ok": true, "did": [..], "skipped": null | "<reason>"}`.
pub async fn handle_session_event(
    ev: SessionEvent,
    store: Arc<dyn VectorStore>,
    principal: &str,
) -> Value {
    let now = chrono::Utc::now().timestamp();
    handle_session_event_at(ev, store, principal, now).await
}

pub(crate) async fn handle_session_event_at(
    ev: SessionEvent,
    store: Arc<dyn VectorStore>,
    principal: &str,
    now: i64,
) -> Value {
    let Some(raw_ns) = ev.namespace.as_deref() else {
        return reply(vec![], Some("missing namespace"));
    };
    if super::check_namespace(raw_ns).is_err() {
        return reply(vec![], Some("invalid namespace"));
    }
    let Some(session) = ev
        .session_id
        .as_deref()
        .filter(|s| claim::is_session(Some(s)))
    else {
        return reply(vec![], Some("missing session_id"));
    };
    let Some(folder) = ev.folder.as_deref() else {
        return reply(vec![], Some("missing folder"));
    };
    let Some(kind) = ev.kind else {
        return reply(vec![], Some("missing or unknown kind"));
    };
    let namespace = crate::server::resolve_namespace(&store, raw_ns).await;
    // The same proof the session file asks for, so every worktree of the
    // namespace's checkout is accepted and a foreign folder is refused
    // before any task is read or written.
    let root = super::resolve_session_root_dir(Path::new(folder));
    let registry_root = super::registry_project_root(&store, &namespace).await;
    let homes = super::session_home_dirs();
    let denied = super::session_root_denied(&root, &namespace, registry_root.as_deref(), &homes);
    if denied.is_some()
        || !super::session_root_authorized(&root, &namespace, registry_root.as_deref(), true)
    {
        return reply(vec![], Some(FOLDER_NOT_AUTHORIZED));
    }
    let reason = cut(
        ev.reason.as_deref().unwrap_or(kind.as_str()),
        REASON_MAX_CHARS,
    );
    let excerpt = ev.excerpt.as_deref().map(|e| cut(e, EXCERPT_MAX_CHARS));
    let mut did = Outcome::default();
    if matches!(kind, SessionEventKind::End | SessionEventKind::Compact) {
        match session_authorized_for_mutation(&store, &namespace, &root, session).await {
            Ok(true) => {}
            Ok(false) => return reply(vec![], Some("session not evidenced in reporting folder")),
            Err(e) => {
                let mut out = reply(vec![], None);
                out["ok"] = json!(false);
                out["error"] = json!(e);
                return out;
            }
        }
    }
    // #672 P1-2: a folder-authorized caller may only end its own session's
    // claims; ending another session namespace-wide requires admin/owner.
    // The plugin presents an opaque harness session id with the daemon
    // bearer (anonymous), so an end the reporting folder evidences is bound
    // to that session's identity, not to the caller's principal (#723 P1).
    if matches!(kind, SessionEventKind::End) {
        let p = principal.trim();
        if p != "admin"
            && p != "owner"
            && p != session
            && !session_evidenced_in_root(&root, session)
        {
            return reply(vec![], Some("caller is not authorized to end this session"));
        }
    }
    match kind {
        SessionEventKind::Start => {
            if let Some(old) = ev
                .replaces
                .as_deref()
                .filter(|s| claim::is_session(Some(s)) && *s != session)
            {
                replace_session(
                    &store, &namespace, &root, old, session, &reason, &ev, now, &mut did,
                )
                .await;
            }
            // The start frame shows where this session's work stopped.
            let rows = match in_progress_tasks(&store, &namespace).await {
                Ok(rows) => rows,
                Err(e) => {
                    did.failed.push(e);
                    Vec::new()
                }
            };
            let mut out = did.into_reply();
            out["handoffs"] = json!(handoffs_for(&rows, session, &root.to_string_lossy()));
            return out;
        }
        SessionEventKind::End => {
            let paths = looked_up_paths(&root, session);
            let handoff = Handoff {
                reason: &reason,
                excerpt: excerpt.as_deref(),
                paths: &paths,
            };
            end_session(&store, &namespace, session, &handoff, now, &mut did).await;
        }
        SessionEventKind::Compact => {
            let paths = looked_up_paths(&root, session);
            let handoff = Handoff {
                reason: &reason,
                excerpt: excerpt.as_deref(),
                paths: &paths,
            };
            compact_session(&store, &namespace, session, &handoff, now, &mut did).await;
        }
    }
    did.into_reply()
}

/// Start replacing `old`: only claims the daemon already recorded as ended
/// by `old`'s own session (within the grace) move to `new`. A successor's
/// `replaced_ended` assertion is not proof of that end — manufacturing an end
/// here would let any start steal a live claim (#672 P1-1). The real end
/// event is the only authority that closes claims.
#[allow(clippy::too_many_arguments)]
async fn replace_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    root: &Path,
    old: &str,
    new: &str,
    reason: &str,
    _ev: &SessionEvent,
    now: i64,
    did: &mut Outcome,
) {
    let (moved, elsewhere) =
        hand_over_session(store, namespace, root, old, new, reason, now, did).await;
    if moved.is_empty() && elsewhere.is_empty() {
        return;
    }
    let golden = super::collect_golden_rules(store, namespace, None).await;
    // Another folder's session file may still map `old` to a claim that
    // moved: a refresh there drops that stale entry. It adds none for `new`,
    // whose session file is the start folder's. A folder with no session
    // file gets none. Only refresh folders the namespace owns (#680).
    let registry_root = super::registry_project_root(store, namespace).await;
    let homes = super::session_home_dirs();
    for folder in &elsewhere {
        let other = Path::new(folder);
        if !other
            .join(".NeuroStrata")
            .join("active_session.json")
            .is_file()
        {
            continue;
        }
        let denied = super::session_root_denied(other, namespace, registry_root.as_deref(), &homes);
        if denied.is_some()
            || !super::session_root_authorized(other, namespace, registry_root.as_deref(), true)
        {
            tracing::warn!(
                folder = %folder,
                namespace = %namespace,
                "handover sweep skipped session file in folder not authorized for namespace"
            );
            continue;
        }
        super::refresh_active_session_file(store, other, namespace, &golden, None, None).await;
    }
    if moved.is_empty() {
        return;
    }
    // The session file names every moved task under `new`; the one the
    // resolver gives the session's own calls is written last, so it is the
    // entry's primary task.
    let root_str = root.to_string_lossy();
    let caller = super::resolve::Caller {
        session_id: new,
        folder: Some(&root_str),
        agent_id: None,
    };
    let primary = super::resolve::active_task_for(&moved, &caller, |_| true).map(|r| r.id.clone());
    let (first, last): (Vec<_>, Vec<_>) =
        moved.iter().partition(|r| Some(&r.id) != primary.as_ref());
    for row in first.into_iter().chain(last) {
        super::refresh_active_session_file(
            store,
            root,
            namespace,
            &golden,
            Some((&row.id, &row.payload)),
            None,
        )
        .await;
    }
}

struct Handoff<'a> {
    reason: &'a str,
    excerpt: Option<&'a str>,
    paths: &'a [String],
}

impl Handoff<'_> {
    fn note(&self, status: &str, at: &str) -> String {
        let mut note = format!("handoff ({}, {}): status {}.", self.reason, at, status);
        if let Some(e) = self.excerpt {
            note.push_str(&format!(" Last message: {e}"));
            if !e.ends_with('.') {
                note.push('.');
            }
        }
        if !self.paths.is_empty() {
            note.push_str(&format!(" Paths looked up: {}.", self.paths.join(", ")));
        }
        note
    }
}

/// A handoff note without its time, `(reason, body)`: the note reads
/// `handoff (<reason>, <utc>): <body>`, and `<utc>` is [`utc`]'s 20-char
/// stamp, so a replay of one report reads the same.
fn untimed_handoff(note: &str) -> Option<(&str, &str)> {
    const STAMP: usize = ", 2026-01-01T00:00:00Z".len();
    let rest = note.strip_prefix("handoff (")?;
    rest.match_indices("): ").find_map(|(i, _)| {
        let reason = rest.get(..i.checked_sub(STAMP)?)?;
        rest.get(reason.len()..i)?
            .starts_with(", ")
            .then(|| (reason, &rest[i + "): ".len()..]))
    })
}

/// Whether `note` repeats the last entry of `task`'s history: the same
/// session's handoff with the same reason and text, at another time.
fn repeats_last_handoff(task: &Value, session: &str, note: &str) -> bool {
    let Some(last) = task
        .get("history")
        .and_then(Value::as_array)
        .and_then(|h| h.last())
    else {
        return false;
    };
    last.get("session").and_then(Value::as_str) == Some(session)
        && last
            .get("note")
            .and_then(Value::as_str)
            .and_then(untimed_handoff)
            .is_some_and(|prev| untimed_handoff(note) == Some(prev))
}

/// The files `session` looked up in `root`, oldest first, at most
/// [`HANDOFF_MAX_PATHS`] (the latest ones): the `queries[]` rows of the
/// folder's ledger that carry the session's id.
pub(crate) fn looked_up_paths(root: &Path, session: &str) -> Vec<String> {
    let ledger = root.join(".NeuroStrata").join("session_queries.json");
    let Some(doc) = std::fs::read_to_string(&ledger)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Vec::new();
    };
    let mut paths: Vec<String> = Vec::new();
    for query in doc
        .get("queries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if query.get("session_id").and_then(Value::as_str) != Some(session)
            || query.get("tool").and_then(Value::as_str) != Some("neurostrata_memories_for_file")
        {
            continue;
        }
        let Some(path) = query.get("query").and_then(Value::as_str) else {
            continue;
        };
        // A path looked up again moves to the end, so the cap keeps the latest.
        paths.retain(|p| p != path);
        paths.push(path.to_string());
    }
    let skip = paths.len().saturating_sub(HANDOFF_MAX_PATHS);
    paths.split_off(skip)
}

fn task_value(task: &Task) -> Value {
    task.payload
        .metadata
        .get("task")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

/// The claim `session` holds on `task` and has not ended.
fn held_claim(task: &Task, session: &str) -> Option<claim::Claim> {
    if task.status() != Status::InProgress {
        return None;
    }
    claim::read_claim(&task_value(task))
        .filter(|c| c.ended.is_none() && c.holder.session_id == session)
}

fn row_task(row: &SearchResult) -> Task {
    Task {
        id: row.id.clone(),
        payload: row.payload.clone(),
    }
}

fn note_ctx(task: &Task, session: &str, note: String) -> Ctx {
    Ctx {
        reason: note,
        extraction_edge_exists: false,
        actor: task.claim_fields().assignee.unwrap_or(session).to_string(),
        session: session.to_string(),
    }
}

/// A legacy claim's lease is the task's `updated_at`, and only the holder's
/// own call renews it: when `after` still carries a legacy claim, a lifecycle
/// note keeps `before`'s `updated_at` (or its absence), so a report never
/// makes a stale claim live again or stretches a live one.
fn keep_legacy_lease(before: &Task, after: &mut Task) {
    if !claim::read_claim(&task_value(after)).is_some_and(|c| c.legacy) {
        return;
    }
    let kept = task_value(before).get("updated_at").cloned();
    let obj = task_obj_mut(&mut after.payload);
    match kept {
        Some(at) => obj.insert("updated_at".into(), at),
        None => obj.remove("updated_at"),
    };
}

async fn in_progress_tasks(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Result<Vec<SearchResult>, String> {
    let now = chrono::Utc::now().timestamp();
    let rows = store
        .list(namespace, None, Some("task"))
        .await
        .map_err(|e| format!("listing the tasks failed: {e}"))?;
    Ok(rows
        .into_iter()
        .filter(|r| {
            gate::is_task(r)
                && !gate::is_retired(&r.payload.metadata, now)
                && gate::task_status(r) == Status::InProgress
        })
        .collect())
}

/// Writes the handoff note on each task `session` holds and, when `end` is
/// set, ends that claim if it is live. One locked write per task.
async fn note_session_tasks(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    session: &str,
    handoff: &Handoff<'_>,
    end: bool,
    now: i64,
    did: &mut Outcome,
) {
    let rows = match in_progress_tasks(store, namespace).await {
        Ok(rows) => rows,
        Err(e) => return did.failed.push(e),
    };
    for row in rows {
        if held_claim(&row_task(&row), session).is_none() {
            continue;
        }
        let lock = claim_lock(&row.id);
        let _guard = lock.lock().await;
        let (task, vector) = match load_task(store, namespace, &row.id).await {
            Ok(found) => found,
            Err(e) => {
                did.failed.push(format!("{}: {e}", row.id));
                continue;
            }
        };
        // Re-read under the lock: another session may have claimed it since.
        let Some(mut held) = held_claim(&task, session) else {
            continue;
        };
        // Only a live claim is ended: an end makes a claim transferable to the
        // session that replaces this one, and a claim already stale must
        // never move (the kernel's handover rule). It keeps its handoff note
        // and stays free to claim the usual way.
        let live = claim::liveness(
            Some(&held),
            claim::updated_at_of(Some(&task_value(&task)), now),
            now,
        ) == KernelClaimState::Live;
        let end = end && live;
        let at = utc(now);
        let mut redactions = Vec::new();
        let note = redact_into(&handoff.note(task.status().as_str(), &at), &mut redactions);
        // A report sent again finds its own note last: it adds nothing.
        let repeat = repeats_last_handoff(&task_value(&task), session, &note);
        if repeat && !end {
            continue;
        }
        let mut noted = if repeat {
            task.clone()
        } else {
            annotate(&task, &note_ctx(&task, session, note))
        };
        if end {
            // A claim read from the old fields becomes a claim object here,
            // so its end is recorded where the next session reads it.
            held.legacy = false;
            claim::end_claim(&mut held, EndReason::SessionEnded, &at, None, None);
            claim::write_claim(task_obj_mut(&mut noted.payload), &held, None);
        }
        keep_legacy_lease(&task, &mut noted);
        let task = noted;
        if let Err(e) = save_task(store, namespace, &task.id, vector, task.payload).await {
            tracing::warn!("session {session}: handoff on {} not saved: {e}", task.id);
            did.failed.push(format!("{}: {e}", task.id));
            continue;
        }
        let mut entry = Map::new();
        entry.insert("task_id".into(), json!(task.id));
        entry.insert(
            "action".into(),
            json!(if end { "ended" } else { "handoff" }),
        );
        if !redactions.is_empty() {
            entry.insert("redactions".into(), json!(redactions));
        }
        did.did.push(Value::Object(entry));
    }
}

/// End: a handoff note on every claim the session holds, in any folder of
/// the namespace and whichever of its agents holds it, then a live claim
/// ends. The task stays in progress; releasing it remains an explicit act.
async fn end_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    session: &str,
    handoff: &Handoff<'_>,
    now: i64,
    did: &mut Outcome,
) {
    note_session_tasks(store, namespace, session, handoff, true, now, did).await;
}

/// Compaction: the handoff note only; the session keeps its claims.
async fn compact_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    session: &str,
    handoff: &Handoff<'_>,
    now: i64,
    did: &mut Outcome,
) {
    note_session_tasks(store, namespace, session, handoff, false, now, did).await;
}

/// The claim `old` held on `task` until its own end, when the kernel lets
/// it be handed over now: the daemon recorded that end within the grace. A
/// claim `old` still holds never moves; the start's word that it replaces
/// `old` proves nothing. The folder the claim names does not matter: the
/// start proved in its own folder that `new` continues `old`, and a
/// session `old` (or its subagent) may have worked and claimed in another
/// worktree than the one it started in, or named none.
fn handover_candidate(task: &Task, old: &str, now: i64) -> Option<claim::Claim> {
    if task.status() != Status::InProgress {
        return None;
    }
    let value = task_value(task);
    let c = claim::read_claim(&value).filter(|c| c.holder.session_id == old)?;
    let state = claim::liveness(Some(&c), claim::updated_at_of(Some(&value), now), now);
    let since_end = c
        .ended
        .as_ref()
        .and_then(|e| gate::age_of_timestamp(&e.at, now));
    handover_allowed(state, since_end, HANDOVER_GRACE_SECS).then_some(c)
}

/// Start replacing `old`: every claim, in any folder of the namespace, that
/// `old`'s own end closed within the grace moves to `new` (the same agent
/// id) with one write per task. Returns the moved tasks in `root` (or with
/// no folder recorded), for the session-file refresh: a claim in another
/// folder belongs in that folder's file, not this one. Also returns those
/// other folders, once each, whose session files may still name `old`.
/// The folder is the moved claim's own. Subagents'
/// claims move first, so the session's own claims carry the latest update,
/// the order the session file and the resolver both rank by.
#[allow(clippy::too_many_arguments)]
async fn hand_over_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    root: &Path,
    old: &str,
    new: &str,
    reason: &str,
    now: i64,
    did: &mut Outcome,
) -> (Vec<SearchResult>, Vec<String>) {
    let root_str = root.to_string_lossy().into_owned();
    let mut moved = Vec::new();
    let mut elsewhere: Vec<String> = Vec::new();
    let mut rows = match in_progress_tasks(store, namespace).await {
        Ok(rows) => rows,
        Err(e) => {
            did.failed.push(e);
            return (moved, elsewhere);
        }
    };
    rows.retain(|row| handover_candidate(&row_task(row), old, now).is_some());
    rows.sort_by_key(|row| {
        claim::read_claim(&task_value(&row_task(row))).is_some_and(|c| c.holder.agent_id.is_none())
    });
    for row in rows {
        let lock = claim_lock(&row.id);
        let _guard = lock.lock().await;
        let (task, vector) = match load_task(store, namespace, &row.id).await {
            Ok(found) => found,
            Err(e) => {
                did.failed.push(format!("{}: {e}", row.id));
                continue;
            }
        };
        let Some(mut c) = handover_candidate(&task, old, now) else {
            continue;
        };
        let at = utc(now);
        let note = format!("session {old} replaced by {new} ({reason})");
        let to = Holder {
            session_id: new.to_string(),
            agent_id: c.holder.agent_id.clone(),
        };
        c.legacy = false;
        let folder = c.worktree.clone().filter(|w| !w.is_empty());
        claim::hand_over(&mut c, to, &at, note.clone());
        let mut noted = annotate(&task, &note_ctx(&task, new, note));
        claim::write_claim(task_obj_mut(&mut noted.payload), &c, None);
        keep_legacy_lease(&task, &mut noted);
        let task = noted;
        if let Err(e) = save_task(store, namespace, &task.id, vector, task.payload.clone()).await {
            tracing::warn!(
                "session {old} -> {new}: handover of {} not saved: {e}",
                task.id
            );
            did.failed.push(format!("{}: {e}", task.id));
            continue;
        }
        did.did
            .push(json!({ "task_id": task.id, "action": "handed_over", "from": old }));
        if let Some(w) = folder.filter(|w| !crate::paths::same_location(w, &root_str)) {
            if !elsewhere.iter().any(|e| crate::paths::same_location(e, &w)) {
                elsewhere.push(w);
            }
            continue;
        }
        moved.push(SearchResult {
            id: task.id,
            score: 0.0,
            payload: task.payload,
            evidence: None,
        });
    }
    (moved, elsewhere)
}

/// The latest handoff note on a task: `{task_id, title, at, reason, note}`,
/// from its history.
pub(crate) fn latest_handoff(row: &SearchResult) -> Option<Value> {
    let entry = row
        .payload
        .metadata
        .get("task")?
        .get("history")?
        .as_array()?
        .iter()
        .rev()
        .find(|h| {
            h.get("note")
                .and_then(Value::as_str)
                .is_some_and(|n| n.starts_with("handoff ("))
        })?;
    let note = entry.get("note").and_then(Value::as_str)?;
    let reason = note
        .strip_prefix("handoff (")
        .and_then(|rest| rest.split(", ").next())
        .unwrap_or("");
    Some(json!({
        "task_id": row.id,
        "title": row.payload.content,
        "at": entry.get("at").cloned().unwrap_or(Value::Null),
        "reason": reason,
        "note": note,
    }))
}

/// The handoffs a session starting in `folder` should see: its own claimed
/// tasks' (including one it inherited by handover), and those of in-progress
/// tasks in the folder whose claim has ended. Never a task another session
/// holds.
pub(crate) fn handoffs_for(rows: &[SearchResult], session: &str, folder: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for row in rows {
        if gate::task_status(row) != Status::InProgress {
            continue;
        }
        let Some(value) = row.payload.metadata.get("task") else {
            continue;
        };
        let Some(c) = claim::read_claim(value) else {
            continue;
        };
        let own = c.ended.is_none() && c.holder.session_id == session;
        let ended_here = c.ended.is_some()
            && claim::legacy_view(value)
                .worktree
                .map(str::to_string)
                .or_else(|| c.worktree.clone())
                .is_some_and(|w| crate::paths::same_location(&w, folder));
        if !(own || ended_here) {
            continue;
        }
        if let Some(h) = latest_handoff(row) {
            out.push(h);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::testkit::StubEmbedder;
    use crate::traits::{Embedder, MemoryPayload};
    use std::sync::atomic::{AtomicBool, Ordering};

    const NS: &str = "LifecycleNs";
    const NOW: i64 = 1_800_000_000;

    /// A start after startup, clear or compact, and a compaction, begin a
    /// new recall epoch for the session; resume, a start without a reason
    /// and an end keep it.
    #[test]
    fn a_report_that_empties_the_context_begins_a_new_recall_epoch() {
        use crate::context::delivered::{DeliveredLedger, EpochStart, SessionScope};
        let scope = SessionScope::new(NS, "s1", None);
        let report = |kind: &str, reason: Option<&str>| {
            let mut body =
                json!({"namespace": NS, "session_id": "s1", "folder": "/x", "kind": kind});
            if let Some(reason) = reason {
                body["reason"] = json!(reason);
            }
            SessionEvent::from_json(&body)
        };
        let ledger = DeliveredLedger::default();
        let keys = vec!["m1#abc".to_string()];
        let cases = [
            (report("start", Some("startup")), true),
            (report("start", Some("clear")), true),
            (report("start", Some("compact")), true),
            (report("compact", Some("auto")), true),
            (report("compact", None), true),
            (report("start", Some("resume")), false),
            (report("start", None), false),
            (report("end", Some("clear")), false),
        ];
        for (ev, resets) in cases {
            ledger.begin_epoch(&scope, EpochStart::Resume);
            ledger.mark_delivered(&scope, &keys);
            begin_recall_epoch(&ev, NS, &ledger);
            assert_eq!(!ledger.is_delivered(&scope, "m1#abc"), resets, "{ev:?}");
        }
        // Another session's report leaves this one's set alone.
        ledger.mark_delivered(&scope, &keys);
        let other = SessionEvent::from_json(
            &json!({"namespace": NS, "session_id": "s2", "folder": "/x", "kind": "start", "reason": "clear"}),
        );
        begin_recall_epoch(&other, NS, &ledger);
        assert!(ledger.is_delivered(&scope, "m1#abc"));
    }

    struct Fixture {
        store: Arc<dyn VectorStore>,
        repo: tempfile::TempDir,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn root(&self) -> String {
            self.repo.path().to_string_lossy().into_owned()
        }
    }

    fn git(args: &[&str], dir: &Path) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    }

    fn git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(&["init", "-q"], dir.path());
        git(
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "init",
            ],
            dir.path(),
        );
        dir
    }

    /// A store whose namespace's registry root is a fresh git checkout.
    async fn fixture() -> Fixture {
        let guard = crate::daemon::project_root_env_test_lock();
        let dir = std::env::temp_dir().join(format!("ns-lifecycle-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        store.init("global").await.unwrap();
        store.init(NS).await.unwrap();
        let repo = git_repo();
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        crate::registry::cache_project_root(&store, Some(&emb), NS, &repo.path().to_string_lossy())
            .await;
        Fixture {
            store,
            repo,
            _guard: guard,
        }
    }

    /// An in-progress task whose claim `holder` (session, agent) took at
    /// `seen` in `worktree`. An empty `worktree` seeds a claim that recorded
    /// none.
    async fn seed(
        store: &Arc<dyn VectorStore>,
        id: &str,
        holder: (&str, Option<&str>),
        worktree: &str,
        seen: i64,
    ) {
        let stored = (!worktree.is_empty()).then_some(worktree);
        seed_stored_worktree(store, id, holder, stored, seen).await;
    }

    /// [`seed`] with the worktree exactly as stored: `Some("")` is a claim
    /// that recorded an empty folder, which the handover reads as none.
    async fn seed_stored_worktree(
        store: &Arc<dyn VectorStore>,
        id: &str,
        holder: (&str, Option<&str>),
        worktree: Option<&str>,
        seen: i64,
    ) {
        let at = utc(seen);
        let mut task = Map::new();
        task.insert("status".into(), json!("in_progress"));
        task.insert("updated_at".into(), json!(at));
        let c = claim::Claim {
            holder: Holder {
                session_id: holder.0.into(),
                agent_id: holder.1.map(str::to_string),
            },
            worktree: worktree.map(str::to_string),
            branch: None,
            claimed_at: Some(at.clone()),
            seen_at: Some(at),
            ended: None,
            history: vec![],
            legacy: false,
            corrupt_downgraded: false,
        };
        claim::write_claim(&mut task, &c, Some("agent"));
        let vector = StubEmbedder.embed(id).await.unwrap();
        store
            .upsert(
                NS,
                id,
                vector,
                MemoryPayload {
                    content: format!("title of {id}"),
                    user_id: "tester".into(),
                    memory_type: "task".into(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "task": Value::Object(task) }),
                },
            )
            .await
            .unwrap();
    }

    async fn task_of(store: &Arc<dyn VectorStore>, id: &str) -> Value {
        let (_, payload) = store.get(NS, id).await.unwrap().expect("task row");
        payload.metadata["task"].clone()
    }

    async fn claim_of(store: &Arc<dyn VectorStore>, id: &str) -> claim::Claim {
        claim::read_claim(&task_of(store, id).await).expect("claim")
    }

    fn notes(task: &Value) -> Vec<String> {
        task["history"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["note"].as_str().map(str::to_string))
            .collect()
    }

    fn event(kind: &str, session: &str, folder: &str) -> Value {
        json!({ "namespace": NS, "session_id": session, "folder": folder, "kind": kind })
    }

    async fn send(f: &Fixture, body: Value, now: i64) -> Value {
        handle_session_event_at(
            SessionEvent::from_json(&body),
            f.store.clone(),
            "admin",
            now,
        )
        .await
    }

    /// A store that fails its writes or its listing on demand.
    struct FlakyStore {
        inner: Arc<dyn VectorStore>,
        fail_writes: AtomicBool,
        fail_list: AtomicBool,
    }

    impl crate::traits::AsAny for FlakyStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[async_trait::async_trait]
    impl VectorStore for FlakyStore {
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }

        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: crate::traits::MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            if self.fail_writes.load(Ordering::SeqCst) {
                anyhow::bail!("injected write failure for {id}");
            }
            self.inner.upsert(namespace, id, vector, payload).await
        }

        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            self.inner
                .search(namespace, vector, limit, include_tasks, include_archived)
                .await
        }

        async fn delete(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
            self.inner.delete(namespace, id).await
        }

        async fn clear_ingested(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.clear_ingested(namespace).await
        }

        async fn reconcile_declared_edges(
            &self,
            namespace: &str,
            id: &str,
            rel_type: &str,
            keep: &[String],
        ) -> anyhow::Result<usize> {
            self.inner
                .reconcile_declared_edges(namespace, id, rel_type, keep)
                .await
        }

        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }

        async fn begin_generation(&self, namespace: &str, source_key: &str) -> anyhow::Result<u64> {
            self.inner.begin_generation(namespace, source_key).await
        }

        async fn publish_generation(
            &self,
            namespace: &str,
            source_key: &str,
            generation: u64,
        ) -> anyhow::Result<()> {
            self.inner
                .publish_generation(namespace, source_key, generation)
                .await
        }

        async fn abort_generation(
            &self,
            namespace: &str,
            source_key: &str,
            generation: u64,
        ) -> anyhow::Result<()> {
            self.inner
                .abort_generation(namespace, source_key, generation)
                .await
        }

        async fn active_generation(
            &self,
            namespace: &str,
            source_key: &str,
        ) -> anyhow::Result<u64> {
            self.inner.active_generation(namespace, source_key).await
        }

        async fn generation_nodes(
            &self,
            namespace: &str,
            generation: u64,
        ) -> anyhow::Result<Vec<String>> {
            self.inner.generation_nodes(namespace, generation).await
        }

        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            if self.fail_list.load(Ordering::SeqCst) {
                anyhow::bail!("injected list failure");
            }
            self.inner.list(namespace, user_id, memory_type).await
        }

        async fn generation_summary(
            &self,
            namespace: &str,
            generation: u64,
        ) -> anyhow::Result<Vec<crate::traits::GenerationRow>> {
            self.inner.generation_summary(namespace, generation).await
        }

        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, crate::traits::MemoryPayload)>> {
            self.inner.get(namespace, id).await
        }

        async fn relocate(
            &self,
            id: &str,
            from: &str,
            to: &str,
        ) -> anyhow::Result<crate::traits::RelocateOutcome> {
            self.inner.relocate(id, from, to).await
        }

        async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
            self.inner.list_namespaces().await
        }

        async fn export_graph(
            &self,
            include_retired: bool,
            include_archived: bool,
            project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
            anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
        ) -> anyhow::Result<serde_json::Value> {
            self.inner
                .export_graph(
                    include_retired,
                    include_archived,
                    project_contexts,
                    anchor_override,
                )
                .await
        }

        async fn increment_access_count(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
            self.inner.increment_access_count(namespace, id).await
        }

        async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
            self.inner.export_database(dir).await
        }

        async fn checkpoint(&self) -> anyhow::Result<()> {
            self.inner.checkpoint().await
        }
    }

    /// A start's word that it replaces a session is no proof: without the
    /// daemon's own record of that session's end, its live claim stays put.
    #[tokio::test]
    async fn a_start_never_takes_a_live_claim_whose_session_has_not_ended() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["did"], json!([]), "{reply}");
        let c = claim_of(&f.store, "t-1").await;
        assert_eq!(c.holder.session_id, "ses-a");
        assert!(c.ended.is_none());
    }

    /// A claim that went stale before its session ended never becomes
    /// transferable through that end: not on Codex's start that reports the
    /// end itself, nor on an end followed by the start that replaces it.
    #[tokio::test]
    async fn a_claim_stale_before_the_end_is_never_handed_over() {
        let f = fixture().await;
        let stale = NOW - gate::STALE_AFTER_SECS - 10;
        seed(&f.store, "t-codex", ("ses-a", None), &f.root(), stale).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["replaced_ended"] = json!(true);
        send(&f, ev, NOW).await;
        assert_eq!(
            claim_of(&f.store, "t-codex").await.holder.session_id,
            "ses-a"
        );

        seed(&f.store, "t-claude", ("ses-x", None), &f.root(), stale).await;
        send(&f, event("end", "ses-x", &f.root()), NOW).await;
        let mut start = event("start", "ses-y", &f.root());
        start["replaces"] = json!("ses-x");
        send(&f, start, NOW + 1).await;
        let task = task_of(&f.store, "t-claude").await;
        assert_eq!(claim::read_claim(&task).unwrap().holder.session_id, "ses-x");
        assert!(
            notes(&task).iter().any(|n| n.starts_with("handoff (end, ")),
            "the handoff is still written"
        );
    }

    /// A write the store refuses is not acknowledged, so the plugin keeps
    /// the report; the replay finishes the work, and a replay of a report
    /// already applied changes nothing.
    #[tokio::test]
    async fn a_failed_write_is_not_acknowledged_and_a_replay_is_harmless() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let flaky = Arc::new(FlakyStore {
            inner: f.store.clone(),
            fail_writes: AtomicBool::new(true),
            fail_list: AtomicBool::new(false),
        });
        let store: Arc<dyn VectorStore> = flaky.clone();
        let end = SessionEvent::from_json(&event("end", "ses-a", &f.root()));
        let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 5).await;
        assert_eq!(reply["ok"], json!(false), "{reply}");
        assert_eq!(http_status(&reply), 503, "{reply}");
        assert!(claim_of(&f.store, "t-1").await.ended.is_none());

        flaky.fail_writes.store(false, Ordering::SeqCst);
        flaky.fail_list.store(true, Ordering::SeqCst);
        let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 5).await;
        assert_eq!(http_status(&reply), 503, "a failed listing: {reply}");

        flaky.fail_list.store(false, Ordering::SeqCst);
        let reply = handle_session_event_at(end.clone(), store.clone(), "admin", NOW + 6).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(reply["did"].as_array().unwrap().len(), 1, "{reply}");
        let mut start = event("start", "ses-c", &f.root());
        start["replaces"] = json!("ses-a");
        let start = SessionEvent::from_json(&start);
        handle_session_event_at(start.clone(), store.clone(), "admin", NOW + 7).await;
        let before = task_of(&f.store, "t-1").await;
        assert_eq!(
            claim::read_claim(&before).unwrap().holder.session_id,
            "ses-c"
        );

        // Replays: the end finds no claim of ses-a left, the start finds
        // nothing ses-a still holds or ended in the grace.
        let again = handle_session_event_at(end, store.clone(), "admin", NOW + 8).await;
        assert_eq!(again["did"], json!([]), "{again}");
        let again = handle_session_event_at(start, store, "admin", NOW + 9).await;
        assert_eq!(again["did"], json!([]), "{again}");
        assert_eq!(task_of(&f.store, "t-1").await, before);
    }

    /// `repo`'s session file, parsed. Panics when it is missing or corrupt: an
    /// unreadable file must not read as "the session lists no claims", or a
    /// test cannot tell a dropped entry from a deleted file.
    fn session_file(repo: &Path) -> Value {
        let path = repo.join(".NeuroStrata").join("active_session.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("session file {} unreadable: {e}", path.display()));
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("session file {} corrupt: {e}", path.display()))
    }

    /// The session's entry in `repo`'s session file, or `None` when the file
    /// does not name it.
    fn session_entry(repo: &Path, session: &str) -> Option<Value> {
        session_file(repo)["sessions"]
            .get(session)
            .filter(|v| !v.is_null())
            .cloned()
    }

    /// The task ids the session's entry in `repo`'s session file names.
    fn session_file_ids(repo: &Path, session: &str) -> Vec<String> {
        let entry = session_entry(repo, session).unwrap_or(Value::Null);
        let mut ids: Vec<String> = entry["task_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if let Some(id) = entry["task_id"].as_str() {
            ids.push(id.to_string());
        }
        ids
    }

    #[tokio::test]
    async fn a_clear_hands_over_a_subagent_claim_with_no_folder_recorded() {
        let f = fixture().await;
        seed(&f.store, "t-sub", ("ses-a", Some("agent-1")), "", NOW).await;
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["reason"] = json!("clear");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        let moved = claim_of(&f.store, "t-sub").await;
        assert_eq!(moved.holder.session_id, "ses-c", "{reply}");
        assert_eq!(moved.holder.agent_id.as_deref(), Some("agent-1"));
        assert!(moved.ended.is_none());
        assert_eq!(moved.history[0].ended.reason, EndReason::HandedOver);
        // A claim that recorded no folder is written to the starting
        // folder's session file (AC4).
        let ids = session_file_ids(f.repo.path(), "ses-c");
        assert!(ids.contains(&"t-sub".to_string()), "{ids:?}");
    }

    /// A claim stored with an empty worktree string recorded no folder: the
    /// handover moves it into the starting folder's session file, exactly as
    /// a claim that stored none. `seed("")` now seeds `None`, so the
    /// stored-empty shape needs its own fixture.
    #[tokio::test]
    async fn a_stored_empty_worktree_is_classified_as_no_folder() {
        let f = fixture().await;
        seed_stored_worktree(&f.store, "t-empty", ("ses-a", None), Some(""), NOW).await;
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["reason"] = json!("clear");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(
            claim_of(&f.store, "t-empty").await.holder.session_id,
            "ses-c",
            "{reply}"
        );
        let ids = session_file_ids(f.repo.path(), "ses-c");
        assert!(ids.contains(&"t-empty".to_string()), "{ids:?}");
    }

    #[tokio::test]
    async fn a_clear_hands_over_a_subagent_claim_in_another_worktree() {
        let f = fixture().await;
        let other = git_repo();
        let elsewhere = other.path().to_string_lossy().into_owned();
        seed(&f.store, "t-here", ("ses-a", None), &f.root(), NOW).await;
        seed(
            &f.store,
            "t-sub",
            ("ses-a", Some("agent-1")),
            &elsewhere,
            NOW,
        )
        .await;
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["reason"] = json!("clear");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        let moved = claim_of(&f.store, "t-sub").await;
        assert_eq!(moved.holder.session_id, "ses-c", "{reply}");
        assert_eq!(moved.worktree.as_deref(), Some(elsewhere.as_str()));
        // The root's session file names only the claim made in the root.
        let ids = session_file_ids(f.repo.path(), "ses-c");
        assert!(ids.contains(&"t-here".to_string()), "{ids:?}");
        assert!(!ids.contains(&"t-sub".to_string()), "{ids:?}");
    }

    /// A claim read from the old fields and one from a claim object, both
    /// recorded in the same other folder, are classified alike: `read_claim`
    /// folds the legacy row's worktree into the claim, so neither moves into
    /// the starting folder's session file.
    #[tokio::test]
    async fn a_legacy_claim_is_classified_by_its_recorded_folder_like_a_native_one() {
        let f = fixture().await;
        let other = git_repo();
        crate::root_marker::write_new_marker(
            other.path(),
            &crate::root_marker::RootConfig::new(NS),
        )
        .expect("write the root marker");
        let elsewhere = other.path().to_string_lossy().into_owned();
        let ns_dir = other.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({
                "namespace": NS,
                "sessions": { "ses-a": { "task_id": "t-native", "task_ids": ["t-native"], "updated_at": 1 } }
            })
            .to_string(),
        )
        .unwrap();
        seed(&f.store, "t-here", ("ses-a", None), &f.root(), NOW).await;
        seed(&f.store, "t-native", ("ses-a", None), &elsewhere, NOW).await;
        seed_legacy(&f.store, "t-legacy", "ses-a", &elsewhere, NOW).await;
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["reason"] = json!("clear");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        for id in ["t-native", "t-legacy"] {
            assert_eq!(
                claim_of(&f.store, id).await.holder.session_id,
                "ses-c",
                "{id}: {reply}"
            );
        }
        // Both landed in the other folder: its file drops ses-a's entry for
        // them, and the root file names neither.
        assert!(
            session_entry(other.path(), "ses-a").is_none(),
            "both claims are classified into the other folder"
        );
        let root_ids = session_file_ids(f.repo.path(), "ses-c");
        for id in ["t-native", "t-legacy"] {
            assert!(!root_ids.contains(&id.to_string()), "{root_ids:?}");
        }
    }

    /// The handover sweep is claim-wide: a claim recorded in a folder outside
    /// the configured set still moves. The folder's session file is refreshed
    /// only when the folder is authorized for the namespace (#680); an
    /// unconfigured folder is left untouched.
    #[tokio::test]
    async fn the_handover_sweep_is_unbounded_across_recorded_folders() {
        let f = fixture().await;
        let unconfigured = tempfile::tempdir().unwrap();
        let folder = unconfigured.path().to_string_lossy().into_owned();
        // No root marker and no git checkout: nothing authorizes this folder.
        let ns_dir = unconfigured.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({
                "namespace": NS,
                "sessions": { "ses-a": { "task_id": "t-out", "task_ids": ["t-out"], "updated_at": 1 } }
            })
            .to_string(),
        )
        .unwrap();
        seed(&f.store, "t-out", ("ses-a", None), &folder, NOW).await;
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["reason"] = json!("clear");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(
            claim_of(&f.store, "t-out").await.holder.session_id,
            "ses-c",
            "the claim moves whatever folder it recorded"
        );
        assert!(
            session_entry(unconfigured.path(), "ses-a").is_some(),
            "an unauthorized folder's session file is not refreshed"
        );
    }

    #[tokio::test]
    async fn a_clear_drops_the_old_sessions_entry_from_another_worktrees_file() {
        let f = fixture().await;
        let other = git_repo();
        crate::root_marker::write_new_marker(
            other.path(),
            &crate::root_marker::RootConfig::new(NS),
        )
        .expect("write the root marker");
        let elsewhere = other.path().to_string_lossy().into_owned();
        seed(
            &f.store,
            "t-sub",
            ("ses-a", Some("agent-1")),
            &elsewhere,
            NOW,
        )
        .await;
        let ns_dir = other.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({
                "namespace": NS,
                "sessions": { "ses-a": { "task_id": "t-sub", "task_ids": ["t-sub"], "updated_at": 1 } }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            session_file_ids(other.path(), "ses-a"),
            vec!["t-sub", "t-sub"]
        );
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["reason"] = json!("clear");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(claim_of(&f.store, "t-sub").await.holder.session_id, "ses-c");
        // The other worktree's file no longer maps the old session to the
        // moved claim, and gains no entry for the new session.
        assert!(session_file_ids(other.path(), "ses-a").is_empty());
        assert!(session_file_ids(other.path(), "ses-c").is_empty());
    }

    #[tokio::test]
    async fn a_start_that_replaces_moves_only_that_sessions_claims() {
        let f = fixture().await;
        let other = git_repo();
        seed(&f.store, "t-a", ("ses-a", None), &f.root(), NOW).await;
        seed(&f.store, "t-b", ("ses-b", None), &f.root(), NOW).await;
        seed(
            &f.store,
            "t-a-elsewhere",
            ("ses-a", None),
            &other.path().to_string_lossy(),
            NOW,
        )
        .await;
        // The daemon records ses-a's end first; that end is the proof.
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["reason"] = json!("clear");
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        let moved = claim_of(&f.store, "t-a").await;
        assert_eq!(moved.holder.session_id, "ses-c");
        assert!(moved.ended.is_none());
        assert_eq!(moved.history[0].holder.session_id, "ses-a");
        assert_eq!(moved.history[0].ended.reason, EndReason::HandedOver);
        assert!(notes(&task_of(&f.store, "t-a").await)
            .contains(&"session ses-a replaced by ses-c (clear)".to_string()));
        assert_eq!(claim_of(&f.store, "t-b").await.holder.session_id, "ses-b");
        // The replaced session's claim in another folder moves too.
        assert_eq!(
            claim_of(&f.store, "t-a-elsewhere").await.holder.session_id,
            "ses-c"
        );
    }

    #[tokio::test]
    async fn a_clear_hands_over_a_claim_its_end_just_closed() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        send(&f, ev.clone(), NOW + HANDOVER_GRACE_SECS).await;
        let c = claim_of(&f.store, "t-1").await;
        assert_eq!(c.holder.session_id, "ses-c", "within the grace it moves");
        assert!(c.ended.is_none());

        seed(&f.store, "t-2", ("ses-x", None), &f.root(), NOW).await;
        send(&f, event("end", "ses-x", &f.root()), NOW).await;
        let mut late = event("start", "ses-y", &f.root());
        late["replaces"] = json!("ses-x");
        send(&f, late, NOW + HANDOVER_GRACE_SECS + 1).await;
        let c = claim_of(&f.store, "t-2").await;
        assert_eq!(c.holder.session_id, "ses-x", "after the grace it stays");
        assert_eq!(c.ended.unwrap().reason, EndReason::SessionEnded);
    }

    /// The handover, not a fallback, is how a session after `/clear` gets
    /// its work: the new session resolves to its predecessor's claim, and a
    /// session in another window still gets nothing.
    #[tokio::test]
    async fn after_clear_the_new_session_gets_its_predecessors_claim() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let mut end = event("end", "ses-a", &f.root());
        end["reason"] = json!("clear");
        send(&f, end, NOW).await;
        let mut start = event("start", "ses-a2", &f.root());
        start["replaces"] = json!("ses-a");
        send(&f, start, NOW + 1).await;

        let rows = in_progress_tasks(&f.store, NS).await.unwrap();
        let root = f.root();
        let resolved = |session: &str| {
            let caller = crate::task::resolve::Caller {
                session_id: session,
                folder: Some(root.as_str()),
                agent_id: None,
            };
            crate::task::resolve::active_task_for(&rows, &caller, |_| true).map(|r| r.id.clone())
        };
        assert_eq!(resolved("ses-a2").as_deref(), Some("t-1"));
        assert_eq!(resolved("ses-b"), None, "another window holds nothing");
    }

    /// Regression (#672 P1-1): a successor's `replaced_ended` assertion is not
    /// proof the holder session ended. A live, never-ended claim must not move.
    #[tokio::test]
    async fn replaced_ended_does_not_manufacture_an_end_or_move_a_live_claim() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["replaced_ended"] = json!(true);
        ev["reason"] = json!("clear");
        send(&f, ev, NOW + 5).await;
        let task = task_of(&f.store, "t-1").await;
        let c = claim::read_claim(&task).unwrap();
        assert_eq!(
            c.holder.session_id, "ses-a",
            "live claim must not move on successor assertion alone"
        );
        assert!(c.ended.is_none(), "no manufactured end record");
        assert!(
            !notes(&task).iter().any(|n| n.contains("replaced by ses-c")),
            "no handover note"
        );
    }

    #[tokio::test]
    async fn end_closes_every_claim_of_the_session() {
        let f = fixture().await;
        let other = git_repo();
        let elsewhere = other.path().to_string_lossy().into_owned();
        seed(&f.store, "t-here", ("ses-a", None), &f.root(), NOW).await;
        seed(&f.store, "t-there", ("ses-a", None), &elsewhere, NOW).await;
        seed(
            &f.store,
            "t-sub",
            ("ses-a", Some("agent-1")),
            &f.root(),
            NOW,
        )
        .await;
        seed(&f.store, "t-other", ("ses-b", None), &f.root(), NOW).await;
        let reply = send(&f, event("end", "ses-a", &f.root()), NOW + 5).await;
        assert_eq!(reply["did"].as_array().unwrap().len(), 3, "{reply}");
        for id in ["t-here", "t-there", "t-sub"] {
            let task = task_of(&f.store, id).await;
            assert_eq!(
                task["status"],
                json!("in_progress"),
                "{id} stays in progress"
            );
            assert!(task.get("session_id").is_none(), "{id}: {task}");
            let ended = claim::read_claim(&task).unwrap().ended.expect("ended");
            assert_eq!(ended.reason, EndReason::SessionEnded, "{id}");
        }
        assert!(claim_of(&f.store, "t-other").await.ended.is_none());
    }

    #[tokio::test]
    async fn compact_writes_a_handoff_and_keeps_the_claim() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let mut ev = event("compact", "ses-a", &f.root());
        ev["reason"] = json!("manual");
        ev["excerpt"] = json!("Wrote the parser");
        send(&f, ev, NOW + 5).await;
        let task = task_of(&f.store, "t-1").await;
        let last = notes(&task).pop().unwrap();
        assert!(last.starts_with("handoff (manual, "), "{last}");
        assert!(last.contains("status in_progress."), "{last}");
        assert!(last.contains("Last message: Wrote the parser."), "{last}");
        let c = claim::read_claim(&task).unwrap();
        assert_eq!(c.holder.session_id, "ses-a");
        assert!(c.ended.is_none());
    }

    fn handoff_count(task: &Value) -> usize {
        notes(task)
            .iter()
            .filter(|n| n.starts_with("handoff ("))
            .count()
    }

    /// A report sent again (a lost answer, a 503 after part of it landed,
    /// two runners flushing one queue) writes its handoff once: for a
    /// compaction, which keeps the claim, and for the end of a claim that was
    /// already stale, which is noted but not ended.
    #[tokio::test]
    async fn a_replayed_report_writes_its_handoff_once() {
        let f = fixture().await;
        seed(&f.store, "t-held", ("ses-a", None), &f.root(), NOW).await;
        let mut compact = event("compact", "ses-a", &f.root());
        compact["excerpt"] = json!("Wrote the parser");
        send(&f, compact.clone(), NOW + 5).await;
        let again = send(&f, compact.clone(), NOW + 9).await;
        assert_eq!(again["did"], json!([]), "{again}");
        assert_eq!(handoff_count(&task_of(&f.store, "t-held").await), 1);
        // A later compaction with news is written.
        compact["excerpt"] = json!("Wrote the lexer");
        send(&f, compact, NOW + 20).await;
        assert_eq!(handoff_count(&task_of(&f.store, "t-held").await), 2);

        let stale = NOW - gate::STALE_AFTER_SECS - 10;
        seed(&f.store, "t-stale", ("ses-s", None), &f.root(), stale).await;
        send(&f, event("end", "ses-s", &f.root()), NOW).await;
        let again = send(&f, event("end", "ses-s", &f.root()), NOW + 3).await;
        assert_eq!(again["did"], json!([]), "{again}");
        let task = task_of(&f.store, "t-stale").await;
        assert_eq!(handoff_count(&task), 1, "{:?}", notes(&task));
        assert!(claim::read_claim(&task).unwrap().ended.is_none());
    }

    /// A session that held several claims in the folder hands them all over,
    /// and the session file names every one under the new session, with the
    /// one the resolver gives the session's own calls first.
    #[tokio::test]
    async fn a_handover_of_several_claims_lists_them_all_in_the_session_file() {
        let f = fixture().await;
        seed(&f.store, "t-1-own", ("ses-a", None), &f.root(), NOW - 30).await;
        seed(
            &f.store,
            "t-2-sub",
            ("ses-a", Some("agent-1")),
            &f.root(),
            NOW - 10,
        )
        .await;
        send(&f, event("end", "ses-a", &f.root()), NOW).await;
        let mut start = event("start", "ses-c", &f.root());
        start["replaces"] = json!("ses-a");
        send(&f, start, NOW + 1).await;
        let file: Value = serde_json::from_str(
            &std::fs::read_to_string(
                f.repo
                    .path()
                    .join(".NeuroStrata")
                    .join("active_session.json"),
            )
            .expect("session file"),
        )
        .unwrap();
        let entry = &file["sessions"]["ses-c"];
        assert_eq!(entry["task_id"], json!("t-1-own"), "{file}");
        let ids: Vec<&str> = entry["task_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            ids.contains(&"t-1-own") && ids.contains(&"t-2-sub"),
            "{file}"
        );
    }

    /// An in-progress task with a legacy claim (the old fields only) that
    /// `session` took in `worktree`, last updated at `updated`.
    async fn seed_legacy(
        store: &Arc<dyn VectorStore>,
        id: &str,
        session: &str,
        worktree: &str,
        updated: i64,
    ) {
        let task = json!({
            "status": "in_progress",
            "updated_at": utc(updated),
            "assignee": "agent",
            "session_id": session,
            "worktree": worktree,
        });
        let vector = StubEmbedder.embed(id).await.unwrap();
        store
            .upsert(
                NS,
                id,
                vector,
                MemoryPayload {
                    content: format!("title of {id}"),
                    user_id: "tester".into(),
                    memory_type: "task".into(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "task": task }),
                },
            )
            .await
            .unwrap();
    }

    async fn legacy_state(store: &Arc<dyn VectorStore>, id: &str, now: i64) -> KernelClaimState {
        let task = task_of(store, id).await;
        let c = claim::read_claim(&task).expect("claim");
        assert!(c.legacy, "{task}");
        claim::liveness(Some(&c), claim::updated_at_of(Some(&task), now), now)
    }

    /// A legacy claim's lease is the task's last update, so a lifecycle
    /// note must not renew it: a stale claim stays stale through its
    /// session's end and every replay, and is never handed over.
    #[tokio::test]
    async fn an_end_never_revives_a_stale_legacy_claim() {
        let f = fixture().await;
        // annotate stamps the wall clock, so the reports run at real time.
        let now = chrono::Utc::now().timestamp();
        let stale = now - gate::STALE_AFTER_SECS - 10;
        seed_legacy(&f.store, "t-old", "ses-a", &f.root(), stale).await;
        let reply = send(&f, event("end", "ses-a", &f.root()), now).await;
        assert_eq!(
            reply["did"],
            json!([{ "task_id": "t-old", "action": "handoff" }])
        );
        assert_eq!(
            legacy_state(&f.store, "t-old", now).await,
            KernelClaimState::Stale
        );
        let task = task_of(&f.store, "t-old").await;
        assert_eq!(task["updated_at"], json!(utc(stale)));
        assert!(notes(&task).iter().any(|n| n.starts_with("handoff (end, ")));

        // The replayed end and the start that replaces ses-a move nothing.
        send(&f, event("end", "ses-a", &f.root()), now + 1).await;
        let mut start = event("start", "ses-b", &f.root());
        start["replaces"] = json!("ses-a");
        start["replaced_ended"] = json!(true);
        send(&f, start, now + 2).await;
        let c = claim_of(&f.store, "t-old").await;
        assert_eq!(c.holder.session_id, "ses-a");
        assert!(c.ended.is_none() && c.legacy);
        assert_eq!(
            legacy_state(&f.store, "t-old", now + 2).await,
            KernelClaimState::Stale
        );
    }

    /// A compaction note keeps a legacy claim's lease where it was: only the
    /// holder's own call renews it.
    #[tokio::test]
    async fn a_compaction_never_renews_a_legacy_claim() {
        let f = fixture().await;
        let now = chrono::Utc::now().timestamp();
        let live = now - gate::STALE_AFTER_SECS + 60;
        let stale = now - gate::STALE_AFTER_SECS - 10;
        seed_legacy(&f.store, "t-live", "ses-a", &f.root(), live).await;
        seed_legacy(&f.store, "t-stale", "ses-a", &f.root(), stale).await;
        let reply = send(&f, event("compact", "ses-a", &f.root()), now).await;
        assert_eq!(reply["did"].as_array().unwrap().len(), 2, "{reply}");
        for (id, at) in [("t-live", live), ("t-stale", stale)] {
            let task = task_of(&f.store, id).await;
            assert_eq!(task["updated_at"], json!(utc(at)), "{id}");
            assert!(notes(&task)
                .iter()
                .any(|n| n.starts_with("handoff (compact, ")));
        }
        assert_eq!(
            legacy_state(&f.store, "t-live", now).await,
            KernelClaimState::Live
        );
        // The lease runs out when it would have without the report.
        assert_eq!(
            legacy_state(&f.store, "t-live", now + 61).await,
            KernelClaimState::Stale
        );
        assert_eq!(
            legacy_state(&f.store, "t-stale", now).await,
            KernelClaimState::Stale
        );
    }

    #[tokio::test]
    async fn the_handoff_lists_the_sessions_paths() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let ns_dir = f.repo.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        let row = |s: &str, q: &str| json!({ "ts": 1, "tool": "neurostrata_memories_for_file", "query": q, "session_id": s });
        let mut queries: Vec<Value> = (0..25)
            .map(|i| row("ses-a", &format!("src/f{i}.rs")))
            .collect();
        queries.push(row("ses-b", "src/not_mine.rs"));
        queries.push(json!({ "ts": 1, "tool": "neurostrata_search_memory", "query": "free text", "session_id": "ses-a" }));
        std::fs::write(
            ns_dir.join("session_queries.json"),
            json!({ "queries": queries }).to_string(),
        )
        .unwrap();
        send(&f, event("end", "ses-a", &f.root()), NOW + 5).await;
        let last = notes(&task_of(&f.store, "t-1").await).pop().unwrap();
        assert!(last.contains("Paths looked up: src/f5.rs, "), "{last}");
        assert!(last.ends_with("src/f24.rs."), "{last}");
        assert!(!last.contains("src/f4.rs,"), "at most 20 paths: {last}");
        assert!(
            !last.contains("not_mine") && !last.contains("free text"),
            "{last}"
        );
    }

    #[tokio::test]
    async fn a_secret_in_the_excerpt_is_redacted() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let key = format!("ghp_{}", "Ab1".repeat(12));
        let mut ev = event("end", "ses-a", &f.root());
        ev["excerpt"] = json!(format!("Set the token to {key}"));
        let reply = send(&f, ev, NOW + 5).await;
        assert_eq!(
            reply["did"][0]["redactions"],
            json!(["github_pat"]),
            "{reply}"
        );
        let task = task_of(&f.store, "t-1").await;
        let last = notes(&task).pop().unwrap();
        assert!(last.contains("[REDACTED:github_pat]"), "{last}");
        assert!(!task.to_string().contains(&key));
        assert!(
            claim::read_claim(&task).unwrap().ended.is_some(),
            "the claim still ends"
        );
    }

    #[tokio::test]
    async fn session_event_authorizes_the_folder_like_the_session_file() {
        let f = fixture().await;
        let worktree = f.repo.path().join("side-worktree");
        git(
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                &worktree.to_string_lossy(),
            ],
            f.repo.path(),
        );
        let wt = worktree.to_string_lossy().into_owned();
        seed(&f.store, "t-wt", ("ses-a", None), &wt, NOW).await;
        send(&f, event("end", "ses-a", &wt), NOW).await;
        let mut ev = event("start", "ses-c", &wt);
        ev["replaces"] = json!("ses-a");
        let ok = send(&f, ev, NOW + 5).await;
        assert_eq!(http_status(&ok), 200, "{ok}");
        assert_eq!(claim_of(&f.store, "t-wt").await.holder.session_id, "ses-c");

        let foreign = git_repo();
        let fr = foreign.path().to_string_lossy().into_owned();
        seed(&f.store, "t-foreign", ("ses-x", None), &fr, NOW).await;
        let refused = send(&f, event("end", "ses-x", &fr), NOW + 5).await;
        assert_eq!(http_status(&refused), 403, "{refused}");
        assert_eq!(refused["ok"], json!(false));
        assert!(claim_of(&f.store, "t-foreign").await.ended.is_none());
        assert!(!foreign.path().join(".NeuroStrata").exists());
    }

    #[tokio::test]
    async fn missing_fields_are_skipped_not_errors() {
        let f = fixture().await;
        let root = f.root();
        let cases = [
            (json!({}), "missing namespace"),
            (
                json!({ "namespace": NS, "folder": root, "kind": "end" }),
                "missing session_id",
            ),
            (
                json!({ "namespace": NS, "session_id": "unknown", "folder": root, "kind": "end" }),
                "missing session_id",
            ),
            (
                json!({ "namespace": NS, "session_id": "s", "kind": "end" }),
                "missing folder",
            ),
            (
                json!({ "namespace": NS, "session_id": "s", "folder": root, "kind": "reboot" }),
                "missing or unknown kind",
            ),
            (
                json!({ "namespace": NS, "session_id": 7, "folder": root, "kind": "end" }),
                "missing session_id",
            ),
        ];
        for (body, why) in cases {
            let reply = send(&f, body.clone(), NOW).await;
            assert_eq!(reply["ok"], json!(true), "{body}: {reply}");
            assert_eq!(reply["skipped"], json!(why), "{body}: {reply}");
            assert_eq!(http_status(&reply), 200);
        }
    }

    /// #672 P1-2: a non-admin caller may not end another session's claims.
    #[tokio::test]
    async fn end_session_refuses_other_session_without_admin() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-victim", None), &f.root(), NOW).await;
        let body = event("end", "ses-victim", &f.root());
        let reply = handle_session_event_at(
            SessionEvent::from_json(&body),
            f.store.clone(),
            "ses-attacker",
            NOW + 5,
        )
        .await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(
            reply["skipped"],
            json!("caller is not authorized to end this session"),
            "{reply}"
        );
        let c = claim_of(&f.store, "t-1").await;
        assert!(c.ended.is_none(), "victim claim must remain live: {c:?}");
    }

    /// #672 P1-2: a session may end its own claims; admin may end any.
    #[tokio::test]
    async fn end_session_allows_own_session_or_admin() {
        let f = fixture().await;
        seed(&f.store, "t-self", ("ses-self", None), &f.root(), NOW).await;
        seed(&f.store, "t-admin", ("ses-other", None), &f.root(), NOW).await;
        let own = event("end", "ses-self", &f.root());
        let reply = handle_session_event_at(
            SessionEvent::from_json(&own),
            f.store.clone(),
            "ses-self",
            NOW + 5,
        )
        .await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert!(claim_of(&f.store, "t-self").await.ended.is_some());

        let admin = event("end", "ses-other", &f.root());
        let reply = handle_session_event_at(
            SessionEvent::from_json(&admin),
            f.store.clone(),
            "admin",
            NOW + 6,
        )
        .await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert!(claim_of(&f.store, "t-admin").await.ended.is_some());
    }

    /// #723 P1: a plugin presents its opaque harness session id with the
    /// daemon bearer (anonymous), so an end the reporting folder evidences
    /// is bound to that session's identity, not the caller's principal.
    #[tokio::test]
    async fn end_session_authorized_by_folder_evidence_with_anonymous_principal() {
        let f = fixture().await;
        let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({ "namespace": NS, "session_id": "ses-anon" }).to_string(),
        )
        .unwrap();
        let body = event("end", "ses-anon", &f.root());
        let reply = handle_session_event_at(
            SessionEvent::from_json(&body),
            f.store.clone(),
            "anonymous",
            NOW,
        )
        .await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_ne!(
            reply["skipped"],
            json!("caller is not authorized to end this session"),
            "an evidenced session end must not be refused: {reply}"
        );
    }

    /// #723 P1: an unrelated session id is still refused for a
    /// non-admin/non-owner principal.
    #[tokio::test]
    async fn end_session_refuses_unrelated_session_for_anonymous_principal() {
        let f = fixture().await;
        seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
        let body = event("end", "ses-victim", &f.root());
        let reply = handle_session_event_at(
            SessionEvent::from_json(&body),
            f.store.clone(),
            "anonymous",
            NOW,
        )
        .await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(
            reply["skipped"],
            json!("caller is not authorized to end this session"),
            "{reply}"
        );
        assert!(
            claim_of(&f.store, "t-victim").await.ended.is_none(),
            "the victim claim must remain live"
        );
    }
}
