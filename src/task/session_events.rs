//! Session lifecycle reports, served as `POST /session/event`.
//!
//! A harness plugin reports that a session started (perhaps replacing an
//! earlier session in the same harness process, as `/clear` does), ended, or
//! compacted. The daemon moves the replaced session's claims to the new
//! session, ends an ending session's claims, and writes a handoff note on
//! each task the session held. Session ids, agent ids and reasons are opaque
//! strings: the daemon knows nothing about the harness that sent them.

use super::claim::{self, EndReason, Holder};
use super::machine::{annotate, Ctx, Status, Task};
use super::{claim_lock, gate, load_task, redact_into, save_task, task_obj_mut};
use crate::formal_kernel::handover_allowed;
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

/// The HTTP status for a reply of [`handle_session_event`]: 403 for a folder
/// the namespace does not own, else 200 (a skipped report is still accepted,
/// so the plugin does not retry what can never succeed).
pub fn http_status(reply: &Value) -> u16 {
    if reply.get("skipped").and_then(Value::as_str) == Some(FOLDER_NOT_AUTHORIZED) {
        403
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

fn cut(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn utc(now: i64) -> String {
    chrono::DateTime::from_timestamp(now, 0)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(super::machine::timestamp)
}

/// Applies one lifecycle report. Replies
/// `{"ok": true, "did": [..], "skipped": null | "<reason>"}`.
pub async fn handle_session_event(ev: SessionEvent, store: Arc<dyn VectorStore>) -> Value {
    let now = chrono::Utc::now().timestamp();
    handle_session_event_at(ev, store, now).await
}

pub(crate) async fn handle_session_event_at(
    ev: SessionEvent,
    store: Arc<dyn VectorStore>,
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
    let denied = super::session_root_denied(
        &root,
        &namespace,
        registry_root.as_deref(),
        &super::session_home_dirs(),
    );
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
    let mut did = Vec::new();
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
            let rows = in_progress_tasks(&store, &namespace).await;
            let mut out = reply(did, None);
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
    reply(did, None)
}

/// Start replacing `old`: with `replaced_ended` the old session's end runs
/// first (its handoff, no excerpt), then its claims move to `new`, and the
/// folder's session file follows.
#[allow(clippy::too_many_arguments)]
async fn replace_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    root: &Path,
    old: &str,
    new: &str,
    reason: &str,
    ev: &SessionEvent,
    now: i64,
    did: &mut Vec<Value>,
) {
    if ev.replaced_ended {
        let paths = looked_up_paths(root, old);
        let handoff = Handoff {
            reason,
            excerpt: None,
            paths: &paths,
        };
        end_session(store, namespace, old, &handoff, now, did).await;
    }
    let moved = hand_over_session(store, namespace, root, old, new, reason, now, did).await;
    if let Some((id, payload)) = moved {
        let golden = super::collect_golden_rules(store, namespace, None).await;
        super::refresh_active_session_file(
            store,
            root,
            namespace,
            &golden,
            Some((&id, &payload)),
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

async fn in_progress_tasks(store: &Arc<dyn VectorStore>, namespace: &str) -> Vec<SearchResult> {
    let now = chrono::Utc::now().timestamp();
    store
        .list(namespace, None, Some("task"))
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| {
            gate::is_task(r)
                && !gate::is_retired(&r.payload.metadata, now)
                && gate::task_status(r) == Status::InProgress
        })
        .collect()
}

/// Writes the handoff note on each task `session` holds and, when `end` is
/// set, ends that claim. One locked write per task.
async fn note_session_tasks(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    session: &str,
    handoff: &Handoff<'_>,
    end: bool,
    now: i64,
    did: &mut Vec<Value>,
) {
    for row in in_progress_tasks(store, namespace).await {
        if held_claim(&row_task(&row), session).is_none() {
            continue;
        }
        let lock = claim_lock(&row.id);
        let _guard = lock.lock().await;
        let Ok((task, vector)) = load_task(store, namespace, &row.id).await else {
            continue;
        };
        // Re-read under the lock: another session may have claimed it since.
        let Some(mut held) = held_claim(&task, session) else {
            continue;
        };
        let at = utc(now);
        let mut redactions = Vec::new();
        let note = redact_into(&handoff.note(task.status().as_str(), &at), &mut redactions);
        let mut task = annotate(&task, &note_ctx(&task, session, note));
        if end {
            // A claim read from the old fields becomes a claim object here,
            // so its end is recorded where the next session reads it.
            held.legacy = false;
            claim::end_claim(&mut held, EndReason::SessionEnded, &at, None, None);
            claim::write_claim(task_obj_mut(&mut task.payload), &held, None);
        }
        if let Err(e) = save_task(store, namespace, &task.id, vector, task.payload).await {
            tracing::warn!("session {session}: handoff on {} not saved: {e}", task.id);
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
        did.push(Value::Object(entry));
    }
}

/// End: a handoff note on every claim the session holds, in any folder of
/// the namespace and whichever of its agents holds it, then the claim ends.
/// The task stays in progress; releasing it remains an explicit act.
async fn end_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    session: &str,
    handoff: &Handoff<'_>,
    now: i64,
    did: &mut Vec<Value>,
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
    did: &mut Vec<Value>,
) {
    note_session_tasks(store, namespace, session, handoff, false, now, did).await;
}

/// The claim `old` holds (or held, until its own end) on `task` in `root`,
/// when the kernel lets it be handed over now.
fn handover_candidate(task: &Task, old: &str, root: &str, now: i64) -> Option<claim::Claim> {
    if task.status() != Status::InProgress {
        return None;
    }
    let value = task_value(task);
    let c = claim::read_claim(&value).filter(|c| c.holder.session_id == old)?;
    let worktree = claim::legacy_view(&value)
        .worktree
        .map(str::to_string)
        .or_else(|| c.worktree.clone())?;
    if !crate::paths::same_location(&worktree, root) {
        return None;
    }
    let state = claim::liveness(Some(&c), claim::updated_at_of(Some(&value), now), now);
    let since_end = c
        .ended
        .as_ref()
        .and_then(|e| gate::age_of_timestamp(&e.at, now));
    handover_allowed(state, since_end, HANDOVER_GRACE_SECS).then_some(c)
}

/// Start replacing `old`: every claim `old` holds in `root`, or that its own
/// end closed within the grace, moves to `new` (the same agent id) with one
/// write per task. Returns the last task moved, for the session-file refresh.
#[allow(clippy::too_many_arguments)]
async fn hand_over_session(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    root: &Path,
    old: &str,
    new: &str,
    reason: &str,
    now: i64,
    did: &mut Vec<Value>,
) -> Option<(String, crate::traits::MemoryPayload)> {
    let root_str = root.to_string_lossy().into_owned();
    let mut moved = None;
    for row in in_progress_tasks(store, namespace).await {
        if handover_candidate(&row_task(&row), old, &root_str, now).is_none() {
            continue;
        }
        let lock = claim_lock(&row.id);
        let _guard = lock.lock().await;
        let Ok((task, vector)) = load_task(store, namespace, &row.id).await else {
            continue;
        };
        let Some(mut c) = handover_candidate(&task, old, &root_str, now) else {
            continue;
        };
        let at = utc(now);
        let note = format!("session {old} replaced by {new} ({reason})");
        let to = Holder {
            session_id: new.to_string(),
            agent_id: c.holder.agent_id.clone(),
        };
        c.legacy = false;
        claim::hand_over(&mut c, to, &at, note.clone());
        let mut task = annotate(&task, &note_ctx(&task, new, note));
        claim::write_claim(task_obj_mut(&mut task.payload), &c, None);
        if let Err(e) = save_task(store, namespace, &task.id, vector, task.payload.clone()).await {
            tracing::warn!(
                "session {old} -> {new}: handover of {} not saved: {e}",
                task.id
            );
            continue;
        }
        did.push(json!({ "task_id": task.id, "action": "handed_over", "from": old }));
        moved = Some((task.id, task.payload));
    }
    moved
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

    const NS: &str = "LifecycleNs";
    const NOW: i64 = 1_800_000_000;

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
    /// `seen` in `worktree`.
    async fn seed(
        store: &Arc<dyn VectorStore>,
        id: &str,
        holder: (&str, Option<&str>),
        worktree: &str,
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
            worktree: Some(worktree.into()),
            branch: None,
            claimed_at: Some(at.clone()),
            seen_at: Some(at),
            ended: None,
            history: vec![],
            legacy: false,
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
        handle_session_event_at(SessionEvent::from_json(&body), f.store.clone(), now).await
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
        assert_eq!(
            claim_of(&f.store, "t-a-elsewhere").await.holder.session_id,
            "ses-a"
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

        let rows = in_progress_tasks(&f.store, NS).await;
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

    #[tokio::test]
    async fn a_start_with_replaced_ended_writes_the_old_handoff_first() {
        let f = fixture().await;
        seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
        let mut ev = event("start", "ses-c", &f.root());
        ev["replaces"] = json!("ses-a");
        ev["replaced_ended"] = json!(true);
        ev["reason"] = json!("clear");
        send(&f, ev, NOW + 5).await;
        let task = task_of(&f.store, "t-1").await;
        let notes = notes(&task);
        let handoff = notes.iter().position(|n| n.starts_with("handoff (clear, "));
        let replaced = notes
            .iter()
            .position(|n| n == "session ses-a replaced by ses-c (clear)");
        assert!(handoff.is_some() && handoff < replaced, "{notes:?}");
        let c = claim::read_claim(&task).unwrap();
        assert_eq!(c.holder.session_id, "ses-c");
        assert!(c.ended.is_none());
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
}
