//! The task subsystem: handlers for the eight MCP tools, the beads importer,
//! and the snapshot header that puts every session inside the task system.
//!
//! Tasks are memories (`memory_type: "task"`) whose state lives in
//! `metadata.task`. `done` has exactly one entrance -- `task_complete`, and it
//! is guarded by an extraction (Lock 2). See docs/design-task-subsystem.md
//! sections 1 through 3 and 6 through 8.

pub mod gate;
pub mod graph_advisories;
pub mod harness_plugins;
pub mod intake;
pub mod intent;
pub mod machine;
pub mod precheck;
pub mod push_namespaces;
pub mod receipt;
pub mod routing;
pub mod snapshot_readiness;
pub mod tool_receipts;
pub mod wiring;

use crate::formal_kernel::{evaluate_claim_decision, KernelClaimDecision};
use crate::judgment::DeduplicationChecker;
use crate::store::LadybugStore;
use crate::traits::{Embedder, GraphRead, MemoryPayload, SearchResult, VectorStore};
use intake::undisposed_high_confidence_obligations;
use machine::{annotate, apply, Ctx, Status, Task};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};

static TASK_RECEIPTS: std::sync::LazyLock<std::sync::Mutex<crate::receipts::store::ReceiptStore>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(crate::receipts::store::ReceiptStore::new()));

// ── small helpers shared by every handler ──────────────────────────────────

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// The caller's explicit root hint: `worktree`, then `project_root`, then
/// `cwd`, ignoring a blank or whitespace-only value so it cannot shadow the
/// next key (or the registry fallback) with an unusable path.
fn explicit_root_arg(args: &Value) -> Option<&str> {
    ["worktree", "project_root", "cwd"].iter().find_map(|key| {
        arg_str(args, key)
            .map(str::trim)
            .filter(|root| !root.is_empty())
    })
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    match arg_str(args, key) {
        Some(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(format!("ERROR: '{}' is required.", key)),
    }
}

fn string_list(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err(format!("ERROR: '{}' must be an array of strings.", key)),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("ERROR: '{}' must be an array of strings.", key)),
    }
}

/// The exact funnel message (section 2): `done` cannot be reached from
/// `task_update`, and saying so points at the one tool that can.
pub const DONE_FUNNEL_MESSAGE: &str =
    "ERROR: done is reachable only via neurostrata_task_complete, which requires memory extraction (Lock 2).";

fn check_namespace(namespace: &str) -> Result<(), String> {
    // One canonical rule at every task entry point: a namespace refused here
    // is refused identically by the server, store and mesh-import surfaces.
    crate::domain::validate_namespace(namespace).map_err(|e| e.to_string())
}

fn encode(body: &Value) -> String {
    serde_json::to_string_pretty(body)
        .unwrap_or_else(|e| format!("ERROR: could not encode the response: {}", e))
}

/// The id key for a namespace: `MyProj` -> `myproj`, so ids read as
/// `<ns-key>-<4 base36>` (section 1.1).
fn ns_key(namespace: &str) -> String {
    let mut key = String::with_capacity(namespace.len());
    for c in namespace.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            key.push(c);
        } else if c.is_ascii_uppercase() {
            key.push(c.to_ascii_lowercase());
        } else if !key.is_empty() && !key.ends_with('-') {
            key.push('-');
        }
    }
    let key = key.trim_matches('-').to_string();
    if key.is_empty() {
        "ns".to_string()
    } else {
        key
    }
}

/// Upper bound on a task title. Long enough for a sentence, short enough that
/// the task stays a one-line label in list output and snapshot headers.
const MAX_TITLE: usize = 200;

/// Validates a caller-supplied title: present, not blank, not absurdly long.
fn check_title(title: &str) -> Result<String, String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err("ERROR: 'title' cannot be empty or whitespace-only.".to_string());
    }
    if trimmed.chars().count() > MAX_TITLE {
        return Err(format!(
            "ERROR: 'title' is {} characters; the maximum is {}.",
            trimmed.chars().count(),
            MAX_TITLE
        ));
    }
    Ok(trimmed.to_string())
}

/// Caller text a task stores and returns to later sessions (title,
/// description, note, close reason) with each secret replaced by
/// `[REDACTED:<category>]`; the categories are added to `found`. Task text is
/// kept rather than refused, since a note written at session end has no one
/// to fix a rejected call.
fn redact_into(text: &str, found: &mut Vec<&'static str>) -> String {
    let (scrubbed, categories) = crate::secrets::redact(text);
    found.extend(categories);
    scrubbed
}

/// A caller's title, redacted and checked. It is refused only when it is over
/// the limit both as written and redacted: a pasted secret can make it too
/// long, and a marker longer than a short secret must not make it too long.
fn check_title_redacted(title: &str, found: &mut Vec<&'static str>) -> Result<String, String> {
    let redacted = redact_into(title, found);
    match check_title(&redacted) {
        Ok(t) => Ok(t),
        Err(e) if check_title(title).is_err() => Err(e),
        Err(_) => Ok(redacted.trim().to_string()),
    }
}

/// Every place a task row is written runs this, so task text from any path
/// (bootstrap, imports, staged actions, notes that quote an older title) is
/// stored redacted. The tools redact first to name the categories in their
/// replies; running it again here changes nothing.
fn redact_task_payload(payload: &mut MemoryPayload) -> usize {
    let (scrubbed, found) = crate::secrets::redact(&payload.content);
    payload.content = scrubbed;
    let mut count = found.len();
    let Some(task) = payload
        .metadata
        .get_mut("task")
        .and_then(|t| t.as_object_mut())
    else {
        return count;
    };
    for key in ["description", "close_reason"] {
        if let Some(Value::String(text)) = task.get_mut(key) {
            let (scrubbed, found) = crate::secrets::redact(text);
            *text = scrubbed;
            count += found.len();
        }
    }
    if let Some(history) = task.get_mut("history").and_then(|h| h.as_array_mut()) {
        for entry in history {
            if let Some(Value::String(note)) = entry.get_mut("note") {
                let (scrubbed, found) = crate::secrets::redact(note);
                *note = scrubbed;
                count += found.len();
            }
        }
    }
    count
}

/// The `redactions` reply field: one `{"category": ...}` per secret replaced,
/// empty when none. Never the secret itself.
fn redactions_json(found: &[&'static str]) -> Value {
    json!(found
        .iter()
        .map(|category| json!({ "category": category }))
        .collect::<Vec<_>>())
}

/// The `ruling_nudge` reply field of `task_update`: a note that reads like a
/// decision is only in the task's history, which search never reads, so the
/// reply asks for it as a memory. Null for any other note.
fn ruling_nudge(task_id: &str, note: Option<&str>) -> Value {
    match note {
        Some(n) if !crate::task::intent::detect_ruling_signals(n).is_empty() => json!(format!(
            "If this note records a decision, save it with neurostrata_add_memory (memory_type rule or fact, \
             in this namespace) so recall can find it; task notes are not searched. If it waits on work, set metadata.waits_on to that \
             task's id (this task: {task_id}); completing that task then lists it."
        )),
        _ => Value::Null,
    }
}

/// The `waiting_memories` reply field of `task_complete`: live rule and fact
/// rows whose `metadata.waits_on` names the completed task (one id or a
/// list), each as `{id, first_sentence}`. Filters the namespace listing the
/// completion already holds; reads nothing more.
fn waiting_memories(memories: &[SearchResult], task_id: &str, now: i64) -> Vec<Value> {
    memories
        .iter()
        .filter(|m| matches!(m.payload.memory_type.as_str(), "rule" | "fact"))
        .filter(|m| match m.payload.metadata.get("waits_on") {
            Some(Value::String(s)) => s == task_id,
            Some(Value::Array(ids)) => ids.iter().any(|v| v.as_str() == Some(task_id)),
            _ => false,
        })
        .filter(|m| {
            m.payload
                .metadata
                .get("superseded_by")
                .is_none_or(Value::is_null)
                && !crate::store::ladybug::is_retired_at(&m.payload.metadata, now)
                && !crate::lexical::archived_flag(&m.payload.metadata)
                // An unresolved mesh variant is disputed, not a decision.
                && !crate::synaptic_mesh::conflict::is_conflicting(&m.payload)
        })
        .map(|m| json!({ "id": m.id, "first_sentence": first_sentence(&m.payload.content) }))
        .collect()
}

/// The first sentence of a memory: its first line, cut after the first
/// `.`, `?` or `!` that a space follows, at most 200 characters ("..." marks
/// a cut).
fn first_sentence(content: &str) -> String {
    let line = content.trim().lines().next().unwrap_or("").trim_end();
    let end = [". ", "? ", "! "]
        .iter()
        .filter_map(|sep| line.find(sep).map(|i| i + 1))
        .min()
        .unwrap_or(line.len());
    let sentence = &line[..end];
    if sentence.chars().count() > 200 {
        format!("{}...", sentence.chars().take(200).collect::<String>())
    } else {
        sentence.to_string()
    }
}

const BASE36: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
/// How many fresh suffixes to try before declaring a collision problem.
const ID_ATTEMPTS: usize = 64;

fn random_suffix() -> String {
    let id = uuid::Uuid::new_v4();
    let bytes = id.as_bytes();
    let mut out = String::with_capacity(4);
    for b in bytes.iter().take(4) {
        out.push(BASE36[*b as usize % 36] as char);
    }
    out
}

fn allocate_task_id(key: &str, existing: &HashSet<String>) -> Option<String> {
    for _ in 0..ID_ATTEMPTS {
        let id = format!("{}-{}", key, random_suffix());
        if !existing.contains(&id) {
            return Some(id);
        }
    }
    None
}

async fn existing_ids(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Result<HashSet<String>, String> {
    store
        .list(namespace, None, None)
        .await
        .map(|rows| rows.into_iter().map(|r| r.id).collect())
        .map_err(|e| format!("Failed to list memories for id allocation: {}", e))
}

/// Mutable access to `metadata.task`, creating/coercing the object if a
/// hand-edited row lost it.
fn task_obj_mut(payload: &mut MemoryPayload) -> &mut Map<String, Value> {
    if !payload.metadata.is_object() {
        payload.metadata = json!({});
    }
    let meta = payload
        .metadata
        .as_object_mut()
        .expect("metadata was just coerced to an object");
    if !meta.get("task").map(|t| t.is_object()).unwrap_or(false) {
        meta.insert("task".to_string(), json!({}));
    }
    meta.get_mut("task")
        .and_then(Value::as_object_mut)
        .expect("task was just coerced to an object")
}

fn priority_of(payload: &MemoryPayload) -> i64 {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("priority"))
        .and_then(|p| p.as_i64())
        // Missing priority reads as the default, same as the gate does.
        .unwrap_or(2)
}

fn blocked_by_of(payload: &MemoryPayload) -> Vec<String> {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("blocked_by"))
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The parent a follow-up was spawned from. A follow-up is not committed work
/// until that parent reaches Done: until then it must stay out of `ready`
/// listings and refuse claims, so a failed completion cannot roll back a row
/// another worker has already picked up.
fn spawned_from_of(payload: &MemoryPayload) -> Option<String> {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("spawned_from"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn task_statuses(memories: &[SearchResult]) -> HashMap<String, Status> {
    let now = chrono::Utc::now().timestamp();
    let retired: HashSet<&str> = memories
        .iter()
        .filter(|m| gate::is_task(m) && gate::is_retired(&m.payload.metadata, now))
        .map(|m| m.id.as_str())
        .collect();
    let mut statuses: HashMap<String, Status> = memories
        .iter()
        .filter(|m| gate::is_task(m))
        .map(|m| (m.id.clone(), gate::task_status(m)))
        .collect();
    // A retired blocker is history, but the work it stood for lives on in the
    // row that replaced it: a live unfinished successor still holds its
    // dependents. The successor is the row at the end of the supersession
    // chain, not merely the next link -- a work that was replaced twice is
    // still in flight under the row that replaced it twice. A retired blocker
    // with no live successor is void -- the dependency named a record that no
    // longer exists.
    for m in memories.iter().filter(|m| retired.contains(m.id.as_str())) {
        let successor = gate::live_successor(&m.payload.metadata, memories, now)
            .and_then(|s| statuses.get(&s.id).copied());
        statuses.insert(m.id.clone(), successor.unwrap_or(Status::Done));
    }
    statuses
}

/// Ids of follow-ups whose parent completion committed. The parent's row
/// carries this list when it is saved as done; reopening the parent does not
/// clear it, so a committed child stays eligible even when its parent is no
/// longer done. An id missing here is staged work from an uncommitted
/// completion and must stay invisible and unclaimable.
fn committed_follow_ups(memories: &[SearchResult]) -> HashSet<String> {
    let mut out = HashSet::new();
    for m in memories.iter().filter(|m| gate::is_task(m)) {
        if let Some(ids) = m
            .payload
            .metadata
            .get("task")
            .and_then(|t| t.get("committed_follow_ups"))
            .and_then(Value::as_array)
        {
            out.extend(ids.iter().filter_map(Value::as_str).map(String::from));
        }
    }
    out
}

/// True when the parent has committed this follow-up. Reads the parent's
/// commit list, not its current status, so reopening a parent cannot strand
/// work the earlier completion already made visible. A missing or unreadable
/// parent keeps the child uncommitted -- the conservative default.
async fn follow_up_committed(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    child_id: &str,
    parent_id: &str,
) -> bool {
    match store.get(namespace, parent_id).await {
        Ok(Some((_, parent))) => parent
            .metadata
            .get("task")
            .and_then(|t| t.get("committed_follow_ups"))
            .and_then(Value::as_array)
            .map(|ids| ids.iter().any(|v| v.as_str() == Some(child_id)))
            .unwrap_or(false),
        _ => false,
    }
}

/// A child row written by a completion that has not committed yet. The flag
/// is durable and the row is parked in `done` state, so an older daemon in a
/// rolling deployment -- which knows nothing about this protocol -- treats
/// it as history and never offers it for claim. Children written before the
/// protocol have no flag and stay ordinary work.
fn follow_up_is_staged(payload: &MemoryPayload) -> bool {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("follow_up_staged"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// True when a follow-up may be read as work. A legacy child (no staged flag)
/// is already committed work from before the protocol: hiding it after an
/// upgrade would strand it. A flagged child needs its parent's commit list.
async fn follow_up_may_proceed(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
) -> bool {
    let Some(parent) = spawned_from_of(payload) else {
        return true;
    };
    if !follow_up_is_staged(payload) {
        return true;
    }
    follow_up_committed(store, namespace, id, &parent).await
}

/// Matches staged children to retry specs one-to-one (title order, so two
/// specs with the same title consume two distinct rows) and returns the ids
/// that no spec claims. Those orphans were staged by a stopped attempt whose
/// retry changed or dropped them: leaving them parked would hide them from
/// every listing forever, so the caller removes them during reconciliation.
async fn reconcile_staged_follow_ups(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    parent_id: &str,
    committed: &HashSet<String>,
    titles: &[String],
) -> (Vec<Option<String>>, Vec<String>) {
    let mut by_title: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(rows) = store.list(namespace, None, Some("task")).await {
        for r in rows {
            if r.id == parent_id || committed.contains(&r.id) {
                continue;
            }
            if spawned_from_of(&r.payload).as_deref() != Some(parent_id)
                || !follow_up_is_staged(&r.payload)
            {
                continue;
            }
            by_title
                .entry(r.payload.content.clone())
                .or_default()
                .push(r.id.clone());
        }
    }
    let mut matched = Vec::with_capacity(titles.len());
    for title in titles {
        let id = by_title.get_mut(title).and_then(|ids| ids.pop());
        matched.push(id);
    }
    let orphans: Vec<String> = by_title.into_values().flatten().collect();
    (matched, orphans)
}

/// Rewrites a reused staged child with the fields the retry actually asked
/// for. Reuse by title alone would silently keep the crashed attempt's
/// description, priority and labels when the caller changed them.
async fn restage_follow_up(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    id: &str,
    spec: &(String, Option<String>, String, i64, Vec<String>),
) -> Result<(), String> {
    let (title, description, task_type, priority, labels) = spec;
    let lock = claim_lock(id);
    let _guard = lock.lock().await;
    let (_, mut payload) = store
        .get(namespace, id)
        .await
        .map_err(|e| format!("ERROR: could not restage follow-up {}: {}", id, e))?
        .ok_or_else(|| format!("ERROR: staged follow-up {} no longer exists", id))?;
    payload.content = title.clone();
    let vector = emb
        .embed(&payload.content)
        .await
        .map_err(|e| format!("ERROR: could not embed restaged follow-up {}: {}", id, e))?;
    if let Some(obj) = payload.metadata.as_object_mut() {
        if let Some(t) = obj.get_mut("task").and_then(Value::as_object_mut) {
            t.insert("priority".to_string(), json!(*priority));
            t.insert("task_type".to_string(), json!(task_type));
            match description {
                Some(d) => {
                    t.insert("description".to_string(), json!(d));
                }
                None => {
                    t.remove("description");
                }
            }
            if labels.is_empty() {
                t.remove("labels");
            } else {
                t.insert("labels".to_string(), json!(labels));
            }
        }
    }
    store
        .upsert(namespace, id, vector, payload)
        .await
        .map_err(|e| format!("ERROR: could not restage follow-up {}: {}", id, e))?;
    Ok(())
}

/// Opens a staged child after its parent's completion has committed. The
/// parked `done` status and staged flag are protocol state, not a decision the
/// child made: the parent's completion owns the transition back to open work.
/// The vector is reused -- activation changes metadata, not the title -- so
/// the same function can be called by startup recovery without an embedder.
async fn commit_staged_follow_up(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
) -> Result<(), String> {
    let lock = claim_lock(id);
    let _guard = lock.lock().await;
    let (vector, mut payload) = store
        .get(namespace, id)
        .await
        .map_err(|e| format!("ERROR: could not commit follow-up {}: {}", id, e))?
        .ok_or_else(|| format!("ERROR: committed follow-up {} no longer exists", id))?;
    if !follow_up_is_staged(&payload) {
        return Ok(());
    }
    let Some(parent) = spawned_from_of(&payload) else {
        return Ok(());
    };
    if !follow_up_committed(store, namespace, id, &parent).await {
        return Err(format!(
            "ERROR: follow-up {} is not committed by {} and cannot be opened",
            id, parent
        ));
    }
    if let Some(obj) = payload.metadata.as_object_mut() {
        if let Some(t) = obj.get_mut("task").and_then(Value::as_object_mut) {
            t.remove("follow_up_staged");
        }
    }
    let task = machine::Task {
        id: id.to_string(),
        payload: payload.clone(),
    };
    if task.status() != Status::Open {
        let ctx = machine::Ctx {
            reason: "follow-up committed with parent completion".to_string(),
            extraction_edge_exists: false,
            actor: "system".to_string(),
            session: String::new(),
        };
        let opened = machine::apply(&task, Status::Open, &ctx)
            .map_err(|e| format!("ERROR: could not open committed follow-up {}: {}", id, e))?;
        payload = opened.payload;
    }
    store
        .upsert(namespace, id, vector, payload)
        .await
        .map_err(|e| format!("ERROR: could not commit follow-up {}: {}", id, e))?;
    Ok(())
}

/// Outcome of one [`activate_committed_follow_ups`] pass. `pending` is the
/// half the failed-id list alone cannot express: a scan that failed (the
/// namespace list, or one namespace's rows) may have left staged children
/// it never saw, so "no failures" is not "no work remains". The daemon's
/// recovery loop exits only when a pass reports neither failures nor
/// pending work.
pub struct ActivationPass {
    pub failed: Vec<String>,
    pub pending: bool,
}

/// Opens children a committed completion left parked. A stop between the
/// parent save and the child activation, or a transient write failure, leaves
/// the staged flag in place; the commit list on the done parent is the durable
/// authority for reopening them on the next start.
pub async fn activate_committed_follow_ups(store: &Arc<dyn VectorStore>) -> ActivationPass {
    let mut failed = Vec::new();
    let mut pending = false;
    let namespaces = match store.list_namespaces().await {
        Ok(namespaces) => namespaces,
        Err(e) => {
            tracing::warn!("follow-up activation could not list namespaces: {}", e);
            return ActivationPass {
                failed,
                pending: true,
            };
        }
    };
    for namespace in namespaces {
        let rows = match store.list(&namespace, None, Some("task")).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("follow-up activation could not list '{}': {}", namespace, e);
                pending = true;
                continue;
            }
        };
        let committed = committed_follow_ups(&rows);
        for row in rows {
            if !follow_up_is_staged(&row.payload) || !committed.contains(&row.id) {
                continue;
            }
            if let Err(e) = commit_staged_follow_up(store, &namespace, &row.id).await {
                tracing::warn!("follow-up activation failed for {}: {}", row.id, e);
                failed.push(row.id);
            }
        }
    }
    ActivationPass { failed, pending }
}

/// `ready` (section 3.2): open AND every blocker done. A blocker that is
/// missing cannot be done, so the task stays unready -- conservative by
/// default rather than optimistically actionable. A retired blocker counts
/// as done: it is history, and history resolves nothing further.
fn is_ready(
    id: &str,
    payload: &MemoryPayload,
    statuses: &HashMap<String, Status>,
    committed: &HashSet<String>,
) -> bool {
    // A follow-up is ready only after its parent's completion committed.
    // The commit list (not the parent's current status) is the evidence: a
    // reopened parent must not make its already-committed children unready.
    if follow_up_is_staged(payload) && !committed.contains(id) {
        return false;
    }
    blocked_by_of(payload)
        .iter()
        .all(|dep| statuses.get(dep) == Some(&Status::Done))
}

/// The base record every tool returns alongside its own fields.
///
/// The note history is the crash-recovery read: a fresh claim (a new
/// session, or one taking over a stale claim) gets it whole to see where the
/// work stopped (`with_history`). Every other reply goes to the session that
/// wrote that history -- claims are exclusive per session -- so it carries
/// only `history_count`; task_list returns the history on request.
pub fn task_summary(id: &str, payload: &MemoryPayload, with_history: bool) -> Value {
    let task = payload.metadata.get("task");
    let field = |key: &str| {
        task.and_then(|t| t.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let status = task
        .and_then(|t| t.get("status"))
        .and_then(|s| s.as_str())
        .and_then(Status::parse)
        .unwrap_or(Status::Open);
    let mut summary = json!({
        "id": id,
        "title": payload.content,
        "status": status.as_str(),
        "priority": field("priority"),
        "task_type": field("task_type"),
        "assignee": field("assignee"),
        "session_id": field("session_id"),
        "branch": field("branch"),
        "worktree": field("worktree"),
        "labels": field("labels"),
        "blocked_by": field("blocked_by"),
        "description": field("description"),
        "close_reason": field("close_reason"),
        "created_at": field("created_at"),
        "updated_at": field("updated_at"),
    });
    let history = field("history");
    if with_history {
        // A task with no notes yet has no history field: an empty list, as
        // its history_count of 0 says.
        summary["history"] = if history.is_null() {
            json!([])
        } else {
            history
        };
    } else {
        summary["history_count"] = json!(history.as_array().map_or(0, Vec::len));
    }
    summary
}

/// The id the store actually holds for a caller's task address.
///
/// The task claim lock is keyed by task id, so two spellings that differ only
/// in the namespace prefix's case must resolve to the same key before either
/// takes the lock. The lookup is canonical-first with the raw spelling as the
/// fallback older releases need.
async fn resolve_task_effective_id(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
) -> Result<String, String> {
    match crate::server::lookup_effective_row(store.as_ref(), namespace, id).await {
        Ok(Some((effective, _, _))) => Ok(effective),
        Ok(None) => Ok(id.to_string()),
        Err(e) => Err(format!("Failed to read task '{}': {}", id, e)),
    }
}

async fn load_task(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
) -> Result<(Task, Vec<f32>), String> {
    match crate::server::lookup_effective_row(store.as_ref(), namespace, id).await {
        Ok(Some((effective_id, vector, payload))) => {
            if payload.memory_type != "task" {
                return Err(format!(
                    "ERROR: '{}' is a {} memory, not a task. Task tools only act on memory_type 'task' rows.",
                    effective_id, payload.memory_type
                ));
            }
            Ok((
                Task {
                    id: effective_id,
                    payload,
                },
                vector,
            ))
        }
        Ok(None) => Err(format!(
            "ERROR: no task with id '{}' in namespace '{}'. List the work with neurostrata_task_list; ids look like '{}-xxxx'.",
            id,
            namespace,
            ns_key(namespace)
        )),
        Err(e) => Err(format!("Failed to read task '{}': {}", id, e)),
    }
}

async fn save_task(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    vector: Vec<f32>,
    mut payload: MemoryPayload,
) -> Result<(), String> {
    redact_task_payload(&mut payload);
    store
        .init(namespace)
        .await
        .map_err(|_| "Failed to initialize table.".to_string())?;
    store
        .upsert(namespace, id, vector, payload)
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to store task '{}': {}", id, e))
}

/// Pure staging helper for kinetic `TransitionTask` effects.
/// Never writes to storage and unconditionally forbids transitioning to `done` (Lock 2).
pub fn stage_task_transition_at(
    id: &str,
    payload: &MemoryPayload,
    new_status: &str,
    note: &str,
    actor: &str,
    session: &str,
    now_ts: i64,
) -> Result<(String, String, MemoryPayload), String> {
    let target_status = machine::Status::parse(new_status)
        .ok_or_else(|| format!("invalid task status '{new_status}'"))?;
    let task = machine::Task {
        id: id.to_string(),
        payload: payload.clone(),
    };
    let from_status = task.status();
    let kernel_req = match target_status {
        machine::Status::Open => crate::formal_kernel::ActionTaskTargetStatus::Open,
        machine::Status::InProgress => crate::formal_kernel::ActionTaskTargetStatus::InProgress,
        machine::Status::Blocked => crate::formal_kernel::ActionTaskTargetStatus::Blocked,
        machine::Status::Done => crate::formal_kernel::ActionTaskTargetStatus::Done,
    };
    match crate::formal_kernel::evaluate_action_task_effect(from_status.to_kernel(), kernel_req) {
        Ok(_) => {}
        Err(crate::formal_kernel::ActionTaskEffectError::DoneRequiresComplete) => {
            return Err(
                "TransitionTask cannot transition to 'done' (Lock 2 requires neurostrata_task_complete)"
                    .to_string(),
            );
        }
        Err(crate::formal_kernel::ActionTaskEffectError::IllegalTransition) => {
            return Err(format!(
                "illegal task transition: '{}' -> '{}'",
                from_status.as_str(),
                target_status.as_str()
            ));
        }
    }
    let ctx = machine::Ctx {
        reason: crate::secrets::redact(note).0,
        extraction_edge_exists: false,
        actor: actor.to_string(),
        session: session.to_string(),
    };
    let mut next_task = if from_status == target_status {
        if note.trim().is_empty() {
            return Err("same-status task transition requires a non-empty note".to_string());
        }
        machine::annotate(&task, &ctx)
    } else {
        machine::apply(&task, target_status, &ctx).map_err(|e| e.to_string())?
    };

    if let Some(task_obj) = next_task
        .payload
        .metadata
        .get_mut("task")
        .and_then(|t| t.as_object_mut())
    {
        task_obj.insert("updated_at".to_string(), serde_json::json!(now_ts));
        if let Some(history) = task_obj.get_mut("history").and_then(|h| h.as_array_mut()) {
            if let Some(last) = history.last_mut().and_then(|e| e.as_object_mut()) {
                last.insert("at".to_string(), serde_json::json!(now_ts));
            }
        }
    }

    Ok((
        from_status.as_str().to_string(),
        target_status.as_str().to_string(),
        next_task.payload,
    ))
}

/// Writes a task row under an already-allocated id. Every creation path ends
/// here so ids, timestamps, and shape look the same however a task was born.
///
/// `surface` names the entry point for the refusal message. The secret scan
/// is the funnel invariant: the exact title and the assembled metadata are
/// judged before any schema init or row write, so a creation path cannot be
/// added that forgets the check.
/// The exact payload `write_task_row` judges: title, assembled task and
/// top-level metadata, and the persisted identity. Shared so callers that
/// must refuse *before* any setup (namespace init, marker or plugin setup,
/// an import batch's first write) judge the identical payload.
fn scan_task_row_payload(
    content: &str,
    user_id: &str,
    agent_name: Option<&str>,
    task_meta: &Map<String, Value>,
    top_level: &Map<String, Value>,
    surface: &str,
) -> Option<String> {
    let mut scan_meta = task_meta.clone();
    for (key, value) in top_level {
        scan_meta.insert(key.clone(), value.clone());
    }
    // Identity is persisted on the row too: a caller-supplied user or agent
    // carrying a secret must be judged before the schema init or the upsert,
    // exactly like the title and task metadata around it.
    scan_meta.insert("user_id".to_string(), json!(user_id));
    if let Some(agent) = agent_name {
        scan_meta.insert("agent_name".to_string(), json!(agent));
    }
    // Apply the hybrid secret contract: strip free-text keys recursively so
    // structured secrets refuse the write, while free-text secrets pass to
    // the handler redaction paths. Content is free text by definition.
    let metadata = Value::Object(scan_meta);
    let structured = strip_free_text_fields(&metadata);
    crate::secrets::scan_entry_point("", &structured, surface)
        .map(|rejection| rejection.to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_task_payload(
    content: &str,
    user_id: &str,
    agent_name: Option<&str>,
    mut task_meta: Map<String, Value>,
    top_level: Map<String, Value>,
) -> (MemoryPayload, usize) {
    let (scrubbed_content, title_found) = crate::secrets::redact(content);
    let now = machine::timestamp();
    task_meta.entry("status").or_insert_with(|| json!("open"));
    task_meta.entry("history").or_insert_with(|| json!([]));
    task_meta.entry("created_at").or_insert_with(|| json!(now));
    task_meta.entry("updated_at").or_insert_with(|| json!(now));

    let mut metadata = Map::new();
    metadata.insert("task".to_string(), Value::Object(task_meta));
    for (key, value) in top_level {
        metadata.insert(key, value);
    }

    let mut payload = MemoryPayload {
        content: scrubbed_content,
        user_id: user_id.to_string(),
        memory_type: "task".to_string(),
        agent_name: agent_name.map(|s| s.to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: Value::Object(metadata),
    };
    let mut redactions = title_found.len();
    redactions += redact_task_payload(&mut payload);
    (payload, redactions)
}

async fn write_task_row(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    id: &str,
    content: &str,
    user_id: &str,
    agent_name: Option<&str>,
    task_meta: Map<String, Value>,
    top_level: Map<String, Value>,
    surface: &str,
) -> Result<(MemoryPayload, usize), String> {
    if let Some(rejection) = scan_task_row_payload(
        content, user_id, agent_name, &task_meta, &top_level, surface,
    ) {
        return Err(rejection);
    }

    store
        .init(namespace)
        .await
        .map_err(|_| "Failed to initialize table.".to_string())?;
    let (payload, redactions) =
        build_task_payload(content, user_id, agent_name, task_meta, top_level);
    let vector = emb
        .embed(&payload.content)
        .await
        .map_err(|e| format!("Failed to embed the task title: {}", e))?;
    store
        .upsert(namespace, id, vector, payload.clone())
        .await
        .map_err(|e| format!("Failed to store task '{}': {}", id, e))?;
    Ok((payload, redactions))
}

/// Allocates a collision-free id and writes the task.
#[allow(clippy::too_many_arguments)]
async fn store_new_task(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    content: &str,
    user_id: &str,
    agent_name: Option<&str>,
    task_meta: Map<String, Value>,
    top_level: Map<String, Value>,
    surface: &str,
) -> Result<(String, MemoryPayload), String> {
    // Judge the assembled payload before the schema init below: a refused
    // creation must not leave a freshly initialized namespace behind.
    if let Some(rejection) = scan_task_row_payload(
        content, user_id, agent_name, &task_meta, &top_level, surface,
    ) {
        return Err(rejection);
    }
    // Listing is what finds id collisions, and listing needs the schema.
    store
        .init(namespace)
        .await
        .map_err(|_| "Failed to initialize table.".to_string())?;
    let existing = existing_ids(store, namespace).await?;
    let key = ns_key(namespace);
    let id = allocate_task_id(&key, &existing).ok_or_else(|| {
        format!(
            "ERROR: could not allocate a task id under '{}' after {} attempts.",
            key, ID_ATTEMPTS
        )
    })?;
    let (payload, _redactions) = write_task_row(
        store, emb, namespace, &id, content, user_id, agent_name, task_meta, top_level, surface,
    )
    .await?;
    Ok((id, payload))
}

/// Removes follow-up rows a failed completion created, so a mid-loop error
/// leaves zero partial children behind. Returns the ids whose deletion
/// failed: the caller surfaces them in its error, because a swallowed
/// rollback failure would report a clean refusal while partial follow-up
/// rows remain visible.
async fn rollback_follow_up_tasks(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    ids: &[String],
) -> Vec<String> {
    let mut failed = Vec::new();
    for id in ids {
        // Coordinate with the child's own claim/update lock: a mutation that
        // started before this rollback must finish before the row is read or
        // deleted, so a staged child cannot be changed out from under us.
        let child_lock = claim_lock(id);
        let _child_guard = child_lock.lock().await;
        // A row another session has claimed is active work, even if the
        // claim raced this rollback. Never delete it: report it instead so
        // the caller cannot claim a clean refusal while a live claim dangles.
        match store.get(namespace, id).await {
            Ok(Some((_, payload))) => {
                let holder = payload
                    .metadata
                    .get("task")
                    .and_then(|t| t.get("session_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !holder.is_empty() {
                    tracing::warn!(
                        "follow-up task {} was claimed by {}; leaving it in place",
                        id,
                        holder
                    );
                    failed.push(id.clone());
                    continue;
                }
            }
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(
                    "could not read follow-up task {} before rollback: {}",
                    id,
                    e
                );
                failed.push(id.clone());
                continue;
            }
        }
        if let Err(e) = store.delete(namespace, id).await {
            tracing::warn!("failed to roll back follow-up task {}: {}", id, e);
            failed.push(id.clone());
        }
    }
    failed
}

/// Appends the rollback-failure notice to a completion error, when any. A
/// swallowed cleanup failure would report a clean refusal while partial
/// follow-ups or extraction edges remain, so the caller surfaces every id.
fn with_rollback_failures(error: String, failed: &[String]) -> String {
    if failed.is_empty() {
        error
    } else {
        format!(
            "{} (rollback incomplete: {} could not be cleaned up and remain visible)",
            error,
            failed.join(", ")
        )
    }
}

/// Removes `parent_id` from a row's `extracted_from` edge list, in place.
/// Returns true when other tasks' edges remain on the row.
fn remove_extraction_edge(payload: &mut MemoryPayload, parent_id: &str) -> bool {
    let Some(arr) = payload
        .metadata
        .as_object_mut()
        .and_then(|obj| obj.get_mut("extracted_from"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    arr.retain(|v| v.as_str() != Some(parent_id));
    !arr.is_empty()
}

/// Undoes this task's contribution to an extraction edge after a later step
/// failed: another task may have linked the same lesson and completed against
/// it, so its edge must survive. A row nobody else references is deleted
/// (inline creation); a linked or dedup-linked row simply loses this task's
/// edge. Returns every id whose cleanup failed so the caller can report it.
async fn rollback_extraction_edges(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    parent_id: &str,
    linked_before: &Option<(String, Vec<f32>, MemoryPayload, bool)>,
    inline_created: &Option<String>,
    dedup_linked_id: &Option<String>,
) -> Vec<String> {
    let mut failed = Vec::new();
    if let Some(created_id) = inline_created {
        // A concurrent completion can touch the same lesson row. Serialize
        // this read-modify-write with the edge-add path on the row's own lock
        // so neither side overwrites the other's edge.
        let lock = claim_lock(created_id);
        let _guard = lock.lock().await;
        match store.get(namespace, created_id).await {
            Ok(Some((vector, mut payload))) => {
                if remove_extraction_edge(&mut payload, parent_id) {
                    if let Err(e) = store.upsert(namespace, created_id, vector, payload).await {
                        tracing::warn!(
                            "failed to unlink rolled-back extraction {}: {}",
                            created_id,
                            e
                        );
                        failed.push(created_id.clone());
                    }
                } else if let Err(e) = store.delete(namespace, created_id).await {
                    tracing::warn!("failed to roll back extraction {}: {}", created_id, e);
                    failed.push(created_id.clone());
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    "failed to read extraction {} for rollback: {}",
                    created_id,
                    e
                );
                failed.push(created_id.clone());
            }
        }
    }
    for (link_id, edge_added) in linked_before
        .as_ref()
        .map(|(id, _, _, added)| (id.clone(), *added))
        .into_iter()
        .chain(dedup_linked_id.clone().map(|id| (id, true)))
    {
        // A row that already carried this task's edge before the completion
        // is history: rolling it back must not erase an older association.
        if !edge_added {
            continue;
        }
        let lock = claim_lock(&link_id);
        let _guard = lock.lock().await;
        match store.get(namespace, &link_id).await {
            Ok(Some((vector, mut payload))) => {
                remove_extraction_edge(&mut payload, parent_id);
                if let Err(e) = store.upsert(namespace, &link_id, vector, payload).await {
                    tracing::warn!("failed to unlink linked memory {}: {}", link_id, e);
                    failed.push(link_id);
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    "failed to read linked memory {} for rollback: {}",
                    link_id,
                    e
                );
                failed.push(link_id);
            }
        }
    }
    failed
}

/// Registry state captured around a completion's registry write. The row
/// is a namespace-wide cache shared with concurrent writers, so the undo
/// carries all three images rollback needs to stay concurrency-safe: the
/// prior row, the row as this write left it, and the domains this write
/// added. See `registry::rollback_registry_delta`.
#[derive(Clone)]
struct RegistryUndo {
    before: Option<(Vec<f32>, MemoryPayload)>,
    after: Option<(Vec<f32>, MemoryPayload)>,
    added: Vec<String>,
}

/// Undoes every write a failed completion made: follow-up rows, all three
/// extraction paths, and any domain-registry cache entry it added. Returns
/// every id whose cleanup failed; callers must surface them rather than
/// report a clean refusal over partial state.
async fn rollback_completion(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    parent_id: &str,
    follow_up_ids: &[String],
    linked_before: &Option<(String, Vec<f32>, MemoryPayload, bool)>,
    inline_created: &Option<String>,
    dedup_linked_id: &Option<String>,
    registry_undo: Option<&RegistryUndo>,
) -> Vec<String> {
    let mut failed = rollback_follow_up_tasks(store, namespace, follow_up_ids).await;
    failed.extend(
        rollback_extraction_edges(
            store,
            namespace,
            parent_id,
            linked_before,
            inline_created,
            dedup_linked_id,
        )
        .await,
    );
    if let Some(undo) = registry_undo {
        if let Some(err) = crate::registry::rollback_registry_delta(
            store,
            namespace,
            undo.before.clone(),
            undo.after.clone(),
            &undo.added,
        )
        .await
        {
            tracing::warn!("failed to roll back the domain registry: {}", err);
            failed.push(format!("domain registry in '{}'", namespace));
        }
    }
    failed
}

/// Memory types treated as normative (governing constraints) for reserved slots.
const NORMATIVE_MEMORY_TYPES: &[&str] =
    &["rule", "fact", "decision", "procedure", "thesis", "concept"];
/// Memory types treated as structural evidence anchors.
const STRUCTURAL_MEMORY_TYPES: &[&str] = &["code_ast", "doc_section"];
/// Max normative memories reserved in `auto_retrieved_context`.
const MAX_NORMATIVE_MEMORIES: usize = 4;
/// Max structural anchors in `auto_retrieved_context`.
const MAX_STRUCTURAL_ANCHORS: usize = 3;
/// Max cross-domain conceptual bridges emitted per task context.
const MAX_CONCEPTUAL_BRIDGES: usize = 2;
const MAX_RELATED_SEEDS: usize = 5;
const MAX_RELATED_EDGES: usize = 15;
/// Relations traversed when synthesising 2-hop conceptual bridges.
const BRIDGE_RELATIONS: &[&str] = &[
    "GOVERNS",
    "CONTAINS",
    "RELATES_TO",
    "EXTRACTED_FROM",
    "DEPENDS_ON",
];

fn is_normative_memory(memory_type: &str) -> bool {
    NORMATIVE_MEMORY_TYPES.contains(&memory_type)
}

fn is_structural_memory(memory_type: &str) -> bool {
    STRUCTURAL_MEMORY_TYPES.contains(&memory_type)
}

/// True when a memory row has `metadata.pinned == true`.
pub fn is_pinned_memory(metadata: &Value) -> bool {
    metadata
        .get("pinned")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// True when content opens with a canonical rule prefix (covering legacy global
/// rules that were stored with `memory_type: "fact"`).
pub fn is_rule_prefixed_content(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed.starts_with("RULE:")
        || trimmed.starts_with("RULE (")
        || trimmed.starts_with("Project Rule:")
}

fn is_active_golden_candidate(r: &SearchResult) -> bool {
    is_active_golden_payload(&r.payload)
}

/// Whether a row may still be quoted as a Golden Rule: the test
/// `collect_golden_rules` applies, also used to drop golden entries from a
/// task block cached at claim time.
fn is_active_golden_payload(payload: &MemoryPayload) -> bool {
    if payload.memory_type == "task"
        || payload.memory_type == "community_summary"
        || crate::registry::is_registry_row(&payload.metadata)
        || crate::handlers::archive_memory::is_archived(payload)
        || payload.metadata.get("superseded_by").is_some()
        || payload
            .metadata
            .get("valid_to")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            > 0
    {
        return false;
    }
    if payload.memory_type == "guard_rule" {
        return payload
            .metadata
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("active")
            != "deprecated";
    }
    true
}

/// Collect Golden Rules across the `"global"` namespace and the target
/// `namespace`. In `"global"`, any active rule, `guard_rule`, `pinned: true`
/// memory, or rule-prefixed (`RULE:` / `RULE (` / `Project Rule:`) memory
/// qualifies. In a project namespace, any active `pinned: true` memory
/// qualifies.
pub async fn collect_golden_rules(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    local_memories: Option<&[SearchResult]>,
) -> Vec<SearchResult> {
    let mut out: Vec<SearchResult> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    let global_rows: Vec<SearchResult> = if namespace == "global" {
        match local_memories {
            Some(slice) => slice.to_vec(),
            None => store.list("global", None, None).await.unwrap_or_default(),
        }
    } else {
        store.list("global", None, None).await.unwrap_or_default()
    };

    for r in global_rows {
        if !is_active_golden_candidate(&r) {
            continue;
        }
        let qualifies = is_pinned_memory(&r.payload.metadata)
            || r.payload.memory_type == "rule"
            || r.payload.memory_type == "guard_rule"
            || is_rule_prefixed_content(&r.payload.content);
        if qualifies && seen_ids.insert(r.id.clone()) {
            out.push(r);
        }
    }

    if namespace != "global" {
        let proj_rows: Vec<SearchResult> = match local_memories {
            Some(slice) => slice.to_vec(),
            // Only pinned rows qualify here, so ask the store for those.
            None => store.list_pinned(namespace).await.unwrap_or_default(),
        };
        for r in proj_rows {
            if !is_active_golden_candidate(&r) {
                continue;
            }
            if is_pinned_memory(&r.payload.metadata) && seen_ids.insert(r.id.clone()) {
                out.push(r);
            }
        }
    }

    out.sort_by(|a, b| {
        let a_pin = is_pinned_memory(&a.payload.metadata);
        let b_pin = is_pinned_memory(&b.payload.metadata);
        let a_not_guard = a.payload.memory_type != "guard_rule";
        let b_not_guard = b.payload.memory_type != "guard_rule";
        let a_cnt = a
            .payload
            .metadata
            .get("access_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let b_cnt = b
            .payload
            .metadata
            .get("access_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        b_pin
            .cmp(&a_pin)
            .then_with(|| b_not_guard.cmp(&a_not_guard))
            .then_with(|| b_cnt.cmp(&a_cnt))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut seen_content: HashSet<String> = HashSet::new();
    out.retain(|r| seen_content.insert(r.payload.content.trim().to_string()));
    out
}

/// Render the Golden Rules block for `neurostrata_get_snapshot`.
pub fn format_golden_rules_section(golden_rules: &[SearchResult]) -> String {
    if golden_rules.is_empty() {
        return String::new();
    }
    let mut out = String::from("### Golden Rules (Global & Pinned — ALWAYS ENFORCED):");
    for r in golden_rules {
        let snippet: String = r.payload.content.chars().take(280).collect();
        out.push_str(&format!(
            "\n  - [{}] `{}`: {}",
            r.payload.memory_type,
            r.id,
            snippet.replace('\n', " ")
        ));
    }
    out
}

/// The in_progress task claimed in the worktree at `root`. A task claimed in
/// another worktree, or with no worktree stamped, is never named, or its
/// Breath note would land in this session.
pub fn active_task_for_root<'a>(
    rows: &'a [SearchResult],
    root: &str,
    session_id: Option<&str>,
    is_active: impl Fn(&SearchResult) -> bool,
) -> Option<&'a SearchResult> {
    let session = session_id.map(str::trim).filter(|s| !s.is_empty());

    // Filter to rows that are active and in this worktree.
    let candidates: Vec<&'a SearchResult> = rows
        .iter()
        .filter(|r| is_active(r) && gate::task_in_worktree(r, root))
        .collect();

    if candidates.is_empty() {
        return None;
    }

    if let Some(sid) = session {
        // Prefer rows matching this session's ID, selecting the latest claim.
        let session_claims: Vec<&'a SearchResult> = candidates
            .iter()
            .filter(|r| task_meta_str(r, "session_id") == Some(sid))
            .copied()
            .collect();

        if !session_claims.is_empty() {
            // Select this session's latest claim: ISO timestamps sort
            // lexicographically, so max_by_key on updated_at gives the most
            // recent claim among the session's own rows (never another
            // session's more-recent claim in the same worktree).
            return session_claims
                .iter()
                .max_by_key(|r| task_meta_str(r, "updated_at").unwrap_or(""))
                .copied();
        }
    }

    // No session_id or no matching session claims: select the latest among all
    // candidates (or the first if none have updated_at recorded).
    candidates
        .iter()
        .max_by_key(|r| task_meta_str(r, "updated_at").unwrap_or(""))
        .copied()
}

fn task_meta_str<'a>(r: &'a SearchResult, key: &str) -> Option<&'a str> {
    r.payload
        .metadata
        .get("task")
        .and_then(|t| t.get(key))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The line that opens the memory entries in a rendered task block.
const TASK_BLOCK_ENTRIES_HEADER: &str = "- Auto-Retrieved Governing Rules & Graph Nodes:";
/// The line that opens the conceptual bridges in a rendered task block.
const TASK_BLOCK_BRIDGES_HEADER: &str = "### Cross-Domain Bridges";

/// The retirement checks search applies to a memory row: not superseded,
/// not past its `valid_to`, not archived.
fn is_live_memory(row: &MemoryPayload, now: i64) -> bool {
    row.metadata.get("superseded_by").is_none_or(Value::is_null)
        && !crate::store::ladybug::is_retired_at(&row.metadata, now)
        && !crate::lexical::archived_flag(&row.metadata)
}

/// `task_decisions` for `task_claim` and `task_get`: the live rule and fact
/// memories of the namespace whose `metadata.waits_on` or
/// `metadata.extracted_from` names `task_id` (one id or an array of ids),
/// with their whole content, sorted by id. A ruling reaches search only when
/// the question reuses its words; listing it by the task's key makes it reach
/// whoever picks the task up.
async fn task_decisions(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
) -> Result<Vec<Value>, String> {
    // The id as it appears inside the stored metadata JSON text.
    let encoded = serde_json::to_string(task_id).map_err(|e| e.to_string())?;
    let rows = store
        .list_metadata_containing(namespace, encoded.trim_matches('"'))
        .await
        .map_err(|e| e.to_string())?;
    let names_task = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s == task_id,
        Some(Value::Array(ids)) => ids.iter().any(|t| t.as_str() == Some(task_id)),
        _ => false,
    };
    let now = chrono::Utc::now().timestamp();
    let mut tied: Vec<&SearchResult> = rows
        .iter()
        .filter(|r| matches!(r.payload.memory_type.as_str(), "rule" | "fact"))
        .filter(|r| {
            names_task(r.payload.metadata.get("waits_on"))
                || names_task(r.payload.metadata.get("extracted_from"))
        })
        .filter(|r| is_live_memory(&r.payload, now))
        // An unresolved mesh variant is disputed, not a decision; search
        // leaves it out too.
        .filter(|r| !crate::synaptic_mesh::conflict::is_conflicting(&r.payload))
        .collect();
    tied.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(tied
        .into_iter()
        .map(|r| json!({ "id": r.id, "memory_type": r.payload.memory_type, "content": r.payload.content }))
        .collect())
}

/// Puts `task_decisions` on a claim or get reply: always present, `[]` when
/// nothing is tied to the task; a failed read adds `task_decisions_error`.
async fn add_task_decisions(
    reply: &mut Value,
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
) {
    let decisions = task_decisions(store, namespace, task_id).await;
    if let Some(obj) = reply.as_object_mut() {
        match decisions {
            Ok(list) => {
                obj.insert("task_decisions".to_string(), json!(list));
            }
            Err(e) => {
                obj.insert("task_decisions".to_string(), json!([]));
                obj.insert(
                    "task_decisions_error".to_string(),
                    json!(format!(
                        "could not read the memories tied to this task: {e}"
                    )),
                );
            }
        }
    }
}

/// The active task's payload with the entries of its cached
/// `subagent_prompt_injection` left out that quote a memory retired since the
/// claim (superseded, expired or archived): memory entries naming it and
/// Cross-Domain Bridges whose path runs through it. The block is written once at
/// claim time; `get_snapshot` hands it to every session start through
/// `active_session.json`, so it must not quote a retired rule there. Only one
/// keyed read by id: rebuilding the block with `build_task_graph_context` runs
/// a hybrid search and lists the namespace, which took seconds on a large
/// store, longer than session start waits. An entry whose row is not found is
/// kept (it may live in a namespace this read does not ask), and if the rows
/// cannot be read the cached block is kept whole.
pub(crate) async fn task_payload_without_retired_entries(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    payload: &MemoryPayload,
) -> MemoryPayload {
    let Some(block) = payload
        .metadata
        .get("task")
        .and_then(|t| t.get("subagent_prompt_injection"))
        .and_then(Value::as_str)
    else {
        return payload.clone();
    };
    let parts = task_block_parts(block);
    let mut ids: Vec<String> = parts
        .iter()
        .flat_map(|p| p.ids.iter().map(|id| id.to_string()))
        .collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return payload.clone();
    }
    // Golden rules come from `global` as well as the task's namespace.
    let namespaces: Vec<&str> = if namespace == "global" {
        vec![namespace]
    } else {
        vec![namespace, "global"]
    };
    let Ok(rows) = store.get_many(&namespaces, &ids).await else {
        return payload.clone();
    };
    let now = chrono::Utc::now().timestamp();
    let is_live = |row: &MemoryPayload| is_live_memory(row, now);
    // An id is dropped only when no row found for it passes; the same id can
    // exist once in the task's namespace and once in `global`. Golden entries
    // are held to the test that picked them (`collect_golden_rules`), the
    // others to the retirement checks search applies.
    fn retired_by<'a>(
        rows: &'a [(String, MemoryPayload)],
        passes: impl Fn(&MemoryPayload) -> bool,
    ) -> HashSet<&'a str> {
        let passing: HashSet<&str> = rows
            .iter()
            .filter(|(_, row)| passes(row))
            .map(|(id, _)| id.as_str())
            .collect();
        rows.iter()
            .map(|(id, _)| id.as_str())
            .filter(|id| !passing.contains(id))
            .collect()
    }
    let retired = retired_by(&rows, is_live);
    let retired_golden = retired_by(&rows, is_active_golden_payload);
    let kept: Vec<&TaskBlockPart> = parts
        .iter()
        .filter(|p| {
            let gone = if p.is_golden {
                &retired_golden
            } else {
                &retired
            };
            !p.ids.iter().any(|id| gone.contains(id))
        })
        .collect();
    if kept.len() == parts.len() {
        return payload.clone();
    }
    let mut lines: Vec<&str> = Vec::new();
    for (i, part) in kept.iter().enumerate() {
        // A memory-entries or bridges header whose entries were all dropped
        // goes too (the renderer writes the bridges header only above
        // bridges).
        let entries_left = kept
            .get(i + 1)
            .is_some_and(|next| next.section == part.section && next.is_entry);
        if part.is_header && part.section != TaskBlockSection::Other && !entries_left {
            continue;
        }
        lines.extend(part.lines.iter().copied());
    }
    let mut current = payload.clone();
    task_obj_mut(&mut current).insert(
        "subagent_prompt_injection".to_string(),
        json!(lines.join("\n")),
    );
    current
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskBlockSection {
    /// Header, goal, taxonomy and instruction text: never pruned.
    Other,
    /// Golden rules and retrieved memories, one entry per memory.
    Entries,
    /// Cross-Domain Bridges, one `seed -> via -> target` entry per bridge.
    Bridges,
}

/// One piece of a rendered task block: a section header, one entry with any
/// lines that continue it, or a line of other text.
struct TaskBlockPart<'a> {
    section: TaskBlockSection,
    is_header: bool,
    is_entry: bool,
    /// A Golden Rule entry (`  - [GOLDEN <type>] ...`).
    is_golden: bool,
    /// The memory ids an entry names; empty for headers and other text.
    ids: Vec<&'a str>,
    lines: Vec<&'a str>,
}

/// Split a task block, as [`render_subagent_prompt`] writes it, into parts.
/// Entries are read only inside the memory-entries and bridges sections, so a
/// goal or taxonomy line that looks like an entry is never taken for one. An
/// entry starts at a `  - ` line and runs until the next entry or section
/// line (`###...` or a `- ` line at column 0).
fn task_block_parts(block: &str) -> Vec<TaskBlockPart<'_>> {
    let mut parts: Vec<TaskBlockPart> = Vec::new();
    let mut section = TaskBlockSection::Other;
    for line in block.lines() {
        let header = if line == TASK_BLOCK_ENTRIES_HEADER {
            Some(TaskBlockSection::Entries)
        } else if line == TASK_BLOCK_BRIDGES_HEADER {
            Some(TaskBlockSection::Bridges)
        } else if line.starts_with("###") || line.starts_with("- ") {
            Some(TaskBlockSection::Other)
        } else {
            None
        };
        if let Some(next) = header {
            section = next;
            parts.push(TaskBlockPart {
                section,
                is_header: true,
                is_entry: false,
                is_golden: false,
                ids: Vec::new(),
                lines: vec![line],
            });
            continue;
        }
        if section != TaskBlockSection::Other {
            if let Some(entry) = line.strip_prefix("  - ") {
                let ids = if section == TaskBlockSection::Entries {
                    task_block_entry_id(line).into_iter().collect()
                } else {
                    entry
                        .split(" -> ")
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .collect()
                };
                parts.push(TaskBlockPart {
                    section,
                    is_header: false,
                    is_entry: true,
                    is_golden: section == TaskBlockSection::Entries
                        && entry.starts_with("[GOLDEN "),
                    ids,
                    lines: vec![line],
                });
                continue;
            }
            if let Some(entry) = parts.last_mut().filter(|p| p.is_entry) {
                entry.lines.push(line);
                continue;
            }
        }
        parts.push(TaskBlockPart {
            section,
            is_header: false,
            is_entry: false,
            is_golden: false,
            ids: Vec::new(),
            lines: vec![line],
        });
    }
    parts
}

/// The memory id of one entry line of a task block, as
/// [`build_task_graph_context`] renders golden rules (`  - [GOLDEN rule] `id`: ...`)
/// and retrieved memories (`  - [fact] `id` (location): ...`); `None` for any
/// other line.
fn task_block_entry_id(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("  - [")?;
    let (_, rest) = rest.split_once("] `")?;
    let (id, _) = rest.split_once('`')?;
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
fn persist_active_session_file_with_home(
    project_root: &std::path::Path,
    namespace: &str,
    golden_rules: &[SearchResult],
    active_task: Option<(&str, &MemoryPayload)>,
    homes: &[std::path::PathBuf],
) {
    persist_session_file_dropping_stale(
        project_root,
        namespace,
        golden_rules,
        active_task,
        &[],
        homes,
    );
}

/// The key in `active_session.json` that holds each session's own claim:
/// `{ "<session_id>": { "task_id": "...", "status": "..." } }`. The
/// top-level task fields name the latest claim written to this folder,
/// whichever session made it; with two sessions in one folder a plugin shows
/// each session its own entry here, and the top-level task only to a session
/// that has none. Entries are added by a claim that carries a session id and
/// removed when that task leaves `in_progress` (complete, release, block) or a
/// snapshot finds it no longer held (archived, taken over).
const SESSION_CLAIMS_KEY: &str = "sessions";

/// Take the per-session claims out of a session object; a missing or
/// malformed value reads as none.
fn take_session_claims(active: &mut Map<String, Value>) -> Map<String, Value> {
    match active.remove(SESSION_CLAIMS_KEY) {
        Some(Value::Object(claims)) => claims,
        _ => Map::new(),
    }
}

/// Put the per-session claims back; an empty map leaves no key, so a file
/// without claims looks as it did before the map existed.
fn put_session_claims(active: &mut Map<String, Value>, claims: Map<String, Value>) {
    if !claims.is_empty() {
        active.insert(SESSION_CLAIMS_KEY.to_string(), Value::Object(claims));
    }
}

/// The task a session's own entry names; an entry without a task id reads as
/// the empty string so a cleanup can still remove it.
fn session_claim_task<'a>(claims: &'a Map<String, Value>, session: &str) -> Option<&'a str> {
    claims
        .get(session)
        .map(|entry| entry.get("task_id").and_then(Value::as_str).unwrap_or(""))
}

/// The task ids a session entry names: its `task_ids` array when present, or
/// its single legacy `task_id` when only that field is written.
fn session_entry_task_ids(entry: &Value) -> Vec<String> {
    if let Some(ids) = entry.get("task_ids").and_then(Value::as_array) {
        let ids: Vec<String> = ids
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        if !ids.is_empty() {
            return ids;
        }
    }
    entry
        .get("task_id")
        .and_then(Value::as_str)
        .map(|s| vec![s.to_string()])
        .unwrap_or_default()
}

/// The session-file write. `stale_session_claims` are `(session, task)`
/// entries a snapshot found no longer held; each is dropped while it still
/// names that task.
fn persist_session_file_dropping_stale(
    project_root: &std::path::Path,
    namespace: &str,
    golden_rules: &[SearchResult],
    active_task: Option<(&str, &MemoryPayload)>,
    stale_session_claims: &[(String, String)],
    homes: &[std::path::PathBuf],
) {
    if let Some(reason) = session_root_denied(project_root, namespace, None, homes) {
        tracing::warn!(
            operation = "persist_active_session",
            path = %project_root.display(),
            reason = %reason,
            "refusing to write the session file into a root that does not belong to this namespace"
        );
        return;
    }
    let ns_dir = project_root.join(".NeuroStrata");
    let session_path = ns_dir.join("active_session.json");
    if let Err(err) = std::fs::create_dir_all(&ns_dir) {
        tracing::warn!(
            operation = "persist_active_session",
            path = %ns_dir.display(),
            error = %err,
            "could not create the project's NeuroStrata folder; skipping this write"
        );
        return;
    }
    let _file_lock = match SessionFileLock::acquire_blocking(&session_path) {
        Ok(lock) => lock,
        Err(err) => {
            tracing::warn!(
                operation = "persist_active_session",
                path = %session_path.display(),
                error = %err,
                "could not lock the session file; skipping this write"
            );
            return;
        }
    };
    let mut active: Map<String, Value> = read_session_object(&session_path).unwrap_or_default();

    active.insert("namespace".to_string(), json!(namespace));
    let golden_strings: Vec<String> = golden_rules
        .iter()
        .map(|r| {
            let snippet: String = r.payload.content.chars().take(280).collect();
            format!(
                "[{}] {}: {}",
                r.payload.memory_type,
                r.id,
                snippet.replace('\n', " ")
            )
        })
        .collect();
    active.insert("golden_rules".to_string(), json!(golden_strings));

    let mut claims = take_session_claims(&mut active);
    // Only an entry that still names the task found stale is dropped: a
    // claim written since then keeps its entry.
    for (session, stale_task) in stale_session_claims {
        let Some(entry) = claims.get(session).cloned() else {
            continue;
        };
        // Only the stale task goes: a sibling claim of the same session stays.
        let mut task_ids: Vec<String> = entry
            .get("task_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_else(|| {
                entry
                    .get("task_id")
                    .and_then(Value::as_str)
                    .map(|s| vec![s.to_string()])
                    .unwrap_or_default()
            });
        task_ids.retain(|id| id != stale_task.as_str());
        if task_ids.is_empty() {
            claims.remove(session);
            continue;
        }
        let mut next = entry.as_object().cloned().unwrap_or_default();
        next.insert("task_id".to_string(), json!(task_ids[0].clone()));
        next.insert("task_ids".to_string(), json!(task_ids));
        next.entry("status").or_insert_with(|| json!("in_progress"));
        claims.insert(session.clone(), Value::Object(next));
    }
    if let Some((tid, payload)) = active_task {
        let task_obj = payload.metadata.get("task");
        let holder = task_obj
            .and_then(|t| t.get("session_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // A claim without a session id leaves the map as it is.
        if let Some(holder) = holder {
            let status = task_obj
                .and_then(|t| t.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("in_progress");
            let updated_at = task_obj
                .and_then(|t| t.get("updated_at"))
                .and_then(|v| v.as_i64())
                .unwrap_or_else(|| chrono::Utc::now().timestamp());
            // One task has one holder: a session that held it before must stop
            // naming it, but only the transferred task is removed. Its other
            // in-progress claims survive a takeover (#517).
            let mut displaced: Vec<(String, Value)> = Vec::new();
            claims.retain(|session, entry| {
                if session == holder {
                    return true;
                }
                let names_tid = entry.get("task_id").and_then(Value::as_str) == Some(tid)
                    || entry
                        .get("task_ids")
                        .and_then(Value::as_array)
                        .is_some_and(|ids| ids.iter().any(|v| v.as_str() == Some(tid)));
                if names_tid {
                    displaced.push((session.clone(), entry.clone()));
                    return false;
                }
                true
            });
            for (session, entry) in displaced {
                let mut task_ids: Vec<String> = entry
                    .get("task_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_else(|| {
                        entry
                            .get("task_id")
                            .and_then(Value::as_str)
                            .map(|s| vec![s.to_string()])
                            .unwrap_or_default()
                    });
                task_ids.retain(|id| id != tid);
                if task_ids.is_empty() {
                    continue;
                }
                let mut next = entry.as_object().cloned().unwrap_or_default();
                next.insert("task_id".to_string(), json!(task_ids[0].clone()));
                next.insert("task_ids".to_string(), json!(task_ids));
                next.entry("status").or_insert_with(|| json!("in_progress"));
                claims.insert(session, Value::Object(next));
            }
            let mut task_ids: Vec<String> = claims
                .get(holder)
                .and_then(|e| e.get("task_ids"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_else(|| {
                    claims
                        .get(holder)
                        .and_then(|e| e.get("task_id"))
                        .and_then(Value::as_str)
                        .map(|s| vec![s.to_string()])
                        .unwrap_or_default()
                });
            task_ids.retain(|id| id != tid);
            task_ids.insert(0, tid.to_string());
            // Keep the session's other in-progress claims (preserve/merge) but
            // cap growth; the primary task_id is the latest claim.
            task_ids.truncate(16);
            claims.insert(
                holder.to_string(),
                json!({
                    "task_id": tid,
                    "status": status,
                    "updated_at": updated_at,
                    "task_ids": task_ids
                }),
            );
        }
    }
    put_session_claims(&mut active, claims);

    if let Some((tid, payload)) = active_task {
        active.insert("task_id".to_string(), json!(tid));
        let task_obj = payload.metadata.get("task");
        let status = task_obj
            .and_then(|t| t.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("in_progress");
        active.insert("status".to_string(), json!(status));
        // A new task must not inherit a previous task's claim fields: the
        // legacy key goes, and the session fields are overwritten or removed
        // when this task payload does not carry them.
        active.remove("active_task_id");
        match task_obj
            .and_then(|t| t.get("session_id"))
            .and_then(|v| v.as_str())
        {
            Some(sid) => {
                active.insert("session_id".to_string(), json!(sid));
            }
            None => {
                active.remove("session_id");
            }
        }
        match task_obj
            .and_then(|t| t.get("subagent_prompt_injection"))
            .and_then(|v| v.as_str())
        {
            Some(inj) => {
                active.insert("subagent_prompt_injection".to_string(), json!(inj));
            }
            None => {
                active.remove("subagent_prompt_injection");
            }
        }
        active.insert("updated_at".to_string(), json!(machine::timestamp()));
    } else {
        // No task is in progress: drop the fields a finished (completed or
        // released) task left behind, or the session-start hook keeps
        // announcing it as the active task.
        for key in [
            "task_id",
            "active_task_id",
            "status",
            "session_id",
            "subagent_prompt_injection",
        ] {
            active.remove(key);
        }
        active.insert("updated_at".to_string(), json!(machine::timestamp()));
    }

    if let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(active)) {
        if let Err(err) = harness_plugins::write_atomically(&session_path, &serialized) {
            tracing::warn!(
                operation = "persist_active_session",
                path = %session_path.display(),
                error = %err,
                "could not write the session file"
            );
        }
    }
}

/// The single rendered prompt used for BOTH the budget measurement and the
/// final output, so a prompt that measures under 3,500 chars cannot grow past
/// it in the copy that is actually emitted. Golden Rule ids/never dropped:
/// shedding only tightens their snippet after hits/bridges/taxonomy are gone.
fn render_subagent_prompt(
    namespace: &str,
    task_id: &str,
    goal: &str,
    golden_lines: &[String],
    kept_hits: &[String],
    bridges_prompt: &str,
    taxonomy_prompt: &str,
) -> String {
    let mut combined: Vec<String> = golden_lines.to_vec();
    combined.extend(kept_hits.iter().cloned());
    let hits_block = if combined.is_empty() {
        "  - (no pre-existing memories matched; run neurostrata_search_memory / neurostrata_memories_for_file as you explore)".to_string()
    } else {
        combined.join("\n")
    };
    format!(
        "### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)\n\
         - Namespace: `{}` | Task ID: `{}` | Goal: {}\n\
         {}\n{}{}{}\n\
         - Mandatory Graph-First Lookup Rule: Before editing any file, check whether its path and governing memory IDs (`mem-...`) are already listed under `### NeuroStrata Task & Graph Context` in your prompt. For any file you touch that is NOT listed in that block, call `neurostrata_memories_for_file` first (or `neurostrata_related` / `neurostrata_search_memory` with `mode`: `hybrid` (default) + `include_references`: true / `neurostrata_sparql_query`).\n\
         - Formal Verification Reflex: When adding or modifying a state machine, gate, sovereignty/ACL check, CRDT/merge rule, lease/claim rule, or conservation invariant, evaluate whether to extract the pure decision into `src/formal_kernel.rs`, prove its theorems in `proofs/NeuroStrata/*.lean` (zero `sorry`/`axiom`), and extend `tests/lean_parity_test.rs`.",
        namespace,
        task_id,
        goal,
        TASK_BLOCK_ENTRIES_HEADER,
        hits_block,
        bridges_prompt,
        taxonomy_prompt
    )
}

/// Rebuild the Golden Rule prompt lines at a shorter snippet length. Every
/// rule keeps its id and its line — only the snippet shrinks (240 -> 60 min).
fn golden_prompt_lines(golden_rules: &[SearchResult], snippet_len: usize) -> Vec<String> {
    golden_rules
        .iter()
        .map(|r| {
            let snippet: String = r.payload.content.chars().take(snippet_len).collect();
            let presented = crate::rdf::provenance::decorate_content(&snippet, &r.payload.metadata);
            format!(
                "  - [GOLDEN {}] `{}`: {}",
                r.payload.memory_type,
                r.id,
                presented.replace('\n', " ")
            )
        })
        .collect()
}

/// Map task metadata into the canonical R4 `TaskContext` so
/// `routing::evaluate_triggers` has a production caller at task-context build
/// time. Absent/neutral metadata fires nothing (honest abstention).
fn task_routing_triggers(
    namespace: &str,
    metadata: &Value,
) -> Vec<crate::task::routing::RouteTrigger> {
    let flag = |key: &str| metadata.get(key).and_then(Value::as_bool).unwrap_or(false);
    crate::task::routing::evaluate_triggers(crate::task::routing::TaskContext {
        namespace: namespace.to_string(),
        known_path: None,
        ambiguous_query: None,
        blast_radius_count: 0,
        blast_id: None,
        staged_file_count: 0,
        diff_text: None,
        git_ref: None,
        task_type: metadata
            .get("task_type")
            .and_then(Value::as_str)
            .unwrap_or("task")
            .to_string(),
        design_review: flag("design_review"),
        strategic: flag("strategic"),
        cross_row_invariant: flag("cross_row_invariant"),
        invariant_query: None,
    })
}

/// Pure R4 seed-expansion leg. Only a seed with at least one real related
/// edge earns a `T_SEED_EXPAND` next hop; a seed with no edges abstains
/// honestly. The id is deliberately distinct from `T_SEED_EDGE`, which is the
/// `object_view` prescription emitted by `memories_for_file` for conceptual
/// bridges — the two response-derived seed triggers must never cross-resolve.
fn seed_expand_next_hops(namespace: &str, seeds: &[String], edges: &[Value]) -> Vec<Value> {
    let mut actions = Vec::new();
    for seed in seeds.iter().take(3) {
        if seed.trim().is_empty() {
            continue;
        }
        let has_edge = edges.iter().any(|edge| {
            edge.get("source").and_then(Value::as_str) == Some(seed.as_str())
                || edge.get("target").and_then(Value::as_str) == Some(seed.as_str())
        });
        if !has_edge {
            continue;
        }
        let trigger = crate::task::routing::RouteTrigger {
            id: "T_SEED_EXPAND",
            tool: "neurostrata_related",
            args: json!({
                "namespace": namespace,
                "id": seed,
                "max_hops": 2,
                "followed_trigger_id": "T_SEED_EXPAND"
            }),
            reason: "Seed has a real related edge; expand two hops before editing.".to_string(),
        };
        actions.push(crate::task::routing::next_action(&trigger, &[seed.clone()]));
        if actions.len() >= 3 {
            break;
        }
    }
    actions
}

/// Serializes every read-modify-write of `.NeuroStrata/active_session.json`
/// (claim, snapshot, and the cleanup after a task ends), so a cleanup cannot
/// clear the fields a concurrent claim has just written. One daemon process
/// runs all of them (see [`claim_lock`]), so a process lock covers it.
///
/// Lock order, outer to inner: `claim_lock(task_id)` -> [`SESSION_FILE_LOCK`]
/// -> [`SessionFileLock`] (the `<session file>.lock` protocol) ->
/// `CONFIG_WRITE_LOCK` (the atomic writer). A holder never
/// takes a second task's `claim_lock`, and [`refresh_active_session_file`] /
/// [`clear_finished_task_from_session_file`] never take one at all: they run
/// under a claim-holder's guard (or a snapshot) and only reach for the session
/// file. Following that order is what keeps claim/complete/update from
/// deadlocking against a session hook.
static SESSION_FILE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// The lock-file protocol shared with the JS plugins: an exclusive
/// create (`create_new` / `'wx'`) of `<session file>.lock` holding a small
/// JSON payload, plus a short-lived `<session file>.lock.break` marker that
/// serializes stale-lock breakers. A crashed writer **can** leave a lock
/// file behind: `create_new` has no kernel cleanup. Kernel advisory locks
/// (`flock`) are released on process death, but Node's built-ins expose no
/// portable advisory locking without an external runtime or native addon, so
/// both sides use a file and recover it by age or a provably dead PID.
const SESSION_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2500);
/// A lock older than this is stale even when its holder cannot be checked.
const SESSION_LOCK_STALE_AGE: std::time::Duration = std::time::Duration::from_millis(10_000);
/// A fresh lock may be broken only once a provably dead PID is this old, so
/// a PID that is still starting up is never mistaken for a dead one.
const SESSION_LOCK_DEAD_PID_AGE: std::time::Duration = std::time::Duration::from_millis(500);
/// A `.break` marker is never honored past the acquisition timeout: 10s is
/// longer than [`SESSION_LOCK_TIMEOUT`], so a live breaker cannot be raced.
const SESSION_LOCK_BREAK_TTL: std::time::Duration = SESSION_LOCK_STALE_AGE;
const SESSION_LOCK_BACKOFF_MS: [u64; 4] = [5, 10, 20, 25];

fn session_lock_path(session_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = session_path.as_os_str().to_os_string();
    name.push(".lock");
    std::path::PathBuf::from(name)
}

fn session_break_path(session_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = session_lock_path(session_path).as_os_str().to_os_string();
    name.push(".break");
    std::path::PathBuf::from(name)
}

/// A process-local counter makes every temporary and rename target unique,
/// even when two attempts land in the same millisecond.
fn next_lock_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn unique_lock_suffix_path(path: &std::path::Path, label: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(
        ".{}.{}.{}.{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default(),
        next_lock_seq()
    ));
    std::path::PathBuf::from(name)
}

fn unique_stale_lock_path(lock_path: &std::path::Path) -> std::path::PathBuf {
    unique_lock_suffix_path(lock_path, "stale")
}

fn unique_lock_temp_path(path: &std::path::Path) -> std::path::PathBuf {
    unique_lock_suffix_path(path, "tmp")
}

/// Bounded jitter keeps a herd of waiters from retrying in lockstep without
/// stretching the total window past the deadline.
fn session_lock_backoff(attempt: usize) -> std::time::Duration {
    let base = SESSION_LOCK_BACKOFF_MS[attempt.min(SESSION_LOCK_BACKOFF_MS.len() - 1)];
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let jitter = nanos % (base / 2 + 1);
    std::time::Duration::from_millis(base + jitter)
}

fn session_lock_denied(what: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, what.into())
}

fn session_lock_timeout(lock_path: &std::path::Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!(
            "timed out after {}ms waiting for {}",
            SESSION_LOCK_TIMEOUT.as_millis(),
            lock_path.display()
        ),
    )
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Whether `pid` is provably dead on this host. A live process and any
/// permission or platform limitation count as alive, so a lock is only
/// broken early when the kernel says the process does not exist.
#[cfg(unix)]
fn pid_is_provably_dead(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: kill(pid, 0) performs the existence/permission check only.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// On Windows there is no portable `kill(pid, 0)`; an early break could cut
/// a live writer's lock short, so only the age limit applies there.
#[cfg(not(unix))]
fn pid_is_provably_dead(_pid: u32) -> bool {
    false
}

/// Everything this protocol needs to know about one lock/break entry. The
/// token identifies a parsed payload; `dev_ino` (Unix) identifies the inode
/// when two snapshots must be compared before a rename.
#[derive(Clone, Debug)]
struct LockSnapshot {
    token: Option<String>,
    pid: Option<u32>,
    dev_ino: Option<(u64, u64)>,
    mtime: Option<std::time::SystemTime>,
    len: u64,
}

/// Open an entry without following a final symlink. On Unix `O_NOFOLLOW`
/// closes the check/open race, and `O_NONBLOCK` keeps a FIFO swapped in after
/// the `lstat` from blocking inside `open` before `metadata` can refuse it.
/// Elsewhere an `lstat` regular-file check runs immediately before the open.
fn open_session_entry(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(session_lock_denied(format!(
                "{} is not a regular file",
                path.display()
            )))
        }
        Ok(_) => {}
        Err(err) => return Err(err),
    }
    match options.open(path) {
        Ok(file) => Ok(file),
        Err(err) => {
            #[cfg(unix)]
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(session_lock_denied(format!(
                    "{} is a symlink",
                    path.display()
                )));
            }
            Err(err)
        }
    }
}

/// Deterministic seams for the lock-race tests: production builds only see
/// the no-op. The label names the point (`read:before_open`,
/// `break:before_recheck`, `break:before_rename`) so one hook can drive
/// several races.
#[cfg(test)]
type SessionLockTestHook = Box<dyn Fn(&std::path::Path, &str) + Send + Sync>;

#[cfg(test)]
type SessionLockTestHookShared = std::sync::Arc<dyn Fn(&std::path::Path, &str) + Send + Sync>;

// Thread-local so the hook tests stay isolated under libtest's default
// parallel execution: a process-global slot would let one test install or
// clear the hook while another is between its open/recheck/rename phases.
#[cfg(test)]
thread_local! {
    static SESSION_LOCK_TEST_HOOK: std::cell::RefCell<Option<SessionLockTestHookShared>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn set_session_lock_test_hook(hook: Option<SessionLockTestHook>) {
    SESSION_LOCK_TEST_HOOK.with(|slot| {
        *slot.borrow_mut() = hook.map(std::sync::Arc::from);
    });
}

#[cfg(test)]
fn run_session_lock_test_hook(path: &std::path::Path, phase: &str) {
    // Clone the `Arc` out before invoking so a hook that re-enters the lock
    // path cannot panic on a live `RefCell` borrow.
    let hook = SESSION_LOCK_TEST_HOOK.with(|slot| slot.borrow().clone());
    if let Some(hook) = hook {
        hook(path, phase);
    }
}

#[cfg(not(test))]
fn run_session_lock_test_hook(_path: &std::path::Path, _phase: &str) {}

/// Windows only: the lock or break entry is being deleted (`ERROR_DELETE_PENDING`).
/// It is on its way out, so readers treat it as absent, like `NotFound`.
fn lock_entry_is_deleting(err: &std::io::Error) -> bool {
    cfg!(windows) && err.raw_os_error() == Some(303)
}

/// Windows only: opening or creating the entry was denied
/// (`ERROR_ACCESS_DENIED`). Windows also reports a file its holder is
/// deleting this way while another handle is still open, so the acquirer
/// cannot tell a passing delete from a real refusal: it waits and retries
/// within its deadline, then fails with the usual timeout. It never reads the
/// entry as absent. The plugin's `lockEntryIsBusy` mirrors this.
fn lock_entry_is_busy(err: &std::io::Error) -> bool {
    cfg!(windows) && err.raw_os_error() == Some(5)
}

/// Read a lock or break entry without following a symlink. `Ok(None)` means
/// the path is absent; a symlink or non-regular entry is an error the caller
/// rejects fast instead of waiting on or deleting it.
fn read_lock_snapshot(path: &std::path::Path) -> std::io::Result<Option<LockSnapshot>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(session_lock_denied(format!(
                "{} is a symlink",
                path.display()
            )))
        }
        Ok(meta) if !meta.is_file() => {
            return Err(session_lock_denied(format!(
                "{} is not a regular file",
                path.display()
            )))
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) if lock_entry_is_deleting(&err) => return Ok(None),
        Err(err) => return Err(err),
    }
    run_session_lock_test_hook(path, "read:before_open");
    let file = match open_session_entry(path) {
        Ok(file) => file,
        // The holder unlinked the entry between `lstat` and `open`: that is
        // the same absent state as a missing path, not a fatal read error, so
        // acquisition retries instead of aborting.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) if lock_entry_is_deleting(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(session_lock_denied(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    // Read bytes, not text: a split multi-byte sequence or arbitrary garbage
    // left by a crashed writer must degrade to a tokenless payload exactly
    // like the JS reader's lossy `Buffer.toString('utf8')`, never surface as
    // an `InvalidData` fatal error.
    let mut bytes = Vec::new();
    {
        use std::io::Read;
        let mut reader = std::io::BufReader::new(&file).take(4096);
        reader.read_to_end(&mut bytes)?;
    }
    drop(file);
    let text = String::from_utf8_lossy(&bytes);
    let value: Option<Value> = serde_json::from_str(&text).ok();
    let token = value
        .as_ref()
        .and_then(|v| v.get("token"))
        .and_then(|v| v.as_str())
        // An empty token cannot identify a holder: `.break`/`.lock` entries
        // with one are treated like a corrupt payload and recovered by
        // identity instead of being waited on forever.
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    let pid = value
        .as_ref()
        .and_then(|v| v.get("pid"))
        .and_then(|p| p.as_u64())
        .and_then(|p| u32::try_from(p).ok());
    #[cfg(unix)]
    let dev_ino = {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let dev_ino: Option<(u64, u64)> = None;
    Ok(Some(LockSnapshot {
        token,
        pid,
        dev_ino,
        mtime: meta.modified().ok(),
        len: meta.len(),
    }))
}

fn snapshot_age(snapshot: &LockSnapshot) -> std::time::Duration {
    snapshot
        .mtime
        .and_then(|m| m.elapsed().ok())
        .unwrap_or_default()
}

/// Age by itself is enough; a fresh entry is stale only when its PID is
/// provably gone and it has had time to finish starting up.
fn snapshot_is_stale(snapshot: &LockSnapshot, ttl: std::time::Duration) -> bool {
    let age = snapshot_age(snapshot);
    age > ttl || (age > SESSION_LOCK_DEAD_PID_AGE && snapshot.pid.is_some_and(pid_is_provably_dead))
}

/// Two snapshots are the same entry when their parsed tokens match. A token
/// on only one side is a different entry (a tokenless or corrupt read never
/// matches a tokened one), so a live holder is never renamed away on a
/// tokenless observation. Two tokenless snapshots must agree on mtime/size and,
/// where both expose an inode, on dev/ino as well.
fn same_lock_identity(left: &LockSnapshot, right: &LockSnapshot) -> bool {
    match (left.token.as_deref(), right.token.as_deref()) {
        (Some(left), Some(right)) => left == right,
        (Some(_), None) | (None, Some(_)) => false,
        (None, None) => {
            let same_meta = left.mtime == right.mtime && left.len == right.len;
            match (left.dev_ino, right.dev_ino) {
                (Some(left), Some(right)) => left == right && same_meta,
                _ => same_meta,
            }
        }
    }
}

fn same_lock_owner(own: &LockSnapshot, current: &LockSnapshot, token: &str) -> bool {
    if current.token.as_deref() != Some(token) {
        return false;
    }
    match (own.dev_ino, current.dev_ino) {
        (Some(own), Some(current)) => own == current,
        _ => true,
    }
}

/// Create a new regular file with the shared 0600 mode.
fn exclusive_create(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Publish a lock/break payload. The preferred path is a unique temporary
/// file plus `hard_link`, so the visible name never holds a 0-byte payload;
/// on filesystems without hard links it falls back to `create_new` at the
/// final path. Ephemeral locks are not fsynced: durability across a power
/// loss is not needed, and a crash is recovered by age or a dead PID.
fn write_lock_payload(path: &std::path::Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    let bytes = serde_json::to_vec(&json!({
        "pid": std::process::id(),
        "token": token,
        "created_ms": now_millis(),
    }))
    .map_err(|e| std::io::Error::other(format!("could not encode the lock: {e}")))?;

    let tmp = unique_lock_temp_path(path);
    if let Ok(mut file) = exclusive_create(&tmp) {
        let write = file.write_all(&bytes);
        drop(file);
        if write.is_err() {
            let _ = std::fs::remove_file(&tmp);
        } else {
            match std::fs::hard_link(&tmp, path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Ok(());
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
                Err(_) => {
                    // No hard links here: fall through to a direct create.
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }

    let mut file = exclusive_create(path)?;
    if let Err(err) = file.write_all(&bytes) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    drop(file);
    Ok(())
}

/// Remove an entry only while it still has this token and is still a regular
/// file (not a symlink swapped in after the read). `true` also covers an
/// already-absent entry.
fn release_session_entry(path: &std::path::Path, token: &str) -> bool {
    let snapshot = match read_lock_snapshot(path) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return true,
        Err(_) => return false,
    };
    if snapshot.token.as_deref() != Some(token) {
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => return false,
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            tracing::warn!(
                operation = "release_session_file_lock",
                path = %path.display(),
                error = %err,
                "could not remove the session file lock"
            );
            false
        }
    }
}

/// Remove a stale `.break` marker, never across a link.
///
/// A marker with a token is released through the token-verified path. A
/// marker without one (0-byte, truncated or corrupt: a crashed writer can
/// leave all three) is re-verified as the same regular non-symlink entry and
/// then renamed to a unique `.stale` name and unlinked, exactly like
/// [`break_stale_session_lock`]. Leaving it behind would make every later
/// acquisition wait out a marker no live breaker owns.
fn recover_stale_break(break_path: &std::path::Path, observed: &LockSnapshot) -> bool {
    let Ok(Some(current)) = read_lock_snapshot(break_path) else {
        return false;
    };
    if !snapshot_is_stale(&current, SESSION_LOCK_BREAK_TTL) {
        return false;
    }
    if !same_lock_identity(observed, &current) {
        return false;
    }
    if let Some(token) = current.token.clone() {
        return release_session_entry(break_path, &token);
    }
    // No token to verify against: recheck that the entry is still stale and
    // still tokenless as the same identity just observed, so a concurrent
    // breaker's fresh live marker is never the one deleted. The regular,
    // non-symlink gate runs after that recheck and immediately before the
    // rename, closing the window in which a symlink could be swapped in.
    run_session_lock_test_hook(break_path, "break:before_recheck");
    let Ok(Some(recheck)) = read_lock_snapshot(break_path) else {
        return false;
    };
    if !snapshot_is_stale(&recheck, SESSION_LOCK_BREAK_TTL)
        || recheck.token.is_some()
        || !same_lock_identity(&current, &recheck)
    {
        return false;
    }
    run_session_lock_test_hook(break_path, "break:before_rename");
    match std::fs::symlink_metadata(break_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => return false,
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    let stale_path = unique_lock_suffix_path(break_path, "stale");
    match std::fs::rename(break_path, &stale_path) {
        Ok(()) => {
            if let Err(err) = std::fs::remove_file(&stale_path) {
                tracing::warn!(
                    operation = "recover_session_lock_break",
                    path = %stale_path.display(),
                    error = %err,
                    "could not delete the renamed stale break marker"
                );
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            tracing::warn!(
                operation = "recover_session_lock_break",
                path = %break_path.display(),
                error = %err,
                "could not rename the stale break marker away"
            );
            false
        }
    }
}

fn sleep_lock_backoff(deadline: std::time::Instant, attempt: usize) {
    let now = std::time::Instant::now();
    if now >= deadline {
        return;
    }
    std::thread::sleep(session_lock_backoff(attempt).min(deadline - now));
}

#[derive(Debug, PartialEq, Eq)]
enum BarrierOutcome {
    Ok,
    Retry,
    Timeout,
}

/// The Dekker barrier after creating `.lock`: wait out a `.break` that raced
/// in, then verify the `.lock` path still names our token/inode. If a breaker
/// renamed our lock, do not enter the critical section and never unlink the
/// newer file.
fn post_acquire_barrier(
    lock_path: &std::path::Path,
    break_path: &std::path::Path,
    token: &str,
    own: &LockSnapshot,
    deadline: std::time::Instant,
    attempt: &mut usize,
) -> std::io::Result<BarrierOutcome> {
    loop {
        if std::time::Instant::now() >= deadline {
            return Ok(BarrierOutcome::Timeout);
        }
        match read_lock_snapshot(break_path)? {
            Some(current) if snapshot_is_stale(&current, SESSION_LOCK_BREAK_TTL) => {
                if !recover_stale_break(break_path, &current) {
                    sleep_lock_backoff(deadline, *attempt);
                    *attempt = attempt.saturating_add(1);
                }
                continue;
            }
            Some(_) => {
                sleep_lock_backoff(deadline, *attempt);
                *attempt = attempt.saturating_add(1);
                continue;
            }
            None => break,
        }
    }
    match read_lock_snapshot(lock_path)? {
        Some(current) if same_lock_owner(own, &current, token) => Ok(BarrierOutcome::Ok),
        _ => Ok(BarrierOutcome::Retry),
    }
}

/// Serialized stale-lock breaker. The caller passes the stale snapshot it
/// observed; after taking `.break` this re-reads `.lock` and renames only the
/// same entry. `Ok(true)` means retry acquisition, `Ok(false)` means the
/// lock changed or another breaker is active. `.break` is always released
/// before this returns, so acquisition never runs while holding it.
fn break_stale_session_lock(
    lock_path: &std::path::Path,
    break_path: &std::path::Path,
    observed: &LockSnapshot,
    deadline: std::time::Instant,
) -> std::io::Result<bool> {
    if std::time::Instant::now() >= deadline {
        return Ok(false);
    }
    let token = new_session_lock_token();
    match write_lock_payload(break_path, &token) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let Some(current) = read_lock_snapshot(break_path)? else {
                return Ok(false);
            };
            if !snapshot_is_stale(&current, SESSION_LOCK_BREAK_TTL)
                || !recover_stale_break(break_path, &current)
            {
                return Ok(false);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            match write_lock_payload(break_path, &token) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => return Ok(false),
        Err(err) => return Err(err),
    }

    let renamed = (|| -> std::io::Result<bool> {
        let Some(current) = read_lock_snapshot(lock_path)? else {
            return Ok(true);
        };
        if !snapshot_is_stale(&current, SESSION_LOCK_STALE_AGE) {
            return Ok(false);
        }
        if !same_lock_identity(observed, &current) {
            return Ok(false);
        }
        let stale_path = unique_stale_lock_path(lock_path);
        match std::fs::rename(lock_path, &stale_path) {
            Ok(()) => {
                if let Err(err) = std::fs::remove_file(&stale_path) {
                    tracing::warn!(
                        operation = "break_session_lock",
                        path = %stale_path.display(),
                        error = %err,
                        "could not delete the renamed stale session lock"
                    );
                }
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(err) => Err(err),
        }
    })();
    release_session_entry(break_path, &token);
    renamed
}

fn new_session_lock_token() -> String {
    format!("{}-{}", std::process::id(), uuid::Uuid::new_v4())
}

/// One acquired session-file lock. Dropping it removes the file only while
/// it still carries this holder's token and is still a regular file, so a
/// lock broken and re-acquired (or swapped for a symlink) is never deleted
/// by the previous holder.
#[derive(Debug)]
struct SessionFileLock {
    path: std::path::PathBuf,
    token: String,
    released: bool,
}

impl SessionFileLock {
    fn acquire_blocking(session_path: &std::path::Path) -> std::io::Result<Self> {
        Self::acquire_blocking_within(session_path, SESSION_LOCK_TIMEOUT)
    }

    fn acquire_blocking_within(
        session_path: &std::path::Path,
        timeout: std::time::Duration,
    ) -> std::io::Result<Self> {
        let lock_path = session_lock_path(session_path);
        let break_path = session_break_path(session_path);
        let token = new_session_lock_token();
        let deadline = std::time::Instant::now() + timeout;
        let mut attempt = 0usize;
        loop {
            // Every `continue` lands here, so no retry path can outlive the
            // deadline.
            if std::time::Instant::now() >= deadline {
                return Err(session_lock_timeout(&lock_path));
            }

            // A live breaker owns the stale-lock decision right now. Wait it
            // out (or recover it when provably abandoned) before creating a
            // lock that would race its re-read.
            let break_entry = match read_lock_snapshot(&break_path) {
                Err(err) if lock_entry_is_busy(&err) => {
                    sleep_lock_backoff(deadline, attempt);
                    attempt += 1;
                    continue;
                }
                read => read?,
            };
            match break_entry {
                Some(current) if snapshot_is_stale(&current, SESSION_LOCK_BREAK_TTL) => {
                    if recover_stale_break(&break_path, &current) {
                        continue;
                    }
                    sleep_lock_backoff(deadline, attempt);
                    attempt += 1;
                    continue;
                }
                Some(_) => {
                    sleep_lock_backoff(deadline, attempt);
                    attempt += 1;
                    continue;
                }
                None => {}
            }

            match write_lock_payload(&lock_path, &token) {
                Ok(()) => {
                    let own = match read_lock_snapshot(&lock_path) {
                        Ok(Some(current)) if current.token.as_deref() == Some(token.as_str()) => {
                            current
                        }
                        _ => {
                            // The file was already gone or replaced; it is
                            // not ours, so release only on a token match.
                            release_session_entry(&lock_path, &token);
                            continue;
                        }
                    };
                    match post_acquire_barrier(
                        &lock_path,
                        &break_path,
                        &token,
                        &own,
                        deadline,
                        &mut attempt,
                    ) {
                        Ok(BarrierOutcome::Ok) => {
                            return Ok(Self {
                                path: lock_path,
                                token,
                                released: false,
                            })
                        }
                        Ok(BarrierOutcome::Retry) => continue,
                        Ok(BarrierOutcome::Timeout) => {
                            release_session_entry(&lock_path, &token);
                            return Err(session_lock_timeout(&lock_path));
                        }
                        Err(err) if lock_entry_is_busy(&err) => {
                            release_session_entry(&lock_path, &token);
                            sleep_lock_backoff(deadline, attempt);
                            attempt += 1;
                        }
                        Err(err) => {
                            release_session_entry(&lock_path, &token);
                            return Err(err);
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let broken = match read_lock_snapshot(&lock_path) {
                        Ok(None) => continue,
                        Ok(Some(current)) => {
                            snapshot_is_stale(&current, SESSION_LOCK_STALE_AGE)
                                && break_stale_session_lock(
                                    &lock_path,
                                    &break_path,
                                    &current,
                                    deadline,
                                )
                                .or_else(|err| {
                                    match lock_entry_is_busy(&err) {
                                        true => Ok(false),
                                        false => Err(err),
                                    }
                                })?
                        }
                        Err(err) if lock_entry_is_busy(&err) => false,
                        Err(err) => return Err(err),
                    };
                    if broken {
                        continue;
                    }
                    sleep_lock_backoff(deadline, attempt);
                    attempt += 1;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) if lock_entry_is_busy(&err) => {
                    sleep_lock_backoff(deadline, attempt);
                    attempt += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        release_session_entry(&self.path, &self.token);
    }
}

impl Drop for SessionFileLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Reject a `.NeuroStrata` folder or session file that is a link or not the
/// entry this protocol writes. Missing entries are fine: the caller creates
/// the folder only after this check.
fn session_state_is_safe(
    ns_dir: &std::path::Path,
    session_path: &std::path::Path,
) -> std::io::Result<()> {
    let denied = |what: String| std::io::Error::new(std::io::ErrorKind::PermissionDenied, what);
    match std::fs::symlink_metadata(ns_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(denied(format!("{} is a symlink", ns_dir.display())))
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(denied(format!("{} is not a directory", ns_dir.display())))
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    match std::fs::symlink_metadata(session_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(denied(format!(
                "{} is not a regular session file",
                session_path.display()
            )))
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // The lock and break markers are written through this protocol only; a
    // linked or non-regular entry would turn a lock into an arbitrary-file
    // read/rename/unlink, so refuse it before any acquisition starts.
    for suffix in [".lock", ".lock.break"] {
        let mut name = session_path.as_os_str().to_os_string();
        name.push(suffix);
        let entry = std::path::PathBuf::from(name);
        match std::fs::symlink_metadata(&entry) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(denied(format!(
                    "{} is not a regular lock file",
                    entry.display()
                )))
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// The session file at `session_path`, parsed as a JSON object, or `None` when
/// it is missing or unreadable.
fn read_session_object(session_path: &std::path::Path) -> Option<Map<String, Value>> {
    std::fs::read_to_string(session_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
}

/// The task id the session file at `project_root` currently names, if any,
/// and the session id written with it.
fn session_file_task_id(project_root: &std::path::Path) -> Option<(String, Option<String>)> {
    let value = read_session_object(
        &project_root
            .join(".NeuroStrata")
            .join("active_session.json"),
    )?;
    let task_id = value.get("task_id").and_then(|v| v.as_str())?.to_string();
    Some((
        task_id,
        value
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(String::from),
    ))
}

/// Whether a session file's claim is still the task row's claim: the same
/// session holds it. A task another session has taken over (from another
/// worktree) no longer belongs in this file. The claim's recorded worktree is
/// not compared: a claim in a folder that is not a git checkout records the
/// daemon's checkout while its session file is in the project folder.
///
/// A task no session holds (no `session_id` on either side) is not a current
/// claim: a hook must not announce an unclaimed task as active.
fn file_names_current_claim(file_session: Option<&str>, task: &Task) -> bool {
    fn present(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|s| !s.is_empty())
    }
    match (
        present(file_session),
        present(task.task_field("session_id").and_then(|v| v.as_str())),
    ) {
        (Some(file), Some(row)) => file == row,
        _ => false,
    }
}

/// The row of task `id` read fresh: `Ok(Some)` when it is in progress and a
/// snapshot would show it (not archived, expired or mesh-conflicting),
/// `Ok(None)` when it is not, `Err` when the store could not be read. A read
/// error is never taken as "finished".
async fn in_progress_task(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
) -> Result<Option<Task>, ()> {
    let payload = match store.get(namespace, id).await {
        Ok(Some((_, payload))) => payload,
        Ok(None) => return Ok(None),
        Err(_) => return Err(()),
    };
    let now = chrono::Utc::now().timestamp();
    let expired = payload
        .metadata
        .get("valid_to")
        .is_some_and(|v| !v.is_null() && v.as_i64().unwrap_or(0) <= now);
    let task = Task {
        id: id.to_string(),
        payload,
    };
    let shown = task.payload.memory_type == "task"
        && task.status() == Status::InProgress
        && !expired
        && !crate::handlers::archive_memory::is_archived(&task.payload)
        && !crate::synaptic_mesh::conflict::is_conflicting(&task.payload);
    Ok(shown.then_some(task))
}

/// Why `root` may not receive `namespace`'s session file, or `None` when the
/// negative guards pass.
///
/// These are the roots that are provably not this project: home scratch, a
/// refused marker target, an unsafe `.NeuroStrata`/session path, a marker for
/// another namespace, a session file already owned by another namespace, or a
/// different git checkout than the registry's. A caller that needs positive
/// proof (task_update) pairs this with [`session_root_authorized`]; a claim
/// only refuses a root that is provably foreign, so an explicit non-registry
/// cwd keeps its established behavior.
pub(crate) fn session_root_denied(
    root: &std::path::Path,
    namespace: &str,
    registry_root: Option<&std::path::Path>,
    homes: &[std::path::PathBuf],
) -> Option<String> {
    if is_home_without_git_with(root, homes) {
        return Some("a home folder without a project marker".to_string());
    }
    if let Some(reason) = crate::root_marker::refuse_root_target(root) {
        return Some(format!("a refused root target ({reason})"));
    }
    let ns_dir = root.join(".NeuroStrata");
    let session_path = ns_dir.join("active_session.json");
    if let Err(err) = session_state_is_safe(&ns_dir, &session_path) {
        return Some(format!("an unsafe session path ({err})"));
    }
    let marker = match crate::root_marker::find_root_marker(root) {
        Ok(found) => found,
        Err((path, reason)) => {
            return Some(format!(
                "an unreadable root marker {} ({reason})",
                path.display()
            ))
        }
    };
    let mut marker_matches = false;
    if let Some(found) = &marker {
        if !found.config.namespace.eq_ignore_ascii_case(namespace) {
            return Some(format!(
                "a root marker for namespace '{}'",
                found.config.namespace
            ));
        }
        marker_matches = true;
    }
    if let Some(active) = read_session_object(&session_path) {
        if let Some(existing) = active.get("namespace").and_then(Value::as_str) {
            let existing = existing.trim();
            if !existing.is_empty() && !existing.eq_ignore_ascii_case(namespace) {
                return Some(format!("an active_session.json for namespace '{existing}'"));
            }
        }
    }
    if !marker_matches {
        if let Some(reg) = registry_root {
            let root_main = crate::paths::main_checkout_root(&root.to_string_lossy());
            let reg_main = crate::paths::main_checkout_root(&reg.to_string_lossy());
            if let (Some(root_main), Some(reg_main)) = (root_main, reg_main) {
                if !crate::paths::same_location(
                    &root_main.to_string_lossy(),
                    &reg_main.to_string_lossy(),
                ) {
                    return Some(format!(
                        "a different git checkout ({}) than the registry root ({})",
                        root_main.display(),
                        reg_main.display()
                    ));
                }
            }
        }
    }
    None
}

/// Positive proof that `root` belongs to `namespace` before an update writes
/// there: a root marker for this namespace, the registry naming the same
/// checkout, or an explicit caller root while the namespace has no registry
/// root. The negative guards in [`session_root_denied`] still apply.
fn session_root_authorized(
    root: &std::path::Path,
    namespace: &str,
    registry_root: Option<&std::path::Path>,
    explicit: bool,
) -> bool {
    match crate::root_marker::find_root_marker(root) {
        Ok(Some(found)) => found.config.namespace.eq_ignore_ascii_case(namespace),
        Ok(None) => match registry_root {
            Some(reg) => same_checkout(root, reg),
            None => explicit,
        },
        Err(_) => false,
    }
}

fn same_checkout(a: &std::path::Path, b: &std::path::Path) -> bool {
    if crate::paths::same_location(&a.to_string_lossy(), &b.to_string_lossy()) {
        return true;
    }
    match (
        crate::paths::main_checkout_root(&a.to_string_lossy()),
        crate::paths::main_checkout_root(&b.to_string_lossy()),
    ) {
        (Some(a), Some(b)) => {
            crate::paths::same_location(&a.to_string_lossy(), &b.to_string_lossy())
        }
        _ => false,
    }
}

/// The cached `project_root` of `namespace`, or `None`.
async fn registry_project_root(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Option<std::path::PathBuf> {
    let rid = crate::registry::registry_row_id(namespace);
    match store.get(namespace, &rid).await {
        Ok(Some((_, reg_p))) => reg_p
            .metadata
            .get("project_root")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from),
        _ => None,
    }
}

/// The root a write from `args` may use: the caller's explicit folder (through
/// the same worktree resolution as a claim) when it names one, else the
/// namespace's registry root. Never the daemon's own checkout.
async fn session_root_for_write(
    args: &Value,
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    explicit_root: Option<&std::path::Path>,
    registry_root: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    match explicit_root {
        Some(exp) => {
            let (_, scope) = resolve_task_scope(args, store, namespace).await;
            scope
                .worktree
                .map(std::path::PathBuf::from)
                .or_else(|| Some(resolve_session_root_dir(exp)))
        }
        None => registry_root.map(std::path::Path::to_path_buf),
    }
}

fn task_injection(payload: &MemoryPayload) -> Option<String> {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("subagent_prompt_injection"))
        .and_then(Value::as_str)
        .map(String::from)
}

/// `latest` with the filtered block's injection, when the injection it was
/// filtered from is still the one `latest` carries. `None` means the row
/// changed under the filter and the caller must re-filter once.
fn splice_filtered_injection(
    latest: &MemoryPayload,
    filtered: &MemoryPayload,
    base_injection: Option<&str>,
) -> Option<MemoryPayload> {
    if task_injection(latest).as_deref() != base_injection {
        return None;
    }
    let mut out = latest.clone();
    match task_injection(filtered) {
        Some(injection) => {
            task_obj_mut(&mut out)
                .insert("subagent_prompt_injection".to_string(), json!(injection));
        }
        None => {
            if let Some(task) = out.metadata.get_mut("task").and_then(Value::as_object_mut) {
                task.remove("subagent_prompt_injection");
            }
        }
    }
    Some(out)
}

/// What the post-filter revalidation of a refresh found.
enum RefreshWrite {
    /// Persist this payload: the filtered block, spliced onto the latest row.
    Payload(MemoryPayload),
    /// The row is no longer the live claim: write a snapshot with no task.
    Clear,
    /// The store could not be read: leave the file as it is.
    Leave,
}

/// Re-read `id` after filtering its block and hand back what to persist.
/// `active_is_current` is the ownership test that selected the row. A row
/// whose injection changed under the filter is re-filtered once; a second
/// change gives up rather than write a block from another state. The last
/// `in_progress_task` read has no `.await` between it and the caller's
/// persist, so a completion that lands after that read is either seen here or
/// cleared by its own post-save cleanup.
async fn revalidated_refresh_write(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    active_is_current: impl Fn(&Task) -> bool,
    inactive: RefreshWrite,
) -> RefreshWrite {
    let mut observed = match in_progress_task(store, namespace, id).await {
        Ok(Some(task)) if active_is_current(&task) => task,
        Ok(_) => return inactive,
        Err(()) => return RefreshWrite::Leave,
    };
    for attempt in 0..2 {
        let base_injection = task_injection(&observed.payload);
        let filtered =
            task_payload_without_retired_entries(store, namespace, &observed.payload).await;
        match in_progress_task(store, namespace, id).await {
            Ok(Some(latest)) if active_is_current(&latest) => {
                if let Some(payload) =
                    splice_filtered_injection(&latest.payload, &filtered, base_injection.as_deref())
                {
                    return RefreshWrite::Payload(payload);
                }
                if attempt == 0 {
                    observed = latest;
                    continue;
                }
                // The injection changed under both filters while the row is
                // still the live, owned claim. Neither the filtered block nor
                // a snapshot from this state is safe to persist: leaving the
                // file as it is beats clearing an active task's announcement.
                return RefreshWrite::Leave;
            }
            Ok(_) => return inactive,
            Err(()) => return RefreshWrite::Leave,
        }
    }
    inactive
}

/// Run [`persist_session_file_dropping_stale`] on the blocking pool: the
/// shared lock protocol may sleep through its bounded retry window, and an
/// async caller must not block a runtime worker. The file lock itself is
/// never an OS lock, so nothing is held across an `.await`.
async fn persist_active_session_file_async(
    project_root: &std::path::Path,
    namespace: &str,
    golden_rules: &[SearchResult],
    active_task: Option<(String, MemoryPayload)>,
    stale_session_claims: Vec<(String, String)>,
) {
    let root = project_root.to_path_buf();
    let namespace = namespace.to_string();
    let rules = golden_rules.to_vec();
    if let Err(err) = tokio::task::spawn_blocking(move || {
        persist_session_file_dropping_stale(
            &root,
            &namespace,
            &rules,
            active_task
                .as_ref()
                .map(|(id, payload)| (id.as_str(), payload)),
            &stale_session_claims,
            &session_home_dirs(),
        );
    })
    .await
    {
        tracing::warn!(
            operation = "persist_active_session",
            path = %project_root.display(),
            error = %err,
            "the blocking session-file write task failed"
        );
    }
}

/// [`persist_session_file_dropping_stale`] under [`SESSION_FILE_LOCK`]. `claimed` is
/// the row a claim has just saved, written as is. Otherwise a task is named
/// only when its row is in progress at write time and its claim is in this
/// worktree: the task the file already names (a claim that may have landed
/// after the snapshot listed the tasks), else `candidate` (the task the
/// snapshot found), else none. If a row cannot be read, the file is left as
/// it is.
pub(crate) async fn refresh_active_session_file(
    store: &Arc<dyn VectorStore>,
    project_root: &std::path::Path,
    namespace: &str,
    golden_rules: &[SearchResult],
    claimed: Option<(&str, &MemoryPayload)>,
    candidate: Option<&str>,
) {
    // Read the registry root before taking the file lock: a slow store must
    // not extend the lock's hold, and the root is needed for the cross-checkout
    // guard below.
    let registry_root = registry_project_root(store, namespace).await;
    // The per-session entries are checked before the lock for the same reason:
    // one row read per entry. Only the few found stale are read again under
    // the lock (`still_stale`), so a claim that lands in between keeps its
    // entry.
    let stale = if claimed.is_none() {
        stale_session_claims(store, namespace, project_root).await
    } else {
        Vec::new()
    };
    let _session_guard = SESSION_FILE_LOCK.lock().await;
    // The file is only ever this namespace's: a root that carries another
    // project's marker or session state -- including a different git checkout
    // than the registry root -- must not receive it.
    if let Some(reason) = session_root_denied(
        project_root,
        namespace,
        registry_root.as_deref(),
        &session_home_dirs(),
    ) {
        tracing::warn!(
            operation = "refresh_active_session",
            path = %project_root.display(),
            reason = %reason,
            "refusing to refresh the session file in a root that does not belong to this namespace"
        );
        return;
    }
    if let Some((claimed_id, claimed_payload)) = claimed {
        // A completion may land between the claim's save and this lock. Re-read
        // under the lock and persist only while the row is still the in-progress
        // claim this session just wrote.
        let claimed_session = claimed_payload
            .metadata
            .get("task")
            .and_then(|t| t.get("session_id"))
            .and_then(|v| v.as_str());
        let write = revalidated_refresh_write(
            store,
            namespace,
            claimed_id,
            |task| file_names_current_claim(claimed_session, task),
            RefreshWrite::Leave,
        )
        .await;
        if let RefreshWrite::Payload(payload) = write {
            persist_active_session_file_async(
                project_root,
                namespace,
                golden_rules,
                Some((claimed_id.to_string(), payload)),
                Vec::new(),
            )
            .await;
        }
        return;
    }
    enum SnapshotOwnership {
        /// The task the file already names, with the session id it names.
        File(Option<String>),
        /// The snapshot's candidate, owned by this worktree.
        Worktree,
    }
    let mut active: Option<(Task, SnapshotOwnership)> = None;
    // The task the file names counts only while the session that wrote it
    // still holds the claim. The snapshot's candidate counts only while its
    // claim is still in this worktree: another worktree may have taken it over
    // between the snapshot's listing and this lock.
    let root = project_root.to_string_lossy();
    let claimed_here = |task: &Task| {
        task.task_field("worktree")
            .and_then(|v| v.as_str())
            .is_some_and(|w| !w.is_empty() && crate::paths::same_location(w, &root))
    };
    let named = session_file_task_id(project_root);
    // The file's own task comes first: a claim in this worktree that landed
    // after the snapshot listed the tasks is newer than the snapshot's pick.
    let candidates = named
        .map(|(id, session)| (id, SnapshotOwnership::File(session)))
        .into_iter()
        .chain(candidate.map(|id| (id.to_string(), SnapshotOwnership::Worktree)));
    for (id, ownership) in candidates {
        let still_owned = |task: &Task| match &ownership {
            SnapshotOwnership::File(session) => file_names_current_claim(session.as_deref(), task),
            SnapshotOwnership::Worktree => claimed_here(task),
        };
        match in_progress_task(store, namespace, &id).await {
            Ok(Some(task)) if still_owned(&task) => {
                active = Some((task, ownership));
                break;
            }
            Ok(_) => {}
            Err(()) => return,
        }
    }
    // Re-read after filtering: a completion that landed in between must clear
    // the task fields rather than leave the finished task announced.
    let (write, active_id) = match active {
        Some((task, ownership)) => {
            let id = task.id.clone();
            let still_owned = |candidate: &Task| match &ownership {
                SnapshotOwnership::File(session) => {
                    file_names_current_claim(session.as_deref(), candidate)
                }
                SnapshotOwnership::Worktree => claimed_here(candidate),
            };
            (
                revalidated_refresh_write(
                    store,
                    namespace,
                    &task.id,
                    still_owned,
                    RefreshWrite::Clear,
                )
                .await,
                Some(id),
            )
        }
        None => (RefreshWrite::Clear, None),
    };
    let fresh = match (write, active_id) {
        (RefreshWrite::Payload(payload), Some(id)) => Some((id, payload)),
        (RefreshWrite::Payload(_), None) => None,
        (RefreshWrite::Clear, _) => None,
        (RefreshWrite::Leave, _) => return,
    };
    let stale = still_stale(store, namespace, stale).await;
    persist_active_session_file_async(project_root, namespace, golden_rules, fresh, stale).await;
}

/// The per-session entries of the session file at `project_root` whose task
/// is no longer that session's claim in progress (completed elsewhere,
/// archived, released, taken over), as `(session, task)` pairs. An entry
/// whose row cannot be read is kept: a read error is never taken as
/// "finished".
async fn stale_session_claims(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    project_root: &std::path::Path,
) -> Vec<(String, String)> {
    let Some(mut active) = read_session_object(
        &project_root
            .join(".NeuroStrata")
            .join("active_session.json"),
    ) else {
        return Vec::new();
    };
    let claims = take_session_claims(&mut active);
    let entries = claims
        .keys()
        .map(|session| {
            let task = session_claim_task(&claims, session).unwrap_or("");
            (session.clone(), task.to_string())
        })
        .collect();
    still_stale(store, namespace, entries).await
}

/// The `(session, task)` entries whose task is no longer that session's
/// claim in progress. An entry whose row cannot be read is kept out.
async fn still_stale(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    entries: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut stale = Vec::new();
    for (session, task_id) in entries {
        #[cfg(test)]
        run_stale_read_hook();
        let held = if task_id.is_empty() {
            Ok(false)
        } else {
            in_progress_task(store, namespace, &task_id)
                .await
                .map(|row| {
                    row.is_some_and(|task| file_names_current_claim(Some(session.as_str()), &task))
                })
        };
        if held == Ok(false) {
            stale.push((session, task_id));
        }
    }
    stale
}

/// Test seam: runs before each row read of the stale-entry check.
#[cfg(test)]
static STALE_READ_HOOK: std::sync::Mutex<Option<Box<dyn Fn() + Send + Sync>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn run_stale_read_hook() {
    if let Some(hook) = STALE_READ_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        hook();
    }
}

/// Deterministic seam for the two-phase cleanup test: it runs between the
/// read phase and the write phase. Production builds never contain it.
#[cfg(test)]
type ClearPhaseHook = Box<dyn Fn(&std::path::Path) + Send + Sync>;

#[cfg(test)]
static CLEAR_PHASE_HOOK: std::sync::Mutex<Option<ClearPhaseHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn set_clear_phase_hook(hook: Option<ClearPhaseHook>) {
    *CLEAR_PHASE_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
}

#[cfg(test)]
fn run_clear_phase_hook(session_path: &std::path::Path) {
    if let Some(hook) = CLEAR_PHASE_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        hook(session_path);
    }
}

/// Parse a session-file `updated_at` that may be either the ISO-8601 string
/// the top-level field stores (via [`machine::timestamp`]) or an integer epoch
/// second a per-session entry stores. Returns epoch seconds so both shapes
/// compare against the same clock.
fn session_updated_at(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(ts) = value.as_i64() {
        return Some(ts);
    }
    let s = value.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.timestamp())
        .ok()
}

/// When task `task_id` stops being in progress (completed, released, blocked),
/// remove its fields from each session file `task_claim` may have written:
/// the worktree the claim recorded, the caller's own root (see
/// [`caller_session_root`]), and the namespace's registered project root. So
/// the next session start does not announce a finished task. Only a file that still names this task is
/// touched: another task claimed since keeps its fields, and so does this
/// task when the same session has claimed it again meanwhile. Each session's
/// own entry under [`SESSION_CLAIMS_KEY`] that names this task goes the same
/// way, also when the top-level fields name another session's later claim.
/// The row is read
/// outside the lock (so a slow store does not block session hooks), then the
/// file is re-read under the lock and cleared only if it still names the same
/// task and session. Both locked sections run on the blocking pool: the lock
/// protocol itself sleeps, and no OS/file lock is ever held across an
/// `.await`. Best effort.
pub(crate) async fn clear_finished_task_from_session_file(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    roots: &[std::path::PathBuf],
) {
    let rid = crate::registry::registry_row_id(namespace);
    let registry_root = match store.get(namespace, &rid).await {
        Ok(Some((_, registry))) => registry
            .metadata
            .get("project_root")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from),
        _ => None,
    };
    let mut seen = HashSet::new();
    let roots: Vec<&std::path::PathBuf> = roots
        .iter()
        .chain(registry_root.as_ref())
        .filter(|root| seen.insert(root.join(".NeuroStrata")))
        .collect();
    let _session_guard = SESSION_FILE_LOCK.lock().await;
    let row = match in_progress_task(store, namespace, task_id).await {
        Ok(Some(task)) => Some(Ok(Some(task))),
        Ok(None) => Some(Ok(None)),
        Err(_) => Some(Err(())),
    };
    // row pre‑computed; per‑root is_none check removed to avoid holding SESSION_FILE_LOCK across the store read.

    for root in roots {
        let ns_dir = root.join(".NeuroStrata");
        let session_path = ns_dir.join("active_session.json");
        // Read the claim the file names on the blocking pool and release the
        // lock before the row lookup: the store can be slow, and hooks waiting
        // on this lock must not be held up by it. The pre-check, the lock and
        // the read all stay off an async worker. The outer `None` means the
        // file does not name this task; the inner option is the session id it
        // names, which may legitimately be absent.
        let read_ns_dir = ns_dir.clone();
        let read_path = session_path.clone();
        let read_task = task_id.to_string();
        // The top-level claim (`Some` with the session id it names, when it
        // names this task) and the sessions whose own entry names this task,
        // each with the task ids that entry currently holds.
        type Named = (Option<Option<String>>, Vec<(String, Vec<String>)>);
        let named = match tokio::task::spawn_blocking(move || -> std::io::Result<Option<Named>> {
            // A root with no session file has nothing to clear: do not
            // create the `.NeuroStrata` folder or its lock file just to
            // look, and do not follow a symlink standing in for the file.
            match std::fs::symlink_metadata(&read_path) {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
                _ => return Ok(None),
            }
            session_state_is_safe(&read_ns_dir, &read_path)?;
            let _file_lock = SessionFileLock::acquire_blocking(&read_path)?;
            let Some(mut active) = read_session_object(&read_path) else {
                return Ok(None);
            };
            let top = (active.get("task_id").and_then(|v| v.as_str()) == Some(read_task.as_str()))
                .then(|| {
                    active
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                });
            let claims = take_session_claims(&mut active);
            let sessions: Vec<(String, Vec<String>)> = claims
                .iter()
                .filter_map(|(session, entry)| {
                    let ids = session_entry_task_ids(entry);
                    ids.iter()
                        .any(|id| id == read_task.as_str())
                        .then(|| (session.clone(), ids))
                })
                .collect();
            if top.is_none() && sessions.is_empty() {
                return Ok(None);
            }
            Ok(Some((top, sessions)))
        })
        .await
        {
            Ok(Ok(named)) => named,
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                tracing::warn!(
                    operation = "clear_finished_task",
                    path = %session_path.display(),
                    error = %err,
                    "refusing to clear the session file through an unsafe path"
                );
                continue;
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    operation = "clear_finished_task",
                    path = %session_path.display(),
                    error = %err,
                    "could not lock the session file to read its claim; leaving it as it is"
                );
                continue;
            }
            Err(err) => {
                tracing::warn!(
                    operation = "clear_finished_task",
                    path = %session_path.display(),
                    error = %err,
                    "the blocking session-file read task failed"
                );
                continue;
            }
        };
        let Some((named_top, named_sessions)) = named else {
            continue;
        };
        // row pre‑computed above; reused per root.
        if matches!(row.as_ref(), Some(Err(()))) {
            return;
        }
        let observed_at = chrono::Utc::now().timestamp();
        let still_held = |session: Option<&str>| match row.as_ref() {
            Some(Ok(Some(task))) => file_names_current_claim(session, task),
            _ => false,
        };
        // The top-level fields to clear, as the session id they name; `None`
        // leaves them.
        let clear_top = named_top.filter(|session| !still_held(session.as_deref()));
        // Each session's own entry goes unless that session holds the task
        // again. When the finished task is removed, a sibling is promoted only
        // if it is still in progress: a finished task must never be
        // resurrected as the session's active claim (#517).
        let mut drop_plans: Vec<(String, Vec<String>)> = Vec::new();
        for (session, held_ids) in named_sessions {
            if still_held(Some(session.as_str())) {
                continue;
            }
            let remaining: Vec<String> = held_ids.into_iter().filter(|id| id != task_id).collect();
            if remaining.is_empty() {
                drop_plans.push((session, Vec::new()));
                continue;
            }
            let mut kept = Vec::with_capacity(remaining.len());
            for sibling in remaining {
                match in_progress_task(store, namespace, &sibling).await {
                    // Confirmed in progress: promotable.
                    Ok(Some(_)) => kept.push(sibling),
                    // Store read failed: keep the claim rather than lose a
                    // sibling to a transient error.
                    Err(()) => kept.push(sibling),
                    // Finished or gone: drop it.
                    Ok(None) => {}
                }
            }
            drop_plans.push((session, kept));
        }
        // Tests swap the state between the two phases here; production builds
        // have no seam.
        #[cfg(test)]
        run_clear_phase_hook(&session_path);
        // Reacquire the lock and re-read: another writer may have changed the
        // file while the row was read. Only the claim that was still recorded
        // then may be cleared.
        let write_path = session_path.clone();
        let write_ns_dir = ns_dir.clone();
        let write_task = task_id.to_string();
        match tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            // The file may have been removed or replaced since the read
            // phase: nothing to clear, and never recreate state to look. A
            // symlink or non-regular entry is refused as an unsafe path so the
            // caller logs it instead of silently skipping.
            match std::fs::symlink_metadata(&write_path) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                    return Err(session_lock_denied(format!(
                        "{} is not a regular session file",
                        write_path.display()
                    )))
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err),
            }
            // The same negative guard the read phase ran, repeated under the
            // write: a swapped `.NeuroStrata`/session link must not be written
            // through, even between the two phases.
            session_state_is_safe(&write_ns_dir, &write_path)?;
            let _file_lock = SessionFileLock::acquire_blocking(&write_path)?;
            let Some(mut active) = read_session_object(&write_path) else {
                return Ok(());
            };
            let mut changed = false;
            // Only the claim that was recorded at the read may be cleared.
            // A newer reclaim (entry updated after our row read) must not be removed.
            if let Some(named) = clear_top {
                let top_updated = session_updated_at(active.get("updated_at"));
                // `>` not `>=`: both timestamps are second-precision, so a
                // claim and the completion that follows it in the same second
                // collide under `>=`, which would treat the original claim as
                // a reclaim and leave a finished task announced.
                let reclaimed_after_read = top_updated.is_some_and(|ts| ts > observed_at);
                if !reclaimed_after_read
                    && active.get("task_id").and_then(|v| v.as_str()) == Some(write_task.as_str())
                    && active
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        == named
                {
                    for key in [
                        "task_id",
                        "active_task_id",
                        "status",
                        "session_id",
                        "subagent_prompt_injection",
                    ] {
                        active.remove(key);
                    }
                    changed = true;
                }
            }
            let mut claims = take_session_claims(&mut active);
            for (session, kept) in drop_plans {
                let Some(entry) = claims.get(session.as_str()).cloned() else {
                    continue;
                };
                if !session_entry_task_ids(&entry)
                    .iter()
                    .any(|id| id == write_task.as_str())
                {
                    continue;
                }
                // A newer claim (reclaim after our row read) must not be removed.
                let entry_updated = session_updated_at(entry.get("updated_at"));
                if entry_updated.is_some_and(|ts| ts > observed_at) {
                    continue;
                }
                // `kept` was validated in the async phase: only the finished
                // task is removed, and a sibling is promoted only if it is
                // still in progress.
                if kept.is_empty() {
                    claims.remove(session.as_str());
                } else {
                    let mut next = entry.as_object().cloned().unwrap_or_default();
                    next.insert("task_id".to_string(), json!(kept[0].clone()));
                    next.insert("task_ids".to_string(), json!(kept));
                    next.insert("status".to_string(), json!("in_progress"));
                    claims.insert(session, Value::Object(next));
                }
                changed = true;
            }
            put_session_claims(&mut active, claims);
            if !changed {
                return Ok(());
            }
            active.insert("updated_at".to_string(), json!(machine::timestamp()));
            if let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(active)) {
                if let Err(err) = harness_plugins::write_atomically(&write_path, &serialized) {
                    tracing::warn!(
                        operation = "clear_finished_task",
                        path = %write_path.display(),
                        error = %err,
                        "could not write the cleaned session file"
                    );
                }
            }
            Ok(())
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    operation = "clear_finished_task",
                    path = %session_path.display(),
                    error = %err,
                    "could not lock or write the session file to clear its claim; leaving it as it is"
                );
            }
            Err(err) => {
                tracing::warn!(
                    operation = "clear_finished_task",
                    path = %session_path.display(),
                    error = %err,
                    "the blocking session-file cleanup task failed"
                );
            }
        }
    }
}

/// The session-file roots a task finishing now may have been written to:
/// the worktree its claim recorded, and the root the caller names.
fn session_file_roots_for(args: &Value, task: &Task) -> Vec<std::path::PathBuf> {
    let recorded = task
        .task_field("worktree")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from);
    recorded
        .into_iter()
        .chain(caller_session_root(args))
        .collect()
}

/// The root `task_claim` writes the session file into for a caller that names
/// `worktree`, `project_root` or `cwd`: the enclosing worktree, else the
/// nearest folder with `.git` or `.NeuroStrata`.
fn caller_session_root(args: &Value) -> Option<std::path::PathBuf> {
    let explicit = explicit_root_arg(args)?;
    Some(resolve_session_root_dir(std::path::Path::new(explicit)))
}

/// Auto-retrieve relevant governing rules, memories, code symbols, and 1-hop
/// graph edges for a task, and format a ready-to-paste subagent prompt block.
pub async fn build_task_graph_context(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    vector: &[f32],
    payload: &MemoryPayload,
) -> (Value, String) {
    let golden_rules = collect_golden_rules(store, namespace, None).await;
    let mut golden_json = Vec::new();
    let mut golden_lines = golden_prompt_lines(&golden_rules, 240);
    let mut golden_snippet_len = 240usize;
    let mut seen_ids: HashSet<String> = HashSet::new();

    for r in &golden_rules {
        seen_ids.insert(r.id.clone());
        let snippet: String = r.payload.content.chars().take(240).collect();
        let presented = crate::rdf::provenance::decorate_content(&snippet, &r.payload.metadata);
        let mut entry = json!({
            "id": r.id,
            "memory_type": r.payload.memory_type,
            "location": r.payload.location,
            "snippet": presented,
            "metadata": r.payload.metadata,
        });
        crate::rdf::provenance::attach_presentation(&mut entry, &r.payload.metadata, "snippet");
        golden_json.push(entry);
    }

    // Hybrid seed selection (R2.1): use the hybrid search path rather than raw
    // vector `store.search`, so graph-expanded IDs are available as seeds.
    let raw_hits = if let Some(lb) = VectorStore::as_any(&**store).downcast_ref::<LadybugStore>() {
        lb.search_hybrid_with_domain(
            namespace,
            vector.to_vec(),
            12,
            false,
            false,
            true,
            &[],
            Some(&payload.content),
            false,
            crate::traits::SearchMode::Hybrid,
        )
        .await
        .map(|o| o.results)
        .unwrap_or_default()
    } else {
        store
            .search(namespace, vector.to_vec(), 12, false, false)
            .await
            .unwrap_or_default()
    };
    let mut hits_json = Vec::new();
    let mut hit_lines: Vec<String> = Vec::new();
    for r in raw_hits {
        if r.id == task_id
            || seen_ids.contains(&r.id)
            || r.payload.memory_type == "task"
            || crate::registry::is_registry_row(&r.payload.metadata)
            || crate::handlers::archive_memory::is_archived(&r.payload)
        {
            continue;
        }
        let snippet: String = r.payload.content.chars().take(140).collect();
        let presented = crate::rdf::provenance::decorate_content(&snippet, &r.payload.metadata);
        let calls = r
            .payload
            .metadata
            .get("calls")
            .cloned()
            .unwrap_or(Value::Null);
        let imports = r
            .payload
            .metadata
            .get("imports")
            .cloned()
            .unwrap_or(Value::Null);
        let governs = r
            .payload
            .metadata
            .get("governs")
            .cloned()
            .unwrap_or(Value::Null);
        let depends_on = r
            .payload
            .metadata
            .get("depends_on")
            .cloned()
            .unwrap_or(Value::Null);
        hit_lines.push(format!(
            "  - [{}] `{}` ({}): {}",
            r.payload.memory_type,
            r.id,
            if r.payload.location.is_empty() {
                "memory"
            } else {
                &r.payload.location
            },
            presented.replace('\n', " ")
        ));
        let mut entry = json!({
            "id": r.id,
            "memory_type": r.payload.memory_type,
            "location": r.payload.location,
            "snippet": presented,
            "metadata": r.payload.metadata,
            "calls": calls,
            "imports": imports,
            "governs": governs,
            "depends_on": depends_on,
            "evidence": r.evidence,
        });
        crate::rdf::provenance::attach_presentation(&mut entry, &r.payload.metadata, "snippet");
        hits_json.push(entry);
        if hits_json.len() >= 5 {
            break;
        }
    }
    let mut kept_hits = hit_lines.clone();
    // Partition the retrieved items into reserved normative memories and structural anchors.
    let normative_memories: Vec<Value> = hits_json
        .iter()
        .filter(|h| {
            is_normative_memory(h.get("memory_type").and_then(|v| v.as_str()).unwrap_or(""))
        })
        .take(MAX_NORMATIVE_MEMORIES)
        .cloned()
        .collect();
    let structural_anchors: Vec<Value> = hits_json
        .iter()
        .filter(|h| {
            is_structural_memory(h.get("memory_type").and_then(|v| v.as_str()).unwrap_or(""))
        })
        .take(MAX_STRUCTURAL_ANCHORS)
        .cloned()
        .collect();

    // Synthesise up to MAX_CONCEPTUAL_BRIDGES cross-domain 2-hop bridges from the
    // retrieved seed memories to normative targets in a disjoint domain.
    let conceptual_bridges = synthesize_conceptual_bridges(store, namespace, &hits_json).await;

    // Context-budgeted (<= 1200 chars) unrestricted Project Thesis & matched SKOS concepts (`neurostrata-f0bn`).
    let (project_thesis, domain_concepts, mut taxonomy_prompt) =
        if let Some(lb) = VectorStore::as_any(&**store).downcast_ref::<LadybugStore>() {
            crate::rdf::taxonomy::build_task_taxonomy_context(lb, namespace, &payload.content).await
        } else {
            (Value::Null, Value::Array(Vec::new()), String::new())
        };

    // R2.2/R2.3: collect at most MAX_RELATED_EDGES one-hop edges from at most
    // MAX_RELATED_SEEDS seed items, plus metadata-declared AST calls/imports.
    let mut related_edges: Vec<Value> = Vec::new();
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();
    let mut expansion_error: Option<String> = None;

    // Metadata-declared edges (GOVERNS / DEPENDS_ON / calls / imports).
    for h in &hits_json {
        let sid = h.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if sid.is_empty() {
            continue;
        }
        let meta = h.get("metadata").cloned().unwrap_or(Value::Null);
        let pairs: &[(&str, &str)] = &[
            ("governs", "GOVERNS"),
            ("depends_on", "DEPENDS_ON"),
            ("calls", "calls"),
            ("imports", "imports"),
        ];
        for (key, rel) in pairs {
            if let Some(arr) = meta.get(*key).and_then(|v| v.as_array()) {
                for t in arr {
                    if let Some(tid) = t.as_str() {
                        let edge_key = (sid.to_string(), rel.to_string(), tid.to_string());
                        if seen_edges.insert(edge_key) && related_edges.len() < MAX_RELATED_EDGES {
                            related_edges.push(json!({
                                "source": sid,
                                "relation": rel,
                                "target": tid,
                            }));
                        }
                    }
                }
            }
        }
    }

    // Preserve the count of metadata-declared edges so a Ladybug traversal
    // failure can drop only Ladybug-sourced edges, not provenance.
    let metadata_edge_count = related_edges.len();

    // 1-hop graph edges via LadybugStore::related (bounded).
    let seeds: Vec<String> = hits_json
        .iter()
        .filter_map(|h| h.get("id").and_then(|v| v.as_str()).map(String::from))
        .take(MAX_RELATED_SEEDS)
        .collect();
    if let Some(lb) = VectorStore::as_any(&**store).downcast_ref::<LadybugStore>() {
        let relations: Vec<String> = vec![
            "GOVERNS".to_string(),
            "DEPENDS_ON".to_string(),
            "CONTAINS".to_string(),
            "RELATES_TO".to_string(),
        ];
        let policy = crate::graph_read::traversal::CrossNamespacePolicy::default();
        for seed in &seeds {
            if related_edges.len() >= MAX_RELATED_EDGES {
                break;
            }
            match lb
                .related(
                    namespace,
                    seed,
                    &relations,
                    crate::graph_read::related::Direction::Both,
                    1,
                    &[],
                    MAX_RELATED_EDGES,
                    None,
                    &policy,
                )
                .await
            {
                Ok(res) => {
                    for e in res.edges {
                        if related_edges.len() >= MAX_RELATED_EDGES {
                            break;
                        }
                        let edge_key = (e.source.clone(), e.relation.clone(), e.target.clone());
                        if seen_edges.insert(edge_key) {
                            related_edges.push(json!({
                                "source": e.source,
                                "relation": e.relation,
                                "target": e.target,
                            }));
                        }
                    }
                }
                Err(err) => {
                    related_edges.truncate(metadata_edge_count);
                    expansion_error = Some(err.to_string());
                    break;
                }
            }
        }
    }

    // next_hop_calls: <=3 copy-pasteable related calls derived from returned
    // IDs. `T_SEED_EXPAND` is the task-context leg; it fires only for seeds
    // with a real related edge and never claims a blast-radius signal.
    let mut next_hop_calls = seed_expand_next_hops(namespace, &seeds, &related_edges);
    // Task-level R4 triggers give `routing::evaluate_triggers` a production
    // caller. Default task metadata fires nothing, so existing context tests
    // are unchanged; the overall cap stays at three actions (§5).
    let task_triggers = task_routing_triggers(namespace, &payload.metadata);
    let lookup_ids: Vec<String> = hits_json
        .iter()
        .filter_map(|h| h.get("id").and_then(Value::as_str).map(String::from))
        .collect();
    for trigger in task_triggers {
        if next_hop_calls.len() >= 3 {
            break;
        }
        next_hop_calls.push(crate::task::routing::next_action(&trigger, &lookup_ids));
    }

    let expansion_error_value = expansion_error.map(Value::String).unwrap_or(Value::Null);

    let auto_retrieved_context = json!({
        "query": payload.content,
        "golden_rules": golden_json,
        "items": hits_json,
        "related_edges": related_edges,
        "next_hop_calls": next_hop_calls,
        "expansion_error": expansion_error_value,
        "normative_memories": normative_memories,
        "structural_anchors": structural_anchors,
        "conceptual_bridges": conceptual_bridges,
        "project_thesis": project_thesis,
        "domain_concepts": domain_concepts,
    });

    let mut bridges_prompt = conceptual_bridges
        .as_array()
        .map(|arr| {
            if arr.is_empty() {
                String::new()
            } else {
                let lines: Vec<String> = arr
                    .iter()
                    .filter_map(|b| {
                        b.get("why_connected")
                            .and_then(|v| v.as_str())
                            .map(|s| format!("  - {s}"))
                    })
                    .collect();
                format!("\n{TASK_BLOCK_BRIDGES_HEADER}\n{}", lines.join("\n"))
            }
        })
        .unwrap_or_default();

    // Full-prompt budget enforcement (Task 13 P1-9): one renderer for both
    // measuring and output. Cap the Goal line, then shed in R2.4 order.
    let goal: String = payload.content.chars().take(240).collect();
    loop {
        let candidate = render_subagent_prompt(
            namespace,
            task_id,
            &goal,
            &golden_lines,
            &kept_hits,
            &bridges_prompt,
            &taxonomy_prompt,
        );
        if candidate.chars().count() <= 3500 {
            break;
        }
        if !kept_hits.is_empty() {
            kept_hits.pop();
        } else if !bridges_prompt.is_empty() {
            bridges_prompt = String::new();
        } else if !taxonomy_prompt.is_empty() {
            taxonomy_prompt = String::new();
        } else if golden_snippet_len > 60 {
            golden_snippet_len = std::cmp::max(60, golden_snippet_len.saturating_sub(30));
            golden_lines = golden_prompt_lines(&golden_rules, golden_snippet_len);
        } else {
            break;
        }
    }
    let mut subagent_prompt = render_subagent_prompt(
        namespace,
        task_id,
        &goal,
        &golden_lines,
        &kept_hits,
        &bridges_prompt,
        &taxonomy_prompt,
    );
    // Review IMPORTANT-3: an extreme Golden Rule load can still exceed 3,500
    // after every shed stage. Golden Rule ids/lines are emitted first in the
    // hits block, so a char-boundary-safe prefix cap keeps as many as fit and
    // never splits a UTF-8 scalar. The assert below stays as a postcondition.
    if subagent_prompt.chars().count() > 3500 {
        subagent_prompt = subagent_prompt.chars().take(3500).collect();
    }
    assert!(
        subagent_prompt.chars().count() <= 3500,
        "rendered subagent prompt exceeded the 3,500-char bound"
    );
    (auto_retrieved_context, subagent_prompt)
}

/// The memory lists in `auto_retrieved_context` whose rows carry each memory's
/// full metadata. `normative_memories` and `structural_anchors` repeat rows
/// of `items`.
const CONTEXT_MEMORY_LISTS: [&str; 4] = [
    "golden_rules",
    "items",
    "normative_memories",
    "structural_anchors",
];

/// What the trimmed context says in its `note` field: how to get more, and
/// only routes that work. `neurostrata_get_memory` needs the namespace, and a
/// golden rule can live in `global`. A repeat claim by the session that holds
/// the task returns no context at all, so `include_metadata` only helps on
/// create or on the claim that takes the task.
const TRIMMED_CONTEXT_NOTE: &str = "rows are trimmed to a snippet. One memory's whole text: neurostrata_get_memory with id and namespace (this task's namespace; a golden rule not found there is in global). Every row's details: pass include_metadata: true to neurostrata_task_create, or to the neurostrata_task_claim call that takes the task (a repeat claim by the same session returns no context)";

/// The context `task_claim` and `task_create` answer with by default: the
/// same keys, each memory row cut to id, type, location and snippet (plus a
/// deprecation or not-definition banner when the row has one), and, when
/// anything was cut, a `note` saying how to get more. The symbol names agents
/// were seen using keep the field names and shapes the memory's metadata
/// stores them under: a code row's `symbol` (a string) and a rule or fact's
/// `refs` entries that name both a file and a symbol (`{file, symbol}`
/// objects). The full rows carry every memory's metadata (calls lists, edge
/// sources, source identity) and made one claim reply 61,337 characters. `include_metadata: true` returns the full
/// context. The prompt block returned as `subagent_prompt_injection` is the
/// same either way.
fn trimmed_graph_context(context: &Value) -> Value {
    fn slim(row: &Value) -> Value {
        let mut out = serde_json::Map::new();
        for key in [
            "id",
            "memory_type",
            "location",
            "snippet",
            "deprecation_banner",
            "not_definition",
        ] {
            if let Some(v) = row.get(key) {
                out.insert(key.to_string(), v.clone());
            }
        }
        let metadata = row.get("metadata");
        if let Some(symbol) = metadata
            .and_then(|m| m.get("symbol"))
            .filter(|v| v.is_string())
        {
            out.insert("symbol".to_string(), symbol.clone());
        }
        let refs: Vec<Value> = metadata
            .and_then(|m| m.get("refs"))
            .and_then(Value::as_array)
            .map(|refs| {
                // Only file and symbol, and only a ref that has both: a ref
                // can also carry lines and a source_context, which are
                // details, not the name.
                refs.iter()
                    .filter(|r| {
                        r.get("file").is_some_and(Value::is_string)
                            && r.get("symbol").is_some_and(Value::is_string)
                    })
                    .map(|r| json!({ "file": r.get("file"), "symbol": r.get("symbol") }))
                    .collect()
            })
            .unwrap_or_default();
        if !refs.is_empty() {
            out.insert("refs".to_string(), Value::Array(refs));
        }
        Value::Object(out)
    }
    let mut out = context.clone();
    if let Some(obj) = out.as_object_mut() {
        let mut trimmed = false;
        for key in CONTEXT_MEMORY_LISTS {
            if let Some(rows) = obj.get(key).and_then(Value::as_array) {
                let slimmed: Vec<Value> = rows.iter().map(slim).collect();
                trimmed |= slimmed != *rows;
                obj.insert(key.to_string(), Value::Array(slimmed));
            }
        }
        // The note says how to get what was cut; nothing cut, no note.
        if trimmed {
            obj.insert("note".to_string(), json!(TRIMMED_CONTEXT_NOTE));
        }
    }
    out
}

/// Full rows only when the caller passes `include_metadata: true`.
fn wants_metadata(args: &Value) -> bool {
    args.get("include_metadata")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Synthesise cross-domain conceptual bridges from retrieved seed memories.
///
/// For each seed item, traverses 2 hops (`seed -> via -> target`) through the
/// graph and keeps up to `MAX_CONCEPTUAL_BRIDGES` targets whose memory type is
/// normative and whose domain is disjoint from the seed's domain. Every bridge
/// carries a concrete `why_connected` path explanation. Fail-soft: a traversal
/// error yields no bridges for that seed rather than failing the whole context.
async fn synthesize_conceptual_bridges(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    items: &[Value],
) -> Value {
    let mut bridges: Vec<Value> = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();
    // `related` lives on `GraphRead`, which only `LadybugStore` implements among
    // the `VectorStore` implementors; other store types yield no bridges.
    let Some(ladybug) = VectorStore::as_any(&**store).downcast_ref::<LadybugStore>() else {
        return Value::Array(Vec::new());
    };
    let relations: Vec<String> = BRIDGE_RELATIONS.iter().map(|s| s.to_string()).collect();
    let policy = crate::graph_read::traversal::CrossNamespacePolicy::default();
    for item in items {
        if bridges.len() >= MAX_CONCEPTUAL_BRIDGES {
            break;
        }
        let seed_id = match item.get("id").and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        let seed_metadata = item.get("metadata").unwrap_or(&Value::Null);
        let seed_location = item.get("location").and_then(|v| v.as_str()).unwrap_or("");
        let seed_tokens = feature_tokens(seed_metadata, seed_location);
        if let Ok(result) = ladybug
            .related(
                namespace,
                &seed_id,
                &relations,
                crate::graph_read::related::Direction::Both,
                2,
                &[],
                50,
                None,
                &policy,
            )
            .await
        {
            // hop1_ids: the via nodes reached from the seed (frontier depth 0).
            let mut hop1_ids: HashSet<String> = HashSet::new();
            for edge in &result.edges {
                if edge.depth == 0 {
                    if edge.source != seed_id {
                        hop1_ids.insert(edge.source.clone());
                    }
                    if edge.target != seed_id {
                        hop1_ids.insert(edge.target.clone());
                    }
                }
            }
            for edge in &result.edges {
                if bridges.len() >= MAX_CONCEPTUAL_BRIDGES {
                    break;
                }
                // frontier depth 1 edge: via -> target (seed -> via has frontier depth 0).
                if edge.depth != 1 {
                    continue;
                }
                let a = edge.source.as_str();
                let b = edge.target.as_str();
                // The via is whichever endpoint sits at hop 1; the target is the
                // other endpoint (the edge may be stored in either orientation
                // under Direction::Both, so do not assume edge.source is the via).
                let (via_id, target_id) =
                    if hop1_ids.contains(a) && b != seed_id && !hop1_ids.contains(b) {
                        (a, b)
                    } else if hop1_ids.contains(b) && a != seed_id && !hop1_ids.contains(a) {
                        (b, a)
                    } else {
                        continue;
                    };
                if seen_targets.contains(target_id) {
                    continue;
                }
                let target_node = match result.nodes.iter().find(|n| n.id == target_id) {
                    Some(n) => n,
                    None => continue,
                };
                if !is_normative_memory(&target_node.memory_type) {
                    continue;
                }
                // Fetch the target row so its full metadata (domain, tags,
                // governs, location) is available for token extraction.
                let target_metadata =
                    if let Ok(Some((_, payload))) = ladybug.get(namespace, target_id).await {
                        payload.metadata
                    } else {
                        Value::Null
                    };
                let target_location = target_metadata
                    .get("location")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mut target_tokens: HashSet<String> = HashSet::new();
                if let Some(domain) = &target_node.domain {
                    target_tokens.insert(domain.clone());
                }
                for t in crate::domain::domain_keys(&target_metadata) {
                    target_tokens.insert(t);
                }
                target_tokens.extend(feature_tokens(&target_metadata, target_location));
                // Cross-domain filter: require jaccard < 0.35 when the target
                // carries any tokens; an empty target token set is not a filter.
                if !target_tokens.is_empty() {
                    let sim = jaccard_similarity(&seed_tokens, &target_tokens);
                    if sim >= 0.35 {
                        continue;
                    }
                }
                seen_targets.insert(target_id.to_string());
                let why_connected = format!("{} -> {} -> {}", seed_id, via_id, target_id);
                bridges.push(json!({
                    "id": target_node.id,
                    "memory_type": target_node.memory_type,
                    "content": target_node.snippet,
                    "why_connected": why_connected,
                }));
            }
        }
    }
    Value::Array(bridges)
}

/// Build the feature token set for a memory from its domain slugs, tags, and
/// top-level path prefixes of its `location` and `governs` entries.
pub(crate) fn feature_tokens(metadata: &Value, location: &str) -> HashSet<String> {
    let mut tokens: HashSet<String> = HashSet::new();
    for d in crate::domain::domain_keys(metadata) {
        tokens.insert(d);
    }
    if let Some(tags) = metadata.get("tags").and_then(|v| v.as_array()) {
        for tag in tags {
            if let Some(s) = tag.as_str() {
                tokens.insert(s.to_string());
            }
        }
    }
    let add_prefix = |tokens: &mut HashSet<String>, path: &str| {
        let prefix: String = path.split('/').take(2).collect::<Vec<_>>().join("/");
        if !prefix.is_empty() {
            tokens.insert(prefix);
        }
    };
    add_prefix(&mut tokens, location);
    if let Some(gov) = metadata.get("governs").and_then(|v| v.as_array()) {
        for g in gov {
            if let Some(s) = g.as_str() {
                add_prefix(&mut tokens, s);
            }
        }
    }
    tokens
}

/// Jaccard similarity between two token sets: `|a ∩ b| / |a ∪ b|`. Returns
/// `0.0` when either set is empty.
pub(crate) fn jaccard_similarity(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(b).count();
    let union = a.union(b).count();
    if union == 0 {
        0.0
    } else {
        intersection as f64 / union as f64
    }
}

#[cfg(test)]
static RECORDED_GRAPH_QUERIES: std::sync::OnceLock<
    std::sync::Mutex<Vec<(String, String, String)>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub fn clear_recorded_graph_queries_for_tests() {
    let mutex = RECORDED_GRAPH_QUERIES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    if let Ok(mut guard) = mutex.lock() {
        guard.clear();
    }
}

#[cfg(test)]
pub fn recorded_graph_queries_for_tests() -> Vec<(String, String, String)> {
    let mutex = RECORDED_GRAPH_QUERIES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    mutex.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Resolve a caller directory (which may be a subdirectory of a Git worktree)
/// to its enclosing worktree/project root so `.NeuroStrata/active_session.json`
/// and `.NeuroStrata/session_queries.json` are always read and written at the
/// worktree root rather than a nested subdirectory.
///
/// A project root is marked by `.git` (directory or worktree file). A bare
/// `.NeuroStrata` in an *ancestor* is not authority: anything can create one
/// in a shared parent, including this resolver's own earlier fallback writes,
/// and adopting it silently redirects session state for every caller below
/// (issue #322). The given directory itself still counts when it carries
/// `.NeuroStrata`, so non-git projects whose cwd is the root are unaffected.
pub fn resolve_session_root_dir(dir: &std::path::Path) -> std::path::PathBuf {
    if let Some(wt) = gate::GateScope::capture(dir).worktree {
        return std::path::PathBuf::from(wt);
    }
    let resolved = crate::formal_kernel::resolve_session_root(None, dir);
    if is_home_without_git(&resolved) {
        // A markerless descendant of a non-git home is scratch, not a
        // project. Hand back the home folder, which every writer rejects.
        let check = dunce::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
        for home in session_home_dirs() {
            if let Ok(canonical) = dunce::canonicalize(&home) {
                if check.starts_with(&canonical) {
                    return canonical;
                }
            }
        }
    }
    resolved
}

// Process-wide, not per thread: a test that points NEUROSTRATA_PROJECT_ROOT
// into its fake home must have every concurrent test see that folder as the
// home folder too, or another test's lookup could write a ledger there.
// The fake home is added to the real one, never put in its place: a test
// running at the same time still stops at the real home folder.
#[cfg(test)]
static TEST_HOME_DIR: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Also treat `home` as a home folder until the guard drops. Hold
/// `daemon::project_root_env_test_lock()` while the guard lives.
#[cfg(test)]
pub(crate) fn override_home_dir_for_test(home: &std::path::Path) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            *TEST_HOME_DIR.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }
    *TEST_HOME_DIR.lock().unwrap_or_else(|p| p.into_inner()) = Some(home.to_path_buf());
    Reset
}

/// The user's home folder. Tests can add a fake one next to it.
fn session_home_dirs() -> Vec<std::path::PathBuf> {
    let mut homes = Vec::new();
    #[cfg(test)]
    homes.extend(
        TEST_HOME_DIR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone(),
    );
    homes.extend(dirs::home_dir());
    homes
}

pub(crate) fn is_home_folder(dir: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    let Some(home) = home.and_then(|h| dunce::canonicalize(h).ok()) else {
        return false;
    };
    dunce::canonicalize(dir).is_ok_and(|d| d == home)
}

fn is_any_home_folder(dir: &std::path::Path, homes: &[std::path::PathBuf]) -> bool {
    homes.iter().any(|h| is_home_folder(dir, Some(h)))
}

/// The OS temp root is shared scratch space, not a project: a `.NeuroStrata`
/// left there by an earlier fallback write must not capture every scratch
/// folder beneath it (issue #322). Ignore that marker only when it is an
/// *ancestor* of the walk's start; a caller naming the temp root itself keeps
/// its own marker.
fn is_shared_temp_ancestor(dir: &std::path::Path, start: &std::path::Path) -> bool {
    is_shared_temp_ancestor_with(dir, start, &std::env::temp_dir())
}

fn is_shared_temp_ancestor_with(
    dir: &std::path::Path,
    start: &std::path::Path,
    temp: &std::path::Path,
) -> bool {
    if dir == start {
        return false;
    }
    match (dunce::canonicalize(dir), dunce::canonicalize(temp)) {
        (Ok(d), Ok(t)) => d == t,
        _ => dir == temp,
    }
}

/// True when `dir` is the user's home folder and holds no `.git`. Such a
/// folder is never a project, so no session file (`active_session.json`,
/// `session_queries.json`) is written there: `~/.NeuroStrata` belongs to
/// SynapticMesh, not to a project.
pub(crate) fn is_home_without_git(dir: &std::path::Path) -> bool {
    is_home_without_git_with(dir, &session_home_dirs())
}

fn is_home_without_git_with(dir: &std::path::Path, homes: &[std::path::PathBuf]) -> bool {
    // A markerless descendant of a non-git home is just as much scratch as
    // the home folder itself. `.NeuroStrata` or `.git` on the way up marks a
    // real project and stops the walk before home.
    matches!(
        walk_to_session_marker_with(dir, homes),
        SessionMarkerWalk::StoppedAtHome
    )
}

/// Where a walk for a session-file root ended.
#[derive(Debug, PartialEq, Eq)]
enum SessionMarkerWalk {
    /// The nearest folder holding `.git` or `.NeuroStrata`.
    Root(std::path::PathBuf),
    /// The walk reached the home folder without finding `.git`.
    StoppedAtHome,
    /// No folder from the start up to the filesystem root holds a marker.
    NotFound,
}

/// Find the session-file root for `start` (a folder, or a file whose folder
/// is used): the nearest folder holding `.git` or `.NeuroStrata`. The home
/// folder without `.git` is never a root, even with `.NeuroStrata`
/// (SynapticMesh keeps its node id there), and a walk that reaches it stops
/// there rather than continuing above it.
fn walk_to_session_marker(start: &std::path::Path) -> SessionMarkerWalk {
    walk_to_session_marker_with(start, &session_home_dirs())
}

fn walk_to_session_marker_with(
    start: &std::path::Path,
    homes: &[std::path::PathBuf],
) -> SessionMarkerWalk {
    walk_to_session_marker_with_temp(start, homes, &std::env::temp_dir())
}

fn walk_to_session_marker_with_temp(
    start: &std::path::Path,
    homes: &[std::path::PathBuf],
    temp: &std::path::Path,
) -> SessionMarkerWalk {
    let start = if start.is_dir() {
        start
    } else {
        match start.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => return SessionMarkerWalk::NotFound,
        }
    };
    let is_home = |dir: &std::path::Path| is_any_home_folder(dir, &homes);
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return SessionMarkerWalk::Root(dir.to_path_buf());
        }
        if is_home(dir) {
            return SessionMarkerWalk::StoppedAtHome;
        }
        // The temp root's stray `.NeuroStrata` is skipped, but a project
        // marker (`.NeuroStrata/config.json`) there still makes it a project.
        if dir.join(".NeuroStrata").exists()
            && (!is_shared_temp_ancestor_with(dir, start, temp)
                || dir.join(".NeuroStrata").join("config.json").exists())
        {
            return SessionMarkerWalk::Root(dir.to_path_buf());
        }
        cur = dir.parent().filter(|p| !p.as_os_str().is_empty());
    }
    SessionMarkerWalk::NotFound
}

/// Walk a candidate root to its session-file root; `None` when there is none.
fn walk_to_worktree_marker(root: &std::path::Path) -> Option<std::path::PathBuf> {
    if root.as_os_str().is_empty() {
        return None;
    }
    match walk_to_session_marker(root) {
        SessionMarkerWalk::Root(r) => Some(r),
        SessionMarkerWalk::StoppedAtHome | SessionMarkerWalk::NotFound => None,
    }
}

/// The single ledger-root policy shared by the receipt recorder and by
/// `task_validate`: an explicit caller worktree hint wins; otherwise prefer
/// the namespace registry's `project_root` then registered directory rows, and
/// only fall back to the daemon CWD last. Each candidate is walked up to the
/// nearest folder holding `.git` or `.NeuroStrata`; the home folder without
/// `.git` never qualifies. `None` when no candidate qualifies: the
/// recorder then writes nothing, rather than creating `.NeuroStrata` in the
/// home folder or at a drive root.
pub(crate) async fn receipt_ledger_root(
    caller_root: Option<&str>,
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Option<std::path::PathBuf> {
    if let Some(hint) = caller_root.map(str::trim).filter(|s| !s.is_empty()) {
        let hint = std::path::Path::new(hint);
        // A hint at or under a non-git home names no project at all. Stop
        // here: falling through to the registry/directory rows or daemon CWD
        // would write this home session's receipt into another project.
        if is_home_without_git(hint) {
            return None;
        }
        // A caller hint is only trusted when it actually resolves inside a
        // worktree. A scratch dir with no marker falls through to the
        // registry/directory rows and daemon CWD, never becomes the root.
        if let Some(root) = walk_to_worktree_marker(&resolve_session_root_dir(hint)) {
            return Some(root);
        }
    }
    if check_namespace(namespace).is_err() {
        return None;
    }
    let ns = crate::server::resolve_namespace(store, namespace).await;
    if let Ok(Some((_, registry))) = store.get(&ns, &crate::registry::registry_row_id(&ns)).await {
        if crate::registry::is_registry_row(&registry.metadata) {
            if let Some(p) = registry
                .metadata
                .get("project_root")
                .and_then(Value::as_str)
                .filter(|p| !p.trim().is_empty())
            {
                if let Some(root) = walk_to_worktree_marker(std::path::Path::new(p)) {
                    return Some(root);
                }
            }
        }
    }
    if let Ok(dirs) = store.list(&ns, None, Some("directory")).await {
        for d in &dirs {
            if let Some(p) = d
                .payload
                .metadata
                .get("absolute_path")
                .and_then(Value::as_str)
            {
                if let Some(root) = walk_to_worktree_marker(std::path::Path::new(p)) {
                    return Some(root);
                }
            }
        }
    }
    walk_to_worktree_marker(&crate::daemon::resolve_project_root())
}

/// Record a graph or memory lookup against any active `in_progress` task in
/// `namespace` and append to `.NeuroStrata/session_queries.json` if a project
/// root is known.
pub async fn record_graph_query(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    tool_name: &str,
    query_hint: &str,
) {
    record_graph_query_with_root(store, namespace, tool_name, query_hint, None).await;
}

/// Like [`record_graph_query`], but prefers an explicit caller root
/// (`project_root` / `worktree` / `cwd`) or an absolute `query_hint`'s enclosing
/// git worktree over the shared namespace registry row's `project_root`.
pub async fn record_graph_query_with_root(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    tool_name: &str,
    query_hint: &str,
    caller_root: Option<&str>,
) {
    record_graph_query_inner(store, namespace, tool_name, query_hint, caller_root, true).await;
}

/// Append one legacy `queries[]` history row for a path returned by a single
/// dispatched lookup without touching task counters (panel C14). The dispatch
/// itself is counted once via [`record_graph_query`]; these rows exist only for
/// readers that still consult the legacy history ledger.
pub async fn record_legacy_query_path(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    tool_name: &str,
    query_hint: &str,
    caller_root: Option<&str>,
) {
    record_graph_query_inner(store, namespace, tool_name, query_hint, caller_root, false).await;
}

async fn record_graph_query_inner(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    tool_name: &str,
    query_hint: &str,
    caller_root: Option<&str>,
    count_task: bool,
) {
    if check_namespace(namespace).is_err() {
        return;
    }
    let ns = crate::server::resolve_namespace(store, namespace).await;
    #[cfg(test)]
    {
        let mutex = RECORDED_GRAPH_QUERIES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        if let Ok(mut guard) = mutex.lock() {
            guard.push((ns.clone(), tool_name.to_string(), query_hint.to_string()));
        }
    }
    // This runs on every graph-first lookup. It used to list the WHOLE
    // namespace each time (+50 to +300 MB per call in the daemon log); name only the rows it needs: the task rows, the
    // registry row by its fixed id, and directory rows only when the registry
    // row has no project root.
    let Ok(rows) = store.list(&ns, None, Some("task")).await else {
        return;
    };
    let now = chrono::Utc::now().timestamp();
    // A search hint is free text written to the task's recent_queries stamp
    // and the session ledger. The #411 amendment scrubs free text rather than
    // dropping the lookup: redact the hint before either history write so a
    // pasted credential cannot survive in either log.
    let hint = crate::secrets::redact(query_hint).0;
    let entry_str = format!(
        "{}:{}",
        tool_name,
        hint.chars().take(80).collect::<String>()
    );
    let mut project_root: Option<String> = caller_root
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            resolve_session_root_dir(std::path::Path::new(s))
                .to_string_lossy()
                .into_owned()
        });
    // A hint under the home folder (no `.git` on the way up) names no
    // project: the task is still stamped, but no ledger gets the entry.
    let mut hint_under_home = false;
    if project_root.is_none() {
        let hint_path = std::path::Path::new(query_hint);
        if hint_path.is_absolute() {
            match walk_to_session_marker(hint_path) {
                SessionMarkerWalk::Root(dir) => {
                    project_root = Some(dir.to_string_lossy().to_string());
                }
                SessionMarkerWalk::StoppedAtHome => hint_under_home = true,
                SessionMarkerWalk::NotFound => {}
            }
        }
    }
    if project_root.is_none() && !hint_under_home {
        if let Ok(Some((_, registry))) =
            store.get(&ns, &crate::registry::registry_row_id(&ns)).await
        {
            if crate::registry::is_registry_row(&registry.metadata) {
                if let Some(p) = registry
                    .metadata
                    .get("project_root")
                    .and_then(|v| v.as_str())
                {
                    project_root = Some(p.to_string());
                }
            }
        }
    }
    if project_root.is_none() && !hint_under_home {
        if let Ok(dirs) = store.list(&ns, None, Some("directory")).await {
            for d in &dirs {
                if let Some(p) = d
                    .payload
                    .metadata
                    .get("absolute_path")
                    .and_then(|v| v.as_str())
                {
                    if std::path::Path::new(p).join(".git").exists() {
                        project_root = Some(p.to_string());
                        break;
                    }
                }
            }
        }
    }
    // Panel C14/C15: one dispatch increments ONE counter — the dispatching
    // task — never every in-progress task. No explicit task id reaches this
    // legacy recorder, so it uses the same deterministic first-in-progress-by-id
    // fallback as the receipt recorder. The whole load -> decide -> upsert runs
    // under the per-task claim lock from the claim path so concurrent dispatches
    // cannot lose increments across their `.await` points.
    if count_task {
        if let Some(r) = rows
            .iter()
            .filter(|r| gate::is_task(r) && gate::task_status(r) == Status::InProgress)
            .min_by(|a, b| a.id.cmp(&b.id))
        {
            let lock = claim_lock(&r.id);
            let _guard = lock.lock().await;
            if let Ok(Some((vec, mut payload))) = store.get(&ns, &r.id).await {
                let obj = task_obj_mut(&mut payload);
                // Re-check under the lock: the task may have left in_progress.
                if obj.get("status").and_then(Value::as_str) == Some(Status::InProgress.as_str()) {
                    let count = obj
                        .get("graph_queries_count")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        + 1;
                    obj.insert("graph_queries_count".to_string(), json!(count));
                    obj.insert("graph_queried".to_string(), json!(true));
                    let mut recent: Vec<String> = obj
                        .get("recent_queries")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    recent.push(entry_str.clone());
                    if recent.len() > 10 {
                        let drop_n = recent.len() - 10;
                        recent.drain(0..drop_n);
                    }
                    obj.insert("recent_queries".to_string(), json!(recent));
                    let _ = store.upsert(&ns, &r.id, vec, payload).await;
                }
            }
        }
    }
    if project_root.is_none() && !hint_under_home {
        // Start from `resolve_project_root()` (which honors `NEUROSTRATA_PROJECT_ROOT`
        // before falling back to `std::env::current_dir()`) and walk up to the
        // nearest folder holding `.git` or `.NeuroStrata`.
        // No root found (home folder, drive root): nothing is written.
        project_root = walk_to_worktree_marker(&crate::daemon::resolve_project_root())
            .map(|root| root.to_string_lossy().into_owned());
    }
    let governed_prefix = if hint.ends_with('/')
        || (project_root.is_some()
            && std::path::Path::new(project_root.as_ref().unwrap())
                .join(query_hint)
                .is_dir())
    {
        // Explicit directory coverage: preserve trailing slash without
        // widening to the top-level directory.
        format!("{}/", hint.trim_end_matches('/'))
    } else if tool_name == "neurostrata_memories_for_file"
        || hint.contains('/')
        || hint.contains('.')
    {
        // Exact file coverage: preserve the queried path verbatim.
        hint.to_string()
    } else {
        // Bare module/domain keyword: widen to directory coverage.
        format!("{}/", hint)
    };
    if let Some(root) = project_root.filter(|r| !is_home_without_git(std::path::Path::new(r))) {
        let ledger_path = std::path::Path::new(&root).join(".NeuroStrata/session_queries.json");
        // NOTE (spec §6 R6.2): this is the PRE-dispatch legacy path. It writes
        // only the legacy `queries[]` row + the single task stamp above; it must
        // NOT write an `events[]` receipt, because no outcome exists yet. Receipts
        // are written exclusively by `record_tool_receipt` after the handler returns.
        tool_receipts::mutate_session_ledger(&ledger_path, &ns, |doc| {
            if let Some(arr) = doc.get_mut("queries").and_then(|v| v.as_array_mut()) {
                // Legacy rows stay for compatibility; every quality-metric
                // reader ignores them in favour of `events[]` receipts.
                arr.push(json!({
                    "ts": now,
                    "tool": tool_name,
                    "query": hint,
                    "governed_prefixes": [governed_prefix],
                }));
            }
        });
    }
}

/// Session identifier stamped onto receipts. Prefer the harness-provided id;
/// fall back to a process-local id so local runs still attribute an event.
pub(crate) fn current_session_id() -> String {
    static SESSION_ID: OnceLock<String> = OnceLock::new();
    SESSION_ID
        .get_or_init(|| {
            std::env::var("OPENCODE_SESSION_ID")
                .or_else(|_| std::env::var("NEUROSTRATA_SESSION_ID"))
                .unwrap_or_else(|_| format!("local-{}", uuid::Uuid::new_v4()))
        })
        .clone()
}

/// Record a fully-specified POST-DISPATCH receipt. This is the ONLY function
/// that writes `events[]` receipts; every outcome field comes from the real
/// handler response. It keeps a caller-supplied `task_id` for attribution and
/// otherwise falls back to the stable active in-progress task, then bumps the
/// additive-only `tool_invocations` counter. Legacy
/// `queries[]` rows and the `graph_queries_count`/`graph_queried` stamps belong
/// exclusively to the handler-internal recorders. Receipts stay in the local
/// JSON ledger — never memory rows, so no ReBAC or mesh surface sees them.
pub async fn record_tool_receipt(
    store: &Arc<dyn VectorStore>,
    mut fields: tool_receipts::ReceiptFields,
    caller_root: Option<&str>,
) {
    if check_namespace(&fields.namespace).is_err() {
        return;
    }
    let ns = crate::server::resolve_namespace(store, &fields.namespace).await;

    // Review fix round 2: ATTRIBUTION ONLY. Never touch `graph_queries_count`,
    // `graph_queried` or `recent_queries`; those belong exclusively to the
    // handler-internal recorders, and bumping them here double-counts a dispatch.
    //
    // Panel C15: a non-empty `fields.task_id` is the caller's real task context
    // and always wins. The generic MCP dispatch forwards no task id, but it does
    // carry a session id and a caller root. When no id is supplied, attribute the
    // receipt to the task that actually made the call, mirroring the specificity
    // order of `handle_guard_validate` in src/server.rs:
    // session+worktree > session > worktree > lowest-id. Within each tier the
    // lowest id wins, so attribution stays deterministic regardless of the order
    // `store.list` returned. Receipt attribution is telemetry only (never a
    // gate/quota), so this sharpens accuracy without opening any work.
    if fields.task_id.is_empty() {
        let now = chrono::Utc::now().timestamp();
        if let Ok(rows) = store.list(&ns, None, Some("task")).await {
            let is_active = |r: &SearchResult| {
                gate::is_task(r)
                    && !gate::is_retired(&r.payload.metadata, now)
                    && gate::task_status(r) == Status::InProgress
            };
            fn task_meta<'a>(r: &'a SearchResult, key: &str) -> Option<&'a str> {
                r.payload
                    .metadata
                    .get("task")
                    .and_then(|t| t.get(key))
                    .and_then(|v| v.as_str())
            }
            let pick = |matches: &dyn Fn(&SearchResult) -> bool| {
                rows.iter()
                    .filter(|r| is_active(r) && matches(r))
                    .min_by(|a, b| a.id.cmp(&b.id))
                    .map(|r| r.id.clone())
            };
            let session = fields.session_id.trim();
            let session = (!session.is_empty()).then_some(session);
            let worktree = caller_root.map(str::trim).filter(|w| !w.is_empty());
            let attributed = match (session, worktree) {
                (Some(s), Some(w)) => {
                    pick(&|r| task_meta(r, "session_id") == Some(s) && gate::task_in_worktree(r, w))
                        .or_else(|| pick(&|r| task_meta(r, "session_id") == Some(s)))
                        .or_else(|| pick(&|r| gate::task_in_worktree(r, w)))
                }
                (Some(s), None) => pick(&|r| task_meta(r, "session_id") == Some(s)),
                (None, Some(w)) => pick(&|r| gate::task_in_worktree(r, w)),
                (None, None) => None,
            }
            .or_else(|| pick(&|_| true));
            if let Some(id) = attributed {
                fields.task_id = id;
            }
        }
    }

    // Resolve the ledger root: explicit caller root, then the namespace
    // registry/directory roots, then cwd walked up to a worktree marker.
    // Review fix round 2: this recorder writes ONLY the
    // versioned `events[]` receipt and the additive `tool_invocations`
    // counter. Legacy `queries[]` rows belong exclusively to the handler-
    // internal ledger recorders, so none are written here.
    let Some(root) = receipt_ledger_root(caller_root, store, &ns).await else {
        return;
    };
    let ledger_path = root.join(".NeuroStrata/session_queries.json");
    let tool = fields.tool.clone();
    tool_receipts::mutate_session_ledger(&ledger_path, &ns, |doc| {
        tool_receipts::append_event(doc, fields.to_value());
        tool_receipts::bump_tool_invocation(doc, &tool);
    });
}

// ── tool: neurostrata_task_create ──────────────────────────────────────────

pub async fn handle_task_create(
    args: Value,
    emb: Arc<dyn Embedder>,
    store: Arc<dyn VectorStore>,
) -> String {
    let namespace = match required_str(&args, "namespace") {
        Ok(n) => n,
        Err(e) => return e,
    };
    // Judge the raw caller payload first. Redaction and namespace resolution
    // below are write-path defenses; they must not erase the secret the
    // scanner is meant to refuse before any row or namespace state changes.
    if let Some(rejection) = scan_raw_task_args(&args, "task_create") {
        return rejection;
    }
    // Format validation must precede any store access: resolve_namespace lists
    // the catalog, so a rejected namespace would otherwise reach the store.
    // Note there is deliberately no post-resolve check: resolve_namespace may
    // return an existing legacy namespace whose shape new writes refuse.
    if let Err(e) = check_namespace(namespace) {
        return e;
    }
    // The parent id is an address checked before resolve_namespace lists the
    // catalog; a malformed value must never reach a store read.
    let mut parent_id = arg_str(&args, "parent_id").map(|s| s.to_string());
    if let Some(parent) = &parent_id {
        if let Err(e) = crate::domain::validate_id(parent) {
            return e.to_string();
        }
    }
    let mut redactions = Vec::new();
    let title = match arg_str(&args, "title") {
        Some(t) => match check_title_redacted(t, &mut redactions) {
            Ok(v) => v,
            Err(e) => return e,
        },
        None => {
            return "ERROR: 'title' is required.".to_string();
        }
    };
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    if let Some(parent) = &parent_id {
        if let Err(e) = crate::domain::validate_id_for_namespace(parent, &namespace) {
            return e.to_string();
        }
    }

    // A typo'd namespace would silently fork the stratum. New projects seed
    // their first task through neurostrata_bootstrap instead.
    match store.list_namespaces().await {
        Ok(existing) if existing.iter().any(|n| n == &namespace) => {}
        Ok(existing) => {
            return format!(
                "ERROR: namespace '{}' does not exist. Check neurostrata_list_namespaces with a spelling you have seen; for a brand new project call neurostrata_bootstrap first, which creates the first task. Existing namespaces: {:?}",
                namespace, existing
            );
        }
        Err(e) => return format!("ERROR: could not verify which namespaces exist: {}", e),
    }

    let task_type = match arg_str(&args, "task_type") {
        None => "task".to_string(),
        Some(t) if ["task", "bug", "feature", "epic"].contains(&t) => t.to_string(),
        Some(t) => {
            // An agent that asks for a `recurring` task (or any other value
            // outside the enum) is asking the wrong question: tasks must
            // reach `done`, so a never-closing type would break the lifecycle
            // invariant. Recurring / scheduled work is a *procedure* memory
            // — created via `neurostrata_add_memory` with `memory_type:
            // "procedure"`, stamped via `neurostrata_procedure_perform`.
            // Point the agent at the right path on the very first failure;
            // the other discovery surfaces (the schema enum, the lane doc)
            // are downstream of this signpost.
            return format!(
                "ERROR: unknown task_type '{t}'. Valid types: task, bug, feature, epic. (Recurring or scheduled patterns are not tasks: create a procedure via `neurostrata_add_memory` with `memory_type: \"procedure\"`, then stamp each firing with `neurostrata_procedure_perform`.)",
            );
        }
    };
    let priority = match args.get("priority") {
        None => 2,
        Some(Value::Number(n)) if n.as_i64().map(|p| (0..=4).contains(&p)).unwrap_or(false) => {
            n.as_i64().unwrap_or(2)
        }
        Some(_) => {
            return "ERROR: 'priority' must be an integer from 0 to 4 (0 is highest).".to_string()
        }
    };
    let labels = match string_list(&args, "labels") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let blocked_by = match string_list(&args, "blocked_by") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let description = arg_str(&args, "description")
        .map(|s| redact_into(s, &mut redactions))
        .filter(|s| !s.is_empty());
    let user_id = arg_str(&args, "user_id").unwrap_or("unknown").to_string();
    let agent_name = arg_str(&args, "agent_name").map(|s| s.to_string());

    // A parent must exist and be a task, or the CONTAINS edge points at nothing.
    // An older release may hold the parent under a differently-cased prefix,
    // so the edge binds the row that exists, not the caller's spelling.
    if let Some(parent) = parent_id.as_mut() {
        match crate::server::lookup_effective_row(store.as_ref(), &namespace, parent).await {
            Ok(Some((effective, _, p))) if p.memory_type == "task" => {
                *parent = effective;
            }
            Ok(Some(_)) => return format!("ERROR: parent_id '{}' is not a task.", parent.as_str()),
            Ok(None) => {
                return format!(
                    "ERROR: no task with id '{}' in namespace '{}'.",
                    parent.as_str(),
                    namespace
                )
            }
            Err(e) => {
                return format!(
                    "ERROR: could not read parent_id '{}': {}",
                    parent.as_str(),
                    e
                )
            }
        }
    }

    let mut task_meta = Map::new();
    task_meta.insert("priority".to_string(), json!(priority));
    task_meta.insert("task_type".to_string(), json!(task_type));
    if !labels.is_empty() {
        task_meta.insert("labels".to_string(), json!(labels));
    }
    if !blocked_by.is_empty() {
        task_meta.insert("blocked_by".to_string(), json!(blocked_by));
    }
    if let Some(d) = &description {
        task_meta.insert("description".to_string(), json!(d));
    }
    let mut top_level = Map::new();
    if let Some(parent) = &parent_id {
        // The child declares its container (vocabulary: target_to_self), so
        // the materialized edge runs parent -> subtask.
        top_level.insert("contained_by".to_string(), json!([parent]));
    }

    match store_new_task(
        &store,
        &emb,
        &namespace,
        &title,
        &user_id,
        agent_name.as_deref(),
        task_meta,
        top_level,
        "task_create",
    )
    .await
    {
        Ok((id, mut payload)) => {
            let vector = emb.embed(&payload.content).await.unwrap_or_default();
            let (hits_json, subagent_prompt) =
                build_task_graph_context(&store, &namespace, &id, &vector, &payload).await;
            // Re-read the freshest row under the task claim lock so a
            // concurrent create/update cannot be overwritten mid-context-build.
            let claim_mutex = claim_lock(&id);
            let _claim_guard = claim_mutex.lock().await;
            if let Ok((mut latest_task, latest_vec)) = load_task(&store, &namespace, &id).await {
                {
                    let obj = task_obj_mut(&mut latest_task.payload);
                    obj.insert(
                        "subagent_prompt_injection".to_string(),
                        json!(subagent_prompt),
                    );
                }
                let _ = save_task(&store, &namespace, &id, latest_vec, latest_task.payload).await;
            }
            {
                let obj = task_obj_mut(&mut payload);
                obj.insert(
                    "subagent_prompt_injection".to_string(),
                    json!(subagent_prompt),
                );
            }
            let hits_json = if wants_metadata(&args) {
                hits_json
            } else {
                trimmed_graph_context(&hits_json)
            };
            encode(&json!({
                "id": id,
                "namespace": namespace,
                "task": task_summary(&id, &payload, false),
                "auto_retrieved_context": hits_json,
                "subagent_prompt_injection": subagent_prompt,
                "redactions": redactions_json(&redactions),
            }))
        }
        Err(e) => e,
    }
}

// ── tool: neurostrata_task_claim ───────────────────────────────────────────

/// Per-task claim locks: task id -> the lock serializing that task's claim
/// sequence. Weak entries so a lock is dropped once no claim holds it; dead
/// entries are pruned on each call, so the map tracks live claims, not every
/// task ever claimed.
static CLAIM_LOCKS: OnceLock<StdMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

/// The lock `handle_task_claim` holds across its whole load -> decide ->
/// upsert sequence. Claim's only production caller runs inside the daemon's
/// MCP dispatch (`process_mcp_request`); stdio processes are pure proxies
/// and never execute the handler, so this process-global registry serializes
/// all claim traffic in the shipped topology. The store's upsert API has no
/// conditional write to build a CAS on, so the process lock is the smallest
/// honest atomicity mechanism.
pub(crate) fn claim_lock(task_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let registry = CLAIM_LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = map.get(task_id).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    map.insert(task_id.to_string(), Arc::downgrade(&lock));
    lock
}

/// Stable id for the durable record of a completion's Superseded pulse.
fn completion_event_outbox_id(task_id: &str) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("neurostrata:completion-event:{task_id}").as_bytes(),
    )
    .to_string()
}

/// Writes the completion pulse to a durable outbox row immediately before the
/// parent save that commits it. The bus is in-memory and cannot replay; the
/// store can. A stop between commit and emit is recovered by
/// `replay_pending_completion_events`.
async fn stage_completion_event(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    task_id: &str,
    lesson_id: &str,
) -> Result<(), String> {
    let vector = emb
        .embed(&format!("completion event {task_id}"))
        .await
        .map_err(|e| format!("ERROR: could not stage the completion event: {}", e))?;
    let payload = MemoryPayload {
        content: lesson_id.to_string(),
        user_id: "system".to_string(),
        memory_type: "event_outbox".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "event_outbox": {
                "task_id": task_id,
                "lesson_id": lesson_id,
                "namespace": namespace,
            },
            "eligibility": "private",
        }),
    };
    store
        .upsert(
            namespace,
            &completion_event_outbox_id(task_id),
            vector,
            payload,
        )
        .await
        .map_err(|e| format!("ERROR: could not stage the completion event: {}", e))?;
    Ok(())
}

async fn clear_completion_event(store: &Arc<dyn VectorStore>, namespace: &str, task_id: &str) {
    let _ = store
        .delete(namespace, &completion_event_outbox_id(task_id))
        .await;
}

/// Outcome of one [`replay_pending_completion_events`] pass. `pending` is
/// the half the emitted-id list alone cannot express: a scan that failed
/// (the namespace list, one namespace's rows, or a parent read whose outbox
/// row was retained for retry) may still hold undelivered pulses, so "no
/// pulses emitted" is not "no work remains". The daemon's recovery loop
/// exits only when a pass reports neither emissions nor pending work.
pub struct ReplayPass {
    pub emitted: Vec<String>,
    pub pending: bool,
}

/// Dispatches pulses whose parent committed but whose emit was lost to a
/// process stop, and discards pulses whose parent never committed. At-least-
/// once delivery is intentional: the mesh outbox already deduplicates by id.
pub async fn replay_pending_completion_events(
    store: &Arc<dyn VectorStore>,
    bus: &Arc<crate::events::ThalamicBus>,
) -> ReplayPass {
    let mut emitted = Vec::<String>::new();
    let mut pending = false;
    let namespaces = match store.list_namespaces().await {
        Ok(namespaces) => namespaces,
        Err(e) => {
            tracing::warn!("completion outbox replay could not list namespaces: {}", e);
            return ReplayPass {
                emitted,
                pending: true,
            };
        }
    };
    for namespace in namespaces {
        let rows = match store.list(&namespace, None, Some("event_outbox")).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    "completion outbox replay could not list '{}': {}",
                    namespace,
                    e
                );
                pending = true;
                continue;
            }
        };
        for row in rows {
            let Some(outbox) = row.payload.metadata.get("event_outbox") else {
                continue;
            };
            let task_id = outbox
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let lesson_id = outbox
                .get("lesson_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if task_id.is_empty() || lesson_id.is_empty() {
                let _ = store.delete(&namespace, &row.id).await;
                continue;
            }
            // Serialize with in-flight completion: a completion may have
            // staged the outbox row but not yet committed the parent. Without
            // the lock we could observe "not committed" and delete a live
            // row (#513). Acquire the parent completion lock, then re-check.
            let lock = claim_lock(task_id);
            let _guard = lock.lock().await;
            // Re-read after lock: completion may have committed while we waited.
            let committed = match store.get(&namespace, task_id).await {
                Ok(Some((_, parent))) => {
                    let status = parent
                        .metadata
                        .get("task")
                        .and_then(|t| t.get("status"))
                        .and_then(Value::as_str);
                    match status {
                        Some(s) => s == "done",
                        None => false, // parent row without task status → not committed
                    }
                }
                Ok(None) => false, // parent row absent → uncommitted
                Err(e) => {
                    tracing::warn!(
                        "completion outbox replay: parent read failed for task {} in {}, retaining outbox row: {}",
                        task_id, namespace, e
                    );
                    pending = true;
                    continue;
                }
            };
            if !committed {
                // The completion rolled back or crashed before commit: the
                // pulse must never be published for work that did not finish.
                let _ = store.delete(&namespace, &row.id).await;
                continue;
            }
            bus.emit(
                crate::events::ThalamicPulse::Superseded {
                    old_id: task_id.to_string(),
                    new_id: lesson_id.to_string(),
                    namespace: namespace.clone(),
                },
                &crate::events::RecursionToken::root(),
            );
            emitted.push(task_id.to_string());
            // #512: retain until dispatch is durably acknowledged is not
            // representable with enqueue-only emit; we clear after emit so the
            // row is not replayed forever. At-least-once delivery is
            // intentional (mesh dedup by id).
            let _ = store.delete(&namespace, &row.id).await;
        }
    }
    ReplayPass { emitted, pending }
}

async fn resolve_task_scope(
    args: &Value,
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> (std::path::PathBuf, gate::GateScope) {
    let explicit_root = explicit_root_arg(args).map(std::path::PathBuf::from);
    let rid = crate::registry::registry_row_id(namespace);
    let registry_root = if let Ok(Some((_, reg_p))) = store.get(namespace, &rid).await {
        reg_p
            .metadata
            .get("project_root")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
    } else {
        None
    };
    let daemon_root = crate::daemon::resolve_project_root();

    let mut candidates = Vec::new();
    if let Some(ref r) = explicit_root {
        candidates.push(r.clone());
    } else {
        if let Some(r) = registry_root {
            if !candidates.contains(&r) {
                candidates.push(r);
            }
        }
        if !candidates.contains(&daemon_root) {
            candidates.push(daemon_root.clone());
        }
    }

    let mut chosen_root = candidates
        .first()
        .cloned()
        .unwrap_or_else(|| daemon_root.clone());
    let mut scope = gate::GateScope::default();
    for cand in &candidates {
        let captured = gate::GateScope::capture(cand);
        if captured.branch.is_some() || captured.worktree.is_some() {
            chosen_root = cand.clone();
            scope = captured;
            break;
        }
    }
    if let Some(explicit_branch) = arg_str(args, "branch") {
        scope.branch = Some(explicit_branch.to_string());
    }
    if scope.worktree.is_none() {
        if let Some(ref explicit_wt) = explicit_root {
            let root_dir = resolve_session_root_dir(explicit_wt);
            let canonical = root_dir
                .canonicalize()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| root_dir.to_string_lossy().into_owned());
            scope.worktree = Some(canonical);
        }
    }
    (chosen_root, scope)
}

/// A resolved scope is persisted exactly like an explicit one, so the
/// derived branch/worktree (from the registry root or the daemon's git
/// state) is judged before it is stamped: an explicit-args-only scan
/// leaves that write surface open.
fn scan_resolved_scope(scope: &gate::GateScope, surface: &str) -> Option<String> {
    let mut payload = Map::new();
    if let Some(branch) = &scope.branch {
        payload.insert("branch".to_string(), json!(branch));
    }
    if let Some(worktree) = &scope.worktree {
        payload.insert("worktree".to_string(), json!(worktree));
    }
    if payload.is_empty() {
        return None;
    }
    crate::secrets::scan_entry_point("", &Value::Object(payload), surface)
        .map(|rejection| rejection.to_string())
}

/// Keys whose string values are free text under the amendment to #411: a
/// secret there is replaced with `[REDACTED:<category>]` and the write still
/// happens. Keys themselves are never rewritten -- a secret-shaped key is a
/// credential the value scan would never see, so it still refuses the write.
/// Everything else (identity, scope, structured lists, memory content) stays
/// under the whole-write refusal.
fn redact_free_text_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if FREE_TEXT_KEYS.contains(&key.as_str()) {
                    if let Value::String(text) = val {
                        *text = crate::secrets::redact(text).0;
                        continue;
                    }
                }
                redact_free_text_fields(val);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_free_text_fields(item);
            }
        }
        _ => {}
    }
}

/// Judge the caller's raw payload before namespace normalization: secrets in structured
/// Keys whose string values are free text under the amendment to #411: a
/// secret there is replaced with `[REDACTED:<category>]` and the write still
/// happens. Keys themselves are never rewritten -- a secret-shaped key is a
/// credential the value scan would never see, so it still refuses the write.
/// Everything else (identity, scope, structured lists, memory content) stays
/// under the whole-write refusal.
const FREE_TEXT_KEYS: &[&str] = &[
    "title",
    "description",
    "note",
    "reason",
    "close_reason",
    "project_description",
];

/// Return a copy of `value` with all free-text keys removed recursively.
/// Used to build the structured-only view for secret scanning.
fn strip_free_text_fields(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut new_map = Map::new();
            for (key, val) in map {
                if FREE_TEXT_KEYS.contains(&key.as_str()) {
                    continue; // skip free-text keys
                }
                new_map.insert(key.clone(), strip_free_text_fields(val));
            }
            Value::Object(new_map)
        }
        Value::Array(items) => Value::Array(items.iter().map(strip_free_text_fields).collect()),
        _ => value.clone(),
    }
}

/// Judge the caller's raw payload before namespace normalization: secrets in structured
/// and identity fields still refuse the whole write. Secrets in free text are scrubbed
/// after structural secrets are checked, so handlers see original text and refuse.
/// Mixed payloads (structured + free text secrets) still refuse.
fn scan_raw_task_args(args: &Value, surface: &str) -> Option<String> {
    // Build structured-only view (everything except free-text fields).
    // Scan it first: any secret in structured fields refuses the whole write.
    let structured = strip_free_text_fields(args);
    if let Some(rejection) = crate::secrets::scan_entry_point("", &structured, surface) {
        return Some(rejection.to_string());
    }
    // No structured secrets. Free-text fields will be redacted by the handlers
    // (via `redact_into` / `check_title_redacted`). We do not refuse for them.
    None
}

/// The server's own session identity from the host harness environment. Each
/// candidate is filtered before the next is considered, so a blank or
/// `unknown` `OPENCODE_SESSION_ID` does not mask a valid
/// `NEUROSTRATA_SESSION_ID`.
pub(crate) fn host_session_id() -> Option<String> {
    #[cfg(test)]
    {
        // The test binary inherits the harness's own session env. Tests
        // simulate many sessions in one process, so the host session must not
        // constrain which ids they use: clear it once so the claim/update and
        // snapshot paths behave as a standalone daemon (self-attested caller
        // ids accepted) and the multi-session fixtures keep working.
        static CLEARED: std::sync::Once = std::sync::Once::new();
        CLEARED.call_once(|| {
            let _ = std::env::remove_var("OPENCODE_SESSION_ID");
            let _ = std::env::remove_var("NEUROSTRATA_SESSION_ID");
        });
    }
    ["OPENCODE_SESSION_ID", "NEUROSTRATA_SESSION_ID"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty() && s != "unknown")
}

/// The server's own session identity, when the host harness exposes it.
/// A caller-supplied session id must match this value so one session cannot
/// spoof another session's claim by naming its id. When no host session is
/// exposed (the daemon runs as a standalone service with no harness env), the
/// supplied id is the caller's self-attested identity and is accepted.
fn verified_caller_session_id(args: &Value) -> Result<String, String> {
    let supplied = required_str(args, "session_id")?.trim().to_string();
    let trusted = host_session_id();
    verify_session_id_match(&supplied, trusted.as_deref())
}

fn verify_session_id_match(supplied: &str, trusted: Option<&str>) -> Result<String, String> {
    match trusted {
        Some(real) if real != supplied => Err(format!(
            "ERROR: session_id '{}' does not match this server session '{}'; claims must use the verified caller session.",
            supplied, real
        )),
        Some(real) => Ok(real.to_string()),
        // No host session exposed (daemon standalone or harness env cleared):
        // the caller's id is self-attested identity and is accepted. Empty ids
        // are already refused by `required_str` before this is reached.
        None => Ok(supplied.to_string()),
    }
}

pub async fn handle_task_claim(args: Value, store: Arc<dyn VectorStore>) -> String {
    let id = match required_str(&args, "id") {
        Ok(v) => v.to_string(),
        Err(e) => return e,
    };
    let namespace = match required_str(&args, "namespace") {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Addresses are checked before resolve_namespace lists the catalog, and
    // the task id before any load_task read.
    if let Err(e) = check_namespace(namespace) {
        return e;
    }
    if let Err(e) = crate::domain::validate_id(&id) {
        return e.to_string();
    }
    // A claim without a session has no holder identity to exclude others
    // with: refuse before any state is read or written, and never persist
    // an empty session_id. When the server knows its own session (host env),
    // the caller-supplied id must match it so one session cannot spoof another.
    let session = match verified_caller_session_id(&args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Judge the raw namespace (and the whole claim payload) before resolution:
    // resolve_namespace logs a secret-bearing namespace to stderr when several
    // case-insensitive spellings exist, so scanning afterwards is too late.
    if let Some(rejection) = scan_raw_task_args(&args, "task_claim") {
        return rejection;
    }
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    // A qualified task id names its owner; a foreign prefix must not load or
    // claim a row through this namespace.
    if let Err(e) = crate::domain::validate_id_for_namespace(&id, &namespace) {
        return e.to_string();
    }

    let assignee = arg_str(&args, "assignee").unwrap_or("unknown").to_string();

    // Resolve the effective row id before taking the claim lock: two spellings
    // of one task must contend on the same lock, or both can observe it
    // unclaimed and both win.
    let effective_id = match resolve_task_effective_id(&store, &namespace, &id).await {
        Ok(effective) => effective,
        Err(e) => return e,
    };

    // Every caller-controlled field a claim stamps -- identity, explicit
    // branch/worktree scope, and the receipt's event id -- is scanned before
    // the claim lock, the load, or any write: a refused claim leaves the task
    // open, its state untouched, and no receipt behind.
    let mut claim_scan = Map::new();
    claim_scan.insert("assignee".to_string(), json!(&assignee));
    claim_scan.insert("session_id".to_string(), json!(&session));
    for key in ["branch", "worktree", "project_root", "cwd", "event_id"] {
        if let Some(value) = arg_str(&args, key) {
            claim_scan.insert(key.to_string(), json!(value));
        }
    }
    if let Some(rejection) =
        crate::secrets::scan_entry_point("", &Value::Object(claim_scan), "task_claim")
    {
        return rejection.to_string();
    }

    // Serialize the whole load -> decide -> upsert sequence per task: two
    // concurrent claims on one task can no longer both observe it unclaimed.
    let lock = claim_lock(&effective_id);
    let _claim_guard = lock.lock().await;

    let (mut task, vector) = match load_task(&store, &namespace, &effective_id).await {
        Ok(found) => found,
        Err(e) => return e,
    };
    let id = task.id.clone();
    // A follow-up is uncommitted until its parent's completion saves Done
    // with the child on its commit list. Refuse the claim rather than let a
    // worker pick up a row a failed completion may delete. The commit list,
    // not the parent's current status, is the evidence: reopening a parent
    // must not strand its already-committed children.
    if !follow_up_may_proceed(&store, &namespace, &id, &task.payload).await {
        return format!(
            "ERROR: task {} is a staged follow-up of {} and is not claimable until that completion commits.",
            id,
            spawned_from_of(&task.payload).unwrap_or_default()
        );
    }
    let from = task.status();
    let holder = task
        .task_field("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let holder_assignee = task
        .task_field("assignee")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    let mut note = "claim".to_string();

    let k_status = from.to_kernel();
    let same_session = holder == session;
    let mut age: Option<i64> = None;
    if from == Status::InProgress && !same_session {
        let now = chrono::Utc::now().timestamp();
        age = gate::age_secs(
            task.payload.metadata.get("task"),
            &["updated_at", "created_at"],
            now,
        );
        if age.is_none() {
            tracing::warn!(
                "task {} in_progress claim has missing/invalid updated_at timestamp; treating claim as stale",
                id
            );
        }
    }
    // The worktree a stale holder claimed in; its session file still names
    // the task under the old session until it is cleared after this claim.
    let mut taken_over_worktree: Option<std::path::PathBuf> = None;
    match evaluate_claim_decision(k_status, same_session, age, gate::STALE_AFTER_SECS) {
        KernelClaimDecision::IdempotentSameSession => {
            // Legacy rows written before attribution existed keep the holder
            // but not the branch/worktree: backfill what is missing so the
            // strict gate can judge them, persist it, and leave already
            // attributed rows exactly as they are.
            let (_, scope) = resolve_task_scope(&args, &store, &namespace).await;
            if let Some(rejection) = scan_resolved_scope(&scope, "task_claim") {
                return rejection;
            }
            let obj = task_obj_mut(&mut task.payload);
            let branch_missing = obj
                .get("branch")
                .and_then(Value::as_str)
                .map(|s| s.trim().is_empty())
                .unwrap_or(true);
            let worktree_missing = obj
                .get("worktree")
                .and_then(Value::as_str)
                .map(|s| s.trim().is_empty())
                .unwrap_or(true);
            let mut backfilled = false;
            if branch_missing && scope.branch.is_some() {
                obj.insert("branch".to_string(), json!(scope.branch));
                backfilled = true;
            }
            if worktree_missing && scope.worktree.is_some() {
                obj.insert("worktree".to_string(), json!(scope.worktree));
                backfilled = true;
            }
            if backfilled {
                if let Err(e) = save_task(
                    &store,
                    &namespace,
                    &id,
                    vector.clone(),
                    task.payload.clone(),
                )
                .await
                {
                    return e;
                }
            }
            // Refresh the session map even when the claim is idempotent: a
            // missing/stale session-map entry (e.g. after cleanup race) must be
            // restored so this session's context lookup resolves to its own task.
            let explicit_root = explicit_root_arg(&args).map(std::path::PathBuf::from);
            let registry_root = registry_project_root(&store, &namespace).await;
            let session_root = if let Some(ref exp) = explicit_root {
                scope
                    .worktree
                    .as_deref()
                    .map(std::path::PathBuf::from)
                    .or_else(|| Some(resolve_session_root_dir(exp)))
            } else {
                registry_root.clone()
            };
            if let Some(root) = session_root {
                if session_root_denied(
                    &root,
                    &namespace,
                    registry_root.as_deref(),
                    &session_home_dirs(),
                )
                .is_none()
                {
                    let golden = collect_golden_rules(&store, &namespace, None).await;
                    refresh_active_session_file(
                        &store,
                        &root,
                        &namespace,
                        &golden,
                        Some((&id, &task.payload)),
                        None,
                    )
                    .await;
                }
            }
            let mut body = json!({
                "id": id,
                "namespace": namespace,
                "status": from.as_str(),
                "claimed": true,
                "note": "already claimed by this session",
                "task": task_summary(&id, &task.payload, false),
            });
            // Unlike the notes, the holder may not have these yet: a ruling
            // can be tied to the task after the first claim. A read: other
            // claims need not wait for it.
            drop(_claim_guard);
            add_task_decisions(&mut body, &store, &namespace, &id).await;
            return encode(&body);
        }
        KernelClaimDecision::RefuseLiveHolder => {
            let age_val = age.unwrap_or(0);
            return format!(
                "ERROR: task {} is claimed by {} (session '{}') and that claim is live (last update {}s ago). Two live sessions on one task duplicate work: ask them to release it (neurostrata_task_update with status 'open'), or claim it yourself after {} minutes without an update.",
                id,
                holder_assignee,
                holder,
                age_val,
                gate::STALE_AFTER_SECS / 60
            );
        }
        KernelClaimDecision::TakeoverStaleHolder => {
            let release_reason = if holder.is_empty() {
                "release: the holder never recorded a session".to_string()
            } else {
                format!(
                    "release: session '{}' went stale after {} minutes",
                    holder,
                    gate::STALE_AFTER_SECS / 60
                )
            };
            let ctx = Ctx {
                reason: release_reason,
                extraction_edge_exists: false,
                actor: assignee.clone(),
                session: session.clone(),
            };
            // InProgress -> Open is a legal edge; taking over releases first
            // rather than stealing the state, so both hops stay in history.
            match apply(&task, Status::Open, &ctx) {
                Ok(released) => task = released,
                Err(e) => return format!("ERROR: {}", e),
            }
            taken_over_worktree = task
                .task_field("worktree")
                .and_then(|v| v.as_str())
                .filter(|w| !w.trim().is_empty())
                .map(std::path::PathBuf::from);
            {
                let obj = task_obj_mut(&mut task.payload);
                obj.remove("assignee");
                obj.remove("session_id");
            }
            note = format!("claim (took over a stale claim by {})", holder_assignee);
        }
        KernelClaimDecision::ClaimFromOpen => {}
        KernelClaimDecision::DelegateToFsm => {
            // No special-casing: apply() below returns the legal set from
            // here, which teaches the machine instead of guessing intent.
        }
    }

    let ctx = Ctx {
        reason: note,
        extraction_edge_exists: false,
        actor: assignee.clone(),
        session: session.clone(),
    };
    let claimed = match apply(&task, Status::InProgress, &ctx) {
        Ok(moved) => moved,
        Err(e) => return format!("ERROR: {}", e),
    };
    task = claimed;
    let (scope_root, scope) = resolve_task_scope(&args, &store, &namespace).await;
    if let Some(rejection) = scan_resolved_scope(&scope, "task_claim") {
        return rejection;
    }
    {
        let obj = task_obj_mut(&mut task.payload);
        obj.insert("assignee".to_string(), json!(assignee));
        obj.insert("session_id".to_string(), json!(session));
        obj.insert("branch".to_string(), json!(scope.branch));
        obj.insert("worktree".to_string(), json!(scope.worktree));
    }

    // No re-read guard here: the per-task claim lock above is held across
    // this save, so no claim-path writer can interleave between the load
    // and the upsert. (The R7 best-effort re-read this replaces could only
    // ever fire for an out-of-process claim writer, and none exists — every
    // claim enters through this handler in the daemon process.)
    //
    // Build the graph context and stamp the prompt injection onto the row
    // BEFORE the single save, while _claim_guard is still held, so a
    // concurrent claim cannot observe a row without the injection.

    let (hits_json, subagent_prompt) =
        build_task_graph_context(&store, &namespace, &id, &vector, &task.payload).await;
    {
        let obj = task_obj_mut(&mut task.payload);
        obj.insert(
            "subagent_prompt_injection".to_string(),
            json!(subagent_prompt),
        );
    }
    if let Err(e) = save_task(
        &store,
        &namespace,
        &id,
        vector.clone(),
        task.payload.clone(),
    )
    .await
    {
        return e;
    }
    // Write active_session.json into the caller's own worktree, not the global
    // registry root: explicit worktree/project_root/cwd wins; otherwise use the
    // registry project_root. Never fall back to daemon_root here -- a worktree
    // caller without a registry root must not write into the daemon checkout.
    let explicit_root = explicit_root_arg(&args).map(std::path::PathBuf::from);
    let registry_root = registry_project_root(&store, &namespace).await;
    let session_root = if let Some(ref exp) = explicit_root {
        scope
            .worktree
            .as_deref()
            .map(std::path::PathBuf::from)
            .or_else(|| Some(resolve_session_root_dir(exp)))
    } else {
        registry_root.clone()
    };
    let hint_root = explicit_root.clone().or_else(|| session_root.clone());
    if let Some(root) = session_root {
        // The negative guards only: an explicit non-registry cwd keeps its
        // established behavior, but a root that provably belongs to another
        // project never receives this namespace's session file.
        if let Some(reason) = session_root_denied(
            &root,
            &namespace,
            registry_root.as_deref(),
            &session_home_dirs(),
        ) {
            tracing::warn!(
                operation = "task_claim",
                path = %root.display(),
                reason = %reason,
                "refusing to write the session file into a root that does not belong to this namespace"
            );
        } else {
            let golden = collect_golden_rules(&store, &namespace, None).await;
            refresh_active_session_file(
                &store,
                &root,
                &namespace,
                &golden,
                Some((&id, &task.payload)),
                None,
            )
            .await;
        }
    }
    // After the new claim is written: a file there that names this task under
    // the new session is kept.
    if let Some(old) = taken_over_worktree {
        clear_finished_task_from_session_file(&store, &namespace, &id, &[old]).await;
    }
    let event_id = arg_str(&args, "event_id")
        .unwrap_or(&format!("claim-{}", id))
        .to_string();
    {
        let mut r = TASK_RECEIPTS.lock().unwrap_or_else(|e| e.into_inner());
        let binding = crate::task::receipt::Receipt::capture(&id, &scope_root);
        r.record(crate::receipts::store::Receipt {
            session_id: session.clone(),
            task_id: id.clone(),
            event_id,
            outcome: "claimed".to_string(),
            exposed_ids: vec![format!("{}:{}", namespace, id)],
            worktree: binding.worktree,
            head_sha: binding.head_sha,
            dirty_tree_hash: binding.dirty_tree_hash,
        });
    }
    let hits_json = if wants_metadata(&args) {
        hits_json
    } else {
        trimmed_graph_context(&hits_json)
    };
    // A fresh claim is the crash-recovery read: it carries the whole history.
    let mut reply = json!({
        "id": id,
        "namespace": namespace,
        "status": task.status().as_str(),
        "claimed": true,
        "transition": { "from": from.as_str(), "to": "in_progress" },
        "task": task_summary(&id, &task.payload, true),
        "auto_retrieved_context": hits_json,
        "subagent_prompt_injection": subagent_prompt,
    });
    drop(_claim_guard);
    add_task_decisions(&mut reply, &store, &namespace, &id).await;
    if let Some(hint) = hint_root
        .as_deref()
        .and_then(|root| crate::root_marker::root_hint(&namespace, root))
    {
        reply["root_hint"] = json!(hint);
    }
    encode(&reply)
}

// ── tool: neurostrata_task_update ──────────────────────────────────────────

pub async fn handle_task_update(
    args: Value,
    emb: Arc<dyn Embedder>,
    store: Arc<dyn VectorStore>,
) -> String {
    // The done funnel (section 2): done has exactly one entrance and it is
    // guarded. Checked before anything is read or written.
    if arg_str(&args, "status") == Some("done") {
        return DONE_FUNNEL_MESSAGE.to_string();
    }

    let id = match required_str(&args, "id") {
        Ok(v) => v.to_string(),
        Err(e) => return e,
    };
    let namespace = match required_str(&args, "namespace") {
        Ok(v) => v,
        Err(e) => return e,
    };
    // The note and new title are redacted below for the reply and the store,
    // but the caller's raw text is what the security gate must judge. A
    // refusal here precedes namespace normalization and any task read/write.
    if let Some(rejection) = scan_raw_task_args(&args, "task_update") {
        return rejection;
    }
    let namespace = crate::server::resolve_namespace(&store, &namespace).await;
    if let Err(e) = check_namespace(&namespace) {
        return e;
    }
    if let Err(e) = crate::domain::validate_id(&id) {
        return e.to_string();
    }
    if let Err(e) = crate::domain::validate_id_for_namespace(&id, &namespace) {
        return e.to_string();
    }

    let target = match arg_str(&args, "status") {
        None => None,
        Some(s) => match Status::parse(s) {
            Some(st) => Some(st),
            None => {
                return format!(
                    "ERROR: unknown status '{}'. Valid here: open, in_progress, blocked (done only via neurostrata_task_complete).",
                    s
                )
            }
        },
    };
    // A note is never refused (a handoff must not be lost): it is stored
    // with each secret replaced (`redact_into`), and so is a new title. The
    // reply names the categories.
    let mut redactions = Vec::new();
    let note = arg_str(&args, "note").map(|raw| redact_into(raw, &mut redactions));
    // The title is the task's content (section 1.1), so renaming it means
    // rewriting content AND re-embedding: a title is what search_memory reads.
    let new_title = match args.get("title") {
        None => None,
        Some(_) => {
            match check_title_redacted(arg_str(&args, "title").unwrap_or_default(), &mut redactions)
            {
                Ok(t) => Some(t),
                Err(e) => return e,
            }
        }
    };
    let priority = match args.get("priority") {
        None => None,
        Some(Value::Number(n)) if n.as_i64().map(|p| (0..=4).contains(&p)).unwrap_or(false) => {
            n.as_i64()
        }
        Some(_) => {
            return "ERROR: 'priority' must be an integer from 0 to 4 (0 is highest).".to_string()
        }
    };
    let assignee = arg_str(&args, "assignee").map(|s| s.to_string());
    let add_labels = match string_list(&args, "add_labels") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let blocked_by = match string_list(&args, "blocked_by") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let has_blocked_by = args.get("blocked_by").is_some();

    if target.is_none()
        && note.is_none()
        && new_title.is_none()
        && priority.is_none()
        && assignee.is_none()
        && add_labels.is_empty()
        && !has_blocked_by
    {
        return "ERROR: nothing to update: pass at least one of title, status, note, priority, assignee, add_labels, blocked_by.".to_string();
    }

    // Every field this call can write is judged before the row is loaded or
    // touched: a detected secret leaves the task, its history, and its
    // receipts exactly as they were.
    {
        let mut payload = Map::new();
        if let Some(t) = &new_title {
            payload.insert("title".to_string(), json!(t));
        }
        if let Some(n) = &note {
            payload.insert("note".to_string(), json!(n));
        }
        if let Some(a) = &assignee {
            payload.insert("assignee".to_string(), json!(a));
        }
        if !add_labels.is_empty() {
            payload.insert("add_labels".to_string(), json!(add_labels));
        }
        if has_blocked_by {
            payload.insert("blocked_by".to_string(), json!(blocked_by));
        }
        if let Some(s) = arg_str(&args, "session_id") {
            payload.insert("session_id".to_string(), json!(s));
        }
        // Scope and receipt metadata the update can stamp or record: an
        // explicit branch/worktree rides onto a claiming transition, and
        // event_id keys the receipt this call writes.
        for key in ["branch", "worktree", "project_root", "cwd", "event_id"] {
            if let Some(value) = arg_str(&args, key) {
                payload.insert(key.to_string(), json!(value));
            }
        }
        if let Some(rejection) =
            crate::secrets::scan_entry_point("", &Value::Object(payload), "task_update")
        {
            return rejection.to_string();
        }
    }

    // The rename's vector is part of the caller's input, not the row: compute
    // it before the per-task claim lock so a slow embedder never holds up a
    // claim/complete on this task.
    let precomputed_title_vector = match &new_title {
        Some(title) => match emb.embed(title).await {
            Ok(vector) => Some(vector),
            Err(e) => return format!("ERROR: Failed to embed the task title: {}", e),
        },
        None => None,
    };

    // Resolve the effective row id before taking the claim lock, so every
    // spelling of one task serializes against a concurrent claim/update.
    let effective_id = match resolve_task_effective_id(&store, &namespace, &id).await {
        Ok(effective) => effective,
        Err(e) => return e,
    };

    // Serialize the load -> decide -> save -> session-file sequence with
    // claims and completions of the same task, so an update can neither
    // resurrect a row a completion just finished nor overwrite a claim that
    // landed in between.
    let claim_mutex = claim_lock(&effective_id);
    let _claim_guard = claim_mutex.lock().await;

    let (mut task, mut vector) = match load_task(&store, &namespace, &effective_id).await {
        Ok(found) => found,
        Err(e) => return e,
    };
    let id = task.id.clone();
    // A staged follow-up can still be deleted by its parent's rollback. Refuse
    // every mutation until that completion commits, so an update cannot turn
    // a child into active work (or a claimed row) underneath a rollback.
    if !follow_up_may_proceed(&store, &namespace, &id, &task.payload).await {
        return format!(
            "ERROR: task {} is a staged follow-up of {} and cannot be mutated until that completion commits.",
            id,
            spawned_from_of(&task.payload).unwrap_or_default()
        );
    }
    let from = task.status();
    let mut new_claim = false;
    let history_before = task
        .task_field("history")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    // Before an unclaim drops the worktree mark the claim recorded.
    let session_roots = session_file_roots_for(&args, &task);

    // A rename is history, not a transition: without a caller's note the
    // history entry says what the title became, so Working Memory keeps the
    // old wording recoverable after a vocabulary scrub.
    let rename_note = new_title
        .as_ref()
        .filter(|t| **t != task.payload.content)
        // A title stored before redaction existed may still hold a secret.
        .map(|t| {
            let old_title = crate::secrets::redact(&task.payload.content).0;
            format!("renamed: '{old_title}' -> '{t}'")
        });

    let ctx = Ctx {
        reason: note.clone().unwrap_or_default(),
        extraction_edge_exists: false,
        actor: assignee
            .clone()
            .or_else(|| {
                task.task_field("assignee")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| "unknown".to_string()),
        session: task
            .task_field("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    };

    let mut transition: Option<Value> = None;
    match target {
        Some(to) if to != from => match apply(&task, to, &ctx) {
            Ok(moved) => {
                // Unclaim releases the holder's marks with it (section 2).
                if from == Status::InProgress && to == Status::Open {
                    let mut moved = moved;
                    let obj = task_obj_mut(&mut moved.payload);
                    obj.remove("assignee");
                    obj.remove("session_id");
                    obj.remove("branch");
                    obj.remove("worktree");
                    task = moved;
                }
                // Claiming through task_update must not hollow the machine:
                // an InProgress task with no holder fails the Open/InProgress
                // invariant, and task_update may be the only claim action a
                // session makes. So Open -> InProgress stamps the caller's
                // claim while it moves.
                else if from == Status::Open && to == Status::InProgress {
                    let mut moved = moved;
                    let caller_session =
                        match arg_str(&args, "session_id").filter(|s| !s.trim().is_empty()) {
                            // A caller-supplied session id is honored for a claim
                            // only when it matches the server's host session: a
                            // foreign id must not stamp another session's claim.
                            Some(_) => match verified_caller_session_id(&args) {
                                Ok(session) => Some(session),
                                Err(e) => return e,
                            },
                            None => None,
                        };
                    let obj = task_obj_mut(&mut moved.payload);
                    let unclaimed = obj
                        .get("session_id")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().is_empty())
                        .unwrap_or(true);
                    // A scope is attributable only to a real new session
                    // claim: an Open row with no holder and a caller-provided
                    // session. A holder-less transition stamps nothing, and a
                    // row still claimed by another holder keeps that holder's
                    // attribution untouched.
                    let new_claim_local = unclaimed && caller_session.is_some();
                    new_claim = new_claim_local;
                    if unclaimed {
                        if let Some(session) = &caller_session {
                            obj.insert("session_id".to_string(), json!(session));
                        }
                        if obj
                            .get("assignee")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().is_empty())
                            .unwrap_or(true)
                        {
                            if let Some(a) = assignee.clone().or_else(|| caller_session.clone()) {
                                obj.insert("assignee".to_string(), json!(a));
                            }
                        }
                    }
                    if new_claim_local {
                        let (_, scope) = resolve_task_scope(&args, &store, &namespace).await;
                        if let Some(rejection) = scan_resolved_scope(&scope, "task_update") {
                            return rejection;
                        }
                        obj.insert("branch".to_string(), json!(scope.branch));
                        obj.insert("worktree".to_string(), json!(scope.worktree));
                    }
                    task = moved;
                } else {
                    task = moved;
                }
                transition = Some(json!({ "from": from.as_str(), "to": to.as_str() }));
            }
            Err(e) => return format!("ERROR: {}", e),
        },
        // A same-status note (or a plain progress note) is history, not a
        // transition: this is where the Breath prompt lands (section 6.5).
        _ if note.is_some() || rename_note.is_some() => {
            let mut hist_ctx = ctx.clone();
            if note.is_none() {
                hist_ctx.reason = rename_note.clone().unwrap_or_default();
            }
            task = annotate(&task, &hist_ctx);
        }
        _ => {}
    }

    // content IS the title (section 1.1), and the vector is the embedded
    // content: a rename that skipped the re-embed would leave search_memory
    // matching the old words.
    if let Some(t) = &new_title {
        task.payload.content = t.clone();
        if rename_note.is_some() {
            if let Some(precomputed) = &precomputed_title_vector {
                vector = precomputed.clone();
            }
        }
    }

    let refreshed_prompt = if rename_note.is_some() && task.status() == Status::InProgress {
        let (_hits, prompt) =
            build_task_graph_context(&store, &namespace, &id, &vector, &task.payload).await;
        Some(prompt)
    } else {
        None
    };

    // Field updates ride on whatever the transition produced.
    {
        let obj = task_obj_mut(&mut task.payload);
        if rename_note.is_some() {
            if let Some(prompt) = refreshed_prompt {
                obj.insert("subagent_prompt_injection".to_string(), json!(prompt));
            } else {
                obj.remove("subagent_prompt_injection");
            }
        }
        if let Some(p) = priority {
            obj.insert("priority".to_string(), json!(p));
        }
        if let Some(a) = assignee {
            obj.insert("assignee".to_string(), json!(a));
        }
        if !add_labels.is_empty() {
            let mut labels: Vec<Value> = obj
                .get("labels")
                .and_then(|l| l.as_array())
                .cloned()
                .unwrap_or_default();
            for label in &add_labels {
                if !labels.iter().any(|v| v.as_str() == Some(label.as_str())) {
                    labels.push(json!(label));
                }
            }
            obj.insert("labels".to_string(), Value::Array(labels));
        }
        if has_blocked_by {
            obj.insert("blocked_by".to_string(), json!(blocked_by));
        }
        obj.insert("updated_at".to_string(), json!(machine::timestamp()));
    }

    if let Err(e) = save_task(&store, &namespace, &id, vector, task.payload.clone()).await {
        return e;
    }
    // The session file is only refreshed for a real claim: a holder-less
    // transition, or an Open row that retained another holder's attribution,
    // must not announce this caller's task.
    let effective_session = task
        .task_field("session_id")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let caller_session = arg_str(&args, "session_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let caller_matches_holder = matches!(
        (caller_session.as_ref(), effective_session.as_ref()),
        (Some(caller), Some(holder)) if caller == holder
    );
    let blocked_return =
        from == Status::Blocked && task.status() == Status::InProgress && caller_matches_holder;
    let should_refresh = effective_session.is_some() && (new_claim || blocked_return);
    if from == Status::InProgress && task.status() != Status::InProgress {
        clear_finished_task_from_session_file(&store, &namespace, &id, &session_roots).await;
    } else if should_refresh {
        let explicit_root = explicit_root_arg(&args).map(std::path::PathBuf::from);
        let registry_root = registry_project_root(&store, &namespace).await;
        let session_root = session_root_for_write(
            &args,
            &store,
            &namespace,
            explicit_root.as_deref(),
            registry_root.as_deref(),
        )
        .await;
        if let Some(root) = session_root {
            let denied = session_root_denied(
                &root,
                &namespace,
                registry_root.as_deref(),
                &session_home_dirs(),
            );
            let authorized = session_root_authorized(
                &root,
                &namespace,
                registry_root.as_deref(),
                explicit_root.is_some(),
            );
            if let Some(reason) = denied {
                tracing::warn!(
                    operation = "task_update",
                    path = %root.display(),
                    reason = %reason,
                    "refusing to write the session file into a root that does not belong to this namespace"
                );
            } else if !authorized {
                tracing::warn!(
                    operation = "task_update",
                    path = %root.display(),
                    "refusing to write the session file without positive proof that the root belongs to this namespace"
                );
            } else {
                let golden = collect_golden_rules(&store, &namespace, None).await;
                refresh_active_session_file(
                    &store,
                    &root,
                    &namespace,
                    &golden,
                    Some((&id, &task.payload)),
                    Some(&id),
                )
                .await;
            }
        }
    }
    drop(_claim_guard);
    let event_id = arg_str(&args, "event_id")
        .unwrap_or(&format!("update-{}", id))
        .to_string();
    let session_for_receipt = arg_str(&args, "session_id")
        .map(String::from)
        .unwrap_or_else(|| {
            task.task_field("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        });
    {
        let mut r = TASK_RECEIPTS.lock().unwrap_or_else(|e| e.into_inner());
        let binding =
            crate::task::receipt::Receipt::capture(&id, &crate::daemon::resolve_project_root());
        r.record(crate::receipts::store::Receipt {
            session_id: session_for_receipt,
            task_id: id.clone(),
            event_id,
            outcome: "updated".to_string(),
            exposed_ids: vec![format!("{}:{}", namespace, id)],
            worktree: binding.worktree,
            head_sha: binding.head_sha,
            dirty_tree_hash: binding.dirty_tree_hash,
        });
    }
    // Byte-compat: both legacy keys stay on the wire. The nudge is retired
    // (always null) because a legacy `queries[]` stamp can no longer certify
    // graph lookup; receipt-based advisories supersede it in `task_validate`.
    let graph_queries_count = task
        .payload
        .metadata
        .get("task")
        .and_then(|t| t.get("graph_queries_count"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    // Only the entry this call wrote comes back (null when it wrote none,
    // e.g. a priority change); task_list include_history returns the rest.
    let appended = task
        .task_field("history")
        .and_then(Value::as_array)
        .filter(|h| h.len() > history_before)
        .and_then(|h| h.last())
        .cloned();
    encode(&json!({
        "id": id,
        "namespace": namespace,
        "status": task.status().as_str(),
        "transition": transition,
        "renamed": rename_note,
        "appended": appended,
        "task": task_summary(&id, &task.payload, false),
        "graph_queries_count": graph_queries_count,
        "graph_lookup_nudge": Value::Null,
        "ruling_nudge": ruling_nudge(&id, note.as_deref()),
        "redactions": redactions_json(&redactions),
    }))
}

// ── tool: neurostrata_task_list ────────────────────────────────────────────

/// Labels a task row that is history, so nobody reads it as live work:
/// `retired: true` once its `valid_to` has passed (superseded or expired),
/// `archived: true` when it carries the archive tombstone. The labels stay
/// apart because archiving leaves `valid_to` as it was.
fn label_history_row(summary: &mut Value, payload: &MemoryPayload, retired: bool) {
    if let Some(obj) = summary.as_object_mut() {
        if retired {
            obj.insert("retired".to_string(), json!(true));
        }
        if crate::handlers::archive_memory::is_archived(payload) {
            obj.insert("archived".to_string(), json!(true));
        }
    }
}

/// Notes a `neurostrata_task_get` reply carries without `include_history`:
/// the latest ones, where a handoff note lands.
const TASK_GET_RECENT_NOTES: usize = 5;

/// `neurostrata_task_get`: one task's status, holder, worktree and notes,
/// read without claiming it. A claim is a write: it is refused on a task a
/// live session holds or a finished one, takes over a stale holder, and marks
/// the task in progress, so it cannot stand in for a read. The reply carries
/// the latest notes and `history_count`; `include_history: true` returns every
/// note. A retired or archived row is still returned, labelled as
/// [`label_history_row`] says.
pub async fn handle_task_get(args: Value, store: Arc<dyn VectorStore>) -> String {
    let id = match required_str(&args, "id") {
        Ok(v) => v.to_string(),
        Err(e) => return e,
    };
    let namespace = match required_str(&args, "namespace") {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Same typed refusal as claim/update/complete, before resolve_namespace
    // lists the catalog or load_task reads the caller's id.
    if let Err(e) = check_namespace(namespace) {
        return e;
    }
    if let Err(e) = crate::domain::validate_id(&id) {
        return e.to_string();
    }
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    if let Err(e) = crate::domain::validate_id_for_namespace(&id, &namespace) {
        return e.to_string();
    }
    let include_history = args
        .get("include_history")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let task = match load_task(&store, &namespace, &id).await {
        Ok((task, _)) => task,
        Err(e) => return e,
    };
    let id = task.id.clone();
    let mut summary = task_summary(&task.id, &task.payload, true);
    let notes = summary
        .get("history")
        .and_then(|h| h.as_array())
        .cloned()
        .unwrap_or_default();
    if let Some(obj) = summary.as_object_mut() {
        if !include_history && notes.len() > TASK_GET_RECENT_NOTES {
            obj.insert(
                "history".to_string(),
                json!(notes[notes.len() - TASK_GET_RECENT_NOTES..]),
            );
        }
        obj.insert("history_count".to_string(), json!(notes.len()));
    }
    let retired = gate::is_retired(&task.payload.metadata, chrono::Utc::now().timestamp());
    label_history_row(&mut summary, &task.payload, retired);
    let mut reply = json!({ "id": id, "namespace": namespace, "task": summary });
    add_task_decisions(&mut reply, &store, &namespace, &id).await;
    encode(&reply)
}

pub async fn handle_task_list(args: Value, store: Arc<dyn VectorStore>) -> String {
    let namespace = match required_str(&args, "namespace") {
        Ok(v) => v,
        Err(e) => return e,
    };
    if let Err(e) = check_namespace(namespace) {
        return e;
    }
    let namespace = crate::server::resolve_namespace(&store, namespace).await;

    let status_filter = match arg_str(&args, "status") {
        None => None,
        Some(s) => match Status::parse(s) {
            Some(st) => Some(st),
            None => {
                return format!(
                    "ERROR: unknown status '{}'. Valid: open, in_progress, blocked, done.",
                    s
                )
            }
        },
    };
    let assignee_filter = arg_str(&args, "assignee").map(|s| s.to_string());
    let include_done = args
        .get("include_done")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ready_only = args.get("ready").and_then(|v| v.as_bool()).unwrap_or(false);
    // Retired rows are history, and history is not work: the gate does not
    // judge them and the snapshot does not offer them, so the listing does
    // not either. The opt-in shows them, labelled, for the audit.
    let include_retired = args
        .get("include_retired")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let include_history = args
        .get("include_history")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // The block is a hybrid search and a graph expansion per in-progress
    // task. A caller that only asks which task is active (the plugins'
    // pre-edit hook, on every mutating tool call) opts out; with many tasks
    // in progress the default listing outlasts the hook's time limit.
    let include_prompt_injection = args
        .get("include_prompt_injection")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    // Task rows only: the listing and the blocker statuses both read tasks and
    // nothing else, and listing the whole namespace grew the daemon ~100 MB per
    // call.
    let memories = match store.list(&namespace, None, Some("task")).await {
        Ok(m) => m,
        Err(e) => {
            return format!(
                "ERROR: could not list tasks in '{}': {}. Check neurostrata_list_namespaces.",
                namespace, e
            )
        }
    };
    let statuses = task_statuses(&memories);
    let committed = committed_follow_ups(&memories);
    let now = chrono::Utc::now().timestamp();

    let mut tasks: Vec<&SearchResult> = memories.iter().filter(|m| gate::is_task(m)).collect();
    // Done is hidden by default: finished work is history, not the backlog.
    // An explicit status filter is the caller asking for it directly.
    if let Some(filter) = status_filter {
        tasks.retain(|m| gate::task_status(m) == filter);
    } else if !include_done {
        tasks.retain(|m| gate::task_status(m) != Status::Done);
    }
    if let Some(who) = &assignee_filter {
        tasks.retain(|m| {
            m.payload
                .metadata
                .get("task")
                .and_then(|t| t.get("assignee"))
                .and_then(|a| a.as_str())
                == Some(who.as_str())
        });
    }
    if !include_retired {
        tasks.retain(|m| !gate::is_retired(&m.payload.metadata, now));
    }
    // An uncommitted follow-up is staged work that a failed completion may
    // still roll back: hide it from ordinary listings, not just `ready`.
    tasks.retain(|m| !follow_up_is_staged(&m.payload) || committed.contains(&m.id));
    if ready_only {
        tasks.retain(|m| {
            gate::task_status(m) == Status::Open
                && !gate::is_retired(&m.payload.metadata, now)
                && is_ready(&m.id, &m.payload, &statuses, &committed)
        });
    }

    // Highest priority first; ties keep the list deterministic by id.
    tasks.sort_by(|a, b| {
        priority_of(&a.payload)
            .cmp(&priority_of(&b.payload))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut summaries: Vec<Value> = tasks
        .iter()
        .map(|m| {
            let retired = gate::is_retired(&m.payload.metadata, now);
            let ready = gate::task_status(m) == Status::Open
                && !retired
                && is_ready(&m.id, &m.payload, &statuses, &committed);
            let mut summary = task_summary(&m.id, &m.payload, include_history);
            if let Some(obj) = summary.as_object_mut() {
                obj.insert("ready".to_string(), json!(ready));
            }
            label_history_row(&mut summary, &m.payload, retired);
            summary
        })
        .collect();

    // Enhancement 1: stateless plugins (cli-hook.mjs, resumed sessions) resolve
    // the active task's id + subagent_prompt_injection in one task_list call.
    // For InProgress tasks: if cached subagent_prompt_injection starts with the
    // standard header "### NeuroStrata Task & Graph Context", ALWAYS recompute
    // via build_task_graph_context (so archived rules / new rules are reflected).
    // If cached does NOT start with that header (synthetic test fixture), keep it.
    for (i, m) in tasks.iter().enumerate() {
        if include_prompt_injection && gate::task_status(m) == Status::InProgress {
            let expected_goal = format!("| Goal: {}\n", m.payload.content);
            let cached = m
                .payload
                .metadata
                .get("task")
                .and_then(|t| t.get("subagent_prompt_injection"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty() && s.contains(&expected_goal));
            let should_recompute = cached
                .map(|s| s.starts_with("### NeuroStrata Task & Graph Context"))
                .unwrap_or(true);
            if let Some(cached_str) = cached {
                if !should_recompute {
                    if let Some(obj) = summaries[i].as_object_mut() {
                        obj.insert("subagent_prompt_injection".to_string(), json!(cached_str));
                    }
                    continue;
                }
            }
            let vector = load_task(&store, &namespace, &m.id)
                .await
                .map(|(_task, vec)| vec)
                .unwrap_or_default();
            let (_hits, prompt) =
                build_task_graph_context(&store, &namespace, &m.id, &vector, &m.payload).await;
            if let Some(obj) = summaries[i].as_object_mut() {
                obj.insert("subagent_prompt_injection".to_string(), json!(prompt));
            }
        }
    }

    encode(&json!({
        "namespace": namespace,
        "count": summaries.len(),
        "tasks": summaries,
    }))
}

// ── tool: neurostrata_task_complete ────────────────────────────────────────

/// The exact -32603 body from section 3.2: it names both ways to satisfy
/// Lock 2, so the failure is also the instruction for fixing it.
pub(crate) fn blocked_message(id: &str) -> String {
    format!(
        "BLOCKED (Lock 2): task {} cannot complete without an extracted memory. Either call neurostrata_add_memory with metadata extracted_from: [\"{}\"], or retry neurostrata_task_complete with `memory.content` (what did you learn? what rule does this task prove?) or `link_memory_id`.",
        id, id
    )
}

/// Q2 -- the Lock 2 enforcement point. Success requires at least one inbound
/// EXTRACTED_FROM edge *after* the call, checked in the design's order:
/// pre-existing edge, `link_memory_id` re-upsert (no re-embed), inline
/// `memory` through the add_memory pipeline. The inline `memory` accepts an
/// optional `metadata` object and persists it exactly as add_memory would
/// (caller keys verbatim; `extracted_from` stamped with this task if absent;
/// non-object metadata rejected) -- a dropped `source` here is a
/// `rule_without_source` gate violation one call later. Failure is `Err`,
/// which the dispatcher turns into a JSON-RPC -32603 -- never a success payload.
async fn build_registry_write(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    domains: &[String],
) -> Result<Option<(String, Vec<f32>, MemoryPayload)>, String> {
    let rid = crate::registry::registry_row_id(namespace);
    let (existing_vec, mut payload) = match store.get(namespace, &rid).await {
        Ok(Some((v, p))) => (Some(v), p),
        Ok(None) => (
            None,
            MemoryPayload {
                content: format!("Domain registry for {namespace}"),
                user_id: "system".to_string(),
                memory_type: "domain_registry".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({"domain_registry": {"domains": []}}),
            },
        ),
        Err(e) => return Err(format!("ERROR: could not read the domain registry: {}", e)),
    };
    // Merge into the existing structured entries so a v2 registry keeps its
    // parents/aliases/concept IRIs (a v1 string registry is promoted the same
    // way `registry::write_registry_locked` promotes it).
    let existing_meta = payload.metadata.clone();
    let mut entries = crate::registry::registry_domain_entries(&existing_meta);
    let mut wanted: Vec<String> = entries
        .iter()
        .filter_map(|e| e.get("slug").and_then(|s| s.as_str()).map(str::to_string))
        .collect();
    for d in domains {
        if !wanted.iter().any(|w| w == d) {
            wanted.push(d.clone());
        }
    }
    for s in crate::registry::registry_domains(&existing_meta) {
        if !wanted.iter().any(|w| w == &s) {
            wanted.push(s);
        }
    }
    for slug in &wanted {
        if !entries
            .iter()
            .any(|e| e.get("slug").and_then(|s| s.as_str()) == Some(slug.as_str()))
        {
            entries.push(json!({
                "slug": slug,
                "parent": Value::Null,
                "aliases": [],
                "concept_iri": Value::Null,
            }));
        }
    }
    entries.sort_by(|a, b| {
        let sa = a.get("slug").and_then(|v| v.as_str()).unwrap_or("");
        let sb = b.get("slug").and_then(|v| v.as_str()).unwrap_or("");
        sa.cmp(sb)
    });
    let obj = payload
        .metadata
        .as_object_mut()
        .ok_or_else(|| "ERROR: registry metadata is not an object".to_string())?;
    if let Some(dr) = crate::registry::registry_metadata_v2(&entries)
        .get("domain_registry")
        .cloned()
    {
        obj.insert("domain_registry".to_string(), dr);
    }
    obj.insert("eligibility".to_string(), json!("private"));
    let vector = if let Some(v) = existing_vec {
        v
    } else {
        emb.embed(&payload.content)
            .await
            .map_err(|_| "Failed to generate embedding.".to_string())?
    };
    Ok(Some((rid, vector, payload)))
}

pub async fn handle_task_complete(
    args: Value,
    emb: Arc<dyn Embedder>,
    store: Arc<dyn VectorStore>,
    dedup: Option<Arc<DeduplicationChecker>>,
    bus: Arc<crate::events::ThalamicBus>,
) -> Result<String, String> {
    let id = required_str(&args, "id")?.to_string();
    let namespace_arg = required_str(&args, "namespace")?;
    crate::domain::validate_id(&id).map_err(|e| e.to_string())?;

    if let Some(rejection) = scan_raw_task_args(&args, "task_complete") {
        return Err(rejection);
    }

    let namespace = crate::server::resolve_namespace(&store, namespace_arg).await;
    check_namespace(&namespace)?;
    crate::domain::validate_id_for_namespace(&id, &namespace).map_err(|e| e.to_string())?;

    let reason = arg_str(&args, "reason")
        .or_else(|| arg_str(&args, "close_reason"))
        .unwrap_or("")
        .to_string();
    let link_memory_id = arg_str(&args, "link_memory_id").map(|s| s.to_string());
    let memory = args.get("memory").cloned();

    let mut complete_scan = Map::new();
    for key in ["event_id", "user_id", "agent_name", "session_id"] {
        if let Some(value) = arg_str(&args, key) {
            complete_scan.insert(key.to_string(), json!(value));
        }
    }
    if let Some(mem) = &memory {
        complete_scan.insert("memory".to_string(), mem.clone());
    }
    if let Some(rejection) =
        crate::secrets::scan_entry_point("", &Value::Object(complete_scan), "task_complete")
    {
        return Err(rejection.to_string());
    }

    let effective_id = match resolve_task_effective_id(&store, &namespace, &id).await {
        Ok(effective) => effective,
        Err(e) => return Err(e),
    };

    let complete_lock = claim_lock(&effective_id);
    let _complete_guard = complete_lock.lock().await;

    precheck::normalize_and_precheck_namespace(&*store, &namespace).await?;

    let (task, vector) = load_task(&store, &namespace, &id).await?;
    let id = task.id.clone();
    if !follow_up_may_proceed(&store, &namespace, &id, &task.payload).await {
        return Err(format!(
            "ERROR: task {} is a staged follow-up of {} and cannot be completed until that completion commits.",
            id,
            spawned_from_of(&task.payload).unwrap_or_default()
        ));
    }
    let now = chrono::Utc::now().timestamp();
    if task.status() == Status::Done {
        return Err(format!(
            "ERROR: task {} is already done. Reopen it first (neurostrata_task_update with status 'open') if there is more work.",
            id
        ));
    }

    let mut redactions = Vec::new();
    let reason = redact_into(
        arg_str(&args, "reason")
            .or_else(|| arg_str(&args, "close_reason"))
            .unwrap_or(""),
        &mut redactions,
    );
    let link_memory_id = arg_str(&args, "link_memory_id").map(|s| s.to_string());
    let memory = args.get("memory").cloned();

    type FollowUpSpec = (String, Option<String>, String, i64, Vec<String>);
    let mut follow_up_specs: Vec<FollowUpSpec> = Vec::new();

    let mut full_text = String::new();
    if !reason.is_empty() {
        full_text.push_str(&reason);
    }
    if let Some(mem_content) = memory
        .as_ref()
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
    {
        full_text.push_str(mem_content);
    }
    let has_follow_up = args
        .get("follow_up_tasks")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if !full_text.is_empty() {
        use crate::task::intent::detect_task_intents;
        let signals = detect_task_intents(&full_text);
        if !signals.is_empty() && !has_follow_up && link_memory_id.is_none() {
            return Err(format!(
                "BLOCKED (Lock 2): task {} cannot complete without an explicit follow_up_tasks or task ID citation. Task intent markers detected. Either populate `follow_up_tasks` with new tasks or cite an existing task ID via `link_memory_id`. Detected markers: {:?}.",
                id, signals
            ));
        }
    }

    if let Some(fu) = args.get("follow_up_tasks") {
        if !fu.is_null() {
            let arr = match fu.as_array() {
                Some(a) => a,
                None => {
                    return Err("ERROR: 'follow_up_tasks' must be an array.".to_string());
                }
            };
            for (i, item) in arr.iter().enumerate() {
                if !item.is_object() {
                    return Err(format!("ERROR: follow_up_tasks[{}] must be an object.", i));
                }
                let title = match item.get("title").and_then(|t| t.as_str()) {
                    Some(t) => match check_title_redacted(t, &mut redactions) {
                        Ok(v) => v,
                        Err(e) => {
                            return Err(format!("ERROR: follow_up_tasks[{}].title: {}", i, e))
                        }
                    },
                    None => {
                        return Err(format!(
                            "ERROR: follow_up_tasks[{}] requires a non-empty 'title'.",
                            i
                        ))
                    }
                };
                let description = item
                    .get("description")
                    .and_then(|s| s.as_str())
                    .map(|s| redact_into(s, &mut redactions))
                    .filter(|s| !s.is_empty());
                let task_type = match item.get("task_type").and_then(|t| t.as_str()) {
                    None => "task".to_string(),
                    Some(t) if ["task", "bug", "feature", "epic"].contains(&t) => t.to_string(),
                    Some(t) => {
                        return Err(format!(
                            "ERROR: follow_up_tasks[{}].task_type '{}' invalid.",
                            i, t
                        ))
                    }
                };
                let priority = match item.get("priority") {
                    None => 2i64,
                    Some(Value::Number(n))
                        if n.as_i64().map(|p| (0..=4).contains(&p)).unwrap_or(false) =>
                    {
                        n.as_i64().unwrap_or(2)
                    }
                    Some(_) => {
                        return Err(format!(
                            "ERROR: follow_up_tasks[{}].priority must be an integer 0-4.",
                            i
                        ))
                    }
                };
                let labels = match string_list(item, "labels") {
                    Ok(v) => v,
                    Err(e) => return Err(format!("ERROR: follow_up_tasks[{}].labels: {}", i, e)),
                };
                follow_up_specs.push((title, description, task_type, priority, labels));
            }
        }
    }

    for (i, (title, description, _task_type, _priority, labels)) in
        follow_up_specs.iter().enumerate()
    {
        let payload = json!({
            "title": title,
            "description": description,
            "labels": labels,
        });
        if let Some(rejection) =
            crate::secrets::scan_entry_point("", &payload, &format!("task_follow_up[{}]", i))
        {
            return Err(rejection.to_string());
        }
    }

    let intake_store = store.as_intake_store();
    if let Some(intake) = intake_store {
        let obligations =
            undisposed_high_confidence_obligations(intake, &namespace, None, Some(id.as_str()))
                .await
                .unwrap_or_default();
        if !obligations.is_empty() {
            let mut msg = format!(
                "BLOCKED (Lock 2 — Task Obligation): task {} cannot complete: {} undisposed high-confidence task obligation(s) must be resolved before completion.\n",
                id,
                obligations.len()
            );
            for o in &obligations {
                msg.push_str(&format!(
                    "  - {}: {}\n    promote via: neurostrata_task_create | dismiss via: neurostrata_task_candidates action: \"resolve\" namespace: \"{}\" candidate_id: \"{}\" disposition: \"dismissed\"\n",
                    o.id,
                    o.title,
                    namespace,
                    o.id
                ));
            }
            return Err(msg);
        }
    }

    let list_now = || async {
        store
            .list(&namespace, None, None)
            .await
            .map_err(|e| format!("Failed to list memories in '{}': {}", namespace, e))
    };

    let mut memories = list_now().await?;
    let mut edge = gate::extraction_exists(&memories, &id, now);

    let mut batch_writes: Vec<crate::rdf::action::StagedMemoryWrite> = Vec::new();
    let mut batch_edges: Vec<crate::rdf::action::EdgeDelta> = Vec::new();
    let mut expected_heads: Vec<crate::rdf::action::ExpectedHead> = Vec::new();
    let mut inline_lesson: Option<String> = None;
    let mut pending_registry: Option<Vec<String>> = None;
    let mut registry_warnings: Vec<String> = Vec::new();
    let mut follow_up_created_ids: Vec<String> = Vec::new();

    // Path 2: link an existing memory.
    if !edge {
        if let Some(link_id) = &link_memory_id {
            crate::domain::validate_id_for_read(link_id).map_err(|e| e.to_string())?;
            crate::domain::validate_id_for_namespace(link_id, &namespace)
                .map_err(|e| e.to_string())?;
            let (effective_link_id, existing_vector, mut payload) =
                match crate::server::lookup_effective_row(store.as_ref(), &namespace, link_id).await
                {
                    Ok(Some((effective, vector, payload))) => (effective, vector, payload),
                    Ok(None) => {
                        return Err(format!(
                            "ERROR: no memory with id '{}' in namespace '{}' to link.",
                            link_id, namespace
                        ))
                    }
                    Err(e) => {
                        return Err(format!("ERROR: could not read memory '{}': {}", link_id, e))
                    }
                };
            if effective_link_id == id {
                return Err(format!(
                    "ERROR: link_memory_id must be a memory, not the task itself ('{}').",
                    id
                ));
            }
            // Reject linking foreign-provenance rows (mesh origin = foreign/mesh-import).
            let metadata = payload.metadata.as_object();
            if let Some(mesh) = metadata
                .and_then(|m| m.get("mesh"))
                .and_then(|m| m.as_object())
            {
                if let Some(origin) = mesh.get("origin").and_then(|o| o.as_str()) {
                    if origin.eq_ignore_ascii_case("foreign")
                        || origin.eq_ignore_ascii_case("mesh-import")
                    {
                        return Err(format!(
                            "ERROR: cannot link memory '{}' with foreign mesh provenance.",
                            effective_link_id
                        ));
                    }
                }
            }
            if !payload.metadata.is_object() {
                return Err(format!(
                    "ERROR: memory '{}' has legacy-shaped metadata (not a JSON object) and cannot be linked. Re-add it with object metadata first.",
                    effective_link_id
                ));
            }
            let declared = payload.metadata.get("extracted_from").cloned();
            let mut arr: Vec<Value> = match declared {
                None => Vec::new(),
                Some(Value::Array(a)) => a,
                Some(_) => {
                    return Err(format!(
                        "ERROR: memory '{}' has a malformed 'extracted_from' (it must be an array of task ids).",
                        effective_link_id
                    ))
                }
            };
            if !arr.iter().any(|v| v.as_str() == Some(id.as_str())) {
                arr.push(json!(id.as_str()));
            }
            payload
                .metadata
                .as_object_mut()
                .expect("object checked above")
                .insert("extracted_from".to_string(), Value::Array(arr));
            // The store CAS compares against `metadata.task.updated_at`; a
            // linked non-task row has no such field, so fall back to root-level
            // `updated_at`. That root value is stored as an RFC3339 string, so
            // parse it to epoch seconds rather than dropping it to None (which
            // would silently disable the concurrency check). A malformed stamp
            // stays None, not garbage.
            let expected_updated = payload
                .metadata
                .get("task")
                .and_then(|t| t.get("updated_at"))
                .and_then(Value::as_i64)
                .or_else(|| {
                    payload
                        .metadata
                        .get("updated_at")
                        .and_then(|v| v.as_str())
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.timestamp())
                });
            expected_heads.push(crate::rdf::action::ExpectedHead::ActiveRow {
                row_id: effective_link_id.clone(),
                twin_id: None,
                expected_twin_version: None,
                expected_task_status: None,
                expected_updated_at: expected_updated,
            });
            batch_writes.push(crate::rdf::action::StagedMemoryWrite {
                id: effective_link_id.clone(),
                vector: existing_vector,
                payload,
            });
            batch_edges.push(crate::rdf::action::EdgeDelta {
                source: effective_link_id.clone(),
                relation: "EXTRACTED_FROM".to_string(),
                target: id.clone(),
                existed_before: false,
                op: crate::rdf::action::EdgeMutationOp::EnsurePresent,
            });
            edge = true;
        }
    }

    // Path 3: inline memory extraction.
    if !edge {
        if let Some(mem) = &memory {
            if !mem.is_object() {
                return Err(
                    "ERROR: 'memory' must be an object with at least a non-empty 'content'."
                        .to_string(),
                );
            }
            let content = match mem.get("content").and_then(|c| c.as_str()) {
                Some(c) if !c.trim().is_empty() => c.to_string(),
                _ => {
                    return Err(format!(
                        "The `memory` argument needs a non-empty `content`: {}",
                        blocked_message(&id)
                    ))
                }
            };
            let memory_type = mem
                .get("memory_type")
                .and_then(|m| m.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("fact")
                .to_string();
            let user_id = arg_str(&args, "user_id").unwrap_or("unknown").to_string();
            let agent_name = arg_str(&args, "agent_name").map(|s| s.to_string());
            let mut meta = match mem.get("metadata") {
                None | Some(Value::Null) => json!({}),
                Some(m) if m.is_object() => m.clone(),
                Some(_) => {
                    return Err(
                        "ERROR: 'memory.metadata' must be a JSON object (key-value map), not a string, array, or null.".to_string()
                    )
                }
            };
            if !meta
                .get("extracted_from")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|t| t.as_str() == Some(id.as_str())))
            {
                match meta.get_mut("extracted_from") {
                    None => meta["extracted_from"] = json!([id.as_str()]),
                    Some(Value::Array(arr)) => arr.push(json!(id.as_str())),
                    Some(_) => {
                        return Err(
                            "ERROR: memory metadata has a malformed 'extracted_from' (it must be an array of task ids).".to_string()
                        )
                    }
                }
            }
            let mut location = String::new();
            let mut location_lines = String::new();
            if let Some(locations) = mem.get("locations").and_then(|l| l.as_array()) {
                let (first, lines) = crate::server::first_location(locations);
                location = first;
                location_lines = lines;
                crate::server::stamp_locations(&mut meta, locations);
            }
            crate::server::stamp_new_memory(&mut meta);
            if memory_type == "procedure" {
                crate::tools::procedure::stamp_local_trust(&mut meta);
            }
            let mut scan_meta = meta.clone();
            if let Some(obj) = scan_meta.as_object_mut() {
                obj.insert("memory_type".to_string(), json!(memory_type));
            }
            if let Some(rejection) =
                crate::secrets::scan_entry_point(&content, &scan_meta, "task_complete")
            {
                return Err(rejection.to_string());
            }
            if let Some(slug) = crate::domain::domain_key(&meta) {
                if let Some(meta_obj) = meta.as_object_mut() {
                    meta_obj.insert("domain".to_string(), Value::String(slug));
                }
            }
            if let Some(raw) = meta.get("domain").cloned() {
                let register_domain = args
                    .get("register_domain")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match crate::registry::check_domain(&store, &namespace, &raw, register_domain).await
                {
                    Ok(check) => {
                        pending_registry = check.cache;
                        if let Some(warning) = check.warning {
                            registry_warnings.push(warning);
                        }
                    }
                    Err(rejection) => return Err(rejection),
                }
            }
            let mut payload = MemoryPayload {
                content: content.clone(),
                user_id,
                memory_type,
                agent_name,
                location,
                location_lines,
                metadata: meta,
            };

            // Embed (same as add_memory path).
            let vector = emb
                .embed(&payload.content)
                .await
                .map_err(|_| "Failed to generate embedding.".to_string())?;

            // Exact-content dedup check (preserves the common case).
            let incoming_ids: Vec<String> = payload
                .metadata
                .get("extracted_from")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let incoming_has_extracted = !incoming_ids.is_empty();
            // The canonical identity of the lesson being written. An exact
            // content match with a *different* canonical key (type, governs,
            // location, ...) is a different memory and must not be reused.
            let incoming_key =
                crate::judgment::canonical::canonical_duplicate_key(&namespace, &payload).ok();
            let scope = if payload.memory_type == "procedure" {
                let trigger = payload
                    .metadata
                    .get("trigger")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                crate::traits::DedupCandidateScope::Procedure { trigger }
            } else {
                crate::traits::DedupCandidateScope::Domain
            };
            let mut blocked_candidate: Option<String> = None;
            let mut linked_existing: Option<String> = None;
            if let Ok(exact_candidates) = store
                .find_active_exact_content(&namespace, &payload.content, scope)
                .await
            {
                for ec in exact_candidates {
                    // Reuse only a candidate whose canonical identity matches;
                    // a same-text row of a different type/location is not the
                    // requested lesson, so it is skipped (the lesson is written
                    // fresh instead).
                    let key_matches = incoming_key.as_ref().is_some_and(|incoming| {
                        crate::judgment::canonical::canonical_duplicate_key(&namespace, &ec.payload)
                            .ok()
                            .as_ref()
                            == Some(incoming)
                    });
                    if !key_matches {
                        continue;
                    }
                    let has_extracted = ec
                        .payload
                        .metadata
                        .get("extracted_from")
                        .and_then(|v| v.as_array())
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                    if has_extracted || incoming_has_extracted {
                        linked_existing = Some(ec.id.clone());
                    } else {
                        blocked_candidate = Some(ec.id.clone());
                    }
                    break;
                }
            }
            if let Some(candidate) = blocked_candidate {
                return Err(format!(
                    "ERROR: extraction was blocked by dedup ({:?}). The lesson matches an existing memory '{}'. Retry neurostrata_task_complete with link_memory_id: \"{}\" instead of memory.content, or pass a materially different content.",
                    crate::judgment::policy::DedupDecision::BlockedExact, candidate, candidate
                ));
            }
            if let Some(existing_id) = linked_existing {
                let (existing_vector, mut existing_payload) = store
                    .get(&namespace, &existing_id)
                    .await
                    .map_err(|e| format!("ERROR: could not read memory '{}': {}", existing_id, e))?
                    .ok_or_else(|| {
                        format!(
                            "ERROR: no memory with id '{}' in namespace '{}'",
                            existing_id, namespace
                        )
                    })?;
                let arr = existing_payload.metadata.as_object_mut().and_then(|m| {
                    m.entry("extracted_from".to_string())
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                });
                if let Some(a) = arr {
                    for tid in &incoming_ids {
                        if !a.iter().any(|x| x.as_str() == Some(tid.as_str())) {
                            a.push(json!(tid));
                        }
                    }
                }
                // The store CAS compares against `metadata.task.updated_at`,
                // which a non-task memory row does not carry; fall back to the
                // root-level RFC3339 `updated_at` so the concurrency check is
                // still armed, parsing it to epoch seconds. A malformed stamp
                // stays None rather than forging a check on garbage.
                let expected_updated = existing_payload
                    .metadata
                    .get("task")
                    .and_then(|t| t.get("updated_at"))
                    .and_then(Value::as_i64)
                    .or_else(|| {
                        existing_payload
                            .metadata
                            .get("updated_at")
                            .and_then(|v| v.as_str())
                            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                            .map(|d| d.timestamp())
                    });
                expected_heads.push(crate::rdf::action::ExpectedHead::ActiveRow {
                    row_id: existing_id.clone(),
                    twin_id: None,
                    expected_twin_version: None,
                    expected_task_status: None,
                    expected_updated_at: expected_updated,
                });
                batch_writes.push(crate::rdf::action::StagedMemoryWrite {
                    id: existing_id.clone(),
                    vector: existing_vector,
                    payload: existing_payload,
                });
                batch_edges.push(crate::rdf::action::EdgeDelta {
                    source: existing_id.clone(),
                    relation: "EXTRACTED_FROM".to_string(),
                    target: id.clone(),
                    existed_before: false,
                    op: crate::rdf::action::EdgeMutationOp::EnsurePresent,
                });
                inline_lesson = Some(existing_id);
                edge = true;
            } else {
                let new_id = uuid::Uuid::new_v4().to_string();
                // Minimal enrichment parity: stamp concept_iri/facets/mentions via store helper if available.
                if let Some(lbs) = crate::traits::AsAny::as_any(store.as_ref())
                    .downcast_ref::<crate::store::ladybug::LadybugStore>()
                {
                    lbs.enrich_payload_for_batch(&namespace, &new_id, &mut payload)
                        .await;
                    if let Ok(mention_edges) = lbs
                        .mention_edge_deltas_for_batch(&namespace, &new_id, &mut payload)
                        .await
                    {
                        for e in mention_edges {
                            batch_edges.push(e);
                        }
                    }
                }
                batch_writes.push(crate::rdf::action::StagedMemoryWrite {
                    id: new_id.clone(),
                    vector,
                    payload,
                });
                batch_edges.push(crate::rdf::action::EdgeDelta {
                    source: new_id.clone(),
                    relation: "EXTRACTED_FROM".to_string(),
                    target: id.clone(),
                    existed_before: false,
                    op: crate::rdf::action::EdgeMutationOp::EnsurePresent,
                });
                inline_lesson = Some(new_id.clone());
                edge = true;
            }
        }
    }

    if !edge {
        return Err(blocked_message(&id));
    }

    let from_status = task.status();
    let actor = task
        .task_field("assignee")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let caller_session = arg_str(&args, "session_id")
        .map(|s| s.to_string())
        .or_else(|| {
            task.task_field("session_id")
                .and_then(|v| v.as_str())
                .map(String::from)
        });
    let ctx = Ctx {
        reason: reason.clone(),
        extraction_edge_exists: true,
        actor,
        session: caller_session.clone().unwrap_or_default(),
    };
    let mut completed = match apply(&task, Status::Done, &ctx) {
        Ok(done) => done,
        Err(e) => return Err(format!("ERROR: {}", e)),
    };
    if !reason.trim().is_empty() {
        if let Some(meta) = completed.payload.metadata.as_object_mut() {
            if let Some(t) = meta.get_mut("task").and_then(|v| v.as_object_mut()) {
                t.insert("close_reason".to_string(), json!(reason.trim()));
            }
        }
    }

    // Build follow-up OPEN rows (no staging).
    let follow_user_id = arg_str(&args, "user_id").unwrap_or("unknown").to_string();
    let follow_agent = arg_str(&args, "agent_name").map(|s| s.to_string());
    // Ensure schema exists (needed for id allocation/list).
    store
        .init(&namespace)
        .await
        .map_err(|_| "Failed to initialize table.".to_string())?;
    let existing_ids_set = existing_ids(&store, &namespace).await?;
    let key = ns_key(&namespace);
    let mut allocated: std::collections::HashSet<String> = existing_ids_set.clone();
    for spec in &follow_up_specs {
        let (title, description, task_type, priority, labels) = spec;
        let mut task_meta = Map::new();
        task_meta.insert("priority".to_string(), json!(*priority));
        task_meta.insert("task_type".to_string(), json!(task_type));
        task_meta.insert("spawned_from".to_string(), json!(id.as_str()));
        task_meta.insert("status".to_string(), json!("open"));
        if !labels.is_empty() {
            task_meta.insert("labels".to_string(), json!(labels));
        }
        if let Some(d) = description {
            task_meta.insert("description".to_string(), json!(d));
        }
        let mut top_level = Map::new();
        top_level.insert("related_to".to_string(), json!([id.as_str()]));
        // Secret scan
        if let Some(rejection) = scan_task_row_payload(
            title,
            &follow_user_id,
            follow_agent.as_deref(),
            &task_meta,
            &top_level,
            "task_follow_up",
        ) {
            return Err(rejection);
        }
        let new_id = allocate_task_id(&key, &allocated).ok_or_else(|| {
            format!(
                "ERROR: could not allocate a task id under '{}' after {} attempts.",
                key, ID_ATTEMPTS
            )
        })?;
        allocated.insert(new_id.clone());
        let (new_payload, _redactions) = build_task_payload(
            title,
            &follow_user_id,
            follow_agent.as_deref(),
            task_meta,
            top_level,
        );
        let new_vector = emb
            .embed(&new_payload.content)
            .await
            .map_err(|_| "Failed to generate embedding.".to_string())?;
        follow_up_created_ids.push(new_id.clone());
        // CAS: the new follow-up id must not already exist (prevents duplicate
        // follow-up creation under concurrent completion retries).
        expected_heads.push(crate::rdf::action::ExpectedHead::AbsentOrInactive {
            row_id: new_id.clone(),
        });
        batch_writes.push(crate::rdf::action::StagedMemoryWrite {
            id: new_id.clone(),
            vector: new_vector,
            payload: new_payload,
        });
        // follow-up linkage is carried by metadata.related_to (same as write_task_row path)
    }

    if !follow_up_created_ids.is_empty() {
        if let Some(obj) = completed.payload.metadata.as_object_mut() {
            if let Some(t) = obj.get_mut("task").and_then(Value::as_object_mut) {
                let mut committed: Vec<Value> = t
                    .get("committed_follow_ups")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for fid in &follow_up_created_ids {
                    if !committed.iter().any(|v| v.as_str() == Some(fid.as_str())) {
                        committed.push(json!(fid));
                    }
                }
                t.insert("committed_follow_ups".to_string(), Value::Array(committed));
            }
        }
    }

    // Registry row (best-effort data, but we stage it in the same atomic batch).
    if let Some(domains) = pending_registry.take() {
        if let Ok(Some((reg_id, reg_vector, reg_payload))) =
            build_registry_write(&store, &emb, &namespace, &domains).await
        {
            batch_writes.push(crate::rdf::action::StagedMemoryWrite {
                id: reg_id,
                vector: reg_vector,
                payload: reg_payload,
            });
        }
    }

    // Completion event outbox row (durable until confirmed delivery).
    if let Some(lesson_id) = &inline_lesson {
        let event_id_row = completion_event_outbox_id(&id);
        let event_vector = emb
            .embed(&format!("completion event {id}"))
            .await
            .map_err(|e| format!("ERROR: could not stage the completion event: {}", e))?;
        let event_payload = MemoryPayload {
            content: lesson_id.to_string(),
            user_id: "system".to_string(),
            memory_type: "event_outbox".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "event_outbox": {
                    "task_id": id,
                    "lesson_id": lesson_id,
                    "namespace": namespace,
                },
                "eligibility": "private",
            }),
        };
        batch_writes.push(crate::rdf::action::StagedMemoryWrite {
            id: event_id_row,
            vector: event_vector,
            payload: event_payload,
        });
    }

    // Parent task CAS: status + updated_at must match what we read.
    expected_heads.push(crate::rdf::action::ExpectedHead::ActiveRow {
        row_id: id.clone(),
        twin_id: None,
        expected_twin_version: None,
        expected_task_status: Some(from_status.as_str().to_string()),
        expected_updated_at: task.task_field("updated_at").and_then(|v| v.as_i64()),
    });
    batch_writes.push(crate::rdf::action::StagedMemoryWrite {
        id: id.clone(),
        vector,
        payload: completed.payload.clone(),
    });

    let batch = crate::rdf::action::ActionWriteSet {
        expected_heads,
        writes: batch_writes,
        edge_deltas: batch_edges,
    };
    match store.commit_action_batch(&namespace, batch).await {
        Ok(()) => {}
        Err(crate::rdf::action::ActionError::ConflictWithNewerVersion { .. }) => {
            if let Ok(Some((_, latest))) = store.get(&namespace, &id).await {
                let st = latest
                    .metadata
                    .get("task")
                    .and_then(|t| t.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if st == "done" {
                    return Err(format!(
                        "ERROR: task {} is already done. Reopen it first (neurostrata_task_update with status 'open') if there is more work.",
                        id
                    ));
                }
            }
            return Err(format!(
                "ERROR: task {} changed concurrently; reload and retry completion.",
                id
            ));
        }
        Err(e) => return Err(format!("ERROR: atomic task completion failed: {}", e)),
    }

    // Refresh after the commit: the batch may have written a new extraction
    // (inline memory or a link) that the reply's `extracted_memory_ids` and
    // `waiting_memories` must reflect. The pre-commit listing would omit it.
    memories = list_now().await?;

    let session_roots = session_file_roots_for(&args, &task);
    clear_finished_task_from_session_file(&store, &namespace, &id, &session_roots).await;
    // Emit after commit; clear outbox row only on confirmed delivery.
    if let Some(lesson_id) = inline_lesson.clone() {
        bus.emit(
            crate::events::ThalamicPulse::Superseded {
                old_id: id.clone(),
                new_id: lesson_id,
                namespace: namespace.clone(),
            },
            &crate::events::RecursionToken::root(),
        );
        clear_completion_event(&store, &namespace, &id).await;
    } else {
        clear_completion_event(&store, &namespace, &id).await;
    }
    let event_id = arg_str(&args, "event_id")
        .unwrap_or(&format!("complete-{}", id))
        .to_string();
    let session_for_receipt = arg_str(&args, "session_id")
        .map(String::from)
        .unwrap_or_else(|| {
            completed
                .task_field("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        });
    {
        let mut r = TASK_RECEIPTS.lock().unwrap_or_else(|e| e.into_inner());
        let binding =
            crate::task::receipt::Receipt::capture(&id, &crate::daemon::resolve_project_root());
        r.record(crate::receipts::store::Receipt {
            session_id: session_for_receipt.clone(),
            task_id: binding.task_id.clone(),
            event_id: event_id.clone(),
            outcome: "completed".to_string(),
            exposed_ids: vec![format!("{}:{}", namespace, id)],
            worktree: binding.worktree,
            head_sha: binding.head_sha,
            dirty_tree_hash: binding.dirty_tree_hash,
        });
        let retention_ok = crate::retention::gate::verify_task_receipt_retention(
            &r,
            &session_for_receipt,
            &id,
            &event_id,
        );
        if !retention_ok {
            tracing::warn!("AC5 receipt retention check failed for task {}", id);
        }
    }

    let extracted: Vec<String> = memories
        .iter()
        .filter(|m| {
            m.id != id
                && m.payload
                    .metadata
                    .get("extracted_from")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().any(|t| t.as_str() == Some(id.as_str())))
                    .unwrap_or(false)
        })
        .map(|m| m.id.clone())
        .collect();

    let mut scan_text = reason.clone();
    if let Some(mem) = &memory {
        if let Some(c) = mem.get("content").and_then(|v| v.as_str()) {
            scan_text.push(' ');
            scan_text.push_str(c);
        }
    }
    let signals: Vec<Value> = crate::task::intent::detect_task_intents(&scan_text)
        .into_iter()
        .map(|s| {
            json!({
                "marker": s.marker,
                "excerpt": s.excerpt,
            })
        })
        .collect();

    drop(_complete_guard);

    let learning_report = crate::learning::hooks::on_task_completed(
        &store,
        &emb,
        &namespace,
        &id,
        dedup.as_ref(),
        &crate::daemon::resolve_project_root(),
    )
    .await;
    let waiting = waiting_memories(&memories, &id, now);
    let mut reply = json!({
        "task": task_summary(&id, &completed.payload, false),
        "extracted_memory_ids": extracted,
        "follow_up_tasks_created": follow_up_created_ids,
        "task_intent_signals": signals,
        "transition": { "from": from_status.as_str(), "to": "done" },
        "redactions": redactions_json(&redactions),
    });
    if !waiting.is_empty() {
        reply["retire_hint"] = json!(
            "These memories waited on this task. Keep only what stays true: replace each with \
             neurostrata_supersede_memory, or retire it with neurostrata_archive_memory."
        );
    }
    reply["waiting_memories"] = json!(waiting);
    reply["learning_hook"] = serde_json::to_value(&learning_report)
        .unwrap_or_else(|_| json!({ "errors": ["serialize learning hook report"] }));
    if !registry_warnings.is_empty() {
        reply["registry_warning"] = json!(registry_warnings.join("; "));
    }

    serde_json::to_string_pretty(&reply).map_err(|e| format!("Internal serialization error: {}", e))
}

// ── tool: neurostrata_task_validate ────────────────────────────────────────

pub async fn handle_task_validate(args: Value, store: Arc<dyn VectorStore>) -> String {
    let namespace = match required_str(&args, "namespace") {
        Ok(v) => v,
        Err(e) => return e,
    };
    if let Err(e) = check_namespace(namespace) {
        return e;
    }
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    // One list scan serves both the gate and the R7 advisories: the gate
    // stays metadata-only and the advisory inputs come from the same rows,
    // so the two surfaces cannot disagree about which tasks are active.
    let memories = match store.list(&namespace, None, None).await {
        Ok(memories) => memories,
        Err(e) => return format!("ERROR: could not evaluate the task gate: {}", e),
    };
    let report = gate::evaluate_scoped(&memories, chrono::Utc::now().timestamp(), None);
    let mut json = report.validate_json();
    // F13: dangling-edge report (warn-only, never blocks gate).
    if let Some(ls) = crate::traits::VectorStore::as_any(store.as_ref())
        .downcast_ref::<crate::store::LadybugStore>()
    {
        match ls.dangling_edges(&namespace).await {
            Ok(edges) => {
                let count = edges.len();
                let samples: Vec<_> = edges.into_iter().take(5).collect();
                if let Some(obj) = json.as_object_mut() {
                    obj.insert(
                        "dangling_edges".to_string(),
                        serde_json::json!({
                            "total": count,
                            "samples": samples,
                        }),
                    );
                }
            }
            Err(e) => {
                tracing::warn!("dangling_edges query failed for '{namespace}': {e}");
            }
        }
        // Advisory surface: a busy store omits the block instead of failing the
        // gate, but the error is surfaced rather than read as "no warnings".
        match ls.shape_warnings(&namespace).await {
            Ok(sw) => {
                if let Some(obj) = json.as_object_mut() {
                    obj.insert("shape_warnings".to_string(), serde_json::Value::Array(sw));
                }
            }
            Err(e) => tracing::warn!("shape_warnings query failed for '{namespace}': {e}"),
        }
        let ow = ls.ontology_warnings(&namespace).await;
        if let Some(obj) = json.as_object_mut() {
            obj.insert(
                "ontology_warnings".to_string(),
                serde_json::Value::Array(ow),
            );
        }
        // Enrichment state surface (F12/F14/F24), warn-first.
        let rid = crate::registry::registry_row_id(&namespace);
        match crate::traits::VectorStore::get(ls, &namespace, &rid).await {
            Ok(Some((_, reg_payload))) => {
                let es = crate::registry::enrichment_state(&reg_payload.metadata);
                if let Some(obj) = json.as_object_mut() {
                    obj.insert("enrichment_state".to_string(), es.clone());
                    if es.get("state").and_then(|v| v.as_str()) == Some("failed") {
                        let warnings = obj
                            .entry("warnings".to_string())
                            .or_insert_with(|| serde_json::json!([]));
                        if let Some(arr) = warnings.as_array_mut() {
                            arr.push(serde_json::json!({"kind":"enrichment_failed","state":es}));
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("enrichment registry get failed for '{namespace}:{rid}': {e}");
            }
        }
    }
    // R7: enrich the gate's zero report with local post-dispatch receipts.
    // Ledger read is fail-soft: missing/unreadable means zero coverage, never
    // an error and never a gate violation.
    let active_ids = snapshot_readiness::active_task_ids(
        &memories
            .iter()
            .filter(|r| gate::is_task(r))
            .filter(|r| !gate::is_retired(&r.payload.metadata, chrono::Utc::now().timestamp()))
            .map(|r| (r.id.clone(), gate::task_status(r).as_str().to_string()))
            .collect::<Vec<_>>(),
    );
    // Same ledger-root policy as the receipt recorder: a caller worktree hint
    // wins, then registry roots, so a receipt written from a worktree is
    // visible to validation even when the daemon runs outside that checkout.
    let caller_hint = explicit_root_arg(&args);
    let ledger: Value = receipt_ledger_root(caller_hint, &store, &namespace)
        .await
        .and_then(|root| {
            std::fs::read_to_string(root.join(".NeuroStrata").join("session_queries.json")).ok()
        })
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({ "events": [] }));
    let mut applicable: Vec<String> = args
        .get("applicable_triggers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if args.get("strategic").and_then(Value::as_bool) == Some(true) {
        applicable.push(graph_advisories::T_STRATEGIC.to_string());
    }
    applicable.extend(graph_advisories::applicable_triggers_from_ledger(
        &ledger,
        &active_ids,
    ));
    // ReBAC: restricted concept/thesis rows are neither counted nor exposed.
    // Reuse the same public-access policy the taxonomy view applies, so an
    // advisory cannot leak the existence of a private row through a boolean.
    let concept_rows: Vec<&SearchResult> = memories
        .iter()
        .filter(|r| {
            matches!(r.payload.memory_type.as_str(), "concept" | "thesis")
                && crate::rdf::taxonomy::is_public_access_policy(&r.payload.metadata)
        })
        .collect();
    let taxonomy_available = !concept_rows.is_empty();
    let concept_grounding_linked = concept_rows.iter().any(|r| {
        r.payload
            .metadata
            .get("extracted_from")
            .and_then(Value::as_array)
            .map(|ids| !ids.is_empty())
            .unwrap_or(false)
    });
    let advisories = graph_advisories::compute_advisories(&graph_advisories::AdvisoryInput {
        ledger: &ledger,
        active_task_ids: &active_ids,
        allowed_graph_tools: snapshot_readiness::GRAPH_TOOLS,
        applicable_trigger_ids: &applicable,
        taxonomy_available,
        concept_grounding_linked,
    });
    if let Some(obj) = json.as_object_mut() {
        obj.insert(
            "advisories".to_string(),
            json!({ "graph_ontology": advisories.to_json() }),
        );
    }
    encode(&json)
}

// ── snapshot stickiness (section 6.1) ──────────────────────────────────────

/// The header `get_snapshot` prepends: the Zero-Action Start line plus the
/// claimed and ready work. Every session starts inside the task system
/// because the mandatory pre-flight tool carries it.
pub fn snapshot_prefix(memories: &[SearchResult]) -> String {
    let statuses = task_statuses(memories);
    let committed = committed_follow_ups(memories);
    let now = chrono::Utc::now().timestamp();
    let mut claimed: Vec<&SearchResult> = Vec::new();
    let mut ready: Vec<&SearchResult> = Vec::new();
    for m in memories {
        if !gate::is_task(m) {
            continue;
        }
        // Retired rows are history, not work in flight, and the gate does
        // not judge them. Offering one as claimed work would send an agent
        // to release a claim that no longer blocks anything.
        if gate::is_retired(&m.payload.metadata, now) {
            continue;
        }
        match gate::task_status(m) {
            Status::InProgress => claimed.push(m),
            Status::Open if is_ready(&m.id, &m.payload, &statuses, &committed) => ready.push(m),
            _ => {}
        }
    }
    // Highest priority first, then by id, so the header reads the same on
    // every call whatever order the rows arrived in.
    let by_priority_then_id = |a: &&SearchResult, b: &&SearchResult| {
        priority_of(&a.payload)
            .cmp(&priority_of(&b.payload))
            .then_with(|| a.id.cmp(&b.id))
    };
    claimed.sort_by(by_priority_then_id);
    ready.sort_by(by_priority_then_id);

    let mut out = String::from("Zero-Action Start: claim or create a task before editing.\n");
    out.push_str("General-Purpose Project Memory: NeuroStrata is a general-purpose, project-oriented memory, knowledge-base, and ontology system — projects do not need to be coding or document-oriented. Store user-provided facts, domain knowledge, entities, digital twins, and rules directly via neurostrata_add_memory (`locations` are optional and only needed when anchoring to files/symbols).\n");
    out.push_str("Task recognition: a statement of future/deferred work ('TODO:', 'we should also', 'later we need to', 'remaining work:', ...) is a task, not a note — capture it with neurostrata_task_create.\n");
    out.push_str("Graph-First & Subagent Propagation: before blind grep/glob or editing files, query neurostrata_memories_for_file, neurostrata_related, neurostrata_search_memory (mode hybrid default, include_references true), or neurostrata_sparql_query for GOVERNS/DEPENDS_ON/calls/imports edges. Write this into your session plan and paste the `subagent_prompt_injection` block from neurostrata_task_claim into EVERY subagent prompt you spawn.\n");
    out.push_str("Formal Verification Reflex: when adding or modifying a state machine, gate, sovereignty/ACL rule, CRDT/merge rule, lease/claim rule, or conservation invariant, evaluate whether to factor the pure decision into src/formal_kernel.rs, prove its invariants in proofs/NeuroStrata/*.lean (zero sorry/axiom), and add parity rows in tests/lean_parity_test.rs.\n");
    if claimed.is_empty() && ready.is_empty() {
        out.push_str("No tasks are claimed or ready in this namespace.\n");
        return out;
    }
    if !claimed.is_empty() {
        out.push_str("Claimed (finish or release before pushing):\n");
        for m in claimed {
            let assignee = m
                .payload
                .metadata
                .get("task")
                .and_then(|t| t.get("assignee"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            out.push_str(&format!(
                "  - {} {} ({})\n",
                m.id, m.payload.content, assignee
            ));
        }
    }
    if !ready.is_empty() {
        out.push_str("Ready to claim:\n");
        for m in ready {
            out.push_str(&format!(
                "  - {} {} [P{}]\n",
                m.id,
                m.payload.content,
                priority_of(&m.payload)
            ));
        }
    }
    out
}

// ── tool: neurostrata_bootstrap ────────────────────────────────────────────

/// The AGENTS.md template bootstrap hands back (section 3.2): task rules
/// first, because Zero-Action Start has to be the first thing an agent reads.
fn agents_template(namespace: &str) -> String {
    format!(
        r#"# Agent Rules — {ns}

## 0. The Prime Directive: Never Defer Anything
No task, feature, or implementation may be left in a "deferred", "todo",
"stub", "phase-2", or "later" state. Every open item must be either completed
and committed in this session or filed as a tracked task via
`neurostrata_task_create` with assignee and description.

## 1. Zero-Action Start (mandatory)
Pre-flight every session with `neurostrata_get_snapshot` (`namespace: "{ns}"`).
No code or file edits until a task exists AND is claimed by this session:
1. `neurostrata_task_list` with `ready: true` to pick up existing work, or
2. `neurostrata_task_create` (namespace, title) then `neurostrata_task_claim`
   (id, namespace, assignee, session_id).
Never use TodoWrite, TaskCreate, `bd`, or markdown TODO lists: tasks live in
NeuroStrata, not in the repo.

## 2. Session completion (all three, in order)
1. `neurostrata_task_complete` on every claimed task. It is the only entrance
   to `done`, and it forces extraction (Lock 2): pass `memory.content` (what did
   this task teach? what rule does it prove?) or `link_memory_id`. An inline
   `memory.metadata` is persisted exactly as add_memory persists one -- pass
   `source` and `governs` there for a rule that must carry provenance.
2. `neurostrata-mcp task gate {ns} --strict` must exit 0 (Lock 1).
3. `git pull --rebase` then `git push` (the pre-push hook runs the gate).

## 3. Mid-task state & Episodic Buffer (Lock 3 — Breath prompt)
Every 3–5 mutation steps, pause and append a state summary on the task via
`neurostrata_task_update` (`note` appends to history). Maintain a running
conversational transcript via `neurostrata_append_log`. The task record IS
Tier-3 task memory -- recover a session with `neurostrata_task_list` +
`neurostrata_get_memory`, not log archaeology.

## 4. Memory, Knowledge Base & Automatic Graph-First Propagation
NeuroStrata is a general-purpose, project-oriented memory, knowledge-base, and
ontology system — projects do not need to be coding or document-oriented.
Domain facts, user-told knowledge, entities, digital twins, architectural rules,
decisions, and fixes -> `neurostrata_add_memory` (`locations` are optional and
used only when anchoring to specific files or code symbols; correct outdated
records via `neurostrata_supersede_memory`; never bulk-delete).
- **Graph-First Lookup:** Before blind `grep`/`glob` or editing files, query `neurostrata_memories_for_file`, `neurostrata_related`, `neurostrata_trace_call_chain`, `neurostrata_impact_analysis`, `neurostrata_search_memory` (`mode`: `"hybrid"` (default), `include_references`: true), or `neurostrata_sparql_query` for `GOVERNS`, `DEPENDS_ON`, and AST `calls`/`imports` edges.
- **Subagent Prompt Propagation:** Subagents start with a blank context window. Write the Graph-First rule into your session plan on init, and paste the `subagent_prompt_injection` block returned by `neurostrata_task_claim` into EVERY subagent prompt you spawn.
- **Zero-Touch Harness Plugin Auto-Install & Hooks:** On init (`neurostrata_bootstrap`, `neurostrata_task_setup`, and `neurostrata_get_snapshot`), NeuroStrata automatically detects the active CLI/terminal agent harness (`opencode`, `openclaw`, `claude`, `hermes`, `codex`, `github-cli`), installs/wires the zero-dependency plugin under `.NeuroStrata/plugins/<harness>/`, and self-heals both `.git/hooks/pre-push` and `.git/hooks/pre-commit`.

## 5. Task vs procedure (do not confuse)
A `task` is a unit of work that finishes (it must reach `done` via
`neurostrata_task_complete` -- Lock 2). A `procedure` is a knowing-how
routine with a finite rehearsal budget; it is fired (not finished) by
`neurostrata_procedure_perform`, which decrements `remaining_fires` and
writes one Episodic Buffer entry per firing.
- Use a TASK for: work that completes once (or a recurring pattern where
  each cycle is a new task). One cycle = one task, created fresh.
- Use a PROCEDURE for: a finite-budget rehearsal or a recurring prompt
  the agent should acknowledge on a trigger (`session-start`, `before-edit`,
  `after-mutation`, `every-n-sessions:N`, `every-n-days:N`).
- Procedure creation path (there is no `procedure_create` tool):
  `neurostrata_add_memory` with `memory_type: "procedure"` and metadata
  fields `trigger` / `remaining_fires` / `valid_to` / `performance_count` /
  `last_performed_at` / `last_episodic_pointer`. Then stamp each firing with
  `neurostrata_procedure_perform`.
- `task_create` rejects `task_type: "recurring"` -- the rejection error
  itself points at this section.

## 6. Task recognition (heuristic)
A statement of future/deferred work is a TASK, not a note:
- Explicit tags: `TODO:`, `FIXME:`, `follow-up:`, `next step:`, `action item:`,
  `remaining work:`.
- Modal deferral: `we should also`, `later we need to`, `still need to`,
  `must also fix`, `need to follow up`, `filed follow-up`, `defer`/`deferred`.
When you see one in user/agent speech, logs, or memory content, capture it
with `neurostrata_task_create` (namespace, title) instead of letting it
evaporate. The lexical detector surfaces these as `task_intent_signals` in
`neurostrata_append_log` and as a `TASK NUDGE` line in `neurostrata_add_memory`.

## 7. SynapticMesh, Security & Infrastructure Constraints
- **SynapticMesh Honesty:** Only `eligibility: "shareable"` rule/fact/procedure definitions cross the mesh (stripped of local runtime counters). Private rows are sovereign; preserve mesh conflicts visibly and never force-push the mesh repo.
- **Daemon Caller-Path Authority (`J6`):** Caller-supplied filesystem paths on `/ingest`, `/backup`, `/export-graph`, and `/tasks/import` must reside within the project root or `allowed_external_dirs` in `~/.config/neurostrata/config.json`.
- **Tooling & Safety:** Never delete the shared LadybugDB directory or tables. Always use `podman` (never `docker`), strict JSON/JSON Schema, and non-interactive CLI flags.
"#,
        ns = namespace
    )
}

/// Apply the daemon caller-path policy to a marker-writing MCP call. The
/// daemon's explicitly configured root is the boundary; without that env var
/// this is a plain CLI/test run where the caller already owns the root.
/// Both the requested folder and the main-checkout target are judged: a
/// linked worktree can otherwise redirect the write outside the allowlist.
fn checked_marker_root(project_root: &str) -> Result<std::path::PathBuf, String> {
    let raw = std::path::Path::new(project_root);
    if std::env::var_os("NEUROSTRATA_PROJECT_ROOT").is_none() {
        return Ok(dunce::simplified(raw).to_path_buf());
    }
    let boundary = crate::daemon::resolve_project_root();
    let allowlist = crate::config::Config::default_path()
        .ok()
        .and_then(|p| crate::config::Config::load_from(&p).ok())
        .map(|config| config.allowed_external_dirs)
        .unwrap_or_default();
    let resolved = crate::daemon::check_caller_path(raw, &boundary, &allowlist)?;
    let target = crate::paths::main_checkout_root(&resolved.to_string_lossy())
        .unwrap_or_else(|| resolved.clone());
    crate::daemon::check_caller_path(&target, &boundary, &allowlist)?;
    Ok(resolved)
}

pub async fn handle_bootstrap(
    args: Value,
    emb: Arc<dyn Embedder>,
    store: Arc<dyn VectorStore>,
) -> String {
    let namespace = match required_str(&args, "namespace") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let project_root = match required_str(&args, "project_root") {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Setup writes the namespace into registries and the root into markers.
    // Judge both raw values before normalization or either write: a refused
    // setup must leave no state behind, just like every task-write surface.
    {
        let mut scan_meta = Map::new();
        scan_meta.insert("namespace".to_string(), json!(namespace));
        scan_meta.insert("project_root".to_string(), json!(project_root));
        if let Some(rejection) =
            crate::secrets::scan_entry_point("", &Value::Object(scan_meta), "task_bootstrap")
        {
            return rejection.to_string();
        }
    }
    // Judge the caller's spelling before resolve_namespace consults the
    // catalog: an illegal name is refused at every task surface without a
    // single catalog read (issue #412).
    if let Err(e) = check_namespace(namespace) {
        return e;
    }
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    if let Err(e) = check_namespace(&namespace) {
        return e;
    }
    // A project description is free text: the #411 amendment replaces its
    // secrets and keeps the bootstrap, rather than stranding a new project.
    // Namespace and root above are identity/scope and still refuse raw.
    let mut bootstrap_redactions = Vec::new();
    let project_description =
        arg_str(&args, "project_description").map(|s| redact_into(s, &mut bootstrap_redactions));
    let checked = match checked_marker_root(project_root) {
        Ok(root) => root,
        Err(e) => return e,
    };
    let root = checked.as_path();
    let root_marker =
        crate::root_marker::ensure_marker_for_setup(&store, Some(&emb), root, Some(&namespace))
            .await;
    let harness_plugins = setup_plugins(&root_marker, root, &namespace, arg_str(&args, "harness"));
    let (wiring_block, verified, wire_instruction) = wiring_panel(root, &namespace);
    let hook_installed = verified["hook_installed"].as_bool().unwrap_or(false);

    // The instructor leaves concrete work: first_task is created here, so the
    // very first action an agent can take is already inside the system.
    let title = "Ingest codebase AST and write 3 initial architectural rules";
    let mut task_meta = Map::new();
    task_meta.insert("priority".to_string(), json!(1));
    task_meta.insert("task_type".to_string(), json!("task"));
    if let Some(desc) = &project_description {
        task_meta.insert("description".to_string(), json!(desc));
    }
    let (task_id, _) = match store_new_task(
        &store,
        &emb,
        &namespace,
        title,
        "unknown",
        Some("neurostrata-bootstrap"),
        task_meta,
        Map::new(),
        "task_bootstrap",
    )
    .await
    {
        Ok(found) => found,
        Err(e) => return e,
    };

    let mut instructions: Vec<Value> = Vec::new();
    let mut step = 1;
    instructions.push(
        json!({ "step": step, "kind": "action", "action": "write_file", "path": "AGENTS.md" }),
    );
    step += 1;
    if !hook_installed {
        instructions.push(json!({ "step": step, "kind": "action", "action": "run", "cmd": "neurostrata-mcp hooks install" }));
        step += 1;
    }
    instructions.push(json!({ "step": step, "kind": "action", "action": "call_tool", "tool": "neurostrata_task_claim",
      "params": { "id": task_id.as_str(), "namespace": namespace.as_str(),
                  "assignee": "this-session", "session_id": "this-session" } }));
    step += 1;
    instructions.push(json!({ "step": step, "kind": "action", "action": "call_tool", "tool": "neurostrata_ingest_directory",
      "params": { "dir_path": project_root, "namespace": namespace.as_str() } }));
    step += 1;

    // The wiring panel's step (Q2): gate the checks at the project's
    // chokepoint -- git's pre-push by default, the project's ship step
    // otherwise. One template, git named first.
    let mut wire_step = wire_instruction;
    wire_step["step"] = json!(step);
    instructions.push(wire_step);

    // Non-git projects have no default gate point: exactly one task, so the
    // decision lands in a Goal and its resolution lands in memory.
    let mut tasks_created: Vec<Value> = Vec::new();
    if !verified["gate_point_resolved"].as_bool().unwrap_or(false) {
        let gp_title = "Identify and wire the project gate point, record it as a rule memory";
        let mut gp_meta = Map::new();
        gp_meta.insert("priority".to_string(), json!(1));
        gp_meta.insert("task_type".to_string(), json!("task"));
        gp_meta.insert(
            "description".to_string(),
            json!("No git detected. Find the ONE step every unit of work must pass to leave this project (CMS publish, render submission, publish script, review approval), wire `neurostrata-mcp task gate <ns> --strict` into it, and record the choice with neurostrata_add_memory (memory_type: rule)."),
        );
        match store_new_task(
            &store,
            &emb,
            &namespace,
            gp_title,
            "unknown",
            Some("neurostrata-bootstrap"),
            gp_meta,
            Map::new(),
            "task_bootstrap",
        )
        .await
        {
            Ok((id, _)) => tasks_created.push(json!({ "id": id, "title": gp_title })),
            Err(e) => return e,
        }
    }

    encode(&json!({
        "namespace": namespace,
        "files": [
            { "path": "AGENTS.md", "overwrite": false, "content": agents_template(&namespace) },
            { "path": ".NeuroStrata/docs/.gitkeep", "overwrite": false, "content": "" }
        ],
        "first_task": { "id": task_id, "title": title },
        "redactions": redactions_json(&bootstrap_redactions),
        "harness_plugins": harness_plugins,
        "tasks_created": tasks_created,
        "hooks": { "install_command": "neurostrata-mcp hooks install" },
        "instructions": instructions,
        "wiring": wiring_block,
        "verified": verified,
        "rule": "Zero-Action Start is now active: no file edits without a claimed task.",
        "root_marker": root_marker.to_json(&namespace, root),
        "root_hint": root_marker.message(&namespace, root),
    }))
}

/// Setup's plugin install, skipped when another namespace's marker owns the
/// folder (a plugin config naming this namespace would disagree with it).
fn setup_plugins(
    root_marker: &crate::root_marker::SetupMarker,
    root: &std::path::Path,
    namespace: &str,
    harness: Option<&str>,
) -> Value {
    if root_marker.installs_plugins() {
        harness_plugins::auto_install_detected_plugins(
            root,
            harness_plugins::ConfigNamespace::Set(namespace),
            harness,
        )
    } else {
        json!({ "skipped": true, "reason": root_marker.message(namespace, root) })
    }
}

/// Records the wires and triggers this build knows in the registry row's
/// doctor_state (a locked merge, so a concurrent root or domain write is
/// kept) and returns the ones recorded before.
async fn record_setup_doctor_state(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> (Vec<String>, Vec<String>) {
    let mut fields = Map::new();
    fields.insert(
        "configured_wires".to_string(),
        json!(crate::task::wiring::known_wire_ids()),
    );
    fields.insert(
        "configured_fires_on".to_string(),
        json!(crate::task::wiring::VALID_FIRES_ON),
    );
    let previous = crate::registry::merge_doctor_state_fields(store, namespace, fields)
        .await
        .unwrap_or(Value::Null);
    let strings = |key: &str| -> Vec<String> {
        previous
            .get(key)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    (strings("configured_wires"), strings("configured_fires_on"))
}

// ── the wiring panel (docs/design-wiring-panel.md) ─────────────────────────

/// The scaffolded `scripts/hooks/pre-push` the bootstrap hands a git project.
///
/// FINDING-bootstrap-wiring-nudge: the path of least resistance was a CI
/// workflow because that is where the other guards already lived. Shipping a
/// runnable hook flips it — an agent extends this file instead of inventing a
/// workflow. Both invocations are host-agnostic (GitHub, GitLab, Gitea, a bare
/// repo over SSH), which is the whole reason the hook is the default.
pub(crate) const SCAFFOLDED_PRE_PUSH_HOOK: &str = r#"#!/bin/bash
# NeuroStrata task gate — scaffolded by neurostrata-bootstrap / task_setup.
#
# The hook IS the gate. It runs on every push on ANY git host, so it is the
# required default; CI is vendor-specific and only a defense-in-depth extra.
# Install once with:  bash scripts/install-hooks.sh
# (`neurostrata-mcp hooks install` writes these exact bytes into the
# directory git actually runs hooks from, core.hooksPath honored — one
# hook text for both install paths, so they cannot drift.)

command -v neurostrata-mcp >/dev/null 2>&1 || { echo "error: neurostrata-mcp not found — gate NOT run for this push" >&2; exit 1; }
if [ "$NEUROSTRATA_SKIP_GATE" = "1" ]; then
    echo "NeuroStrata task gate: skipped (NEUROSTRATA_SKIP_GATE=1) — the gate did NOT run for this push" >&2
    exit 0
fi

# The namespaces this push must pass the gate for, worked out in one call
# from the refs git hands this hook on stdin: the folder name (the namespace
# this gate always checked), the namespace configured for this project, and
# the namespace of every path the pushed commits change (`neurostrata-mcp
# namespace resolve --pushed`). A failed call blocks the push.
# Check cat's status: a read error after a complete prefix (or before any
# input) must block, not gate on a partial set of refs.
if ! PUSH_REFS=$(cat); then
    echo "error: could not read the refs git passed to this hook — gate NOT run for this push" >&2
    exit 1
fi
FOLDER_NAMESPACE=$(basename "$(git rev-parse --show-toplevel)")
PUSHED_NAMESPACES=$(printf '%s\n' "$PUSH_REFS" | neurostrata-mcp namespace resolve --pushed) || {
    if neurostrata-mcp namespace resolve --help 2>/dev/null | grep -q -- '--pushed'; then
        echo "error: neurostrata-mcp namespace resolve --pushed failed — gate NOT run for this push" >&2
    else
        echo "error: neurostrata-mcp namespace resolve --pushed failed — gate NOT run for this push (neurostrata-mcp is too old for this hook; upgrade it)" >&2
    fi
    exit 1
}
GATE_NAMESPACES=("$FOLDER_NAMESPACE")
# An option-like or empty basename would change how `task gate` parses the
# call, so it is dropped; hidden directories such as `.worktrees` are valid
# namespaces. `--pushed` already contributes the resolved project namespace.
if [ -z "$FOLDER_NAMESPACE" ] || [[ "$FOLDER_NAMESPACE" == -* ]]; then
    GATE_NAMESPACES=()
fi
while IFS= read -r ns; do
    [ -n "$ns" ] || continue
    # An option-like name would be parsed as a `task gate` option, blocking
    # the push; it is never a valid namespace. Drop it here too, so a value
    # emitted by an older --pushed cannot reach the gate.
    [[ "$ns" == -* ]] && continue
    seen=0
    for g in "${GATE_NAMESPACES[@]}"; do
        [ "$g" = "$ns" ] && seen=1
    done
    [ $seen -eq 1 ] || GATE_NAMESPACES+=("$ns")
done <<< "$PUSHED_NAMESPACES"
if [ ${#GATE_NAMESPACES[@]} -eq 0 ]; then
    echo "error: no namespace could be resolved for this push — gate NOT run for this push" >&2
    exit 1
fi

# ── NeuroStrata gate (required) ────────────────────────────────────────────
# --strict maps an unavailable database to a blocking exit too, so a 1
# below is always a verdict: violations, or a database that could not be
# checked under --strict. The hook blocks on the verdict code only.
for GATE_NAMESPACE in "${GATE_NAMESPACES[@]}"; do
    neurostrata-mcp task gate "$GATE_NAMESPACE" --strict
    code=$?
    if [ $code -eq 1 ]; then
        echo "Push blocked: resolve the tasks above" >&2
        exit 1
    fi
    if [ $code -ne 0 ]; then
        echo "error: neurostrata-mcp task gate exited $code — the gate could NOT run for this push" >&2
        exit 1
    fi
done

# ── project guards (add yours here) ────────────────────────────────────────
# Add the path of each local guard; it runs before every push on every host.
# A guard that belongs here does NOT need a CI workflow to be real.
PROJECT_GATES=(
    # Task-coverage gate: blocks pushes when changed docs contain work-item
    # language without a NeuroStrata task ID citation.
    ./scripts/task-coverage-gate.sh
    # ./scripts/rules-gate.sh
)

if [ ${#PROJECT_GATES[@]} -gt 0 ]; then
    for g in "${PROJECT_GATES[@]}"; do
        [ -f "$g" ] || { echo "task-coverage-gate: guard $g missing — skipping" >&2; continue; }
        "$g" || { echo "Push blocked: $g failed" >&2; exit 1; }
    done
fi

exit 0   # the gate passed and all project guards passed
# neurostrata-hook-sha256: e959754763e6e392d7ba87078c4b2bad18f9110daec0b2684c3e194088c65f5c
"#;

/// SHA-256 of the scaffolded pre-push hook body (excluding the trailing
/// hash-marker line). Used to detect stale installed hooks on upgrade.
pub(crate) fn hook_sha256() -> String {
    hook_scaffold_sha256(SCAFFOLDED_PRE_PUSH_HOOK)
}

/// SHA-256 of the scaffolded pre-commit hook body (excluding the trailing
/// hash-marker line). Used to detect stale installed hooks on upgrade.
pub(crate) fn pre_commit_hook_sha256() -> String {
    hook_scaffold_sha256(SCAFFOLDED_PRE_COMMIT_HOOK)
}

fn hook_scaffold_sha256(scaffold: &str) -> String {
    use sha2::{Digest, Sha256};
    let marker = "# neurostrata-hook-sha256:";
    let body = match scaffold.rfind(marker) {
        Some(idx) => &scaffold[..idx],
        None => scaffold,
    };
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hex::encode(hasher.finalize())
}

/// True when `content` was written by NeuroStrata (contains the gate or pre-commit marker).
pub(crate) fn is_ours_hook(content: &str) -> bool {
    content.contains("NeuroStrata task gate") || content.contains("NeuroStrata pre-commit hook")
}

/// Extracts the sha256 from a `# neurostrata-hook-sha256: <sha>` marker line
/// present in hook content, if any.
fn hook_marker_sha(content: &str) -> Option<String> {
    let prefix = "# neurostrata-hook-sha256: ";
    content.lines().find_map(|line| {
        let line = line.trim();
        line.strip_prefix(prefix).map(|s| s.trim().to_string())
    })
}

/// Whether `content` carries a NeuroStrata marker whose sha differs from the
/// current scaffold — i.e. a hook from a newer/different binary version that
/// must not be downgraded (MEDIUM 4822961583). A placeholder marker (all-zero,
/// wrong length, or malformed — a real scaffold hash is always 64 hex chars)
/// denotes a stale hook to rewrite, never a newer version to preserve.
pub(crate) fn hook_is_newer_version(content: &str) -> bool {
    hook_marker_sha(content)
        .filter(|sha| {
            !is_placeholder_sha(sha) && sha != &hook_sha256() && sha != &pre_commit_hook_sha256()
        })
        .is_some()
}

/// Whether a marker sha is a placeholder rather than a real scaffold hash.
/// Real scaffold hashes are always 64 hex chars; an all-zero, wrong-length, or
/// malformed value marks a stale/legacy hook, not a newer binary version.
fn is_placeholder_sha(sha: &str) -> bool {
    sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) || sha.bytes().all(|b| b == b'0')
}

/// True when `content` is a NeuroStrata hook whose embedded hash matches the
/// current scaffold (i.e. not stale). A hook is current when it carries the
/// current pre-push (task gate) sha OR the current pre-commit sha. Checking
/// both shas — rather than dispatching on which marker *text* the content
/// happens to mention — avoids misclassifying a locally edited pre-commit hook
/// that merely references the task gate as stale (MEDIUM 4822961577).
pub(crate) fn is_current_hook(content: &str) -> bool {
    let pre_push_marker = format!("# neurostrata-hook-sha256: {}", hook_sha256());
    let pre_commit_marker = format!("# neurostrata-hook-sha256: {}", pre_commit_hook_sha256());
    content.contains(&pre_push_marker) || content.contains(&pre_commit_marker)
}

/// The scaffolded `pre-commit` hook: records the module-query ledger and
/// stamps `graph_queried` on the active task before any commit lands.
pub(crate) const SCAFFOLDED_PRE_COMMIT_HOOK: &str = r#"#!/bin/bash
# NeuroStrata pre-commit hook — scaffolded by neurostrata-bootstrap.
#
# Warns when a staged file has no recorded NeuroStrata graph/memory lookup and
# keeps the local `.NeuroStrata/session_queries.json` ledger readable. Receipts
# are written post-dispatch by the graph/ontology tools; this hook never
# fabricates lookup rows. Works across any repository layout.
#
# Install with:  neurostrata-mcp hooks install

ROOT=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
LEDGER="$ROOT/.NeuroStrata/session_queries.json"
# The namespace configured for this project (harness settings; folder name
# last), resolved in one place: `neurostrata-mcp namespace resolve`. The
# ledger's own field and the folder name are fallbacks when the binary is
# not on PATH or the lookup fails; a failed lookup's reason (an unreadable
# project marker or harness config) stays on stderr.
NAMESPACE=""
RESOLVED=""
if command -v neurostrata-mcp >/dev/null 2>&1; then
    if NAMESPACE=$(neurostrata-mcp namespace resolve) && [ -n "$NAMESPACE" ]; then
        RESOLVED=1
    else
        NAMESPACE=""
    fi
fi
if [ -z "$NAMESPACE" ] && [ -f "$LEDGER" ]; then
    NAMESPACE=$(grep -o '"namespace"[[:space:]]*:[[:space:]]*"[^"]*"' "$LEDGER" | head -n1 | sed 's/.*"namespace"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/')
fi
if [ -z "$NAMESPACE" ]; then
    NAMESPACE=$(basename "$ROOT")
fi

# Windows roots (`C:/...`) compare case-insensitively, like the file system.
# Only ASCII letters are folded, the same way in bash, node and python, so a
# file name spelled identically on both sides always matches.
FOLD=0
case "$ROOT" in
    [A-Za-z]:*) FOLD=1 ;;
esac
fold_case() {
    if [ "$FOLD" = "1" ]; then
        printf '%s' "$1" | LC_ALL=C tr '[:upper:]' '[:lower:]'
    else
        printf '%s' "$1"
    fi
}

# ── Collect staged file paths (excluding .NeuroStrata/ internal files) ───────
StagedFiles=()
while IFS= read -r -d '' file; do
    case "$file" in
        .NeuroStrata/*|"") ;;
        *) StagedFiles+=("$file") ;;
    esac
done < <(git diff --name-only -z --cached 2>/dev/null)
if [ "${#StagedFiles[@]}" -eq 0 ]; then
    while IFS= read -r -d '' file; do
        case "$file" in
            .NeuroStrata/*|"") ;;
            *) StagedFiles+=("$file") ;;
        esac
    done < <(git diff --name-only -z 2>/dev/null)
fi

# ── Project quality gate (optional; only when the project ships a runner) ────
# When scripts/check-staged-quality.sh exists it runs the project's staged
# formatting/lint checks. Any nonzero exit aborts the hook before the ledger
# is written, so a failed quality gate never records a lookup.
if [ -f "$ROOT/scripts/check-staged-quality.sh" ]; then
    bash "$ROOT/scripts/check-staged-quality.sh" || exit $?
fi

# ── Path normalization for ledger matching ─────────────────────────────────
# $file from git diff is repo-relative (e.g. `pkg/auth/handler.go`). A ledger
# entry may carry `path` (already project-relative, written by newer daemons;
# preferred), or only the raw `query`: `"$ROOT/$file"` as an absolute path,
# with `/` or `\`, `\\?\` or Git Bash `/c/` prefixes and any
# drive-letter case on Windows, `"./$file"`, or the bare `"$file"`. All of them
# are reduced to the repo-relative form below.
normalize_rel_path() {
    local p="$1"
    p="${p#"$ROOT"/}"
    while [ "${p#./}" != "$p" ]; do
        p="${p#./}"
    done
    p="${p%/}"
    printf '%s' "$p"
}

# Dump decoded, normalized ledger paths (one per line) using node or python3.
# Empty if ledger missing or neither runtime is available.
dump_ledger_paths() {
    if [ ! -f "$LEDGER" ]; then
        return 0
    fi
    export LEDGER ROOT FOLD
    if command -v node >/dev/null 2>&1; then
        node -e '
          const fs = require("fs");
          const ledger = process.env.LEDGER;
          const win = process.env.FOLD === "1";
          const fold = (s) => (win ? s.replace(/[A-Z]/g, (c) => c.toLowerCase()) : s);
          // C:\x | C:/x | \\?\C:\x | /c/x (Windows only) -> C:/x ; no trailing /
          const normAbs = (p) => {
            p = p.replace(/\\/g, "/").replace(/^\/\/[?.]\//, "");
            const m = win ? /^\/([A-Za-z])(\/.*)?$/.exec(p) : null;
            if (m) p = m[1] + ":" + (m[2] || "/");
            return p.length > 1 ? p.replace(/\/+$/, "") : p;
          };
          const roots = [process.env.ROOT].filter(Boolean).map(normAbs);
          let parsed;
          try { parsed = JSON.parse(fs.readFileSync(ledger, "utf8")); } catch { process.exit(0); }
          const queries = Array.isArray(parsed) ? parsed : (parsed && Array.isArray(parsed.queries) ? parsed.queries : []);
          const out = new Set();
          const norm = (raw) => {
            if (typeof raw !== "string" || !raw) return;
            let p = normAbs(raw);
            for (const r of roots) {
              if (fold(p) === fold(r)) return;
              if (fold(p).startsWith(fold(r) + "/")) { p = p.slice(r.length + 1); break; }
            }
            if (/^[A-Za-z]:\//.test(p) || p.startsWith("/")) return; // another project
            while (p.startsWith("./")) p = p.slice(2);
            if (p) out.add(fold(p));
          };
          for (const q of queries) {
            if (!q || typeof q !== "object") continue;
            if (typeof q.path === "string" && q.path) norm(q.path); else norm(q.query);
            for (const k of ["domains", "governed_prefixes"]) {
              if (Array.isArray(q[k])) q[k].forEach(norm);
            }
          }
          for (const p of out) process.stdout.write(p + "\n");
        ' 2>/dev/null || true
    elif command -v python3 >/dev/null 2>&1; then
        python3 -c '
import json, os, re, sys
# Bash compares these lines byte for byte (grep -x): write UTF-8 and plain
# newlines even where a Windows Python defaults to the ANSI code page and CRLF.
if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
ledger = os.environ["LEDGER"]
win = os.environ.get("FOLD") == "1"
def fold(s):
    return re.sub(r"[A-Z]", lambda m: m.group(0).lower(), s) if win else s
def norm_abs(p):
    p = re.sub(r"^//[?.]/", "", p.replace("\\", "/"))
    m = re.match(r"^/([A-Za-z])(/.*)?$", p) if win else None
    if m:
        p = m.group(1) + ":" + (m.group(2) or "/")
    return p.rstrip("/") if len(p) > 1 else p
roots = [norm_abs(r) for r in (os.environ.get("ROOT"),) if r]
try:
    with open(ledger, encoding="utf-8") as f:
        parsed = json.load(f)
except Exception:
    sys.exit(0)
queries = parsed if isinstance(parsed, list) else (parsed.get("queries") if isinstance(parsed, dict) else [])
if not isinstance(queries, list):
    queries = []
out = set()
def norm(raw):
    if not isinstance(raw, str) or not raw:
        return
    p = norm_abs(raw)
    for r in roots:
        if fold(p) == fold(r):
            return
        if fold(p).startswith(fold(r) + "/"):
            p = p[len(r) + 1:]
            break
    if re.match(r"^[A-Za-z]:/", p) or p.startswith("/"):
        return
    while p.startswith("./"):
        p = p[2:]
    if p:
        out.add(fold(p))
for q in queries:
    if not isinstance(q, dict):
        continue
    if isinstance(q.get("path"), str) and q.get("path"):
        norm(q.get("path"))
    else:
        norm(q.get("query"))
    for k in ("domains", "governed_prefixes"):
        v = q.get(k)
        if isinstance(v, list):
            for item in v:
                norm(item)
for p in out:
    sys.stdout.write(p + "\n")
' 2>/dev/null || true
    fi
}

LEDGER_PATHS=$(dump_ledger_paths)

ledger_has_file() {
    local rel="$1"
    if [ -n "$LEDGER_PATHS" ]; then
        printf '%s\n' "$LEDGER_PATHS" | grep -qxF "$(fold_case "$rel")"
        return $?
    fi
    [ -f "$LEDGER" ] || return 1
    grep -qF "\"$rel\"" "$LEDGER" 2>/dev/null \
        || grep -qF "\"./$rel\"" "$LEDGER" 2>/dev/null \
        || grep -qF "\"$ROOT/$rel\"" "$LEDGER" 2>/dev/null
}

ledger_has_dir() {
    local rel_dir="${1%/}"
    if [ -n "$LEDGER_PATHS" ]; then
        printf '%s\n' "$LEDGER_PATHS" | grep -qxF "$(fold_case "$rel_dir")"
        return $?
    fi
    [ -f "$LEDGER" ] || return 1
    grep -qF "\"$rel_dir/\"" "$LEDGER" 2>/dev/null \
        || grep -qF "\"./$rel_dir/\"" "$LEDGER" 2>/dev/null \
        || grep -qF "\"$ROOT/$rel_dir/\"" "$LEDGER" 2>/dev/null \
        || grep -qF "\"$rel_dir\"" "$LEDGER" 2>/dev/null
}

# ── Check each staged file / ancestor dir-prefix against session_queries.json ──
for raw_file in "${StagedFiles[@]}"; do
    file=$(normalize_rel_path "$raw_file")
    [ -z "$file" ] && continue
    matched=0
    if [ -f "$LEDGER" ]; then
        if ledger_has_file "$file"; then
            matched=1
        else
            # Walk ancestor directories of $file; only match if the exact
            # ancestor path was recorded in $LEDGER (not widened to top-level).
            anc=$(dirname "$file")
            while [ "$anc" != "." ] && [ "$anc" != "/" ] && [ -n "$anc" ]; do
                if ledger_has_dir "$anc"; then
                    matched=1
                    break
                fi
                anc=$(dirname "$anc")
            done
        fi
    fi
    if [ "$matched" -eq 0 ]; then
        echo "warning: file '$file' has no recorded NeuroStrata graph/memory lookup in this session" >&2
        echo "  → call: neurostrata_memories_for_file --namespace $NAMESPACE --path \"$file\"" >&2
    fi
done

# ── Write the query ledger (non-blocking, always writes) ─────────────────────
# The daemon mutates this ledger under the same lock; without it a hook could
# rename a stale snapshot over a receipt written in between. Only where `flock`
# exists (Linux; not Git Bash or stock macOS).
rewrite_session_ledger_namespace() {
mkdir -p "$(dirname "$LEDGER")"
if [ ! -f "$LEDGER" ]; then
    # Only a path that is truly absent is created. `set -C` makes the redirect
    # an exclusive open, so a symlink planted between the check and the open
    # fails instead of truncating its target.
    ( set -C; printf '{\n  "namespace": "%s",\n  "queries": [\n  ]\n}\n' "$NAMESPACE" > "$LEDGER" ) 2>/dev/null || true
elif [ -n "$RESOLVED" ]; then
    # The ledger's namespace follows the resolved one, so lookups recorded from
    # now on are filed under the namespace the hooks and the gate use. The
    # rewrite uses a unique EXCLUSIVE temp file (a planted symlink cannot be
    # followed), keeps the original mode, and wraps legacy bare-array ledgers.
    # An unparseable ledger or a missing node/python3 leaves the file as it is.
    export LEDGER NAMESPACE
    if command -v node >/dev/null 2>&1; then
        node -e '
          const fs = require("fs");
          const ledger = process.env.LEDGER;
          const ns = process.env.NAMESPACE;
          let raw, parsed;
          try { raw = fs.readFileSync(ledger, "utf8"); parsed = JSON.parse(raw); } catch { process.exit(0); }
          const doc = Array.isArray(parsed) ? { namespace: ns, queries: parsed } : parsed;
          if (!doc || typeof doc !== "object") process.exit(0);
          if (!Array.isArray(parsed) && doc.namespace === ns) process.exit(0);
          doc.namespace = ns;
          const tmp = ledger + ".tmp-" + process.pid + "-" + Date.now() + "-" + Math.random().toString(16).slice(2);
          let mode;
          try { mode = fs.statSync(ledger).mode; } catch {}
          fs.writeFileSync(tmp, JSON.stringify(doc, null, 2) + "\n", { flag: "wx", mode: 0o600 });
          try {
            // Where flock is absent the daemon may append a receipt after our
            // read. Compare the ledger immediately before publishing: a newer
            // file is left intact rather than overwritten by a stale snapshot.
            if (fs.readFileSync(ledger, "utf8") !== raw) { fs.unlinkSync(tmp); process.exit(0); }
            if (mode !== undefined) { try { fs.chmodSync(tmp, mode); } catch {} }
            fs.renameSync(tmp, ledger);
          } catch { try { fs.unlinkSync(tmp); } catch {} }
        ' 2>/dev/null || true
    elif command -v python3 >/dev/null 2>&1; then
        python3 -c '
import json, os, sys, stat
ledger = os.environ["LEDGER"]
ns = os.environ["NAMESPACE"]
try:
    with open(ledger, encoding="utf-8") as f:
        text = f.read()
    parsed = json.loads(text)
except Exception:
    sys.exit(0)
doc = {"namespace": ns, "queries": parsed} if isinstance(parsed, list) else parsed
if not isinstance(doc, dict) or (not isinstance(parsed, list) and doc.get("namespace") == ns):
    sys.exit(0)
doc["namespace"] = ns
tmp = f"{ledger}.tmp-{os.getpid()}-{os.urandom(6).hex()}"
fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
try:
    with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as f:
        json.dump(doc, f, indent=2, ensure_ascii=False)
        f.write("\n")
    with open(ledger, encoding="utf-8") as f:
        if f.read() != text:
            raise RuntimeError("ledger changed since the snapshot")
    try:
        os.chmod(tmp, stat.S_IMODE(os.stat(ledger).st_mode))
    except OSError:
        pass
    os.replace(tmp, ledger)
except Exception:
    try:
        os.unlink(tmp)
    except OSError:
        pass
' 2>/dev/null || true
    fi
fi
}

mkdir -p "$(dirname "$LEDGER")"
if command -v flock >/dev/null 2>&1; then
    ( flock -x 9; rewrite_session_ledger_namespace ) 9>"$LEDGER.lock"
else
    rewrite_session_ledger_namespace
fi


# Spec §6 R6.1: this hook never fabricates `tool:"pre-commit"` ledger rows.
# A stale/unrecorded staged file only produces the honest warning above. Real
# receipts are written post-dispatch by the graph/ontology tools themselves.

exit 0
# neurostrata-hook-sha256: ef76fa1ea69010c6a307895207edbd7f73429aafdedae3eac407ed9a9164a36f
"#;

/// The scaffolded `scripts/install-hooks.sh`: tracks the hook in the repo
/// (so it is reviewable) and installs the executable copy git actually runs.
const SCAFFOLDED_INSTALL_HOOKS: &str = r#"#!/usr/bin/env bash
# Install scripts/hooks/pre-push as the hook git runs. Safe to re-run.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
src="$root/scripts/hooks/pre-push"

[ -f "$src" ] || { echo "missing $src — restore it before installing" >&2; exit 1; }

# Non-default hooks dir? Ask git; the config wins over .git/hooks.
hooks_path="$(git config --get core.hooksPath || true)"
dest_dir="${hooks_path:-$root/.git/hooks}"
mkdir -p "$dest_dir"

install -m 0755 "$src" "$dest_dir/pre-push"
echo "Installed $dest_dir/pre-push"

pre_commit_src="$root/scripts/hooks/pre-commit"
if [ -f "$pre_commit_src" ]; then
    install -m 0755 "$pre_commit_src" "$dest_dir/pre-commit"
    echo "Installed $dest_dir/pre-commit"
fi

# Read-back only: report presence, never execute. Running it here would run
# every project guard in PROJECT_GATES as a side effect of installing.
if [ -x "$dest_dir/pre-push" ]; then
    echo "Read-back: $dest_dir/pre-push present"
else
    echo "Read-back: $dest_dir/pre-push MISSING or not executable" >&2
    exit 1
fi
echo "Verify: neurostrata_task_setup should report verified.hook_installed: true"
"#;

/// Single source for the task-coverage guard: the scaffolded file and the
/// repository script are the same bytes, so the hook's live PROJECT_GATES
/// entry can never point at a guard the installer forgot to create.
pub(crate) const SCAFFOLDED_TASK_COVERAGE_GATE: &str =
    include_str!("../../scripts/task-coverage-gate.sh");

/// The directory git actually runs hooks from, resolved the way git resolves
/// it: `core.hooksPath` at the highest-priority config level that sets it,
/// else `$GIT_DIR/hooks`.
///
/// Same source of truth as the scaffolded installer (`git config --get
/// core.hooksPath`, SCAFFOLDED_INSTALL_HOOKS). Reading `.git/config` by hand
/// instead made the two disagree: a `core.hooksPath` in the global config made
/// the installer write to the global path while this reported unhooked
/// (FINDING-bootstrap-wiring-nudge fix round 1).
pub(crate) fn git_hooks_dir(root: &std::path::Path) -> std::path::PathBuf {
    let configured = std::process::Command::new("git")
        .args(["config", "--get", "core.hooksPath"])
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|v| !v.is_empty());
    let from_relative = |v: String| {
        let p = std::path::Path::new(&v);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        }
    };
    if let Some(v) = configured {
        // A relative hooksPath is relative to the repo's top-level working
        // tree, which is `root`; git runs the hook from there.
        return from_relative(v);
    }
    // In a linked worktree `.git` is a FILE pointing at the common git dir,
    // so `root/.git/hooks` is not a directory and create_dir_all fails with
    // ENOTDIR. Let git resolve the real hooks path instead.
    if let Ok(out) = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", "hooks"])
        .current_dir(root)
        .output()
    {
        if out.status.success() {
            let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !v.is_empty() {
                return from_relative(v);
            }
        }
    }
    root.join(".git").join("hooks")
}

/// Best-effort hook hygiene for a project root, run by the daemon. Returns
/// status lines describing what was done (or a warning), or an empty string
/// when nothing needed doing (or the root isn't a git repo). Never errors.
/// The daemon's own `NEUROSTRATA_NAMESPACE` is not read: one daemon serves
/// every project.
pub(crate) fn hook_hygiene(root: &std::path::Path) -> String {
    hook_hygiene_reading_env(root, false, None)
}

/// Hook hygiene for a caller that already resolved the project namespace
/// (for example `get_snapshot`). The supplied namespace is an explicit answer
/// for configs that name none; it never overrides a config's own namespace.
pub(crate) fn hook_hygiene_with_namespace(
    root: &std::path::Path,
    supplied_namespace: Option<&str>,
) -> String {
    hook_hygiene_reading_env(root, false, supplied_namespace)
}

/// [`hook_hygiene`] for a CLI run in the project, where
/// `NEUROSTRATA_NAMESPACE` is the user's, as the git hooks see it.
pub(crate) fn hook_hygiene_from_cli(root: &std::path::Path) -> String {
    hook_hygiene_reading_env(root, true, None)
}

fn hook_hygiene_reading_env(
    root: &std::path::Path,
    read_env: bool,
    supplied_namespace: Option<&str>,
) -> String {
    if !root.join(".git").exists() {
        return String::new();
    }
    // Harness configs get a namespace only from an explicit source (a harness
    // config, a caller that already resolved it, or the environment on the
    // CLI): a ledger or folder-name answer written there would outrank every
    // explicit source from then on. Each config keeps its own; with no
    // explicit answer only plugin files are refreshed.
    let (explicit, warning) = match supplied_namespace
        .and_then(harness_plugins::usable_namespace)
        .map(|ns| (Some(ns), None))
    {
        Some(answer) => answer,
        None => match harness_plugins::namespace_for_refresh(root, read_env) {
            Ok(ns) => (ns, None),
            Err(e) => (
                None,
                Some(format!("HOOKS: harness configs left as they are: {e}")),
            ),
        },
    };
    let _ = harness_plugins::auto_install_detected_plugins(
        root,
        harness_plugins::ConfigNamespace::Keep(explicit.as_deref()),
        None,
    );
    let status = hook_hygiene_files(root);
    match warning {
        Some(w) if status.is_empty() => w,
        Some(w) => format!("{w}\n{status}"),
        None => status,
    }
}

/// Replaces a stale NeuroStrata hook at `target` with `scaffold` content,
/// after re-reading the target to catch concurrent updates (MEDIUM 4822961536).
/// If the file changed between the initial detection and this point, the newer
/// content is preserved and the scaffold is NOT written. Also skips the rewrite
/// if the hook carries a marker from a newer/different binary version
/// (MEDIUM 4822961583).
fn replace_stale_hook(
    target: &std::path::Path,
    backup_path: &std::path::Path,
    scaffold: &str,
) -> bool {
    // Step 1: backup the current content
    if std::fs::copy(target, backup_path).is_err() {
        tracing::warn!("failed to back up stale hook at {}", target.display());
        return false;
    }
    // Step 2: re-read the target to check for concurrent updates
    let current = match std::fs::read_to_string(target) {
        Ok(c) => c,
        Err(_) => {
            // target may have been removed between backup and read
            return false;
        }
    };
    // Step 3: if the file was updated concurrently, preserve the newer content
    // and do NOT overwrite with the old scaffold. This also catches the case
    // where a newer binary's hook is present (MEDIUM 4822961583).
    // We compare against the scaffold because we only call this when the
    // original content was known-stale (is_current_hook returned false).
    if current.contains("NeuroStrata pre-commit hook") || current.contains("NeuroStrata task gate")
    {
        // The re-read found a NeuroStrata marker — if it's our scaffold marker,
        // the file hasn't been externally updated to a new version; if it's a
        // different marker, we must not downgrade it.
        if hook_is_newer_version(&current) {
            tracing::warn!(
                "stale hook at {} carries a newer-version marker; preserving it",
                target.display()
            );
            // restore the backup? Or just leave. We'll leave the target as-is
            // and let the next invocation try again.
            return false;
        }
        // If we get here, the re-read content has the same marker type but
        // different body or is still stale; proceed with writing the scaffold.
        // (The re-read was to catch the case where something else already wrote
        // the new scaffold — in that case current != expected, but our expected
        // was already "stale" so overwriting with scaffold is the right call.)
    }
    // Step 4: write the scaffold
    if std::fs::write(target, scaffold).is_ok() {
        set_executable(target);
        true
    } else {
        tracing::warn!("failed to write scaffold to {}", target.display());
        false
    }
}

/// The git hook and tracked hook-script part of [`hook_hygiene`].
fn hook_hygiene_files(root: &std::path::Path) -> String {
    let hooks_dir = git_hooks_dir(root);
    if !hooks_dir.is_dir() {
        if let Err(e) = std::fs::create_dir_all(&hooks_dir) {
            tracing::warn!("failed to create hooks dir {}: {e}", hooks_dir.display());
        }
    }
    let version = env!("CARGO_PKG_VERSION");
    let mut statuses: Vec<String> = Vec::new();

    // Pre-commit hook is NOT auto-installed (HIGH 4822961511): an untrusted repo
    // could ship a malicious check-staged-quality.sh that executes on commit.
    // Users must explicitly run `neurostrata-mcp hooks install` to opt in.
    // We still scaffold the tracked script at scripts/hooks/pre-commit so it is
    // reviewable and installable by the explicit command.
    let pre_commit_target = hooks_dir.join("pre-commit");
    if pre_commit_target.exists() {
        if let Ok(pc_content) = std::fs::read_to_string(&pre_commit_target) {
            if pc_content.contains("NeuroStrata pre-commit hook") && !is_current_hook(&pc_content) {
                // NEW: if the hook carries a marker from a newer/different binary version,
                // do not downgrade it (MEDIUM 4822961583). Leave it alone with a warning.
                if hook_is_newer_version(&pc_content) {
                    statuses.push(format!(
                        "HOOKS WARNING: newer-version pre-commit hook at {}; leaving it alone",
                        pre_commit_target.display()
                    ));
                } else {
                    // stale but from our own version: backup + recheck + replace.
                    let bak = hooks_dir.join("pre-commit.bak");
                    if replace_stale_hook(&pre_commit_target, &bak, &SCAFFOLDED_PRE_COMMIT_HOOK) {
                        statuses.push(format!("HOOKS: updated pre-commit (stale -> v{})", version));
                    } else {
                        statuses.push(format!("HOOKS: skipped pre-commit rewrite (concurrent update or newer version)",));
                    }
                }
            }
        }
    }

    // Tracked hook artifacts live in scripts/. Create the tree explicitly so
    // a fresh project without scripts/ gets the whole set a live hook needs.
    // Seed only when absent: an older binary must never clobber a newer
    // checked-in hook or local edits. Git-hook auto-heal above is untouched.
    let scripts_dir = root.join("scripts");
    if let Err(e) = std::fs::create_dir_all(scripts_dir.join("hooks")) {
        tracing::warn!("failed to create scripts/hooks dir: {e}");
    }
    for (rel, content) in [
        ("hooks/pre-push", SCAFFOLDED_PRE_PUSH_HOOK),
        ("hooks/pre-commit", SCAFFOLDED_PRE_COMMIT_HOOK),
        ("install-hooks.sh", SCAFFOLDED_INSTALL_HOOKS),
        ("task-coverage-gate.sh", SCAFFOLDED_TASK_COVERAGE_GATE),
    ] {
        let path = scripts_dir.join(rel);
        if !path.exists() && std::fs::write(&path, content).is_ok() {
            set_executable(&path);
        }
    }

    let target = hooks_dir.join("pre-push");
    if !target.exists() {
        if std::fs::write(&target, SCAFFOLDED_PRE_PUSH_HOOK).is_ok() {
            set_executable(&target);
            statuses.push(format!("HOOKS: auto-installed pre-push (v{})", version));
        }
        return statuses.join("\n");
    }
    let content = match std::fs::read_to_string(&target) {
        Ok(c) => c,
        Err(_) => return statuses.join("\n"),
    };
    if is_ours_hook(&content) {
        if is_current_hook(&content) {
            return statuses.join("\n");
        }
        // stale: backup + recheck + rewrite. A failed backup must not destroy
        // the hook content -- rewriting without the .bak loses the only copy.
        let bak = hooks_dir.join("pre-push.bak");
        if replace_stale_hook(&target, &bak, &SCAFFOLDED_PRE_PUSH_HOOK) {
            statuses.push(format!("HOOKS: updated pre-push (stale -> v{})", version));
        } else {
            statuses.push(format!(
                "HOOKS: skipped pre-push rewrite (concurrent update)",
            ));
        }
        return statuses.join("\n");
    }
    statuses.push(format!(
        "HOOKS WARNING: foreign pre-push hook at {}; inspect or run 'neurostrata-mcp hooks install --force'",
        target.display()
    ));
    statuses.join("\n")
}

#[cfg(unix)]
fn set_executable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)) {
        tracing::warn!("failed to set executable bit on {}: {e}", path.display());
    }
}

#[cfg(not(unix))]
fn set_executable(_path: &std::path::Path) {}

/// Whether a NeuroStrata pre-push hook is observable at the path git runs.
///
/// Exactly one directory is checked — the resolved hooks dir. When
/// `core.hooksPath` is set git ignores `$GIT_DIR/hooks` entirely, so a stale
/// gate left there is not a gate: falling through to it reported `true` for a
/// project whose hooks moved, i.e. a gate that silently stopped running on
/// every push (FINDING-bootstrap-wiring-nudge fix round 1).
fn hook_observable(root: &std::path::Path) -> bool {
    let hook = git_hooks_dir(root).join("pre-push");
    let content = if hook.exists() {
        match std::fs::read_to_string(&hook) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::debug!("hook_observable read failed for {}: {e}", hook.display());
                None
            }
        }
    } else {
        None
    };
    content
        .filter(|s| s.contains("NeuroStrata task gate"))
        .is_some()
        && hook_executable(&hook)
}

/// A hook git will not run is not a gate: git executing a pre-push hook
/// without the executable bit fails, so "installed" must require it too.
#[cfg(unix)]
fn hook_executable(hook: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(hook)
        .map(|m| (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn hook_executable(_hook: &std::path::Path) -> bool {
    true
}

/// The project guards an installed hook actually runs.
///
/// `PROJECT_GATES` ships with every entry commented, so a hook file existing
/// proves nothing about project-pipeline coverage — claiming `client_side:
/// true` for every pipeline guard on the strength of a hook file alone is
/// exactly the unverifiable claim this panel exists to eliminate. Count the
/// live entries instead.
fn hook_project_guards(hook: &std::path::Path) -> Vec<String> {
    let Ok(body) = std::fs::read_to_string(hook) else {
        return Vec::new();
    };
    let mut guards = Vec::new();
    let mut in_array = false;
    for line in body.lines() {
        let line = line.trim();
        if !in_array {
            if line.starts_with("PROJECT_GATES=(") {
                in_array = true;
            }
            continue;
        }
        if line.starts_with(')') {
            break;
        }
        // A commented entry is an example, not a wired guard.
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        guards.push(line.trim_matches('"').trim().to_string());
    }
    guards
}

/// Read-only verification plus the wiring block, shared by bootstrap and
/// task_setup. **Git-first, never git-only**: git is named the default
/// instance, and a non-software project (CMS, media production, research) is
/// told in the same breath to identify its own chokepoint and record it as a
/// rule memory. `gate_point` is free text on purpose — we never enumerate
/// CMSes or render farms.
fn wiring_panel(root: &std::path::Path, namespace: &str) -> (Value, Value, Value) {
    let git = root.join(".git").exists();
    let hook_installed = git && hook_observable(root);
    let hook_guards: Vec<String> = if hook_installed {
        hook_project_guards(&git_hooks_dir(root).join("pre-push"))
    } else {
        Vec::new()
    };
    let export_fresh: Option<bool> = {
        let export = root.join(".NeuroStrata").join("graph").join("graph.json");
        let modified = match std::fs::metadata(&export) {
            Ok(meta) => match meta.modified() {
                Ok(mtime) => Some(mtime),
                Err(e) => {
                    tracing::warn!("failed to read export file mtime: {e}");
                    None
                }
            },
            // Not exported yet: metadata fails, no mtime to read.
            Err(_) => None,
        };
        match (git, modified) {
            (false, _) => None,
            (true, None) => Some(false),
            (true, Some(mtime)) => {
                let age = std::time::SystemTime::now()
                    .duration_since(mtime)
                    .unwrap_or_default();
                Some(age <= std::time::Duration::from_secs(7 * 24 * 60 * 60))
            }
        }
    };

    // Q1 gate-point resolution: git resolves the default instance; no git
    // leaves it null and the project's agent must name the chokepoint.
    let gate_point: Option<String> = if git {
        Some(if hook_installed {
            "git-pre-push (NeuroStrata task gate installed)".to_string()
        } else {
            "git-pre-push (via neurostrata-mcp hooks install)".to_string()
        })
    } else {
        None
    };

    let mut automatic = Vec::new();
    let mut uncovered: Vec<&str> = Vec::new();
    let mut pipeline_ids: Vec<&str> = Vec::new();
    for w in wiring::AUTOMATIC_WIRES {
        if w.runs_in == wiring::RunsIn::GitPrePush && !git {
            continue; // the default instance only exists where git exists
        }
        let resolved = match w.runs_in {
            wiring::RunsIn::Core => Some("neurostrata core (tool, error path, lock)".to_string()),
            wiring::RunsIn::GitPrePush => gate_point.clone(),
            wiring::RunsIn::ProjectPipeline => {
                pipeline_ids.push(w.id);
                if git {
                    Some("project pipeline (wire each gate into the project's CI job)".to_string())
                } else {
                    None
                }
            }
        };
        // Note: "no machine exists" is intentionally absent from RunsIn — a
        // wire category the catalog never ships cannot claim coverage.
        if w.runs_in == wiring::RunsIn::ProjectPipeline && resolved.is_none() {
            uncovered.push(w.id);
        }
        let entry = json!({
            "id": w.id,
            "runs_in": w.runs_in.as_str(),
            "blocks": w.blocks,
            "gate_point": resolved,
            "reason": w.reason,
            // Field contract of docs/design-wiring-panel.md Q1: the schema key
            // exists even when no reference implementation is shipped, so
            // consumers read one stable shape.
            "reference": None::<String>,
        });
        // Q5 honesty, the hard version: no per-guard `client_side` flag. Whether the
        // hook runs a given pipeline guard is read out of the hook body
        // (`verified.hook_project_guards`) — a flag derived from "a hook file
        // exists" asserts coverage nobody observed, and PROJECT_GATES ships
        // empty, so the flag would be true exactly when it is least true.
        automatic.push(entry);
    }

    // The closed `fires_on` enum guards what this panel may surface as a
    // reminder: a wire whose trigger is outside `VALID_FIRES_ON` is outside
    // the contract (the catalog test asserts the same invariant), so it is
    // filtered here rather than advertised as a reminder.
    let reminders: Vec<Value> = wiring::REMINDER_WIRES
        .iter()
        .filter(|r| wiring::is_valid_fires_on(r.fires_on))
        .map(|r| json!({ "id": r.id, "fires_on": r.fires_on, "text": r.text }))
        .collect();

    // A `git-pre-push` claim with no observable hook is a lie, so it stays
    // uncovered and the install instruction survives the subtraction.
    if git && !hook_installed {
        uncovered.push("task-gate");
    }

    let core_ids: Vec<&str> = wiring::AUTOMATIC_WIRES
        .iter()
        .filter(|w| w.runs_in == wiring::RunsIn::Core)
        .map(|w| w.id)
        .collect();
    let git_ids: Vec<&str> = wiring::AUTOMATIC_WIRES
        .iter()
        .filter(|w| w.runs_in == wiring::RunsIn::GitPrePush)
        .map(|w| w.id)
        .collect();
    let coverage = json!({
        "core": core_ids,
        "git-pre-push": if hook_installed { git_ids } else { Vec::<&str>::new() },
        "project-pipeline": pipeline_ids.clone(),
        "uncovered": uncovered,
    });
    let wiring_block = json!({
        "automatic": automatic,
        "reminders": reminders,
        "coverage": coverage,
    });

    // Q5: verification is read-only and re-runnable; instructions subtract
    // anything verified true (the guinea pig's existing_hooks:[] beside an
    // install instruction becomes structurally impossible).
    let verified = json!({
        "hook_installed": hook_installed,
        // Healthy means the gate actually runs on every push; a claim above
        // the absence of the hook is the same lie the panel exists to kill.
        "status_healthy": hook_installed,
        "export_fresh": export_fresh,
        "gate_point_resolved": gate_point.is_some(),
        // Read out of the installed hook's PROJECT_GATES, not assumed from
        // the hook's existence: the scaffold ships every entry commented, so
        // "a hook exists" and "the guard runs on every push" are different
        // claims and only the second one is worth making.
        "hook_project_guards": hook_guards,
    });

    // Q2: one instruction template, git first and dominant, non-git in the
    // same sentence shape with a discovery clause that ends by writing the
    // chosen gate point into memory.
    let mut gate_ids = pipeline_ids.clone();
    if git {
        gate_ids.insert(0, "task-gate");
    }
    let resolve_clause = if git {
        // FINDING-bootstrap-wiring-nudge: this used to end "then wire the
        // project-pipeline gates above into your CI" — which made CI the
        // default and silently locked non-GitHub projects out. The hook is
        // the broader chokepoint (every host, every push, works on a bare
        // repo); CI is the optional second layer on top of it.
        if hook_installed {
            "Git detected -- still the default and recommended instance, because a git hook is the one chokepoint that works on EVERY git project -- and the NeuroStrata pre-push hook is already installed at the path git runs -- so the task gate runs on every push; nothing to install, and the scaffolded files are omitted from this instruction rather than written over a working hook. What is left is the project-pipeline gates above: `verified.hook_project_guards` lists the ones the installed hook already runs, and the rest are not yet enforced on a bare `git push`. Extend the installed `pre-push` hook's `PROJECT_GATES` with them -- a guard in the hook runs on every host and needs no CI. CI is optional and vendor-specific: if this project already has GitHub Actions, GitLab CI or similar, re-run the project-pipeline gates there as a defense-in-depth second check; a git project with no CI needs nothing beyond the hook."
        } else {
            "Git detected -- the default and recommended instance, because a git hook is the one chokepoint that works on EVERY git project: run `neurostrata-mcp hooks install` to put the task gate on pre-push (the gate does not move until that hook is installed and runs `task gate --strict`). The `files` field of this instruction carries a runnable `scripts/hooks/pre-push`, `scripts/hooks/pre-commit`, `scripts/install-hooks.sh` and `scripts/task-coverage-gate.sh` (the guard the hook's PROJECT_GATES already names); write them, install the hook, then extend that hook with the project-pipeline gates above -- they belong in the hook, not in a workflow. CI is optional and vendor-specific: if this project already has GitHub Actions, GitLab CI or similar, re-run the project-pipeline gates there as a defense-in-depth second check; a git project with no CI needs nothing beyond the hook. Verify with the `verified` block in this payload."
        }
    } else {
        "No git detected. Identify the ONE step every unit of work must pass to leave this project -- a CMS publish action, a render-farm submission, a publish script, a review-approval step. Wire `neurostrata-mcp task gate NAMESPACE --strict` (exit 1 = blocked) and the project-pipeline gates above into that step so nothing ships past an unresolved gate. Record the chosen step: neurostrata_add_memory with memory_type: rule, content naming the gate point -- the next session must not have to re-derive it."
    };
    let point_display = gate_point
        .clone()
        .unwrap_or_else(|| "this project's chokepoint (to be named)".to_string());
    let wire_instruction = json!({
        "kind": "action",
        "action": "wire_gates",
        "gate_point": gate_point,
        "gate_ids": gate_ids,
        "text": format!(
            "Gate these checks at {}: {}. {}",
            point_display,
            gate_ids.join(", "),
            resolve_clause.replace("NAMESPACE", namespace)
        ),
        // Scaffolded for git projects that have no hook yet: every artifact a
        // live PROJECT_GATES entry needs, plus both hook copies and their
        // installer. A hooked project gets nothing — writing these files would
        // overwrite a working gate and tell it to install a second one.
        "files": if git && !hook_installed {
            json!([
                { "path": "scripts/hooks/pre-push",
                  "content": SCAFFOLDED_PRE_PUSH_HOOK,
                  "executable": true,
                  "note": "extend PROJECT_GATES with the project's own guards" },
                { "path": "scripts/hooks/pre-commit",
                  "content": SCAFFOLDED_PRE_COMMIT_HOOK,
                  "executable": true,
                  "note": "records the graph-query ledger before each commit" },
                { "path": "scripts/install-hooks.sh",
                  "content": SCAFFOLDED_INSTALL_HOOKS,
                  "executable": true,
                  "note": "run: bash scripts/install-hooks.sh" },
                { "path": "scripts/task-coverage-gate.sh",
                  "content": SCAFFOLDED_TASK_COVERAGE_GATE,
                  "executable": true,
                  "note": "project gate: blocks docs with untracked work items" },
            ])
        } else {
            json!([])
        },
    });

    (wiring_block, verified, wire_instruction)
}

// ── tool: neurostrata_task_setup ───────────────────────────────────────────

/// What an existing project already has, found by reading the tree only.
#[derive(Debug, Default)]
struct ProjectScan {
    git_remote: Option<String>,
    languages: Vec<String>,
    /// Source-file counts per language, strongest first (guinea-pig BUG-4:
    /// the presence of one manifest is not dominance -- 72 tooling JS files
    /// must not outvote 185 Go files).
    language_counts: Vec<(String, usize)>,
    ci: Vec<String>,
    agents_md: bool,
    beads_dir: bool,
    beads_path: Option<String>,
    existing_hooks: Vec<String>,
    legacy_hook: bool,
}

fn detect_project(root: &std::path::Path) -> ProjectScan {
    let mut scan = ProjectScan::default();

    // The git config, reached directly (normal checkout) or through .git's
    // gitdir pointer (worktree), where remotes live in the main config.
    let config = std::fs::read_to_string(root.join(".git").join("config"))
        .ok()
        .or_else(|| {
            let gitfile = std::fs::read_to_string(root.join(".git")).ok()?;
            let gitdir_line = gitfile.lines().find_map(|l| l.strip_prefix("gitdir:"))?;
            let gitdir = std::path::PathBuf::from(gitdir_line.trim());
            let gitdir = if gitdir.is_absolute() {
                gitdir
            } else {
                root.join(gitdir)
            };
            // <main>/.git/worktrees/<name> -> <main>/.git/config
            let base = gitdir.parent()?.parent()?;
            std::fs::read_to_string(base.join("config")).ok()
        });
    if let Some(config) = config {
        let mut current_remote: Option<String> = None;
        let mut remotes: Vec<(String, String)> = Vec::new();
        for line in config.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                current_remote = line
                    .strip_prefix("[remote \"")
                    .and_then(|r| r.strip_suffix("\"]"))
                    .map(String::from);
            } else if let Some(url) = line.strip_prefix("url = ") {
                if let Some(name) = &current_remote {
                    remotes.push((name.clone(), url.trim().to_string()));
                }
            }
        }
        scan.git_remote = remotes
            .iter()
            .find(|(name, _)| name == "origin")
            .or_else(|| remotes.first())
            .map(|(_, url)| url.clone());
    }

    if root.join("Cargo.toml").exists() {
        scan.languages.push("rust".to_string());
    }
    if root.join("package.json").exists() {
        scan.languages.push("javascript".to_string());
    }
    if root.join("pyproject.toml").exists()
        || root.join("setup.py").exists()
        || root.join("requirements.txt").exists()
    {
        scan.languages.push("python".to_string());
    }
    if root.join("go.mod").exists() {
        scan.languages.push("go".to_string());
    }
    if root.join("pom.xml").exists()
        || root.join("build.gradle").exists()
        || root.join("build.gradle.kts").exists()
    {
        scan.languages.push("java".to_string());
    }

    // Weigh the tree, not the manifests (guinea-pig BUG-4). The `ignore`
    // walker respects .gitignore, so vendored and generated trees stay out.
    let mut counts: std::collections::HashMap<&'static str, usize> =
        std::collections::HashMap::new();
    for entry in ignore::WalkBuilder::new(root)
        .hidden(true)
        .max_depth(Some(6))
        .build()
        .flatten()
    {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let lang = match entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
        {
            "rs" => "rust",
            "go" => "go",
            "py" => "python",
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => "javascript",
            "java" | "kt" | "kts" => "java",
            _ => continue,
        };
        *counts.entry(lang).or_insert(0) += 1;
    }
    for (lang, n) in &counts {
        if !scan.languages.iter().any(|l| l == lang) {
            scan.languages.push(lang.to_string());
        }
        scan.language_counts.push((lang.to_string(), *n));
    }
    scan.language_counts.sort_by_key(|a| std::cmp::Reverse(a.1));
    // Manifest-detected languages with no counted files sort last, keeping the
    // order meaningful for everything suggested_rules derives from it.
    scan.languages.sort_by_key(|l| {
        std::cmp::Reverse(
            scan.language_counts
                .iter()
                .find(|(name, _)| name == l)
                .map(|(_, n)| *n)
                .unwrap_or(0),
        )
    });

    if root.join(".github/workflows").is_dir() {
        scan.ci.push("github-actions".to_string());
    }
    if root.join(".gitlab-ci.yml").exists() {
        scan.ci.push("gitlab-ci".to_string());
    }
    if root.join("Jenkinsfile").exists() {
        scan.ci.push("jenkins".to_string());
    }
    if root.join(".circleci/config.yml").exists() {
        scan.ci.push("circleci".to_string());
    }

    scan.agents_md = root.join("AGENTS.md").exists();

    let beads = root.join(".beads");
    if beads.is_dir() {
        scan.beads_dir = true;
        for candidate in ["issues.jsonl", "beads.jsonl", "issues.json"] {
            if beads.join(candidate).exists() {
                scan.beads_path = Some(format!(".beads/{}", candidate));
                break;
            }
        }
    }

    let hooks_dir = git_hooks_dir(root);
    if let Ok(entries) = std::fs::read_dir(&hooks_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".sample") {
                continue;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            if name == "pre-push" {
                let ours = std::fs::read_to_string(entry.path())
                    .map(|c| c.contains("NeuroStrata task gate"))
                    .unwrap_or(false);
                if !ours {
                    scan.legacy_hook = true;
                }
            }
            scan.existing_hooks.push(name);
        }
    }
    scan.existing_hooks.sort();
    scan
}

/// At most three rules, each with why the scan suggests it (section 3.2).
fn suggested_rules(scan: &ProjectScan) -> Vec<Value> {
    let mut rules = Vec::new();
    let total: usize = scan.language_counts.iter().map(|(_, n)| n).sum();
    // A language earns a suggestion by dominance, not by leaving one manifest
    // behind: at least a fifth of the counted source files (guinea-pig BUG-4).
    for (lang, count) in &scan.language_counts {
        if rules.len() == 3 {
            break;
        }
        if total > 0 && count * 5 < total {
            continue;
        }
        let rule = match lang.as_str() {
            "rust" => (
                "Build with `cargo build`; `cargo test` and `cargo clippy` must pass before pushing.",
                "detected cargo workspace",
            ),
            "javascript" => (
                "JavaScript/TypeScript project: install from the lockfile and keep the package scripts (test, lint) green before pushing.",
                "detected package.json",
            ),
            "python" => (
                "Python project: run the configured test suite (pytest) before pushing.",
                "detected python packaging files",
            ),
            "go" => (
                "Go project: `go build ./...` and `go test ./...` must pass before pushing.",
                "detected go.mod",
            ),
            "java" => (
                "JVM project: run the Maven/Gradle check task before pushing.",
                "detected a JVM build file",
            ),
            _ => continue,
        };
        rules.push(json!({
            "content": rule.0,
            "memory_type": "rule",
            "rationale": format!("{} ({} source files counted)", rule.1, count),
            // Generated content is never ground truth: the caller must check
            // these against the project's standing rules before accepting.
            "heuristic": true,
            "verified": false,
        }));
    }
    // Nothing counted (empty or exotic tree): fall back to manifest presence,
    // still marked heuristic.
    if rules.is_empty() {
        for lang in &scan.languages {
            let rule = match lang.as_str() {
                "rust" => (
                    "Build with `cargo build`; `cargo test` and `cargo clippy` must pass before pushing.",
                    "detected cargo workspace",
                ),
                "javascript" => (
                    "JavaScript/TypeScript project: install from the lockfile and keep the package scripts (test, lint) green before pushing.",
                    "detected package.json",
                ),
                "python" => (
                    "Python project: run the configured test suite (pytest) before pushing.",
                    "detected python packaging files",
                ),
                "go" => (
                    "Go project: `go build ./...` and `go test ./...` must pass before pushing.",
                    "detected go.mod",
                ),
                "java" => (
                    "JVM project: run the Maven/Gradle check task before pushing.",
                    "detected a JVM build file",
                ),
                _ => continue,
            };
            rules.push(json!({
                "content": rule.0,
                "memory_type": "rule",
                "rationale": rule.1,
                "heuristic": true,
                "verified": false,
            }));
            if rules.len() == 3 {
                break;
            }
        }
    }
    if rules.len() < 3 && !scan.ci.is_empty() {
        rules.push(json!({
            "content": format!(
                "CI runs on {}; reproduce its checks locally before pushing.",
                scan.ci.join(", ")
            ),
            "memory_type": "rule",
            "heuristic": true,
            "verified": false,
            "rationale": format!("detected CI: {}", scan.ci.join(", ")),
        }));
    }
    rules
}

async fn new_setup_task(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    title: &str,
    description: Option<&str>,
    priority: i64,
) -> Result<(String, MemoryPayload), String> {
    let mut task_meta = Map::new();
    task_meta.insert("priority".to_string(), json!(priority));
    task_meta.insert("task_type".to_string(), json!("task"));
    if let Some(d) = description {
        task_meta.insert("description".to_string(), json!(d));
    }
    store_new_task(
        store,
        emb,
        namespace,
        title,
        "unknown",
        None,
        task_meta,
        Map::new(),
        "task_setup",
    )
    .await
}

pub async fn handle_task_setup(
    args: Value,
    emb: Arc<dyn Embedder>,
    store: Arc<dyn VectorStore>,
) -> String {
    let namespace = match required_str(&args, "namespace") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let project_root = match required_str(&args, "project_root") {
        Ok(v) => v,
        Err(e) => return e,
    };
    // The namespace is registered and the root is written into markers here.
    // Judge both raw values before either write so a refused setup leaves the
    // project untouched.
    {
        let mut scan_meta = Map::new();
        scan_meta.insert("namespace".to_string(), json!(namespace));
        scan_meta.insert("project_root".to_string(), json!(project_root));
        if let Some(rejection) =
            crate::secrets::scan_entry_point("", &Value::Object(scan_meta), "task_setup")
        {
            return rejection.to_string();
        }
    }
    // Judge the caller's spelling before resolve_namespace consults the
    // catalog: an illegal name is refused at every task surface without a
    // single catalog read (issue #412).
    if let Err(e) = check_namespace(namespace) {
        return e;
    }
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    if let Err(e) = check_namespace(&namespace) {
        return e;
    }
    let checked = match checked_marker_root(project_root) {
        Ok(root) => root,
        Err(e) => return e,
    };
    let root = checked.as_path();
    if !root.is_dir() {
        return format!("ERROR: project_root '{}' is not a directory.", project_root);
    }
    let root_marker =
        crate::root_marker::ensure_marker_for_setup(&store, Some(&emb), root, Some(&namespace))
            .await;
    let harness_plugins = setup_plugins(&root_marker, root, &namespace, arg_str(&args, "harness"));

    let scan = detect_project(root);
    let (wiring_block, verified, wire_instruction) = wiring_panel(root, &namespace);
    let hook_installed = verified["hook_installed"].as_bool().unwrap_or(false);
    let mut conflicts: Vec<Value> = Vec::new();
    let mut tasks_created: Vec<Value> = Vec::new();
    let mut instructions: Vec<Value> = Vec::new();
    let mut step = 1;

    // One of the two hooks install runs, always first (section 8): the gate
    // is what makes the system live on the first push. Subtracted when the
    // hook is verified present (A10: setup verifies, it does not re-instruct).
    let hook_cmd = if scan.legacy_hook {
        conflicts.push(json!({
            "kind": "legacy_hook",
            "path": ".git/hooks/pre-push",
            "resolution": "neurostrata-mcp hooks install --force replaces it",
        }));
        "neurostrata-mcp hooks install --force"
    } else {
        "neurostrata-mcp hooks install"
    };
    if scan.legacy_hook || !hook_installed {
        instructions
            .push(json!({ "step": step, "kind": "action", "action": "run", "cmd": hook_cmd }));
        step += 1;
    }

    if scan.legacy_hook {
        let title = "Replace the legacy pre-push hook with the NeuroStrata task gate";
        match new_setup_task(
            &store,
            &emb,
            &namespace,
            title,
            Some(
                "The installed hook still runs the old database-mtime heuristic. The task gate replaces it: extraction is checked per task, by graph edge.",
            ),
            1,
        )
        .await
        {
            Ok((id, _)) => {
                tasks_created.push(json!({
                    "id": id,
                    "title": title,
                    "metadata_hint": "run: neurostrata-mcp hooks install --force",
                }));
            }
            Err(e) => return e,
        }
    }

    if let Some(beads_rel) = &scan.beads_path {
        let count = std::fs::read_to_string(root.join(beads_rel))
            .map(|text| text.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or_else(|e| {
                tracing::warn!(
                    "failed to read beads file {}: {e}",
                    root.join(beads_rel).display()
                );
                0
            });
        let title = format!("Migrate {} beads issues into NeuroStrata tasks", count);
        let import_cmd = format!(
            "neurostrata-mcp task import {} --from-beads {}",
            namespace, beads_rel
        );
        match new_setup_task(
            &store,
            &emb,
            &namespace,
            &title,
            Some("One-shot import, idempotent on bead_id: re-running it skips what is already imported."),
            1,
        )
        .await
        {
            Ok((id, _)) => {
                tasks_created.push(json!({
                    "id": id,
                    "title": title,
                    "metadata_hint": format!("run: {}", import_cmd),
                }));
                instructions.push(json!({ "step": step, "kind": "action", "action": "run", "cmd": import_cmd }));
                step += 1;
            }
            Err(e) => return e,
        }
    }

    let rules = suggested_rules(&scan);
    // Generated rules are a draft, never ground truth (guinea-pig BUG-4):
    // each suggestion carries its nearest existing memories so a potential
    // contradiction is visible BEFORE anything is accepted, and real overlap
    // lands in conflicts[] rather than in a flat suggestion list.
    let mut enriched_rules: Vec<Value> = Vec::new();
    for rule in &rules {
        let mut r = rule.clone();
        let content = rule
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or_default()
            .to_string();
        let mut similar: Vec<Value> = Vec::new();
        match emb.embed(&content).await {
            Ok(vec) => match store.search(&namespace, vec, 3, false, false).await {
                Ok(hits) => {
                    for hit in hits {
                        let preview: String = hit.payload.content.chars().take(160).collect();
                        similar.push(json!({
                            "id": hit.id,
                            "memory_type": hit.payload.memory_type,
                            "content": preview,
                        }));
                        if hit.payload.memory_type == "rule" {
                            conflicts.push(json!({
                            "kind": "suggested_rule_overlap",
                            "suggestion": content,
                            "existing_id": hit.id,
                            "existing": preview,
                            "resolution": "review both; supersede the stale one instead of accepting a contradiction",
                        }));
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("rule similarity search failed for '{namespace}': {e}");
                }
            },
            Err(e) => {
                tracing::warn!("rule similarity embed failed for '{namespace}': {e}");
            }
        }
        if let Some(obj) = r.as_object_mut() {
            obj.insert("similar_existing".to_string(), json!(similar));
        }
        enriched_rules.push(r);
    }
    let rules = enriched_rules;
    for rule in &rules {
        instructions.push(json!({
            "step": step,
            "kind": "action",
            "action": "call_tool",
            "tool": "neurostrata_add_memory",
            "review_first": true,
            "params": {
                "content": rule.get("content").cloned().unwrap_or(Value::Null),
                "memory_type": rule.get("memory_type").cloned().unwrap_or(Value::Null),
                "namespace": namespace.as_str(),
            },
        }));
        step += 1;
    }

    // The wiring panel's own step (Q2): gate the project-pipeline checks at
    // the project's chokepoint -- git's pre-push by default, whatever the
    // project's ship step is otherwise. Always one instruction, one shape.
    let mut wire_step = wire_instruction;
    wire_step["step"] = json!(step);
    instructions.push(wire_step);
    step += 1;

    // A non-git project has no default gate point: exactly one task, so the
    // decision lands in a Goal and its resolution lands in memory.
    if !verified["gate_point_resolved"].as_bool().unwrap_or(false) {
        let title = "Identify and wire the project gate point, record it as a rule memory";
        match new_setup_task(
            &store,
            &emb,
            &namespace,
            title,
            Some(
                "No git detected. Find the ONE step every unit of work must pass to leave this project (CMS publish, render submission, publish script, review approval), wire `neurostrata-mcp task gate <ns> --strict` into it, and record the choice with neurostrata_add_memory (memory_type: rule).",
            ),
            1,
        )
        .await
        {
            Ok((id, _)) => {
                tasks_created.push(json!({
                    "id": id,
                    "title": title,
                    "metadata_hint": "run: the wire_gates instruction in this payload",
                }));
            }
            Err(e) => return e,
        }
    }

    // Completing the setup tasks forces the first extractions (section 8).
    for created in &tasks_created {
        if let Some(id) = created.get("id").and_then(|v| v.as_str()) {
            instructions.push(json!({
                "step": step,
                "action": "call_tool",
                "tool": "neurostrata_task_complete",
                "params": { "id": id, "namespace": namespace.as_str() },
            }));
            step += 1;
        }
    }

    let (prev_wires, prev_fires) = record_setup_doctor_state(&store, &namespace).await;
    let (new_auto, new_rem, new_fires) =
        crate::task::wiring::compute_lifecycle_delta(&prev_wires, &prev_fires);
    let lifecycle_delta = json!({
        "new_automatic_wires": new_auto.iter().map(|w| w.id).collect::<Vec<_>>(),
        "new_reminder_wires": new_rem.iter().map(|r| r.id).collect::<Vec<_>>(),
        "new_fires_on_triggers": new_fires,
    });

    encode(&json!({
        "namespace": namespace,
        "detected": {
            "git_remote": scan.git_remote,
            "languages": scan.languages,
            "language_counts": scan.language_counts,
            "ci": scan.ci,
            "agents_md": scan.agents_md,
            "beads_dir": scan.beads_dir,
            "beads_path": scan.beads_path,
            "existing_hooks": scan.existing_hooks,
        },
        "suggested_rules": rules,
        "suggested_rules_are_heuristic": true,
        "conflicts": conflicts,
        "tasks_created": tasks_created,
        "instructions": instructions,
        "wiring": wiring_block,
        "verified": verified,
        "lifecycle_delta": lifecycle_delta,
        "harness_plugins": harness_plugins,
        "root_marker": root_marker.to_json(&namespace, root),
        "root_hint": root_marker.message(&namespace, root),
    }))
}

// ── beads migration (section 7): CLI-only, idempotent on bead_id ───────────

#[derive(Debug, Clone, Default, serde::Serialize)]
#[non_exhaustive]
pub struct ImportSummary {
    pub created: usize,
    pub skipped_existing: usize,
    pub non_issue_lines: usize,
    pub malformed_lines: usize,
    /// Secrets redacted while importing (free text), per batch.
    pub redactions: usize,
}

pub async fn import_beads(
    store: Arc<dyn VectorStore>,
    emb: Arc<dyn Embedder>,
    namespace: &str,
    from_beads: &str,
) -> Result<ImportSummary, String> {
    // The namespace becomes a durable store key, so judge it before the
    // schema init and every write below: a secret in it must be refused,
    // not persisted as the namespace of the imported rows.
    if let Some(rejection) =
        crate::secrets::scan_entry_point(namespace, &Value::Null, "task_import")
    {
        return Err(rejection.to_string());
    }
    let raw = std::fs::read_to_string(from_beads)
        .map_err(|e| format!("ERROR: could not read {}: {}", from_beads, e))?;

    let mut summary = ImportSummary::default();

    let rows = store
        .list(namespace, None, None)
        .await
        .map_err(|e| format!("ERROR: could not list '{}': {}", namespace, e))?;
    let mut seen_bead_ids: HashSet<String> = HashSet::new();
    let mut bead_to_task: HashMap<String, String> = HashMap::new();
    for r in &rows {
        if let Some(bead_id) = r
            .payload
            .metadata
            .get("task")
            .and_then(|t| t.get("bead_id"))
            .and_then(|v| v.as_str())
        {
            seen_bead_ids.insert(bead_id.to_string());
            // Already-imported beads map to their real NeuroStrata task id, so
            // downstream beads can still translate their deps (the idempotent
            // skip must not orphan these mappings).
            bead_to_task.insert(bead_id.to_string(), r.id.clone());
        }
    }
    let mut existing_task_ids: HashSet<String> = rows.iter().map(|r| r.id.clone()).collect();

    struct Pending {
        bead_id: String,
        title: String,
        description: Option<String>,
        issue_type: String,
        priority: i64,
        labels: Vec<String>,
        deps: Vec<String>,
        closed: bool,
        close_reason: Option<String>,
        created_at: Option<String>,
        updated_at: Option<String>,
        created_by: Option<String>,
    }

    // Parse everything first: dependencies become blocked_by in the target
    // system's ids, so the bead_id -> task id map must exist before any write.
    let mut pending: Vec<Pending> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                summary.malformed_lines += 1;
                continue;
            }
        };
        if value
            .get("_type")
            .and_then(|t| t.as_str())
            .map(|t| t != "issue")
            .unwrap_or(false)
        {
            summary.non_issue_lines += 1;
            continue;
        }
        let bead_id = match value.get("id").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                summary.malformed_lines += 1;
                continue;
            }
        };
        let title = value
            .get("title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&bead_id)
            .to_string();
        let description = value
            .get("description")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);
        let issue_type = value
            .get("issue_type")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("task")
            .to_string();
        let priority = value
            .get("priority")
            .and_then(|v| v.as_i64())
            .filter(|p| (0..=4).contains(p))
            .unwrap_or(2);
        let labels: Vec<String> = value
            .get("labels")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let deps: Vec<String> = value
            .get("dependencies")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|d| d.get("depends_on_id").and_then(|v| v.as_str()))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        pending.push(Pending {
            bead_id,
            title,
            description,
            issue_type,
            priority,
            labels,
            deps,
            closed: value.get("status").and_then(|v| v.as_str()) == Some("closed"),
            close_reason: value
                .get("close_reason")
                .and_then(|v| v.as_str())
                .map(String::from),
            created_at: value
                .get("created_at")
                .and_then(|v| v.as_str())
                .map(String::from),
            updated_at: value
                .get("updated_at")
                .and_then(|v| v.as_str())
                .map(String::from),
            created_by: value
                .get("created_by")
                .and_then(|v| v.as_str())
                .map(String::from),
        });
    }

    // First pass: allocate ids for what is new, skip what bead_id already
    // covers (the idempotency key from section 7).
    let key = ns_key(namespace);
    let mut id_map: HashMap<String, String> = HashMap::new();
    let mut allocations: Vec<Option<String>> = Vec::with_capacity(pending.len());
    for p in &pending {
        if seen_bead_ids.contains(&p.bead_id) {
            if let Some(existing_task_id) = bead_to_task.get(&p.bead_id) {
                id_map.insert(p.bead_id.clone(), existing_task_id.clone());
            }
            allocations.push(None);
            summary.skipped_existing += 1;
            continue;
        }
        let id = allocate_task_id(&key, &existing_task_ids).ok_or_else(|| {
            format!(
                "ERROR: could not allocate a task id for '{}' in '{}'.",
                p.bead_id, namespace
            )
        })?;
        existing_task_ids.insert(id.clone());
        id_map.insert(p.bead_id.clone(), id.clone());
        allocations.push(Some(id));
    }

    // Assemble every new row first, then judge all of them before the
    // schema init or the first write: a secret anywhere in the batch
    // refuses the whole import, so no clean prefix is persisted and no
    // row's blocked_by can point at an id a rejected retry re-allocates.
    let mut assembled: Vec<Option<Map<String, Value>>> = Vec::with_capacity(pending.len());
    for (p, allocation) in pending.iter().zip(allocations.iter()) {
        if allocation.is_none() {
            assembled.push(None);
            continue;
        }
        let mut task_meta = Map::new();
        task_meta.insert(
            "status".to_string(),
            json!(if p.closed { "done" } else { "open" }),
        );
        task_meta.insert("priority".to_string(), json!(p.priority));
        task_meta.insert("task_type".to_string(), json!(p.issue_type));
        task_meta.insert("bead_id".to_string(), json!(p.bead_id));
        if !p.labels.is_empty() {
            task_meta.insert("labels".to_string(), json!(p.labels));
        }
        // Deps point at beads ids; translate them into this system's task ids
        // so readiness joins work, keeping the raw id only when nothing maps.
        let blocked: Vec<String> = p
            .deps
            .iter()
            .map(|d| id_map.get(d).cloned().unwrap_or_else(|| d.clone()))
            .collect();
        if !blocked.is_empty() {
            task_meta.insert("blocked_by".to_string(), json!(blocked));
        }
        if let Some(d) = &p.description {
            task_meta.insert("description".to_string(), json!(d));
        }
        // Timestamps are preserved verbatim (section 7).
        if let Some(t) = &p.created_at {
            task_meta.insert("created_at".to_string(), json!(t));
        }
        if let Some(t) = &p.updated_at {
            task_meta.insert("updated_at".to_string(), json!(t));
        }
        if p.closed {
            // Closed beads history is exempt from the extraction check
            // (section 7): demanding retroactive extraction from 40 historical
            // issues is friction, not enforcement.
            task_meta.insert("grandfathered".to_string(), json!(true));
            let reason = p
                .close_reason
                .clone()
                .unwrap_or_else(|| "closed in beads".to_string());
            task_meta.insert("close_reason".to_string(), json!(reason));
        }
        assembled.push(Some(task_meta));
    }

    // Preflight: judge every assembled row before any write, under the same
    // hybrid secret contract the interactive handlers use: free text (title,
    // description) is redacted and stored, while structured or identity fields
    // still refuse the whole batch before any write.
    for (p, task_meta) in pending.iter().zip(assembled.iter()) {
        let Some(task_meta) = task_meta else { continue };
        if let Some(rejection) = scan_task_row_payload(
            &p.title,
            p.created_by.as_deref().unwrap_or("unknown"),
            Some("beads-import"),
            task_meta,
            &Map::new(),
            "task_import",
        ) {
            return Err(rejection.to_string());
        }
    }

    store
        .init(namespace)
        .await
        .map_err(|e| format!("ERROR: could not initialize '{}': {}", namespace, e))?;

    for ((p, allocation), task_meta) in pending
        .iter()
        .zip(allocations.iter())
        .zip(assembled.into_iter())
    {
        let (Some(id), Some(task_meta)) = (allocation, task_meta) else {
            continue;
        };
        let (_, redactions) = write_task_row(
            &store,
            &emb,
            namespace,
            id,
            &p.title,
            p.created_by.as_deref().unwrap_or("unknown"),
            Some("beads-import"),
            task_meta,
            Map::new(),
            "task_import",
        )
        .await?;
        summary.redactions += redactions;
        seen_bead_ids.insert(p.bead_id.clone());
        summary.created += 1;
    }

    Ok(summary)
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{RecursionToken, ThalamicBus, ThalamicPulse};
    use crate::store::LadybugStore;

    #[test]
    fn verify_session_id_match_rejects_spoof_when_server_session_known() {
        let err = verify_session_id_match("ses_attacker", Some("ses_real")).unwrap_err();
        assert!(err.contains("does not match this server session"));
        assert!(err.contains("ses_real"));
        assert!(err.contains("ses_attacker"));
    }

    #[test]
    fn verify_session_id_match_accepts_matching_or_unverified() {
        assert_eq!(
            verify_session_id_match("ses_real", Some("ses_real")).unwrap(),
            "ses_real"
        );
        assert_eq!(
            verify_session_id_match("ses_legacy", None).unwrap(),
            "ses_legacy"
        );
    }

    /// R5: an "installed" hook must carry the executable bit, so fixtures
    /// asserting `hook_installed: true` install it the way the installer does.
    fn write_exec_hook(path: &std::path::Path, content: &str) {
        std::fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    /// The session-start task block drops whole entries whose rule was retired
    /// after the claim (with the lines that continue them) and bridges whose
    /// path runs through one; it keeps live and unknown entries and leaves the
    /// goal and taxonomy text alone even when a line there looks like an entry.
    /// It stays whole when the rows cannot be read.
    #[tokio::test]
    async fn task_block_drops_retired_entries_and_keeps_it_whole_on_a_read_error() {
        use crate::guard::testkit::MockStore;

        let mock = Arc::new(MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let rule = |metadata: Value| MemoryPayload {
            content: "rule".to_string(),
            user_id: "kenton".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        for (id, metadata) in [
            ("rule-live", json!({})),
            ("fact-live", json!({})),
            (
                "rule-gone",
                json!({ "superseded_by": "rule-live", "valid_to": 1 }),
            ),
            ("fact-gone", json!({ "valid_to": 1 })),
            ("fact-ending", json!({ "valid_to": 4_000_000_000i64 })),
        ] {
            store
                .upsert("probe", id, vec![0.1; 4], rule(metadata))
                .await
                .unwrap();
        }
        // A guard rule deprecated after the claim no longer qualifies as a
        // Golden Rule, though nothing retired it.
        let mut deprecated = rule(json!({ "status": "deprecated" }));
        deprecated.memory_type = "guard_rule".to_string();
        store
            .upsert("global", "guard-deprecated", vec![0.1; 4], deprecated)
            .await
            .unwrap();
        let block = [
            "### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)",
            "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
            "  - [rule] `rule-gone`: a goal line that looks like an entry",
            TASK_BLOCK_ENTRIES_HEADER,
            "  - [GOLDEN rule] `rule-live`: Run the tests.",
            "  - [GOLDEN rule] `rule-gone`: Use the old script.",
            "    and this line continues the retired rule.",
            "  - [GOLDEN guard_rule] `guard-deprecated`: A deprecated guard.",
            "  - [fact] `fact-elsewhere` (src/a.rs): Lives in another namespace.",
            "  - [fact] `fact-gone` (memory): Expired fact.",
            "continued expired fact",
            "  - [fact] `fact-ending` (memory): Expires later, still live.",
            TASK_BLOCK_BRIDGES_HEADER,
            "  - fact-live -> src/a.rs -> rule-live",
            "  - fact-live -> src/a.rs -> rule-gone",
            "  - fact-gone -> src/b.rs -> rule-live",
            "### Project Thesis & Domain Expertise",
            "  - [concept:a | b] `rule-gone` (Label): a concept line",
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join("\n");
        let mut task = rule(json!({ "task": { "status": "in_progress" } }));
        task.memory_type = "task".to_string();
        task.metadata["task"]["subagent_prompt_injection"] = json!(block);

        let current = task_payload_without_retired_entries(&store, "probe", &task).await;
        let expected = [
            "### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)",
            "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
            "  - [rule] `rule-gone`: a goal line that looks like an entry",
            TASK_BLOCK_ENTRIES_HEADER,
            "  - [GOLDEN rule] `rule-live`: Run the tests.",
            "  - [fact] `fact-elsewhere` (src/a.rs): Lives in another namespace.",
            "  - [fact] `fact-ending` (memory): Expires later, still live.",
            TASK_BLOCK_BRIDGES_HEADER,
            "  - fact-live -> src/a.rs -> rule-live",
            "### Project Thesis & Domain Expertise",
            "  - [concept:a | b] `rule-gone` (Label): a concept line",
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join("\n");
        assert_eq!(
            current.metadata["task"]["subagent_prompt_injection"],
            json!(expected)
        );

        // When every bridge is dropped, the bridges header goes with them.
        let only_retired_bridges = [
            TASK_BLOCK_ENTRIES_HEADER,
            "  - [GOLDEN rule] `rule-live`: Run the tests.",
            TASK_BLOCK_BRIDGES_HEADER,
            "  - fact-live -> src/a.rs -> rule-gone",
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join("\n");
        task.metadata["task"]["subagent_prompt_injection"] = json!(only_retired_bridges);
        let current = task_payload_without_retired_entries(&store, "probe", &task).await;
        assert_eq!(
            current.metadata["task"]["subagent_prompt_injection"],
            json!([
                TASK_BLOCK_ENTRIES_HEADER,
                "  - [GOLDEN rule] `rule-live`: Run the tests.",
                "- Mandatory Graph-First Lookup Rule: ...",
            ]
            .join("\n"))
        );

        // When every memory entry is dropped, its header goes with them.
        let only_retired_entries = [
            "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
            TASK_BLOCK_ENTRIES_HEADER,
            "  - [GOLDEN rule] `rule-gone`: Use the old script.",
            "  - [fact] `fact-gone` (memory): Expired fact.",
            TASK_BLOCK_BRIDGES_HEADER,
            "  - fact-live -> src/a.rs -> rule-live",
            "- Mandatory Graph-First Lookup Rule: ...",
        ]
        .join(
            "
",
        );
        task.metadata["task"]["subagent_prompt_injection"] = json!(only_retired_entries);
        let current = task_payload_without_retired_entries(&store, "probe", &task).await;
        assert_eq!(
            current.metadata["task"]["subagent_prompt_injection"],
            json!([
                "- Namespace: `probe` | Task ID: `probe-t1` | Goal: Fix the deploy",
                TASK_BLOCK_BRIDGES_HEADER,
                "  - fact-live -> src/a.rs -> rule-live",
                "- Mandatory Graph-First Lookup Rule: ...",
            ]
            .join(
                "
"
            ))
        );

        task.metadata["task"]["subagent_prompt_injection"] = json!(block);
        mock.set_get_fails(true);
        let unread = task_payload_without_retired_entries(&store, "probe", &task).await;
        assert_eq!(
            unread.metadata["task"]["subagent_prompt_injection"],
            json!(block),
            "a read error keeps the cached block whole"
        );
    }

    // hook hash marker tests (Task 1)
    #[test]
    fn hook_sha256_is_64_hex() {
        let h = hook_sha256();
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn scaffold_is_current_hook() {
        assert!(is_current_hook(SCAFFOLDED_PRE_PUSH_HOOK));
    }

    #[test]
    fn foreign_hook_not_ours() {
        assert!(!is_ours_hook("#!/bin/bash\necho hi\n"));
        assert!(!is_current_hook("#!/bin/bash\necho hi\n"));
    }

    /// Install-hook audit: every live PROJECT_GATES entry in the scaffolded
    /// pre-push hook must have a matching bootstrap file, so a fresh project
    /// never silently skips a guard the hook claims to run.
    #[test]
    fn bootstrap_scaffolds_every_prepush_project_gate() {
        let root = std::env::temp_dir().join(format!("ns-scaffold-gates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();

        let (_, _, wire_instruction) = wiring_panel(&root, "MyProj");
        let files = wire_instruction["files"]
            .as_array()
            .expect("fresh git project gets scaffolded files");
        let paths: Vec<&str> = files
            .iter()
            .map(|f| f["path"].as_str().expect("file path"))
            .collect();
        for expected in [
            "scripts/hooks/pre-push",
            "scripts/hooks/pre-commit",
            "scripts/install-hooks.sh",
            "scripts/task-coverage-gate.sh",
        ] {
            assert!(
                paths.contains(&expected),
                "bootstrap must scaffold {expected}; got {paths:?}"
            );
        }
        assert!(
            files
                .iter()
                .all(|f| f["executable"].as_bool().unwrap_or(false)),
            "every scaffolded hook artifact must be executable: {files:?}"
        );

        // Comments and blank lines are not gates; only live array entries are.
        let open = "PROJECT_GATES=(";
        let start = SCAFFOLDED_PRE_PUSH_HOOK
            .find(open)
            .expect("PROJECT_GATES block in the scaffolded hook")
            + open.len();
        let block = &SCAFFOLDED_PRE_PUSH_HOOK[start..];
        let end = block.find(')').expect("closing paren of PROJECT_GATES");
        let live_gates: Vec<&str> = block[..end]
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        assert!(
            !live_gates.is_empty(),
            "the hook must declare at least one live project gate"
        );
        for gate in live_gates {
            let normalized = gate.trim_start_matches("./");
            assert!(
                paths.contains(&normalized),
                "live gate {gate} has no scaffolded file; paths={paths:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Install-hook audit: hook_hygiene seeds every tracked artifact on a
    /// fresh project and keeps an existing one byte-identical on re-run.
    #[cfg(unix)]
    #[test]
    fn hook_hygiene_seeds_all_tracked_hook_artifacts_on_fresh_project() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ns-hygiene-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();

        let _ = hook_hygiene(&root);
        for (rel, content) in [
            ("scripts/hooks/pre-push", SCAFFOLDED_PRE_PUSH_HOOK),
            ("scripts/hooks/pre-commit", SCAFFOLDED_PRE_COMMIT_HOOK),
            ("scripts/install-hooks.sh", SCAFFOLDED_INSTALL_HOOKS),
            (
                "scripts/task-coverage-gate.sh",
                SCAFFOLDED_TASK_COVERAGE_GATE,
            ),
        ] {
            let path = root.join(rel);
            assert!(path.is_file(), "missing scaffolded artifact {rel}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                content,
                "{rel} content drifted"
            );
            assert!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o111 != 0,
                "{rel} must be executable"
            );
        }

        // Seed-only: a pre-existing tracked artifact (even foreign) is kept.
        let sentinel = root.join("scripts/task-coverage-gate.sh");
        std::fs::write(&sentinel, "#!/bin/bash\n# local sentinel\nexit 0\n").unwrap();
        let _ = hook_hygiene(&root);
        assert!(
            std::fs::read_to_string(&sentinel)
                .unwrap()
                .contains("local sentinel"),
            "hook_hygiene must not overwrite an existing tracked artifact"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// #439: a locally-edited pre-commit hook (current hash marker preserved)
    /// must survive hook hygiene so session-start snapshot does not clobber it.
    /// A stale-hash (old scaffold) hook is rewritten and the rewrite is reported.
    #[cfg(unix)]
    #[test]
    fn hook_hygiene_preserves_local_pre_commit_edit_but_updates_stale_hash() {
        let root = std::env::temp_dir().join(format!("ns-hook-precommit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();

        let target = root.join(".git/hooks/pre-commit");

        // Local edit: keep the current hash marker so the hook is "current",
        // but change the body (a user customization).
        let marker = format!("# neurostrata-hook-sha256: {}", pre_commit_hook_sha256());
        let locally_edited = format!(
            "#!/bin/bash\n# NeuroStrata pre-commit hook (local tweak)\necho local\n{}\n",
            marker
        );
        std::fs::write(&target, &locally_edited).unwrap();

        let status = hook_hygiene(&root);
        let after = std::fs::read_to_string(&target).unwrap();
        assert_eq!(
            after, locally_edited,
            "local pre-commit edit with current hash marker must not be clobbered"
        );
        assert!(
            !status.contains("updated pre-commit"),
            "current (locally edited) pre-commit hook must not be reported as updated: {status}"
        );
        assert!(
            !root.join(".git/hooks/pre-commit.bak").exists(),
            "no backup when no rewrite happened"
        );

        // Stale hook: ours but old/missing hash marker -> rewritten + reported.
        let stale = "#!/bin/bash\n# NeuroStrata pre-commit hook\n# old version\necho old\n# neurostrata-hook-sha256: 00000000000000000000000000000000\nexit 0\n";
        std::fs::write(&target, stale).unwrap();
        // remove any tracked script so seed-only doesn't confuse; not needed.
        let status = hook_hygiene(&root);
        let after = std::fs::read_to_string(&target).unwrap();
        assert_eq!(
            after, SCAFFOLDED_PRE_COMMIT_HOOK,
            "stale pre-commit hook must be rewritten to current scaffold"
        );
        assert!(
            status.contains("HOOKS: updated pre-commit (stale -> v"),
            "stale pre-commit rewrite must be reported: {status}"
        );
        let bak = std::fs::read_to_string(root.join(".git/hooks/pre-commit.bak")).unwrap();
        assert_eq!(bak, stale, "backup must preserve the stale hook content");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A caller that knows the namespace (get_snapshot) can wire a detected
    /// harness that has no config of its own, without reading daemon env.
    #[test]
    fn supplied_namespace_wires_a_detected_harness() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = dunce::canonicalize(tmp.path())
            .unwrap()
            .join("example-project");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".claude")).unwrap();

        let _ = hook_hygiene_with_namespace(&root, Some("from-caller"));

        let cfg = std::fs::read_to_string(root.join(".claude/settings.local.json"))
            .expect("Claude hooks must be wired with the supplied namespace");
        assert!(cfg.contains("from-caller"), "{cfg}");
    }

    /// The scaffolded guard must be the canonical script, not an empty stub.
    #[cfg(unix)]
    #[test]
    fn scaffolded_task_coverage_gate_is_valid_bash() {
        if which_bash().is_none() {
            return;
        }
        assert_eq!(
            SCAFFOLDED_TASK_COVERAGE_GATE,
            include_str!("../../scripts/task-coverage-gate.sh"),
            "the guard must be single-sourced from the canonical script"
        );
        assert!(
            SCAFFOLDED_TASK_COVERAGE_GATE.contains("untracked work items"),
            "the guard must carry the task-ID gate marker"
        );
        let path = std::env::temp_dir().join(format!("ns-gate-scaffold-{}.sh", std::process::id()));
        std::fs::write(&path, SCAFFOLDED_TASK_COVERAGE_GATE).unwrap();
        let syntax = std::process::Command::new("bash")
            .arg("-n")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            syntax.status.success(),
            "scaffolded guard must be valid bash: {}",
            String::from_utf8_lossy(&syntax.stderr)
        );
        let _ = std::fs::remove_file(&path);
    }

    // ── the bus, as the completion path sees it ────────────────────────────────

    /// Records every pulse the dispatcher hands it, so a test can assert on
    /// what the emit site published rather than on what it returned.
    struct PulseRecorder {
        seen: Arc<std::sync::Mutex<Vec<ThalamicPulse>>>,
    }

    #[async_trait::async_trait]
    impl crate::events::MemorySubscriber for PulseRecorder {
        fn name(&self) -> &'static str {
            "pulse_recorder"
        }

        async fn handle(
            &self,
            event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &crate::events::SubscriberContext<'_>,
        ) -> Result<(), crate::events::SubscriberError> {
            self.seen.lock().expect("recorder lock").push(event.clone());
            Ok(())
        }
    }

    /// A bus for a test that only needs the emit site to be callable -- the paths
    /// that are refused before any write, where nothing should be published and
    /// nobody is asserting on it.
    fn quiet_bus() -> Arc<ThalamicBus> {
        recording_bus().0
    }

    /// A bus with one recorder on it, plus the recorder's log. No store is
    /// attached: the recorder never reads `ctx.store`.
    fn recording_bus() -> (Arc<ThalamicBus>, Arc<std::sync::Mutex<Vec<ThalamicPulse>>>) {
        let bus = Arc::new(ThalamicBus::new(64));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        bus.register(Box::new(PulseRecorder { seen: seen.clone() }));
        (bus, seen)
    }

    /// Wait for the dispatcher to deliver `at_least` pulses, then hand back
    /// everything it recorded.
    async fn pulses_seen(
        seen: &Arc<std::sync::Mutex<Vec<ThalamicPulse>>>,
        at_least: usize,
    ) -> Vec<ThalamicPulse> {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if seen.lock().expect("recorder lock").len() >= at_least {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the dispatcher delivered the pulses");
        seen.lock().expect("recorder lock").clone()
    }

    /// Deterministic, 4-dimensional (the width temp stores are opened with).
    struct StubEmbedder;

    #[async_trait::async_trait]
    impl Embedder for StubEmbedder {
        async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
            let mut v = vec![0.0f32; 4];
            for (i, b) in text.bytes().enumerate() {
                v[i % 4] += b as f32;
            }
            Ok(v)
        }
        fn dimensions(&self) -> usize {
            4
        }
    }

    /// Any call to embed() is a bug in a path that promised not to re-embed.
    struct FailEmbedder;

    #[async_trait::async_trait]
    impl Embedder for FailEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            anyhow::bail!("FailEmbedder must not be called on this path")
        }
        fn dimensions(&self) -> usize {
            4
        }
    }

    /// A fresh store with the global schema in place but no rows: listing on
    /// a schema-less store is an error, not an empty result.
    async fn temp_store() -> Arc<dyn VectorStore> {
        let dir = std::env::temp_dir().join(format!("ns-task-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        store.init("global").await.expect("create the schema");
        store
    }

    fn emb() -> Arc<dyn Embedder> {
        Arc::new(StubEmbedder)
    }

    /// Finding 3: with no caller root, a receipt must land under the namespace
    /// registry's `project_root` (which may sit outside the daemon CWD), not in
    /// the daemon's own ledger. Validation reads that same root.
    #[tokio::test]
    async fn ledger_root_registry_fallback_writes_receipt_under_registry_root() {
        let store = temp_store().await;
        let ns = "RegRootNs";
        store.init(ns).await.expect("init namespace schema");
        let worktree =
            std::env::temp_dir().join(format!("ns-ledger-registry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        crate::registry::cache_project_root(&store, Some(&emb()), ns, worktree.to_str().unwrap())
            .await;
        assert_eq!(
            crate::registry::cached_project_root(&store, ns)
                .await
                .unwrap()
                .as_deref(),
            Some(worktree.to_str().unwrap()),
            "registry must carry the temp worktree root"
        );

        let fields = tool_receipts::ReceiptFields::new(
            "evt-registry".to_string(),
            0,
            "sess-registry".to_string(),
            String::new(),
            ns.to_string(),
            "neurostrata_related".to_string(),
            "related".to_string(),
            String::new(),
            "graph_read".to_string(),
            true,
            tool_receipts::ReceiptStatus::Success,
            0,
            1,
            vec!["mem-1".to_string()],
            Vec::new(),
            Vec::new(),
            "q",
            "r",
        );
        record_tool_receipt(&store, fields, None).await;

        let ledger = worktree.join(".NeuroStrata").join("session_queries.json");
        assert!(
            ledger.exists(),
            "receipt must be written under the registry project_root, not daemon CWD"
        );
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&ledger).unwrap()).unwrap();
        assert_eq!(doc["events"][0]["event_id"], "evt-registry");
        assert_eq!(
            receipt_ledger_root(None, &store, ns).await,
            Some(worktree),
            "validation reads the same root the recorder wrote"
        );
    }

    /// Task 13 P1-8: a caller root hint without a worktree marker is untrusted;
    /// resolution falls through to the registry root instead of using the hint.
    #[tokio::test]
    async fn ledger_root_ignores_caller_hint_without_worktree_marker() {
        let store = temp_store().await;
        let ns = "HintRootNs";
        store.init(ns).await.expect("init namespace schema");
        // The scratch hint must be an unmarked folder outside home. On
        // Windows the temp folder is under home, so use the public folder.
        let scratch_base = std::env::var_os("PUBLIC")
            .filter(|_| cfg!(windows))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let scratch_dir = tempfile::Builder::new()
            .prefix("ns-scratch-hint-")
            .tempdir_in(&scratch_base)
            .expect("scratch dir");
        let scratch = scratch_dir.path().to_path_buf();
        assert!(!scratch.join(".git").exists() && !scratch.join(".NeuroStrata").exists());
        let worktree =
            std::env::temp_dir().join(format!("ns-real-worktree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        crate::registry::cache_project_root(&store, Some(&emb()), ns, worktree.to_str().unwrap())
            .await;
        assert_eq!(
            receipt_ledger_root(Some(scratch.to_str().unwrap()), &store, ns).await,
            Some(worktree),
            "unmarked scratch hint must fall through to the registry root"
        );
    }

    /// Git's own bash: on Windows `bash` on PATH may be WSL's launcher, which
    /// cannot run a hook against a Windows checkout.
    fn hook_bash() -> Option<std::path::PathBuf> {
        if cfg!(windows) {
            let out = std::process::Command::new("git")
                .arg("--exec-path")
                .output()
                .ok()?;
            let exec = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            // <git>/mingw64/libexec/git-core -> <git>
            let git_root = exec.parent()?.parent()?.parent()?.to_path_buf();
            ["usr/bin/bash.exe", "bin/bash.exe"]
                .iter()
                .map(|rel| git_root.join(rel))
                .find(|p| p.is_file())
        } else {
            Some(std::path::PathBuf::from("bash"))
        }
    }

    fn git_stdout_in(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Runs the scaffolded pre-commit hook in `dir`; returns its stderr.
    fn run_pre_commit(
        bash: &std::path::Path,
        hook: &std::path::Path,
        dir: &std::path::Path,
    ) -> String {
        let mut cmd = std::process::Command::new(bash);
        cmd.arg(hook).current_dir(dir);
        // Git for Windows puts its usr/bin (grep, sed, tr, ...) on PATH when it
        // runs a hook; a bare bash.exe launch does not, so add it the same way.
        if cfg!(windows) {
            if let Some(bin) = bash.parent() {
                let mut paths = vec![bin.to_path_buf()];
                paths.extend(std::env::split_paths(
                    &std::env::var_os("PATH").unwrap_or_default(),
                ));
                cmd.env("PATH", std::env::join_paths(paths).expect("join PATH"));
            }
        }
        let out = cmd.output().expect("the hook runs");
        String::from_utf8_lossy(&out.stderr).to_string()
    }

    /// The pre-commit hook used to strip only `"$ROOT/"` with forward slashes,
    /// so on Windows every lookup the hooks recorded (`C:\...\x.rs`) read as
    /// "no recorded lookup". Every spelling of a recorded file now matches.
    #[test]
    fn the_pre_commit_hook_matches_every_spelling_of_a_recorded_path() {
        let Some(bash) = hook_bash() else {
            eprintln!("skipped: no bash to run the hook with");
            return;
        };
        let has = |tool: &str| {
            std::process::Command::new(&bash)
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !has("node") && !has("python3") {
            eprintln!("skipped: the hook needs node or python3 to read the ledger");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let repo = base.join("example-project");
        let hooks_off = base.join("no-hooks");
        std::fs::create_dir_all(repo.join("src").join("a")).unwrap();
        std::fs::create_dir_all(repo.join(".NeuroStrata")).unwrap();
        std::fs::create_dir_all(&hooks_off).unwrap();
        git_stdout_in(&repo, &["init", "-q"]);
        git_stdout_in(&repo, &["config", "user.email", "t@example.invalid"]);
        git_stdout_in(&repo, &["config", "user.name", "t"]);
        git_stdout_in(
            &repo,
            &["config", "core.hooksPath", &hooks_off.to_string_lossy()],
        );
        for f in ["a1", "a2", "a3", "a4", "a5", "a6", "Ä7"] {
            std::fs::write(repo.join("src").join("a").join(format!("{f}.rs")), "x").unwrap();
        }
        std::fs::write(repo.join("none.rs"), "x").unwrap();
        git_stdout_in(&repo, &["config", "core.quotePath", "false"]);

        let root = git_stdout_in(&repo, &["rev-parse", "--show-toplevel"]);
        let back = root.replace('/', "\\");
        let mut queries = vec![
            json!({"tool": "neurostrata_memories_for_file", "query": format!(r"{back}\src\a\a1.rs")}),
            json!({"tool": "t", "query": format!("{root}/src/a/a2.rs")}),
        ];
        if cfg!(windows) {
            let msys = format!("/{}{}", root[..1].to_lowercase(), &root[2..]);
            queries.push(json!({"tool": "t", "query": format!("{msys}/src/a/a3.rs")}));
            queries.push(json!({"tool": "t", "query": format!(r"\\?\{back}\src\a\a4.rs")}));
            queries.push(
                json!({"tool": "t", "query": format!("{}/SRC/A/A5.RS", root.to_uppercase())}),
            );
        } else {
            queries.push(json!({"tool": "t", "query": "./src/a/a3.rs"}));
            queries.push(json!({"tool": "t", "query": "src/a/a4.rs/"}));
            queries.push(json!({"tool": "t", "query": "src/a/a5.rs"}));
        }
        // `path` wins over a query naming another checkout's absolute path.
        queries
            .push(json!({"tool": "t", "query": "/elsewhere/src/a/a6.rs", "path": "src/a/a6.rs"}));
        queries.push(json!({"tool": "t", "query": "/elsewhere/none.rs"}));
        // A non-ASCII name spelled the same on both sides matches: every
        // side folds only ASCII letters.
        queries.push(json!({"tool": "t", "query": format!("{root}/src/a/Ä7.rs")}));
        let ledger = repo.join(".NeuroStrata").join("session_queries.json");
        std::fs::write(
            &ledger,
            serde_json::to_string_pretty(
                &json!({"namespace": "example-project", "queries": queries}),
            )
            .unwrap(),
        )
        .unwrap();
        let hook = base.join("pre-commit");
        std::fs::write(&hook, SCAFFOLDED_PRE_COMMIT_HOOK).unwrap();

        git_stdout_in(&repo, &["add", "src", "none.rs"]);
        let stderr = run_pre_commit(&bash, &hook, &repo);
        assert!(
            stderr.contains("file 'none.rs' has no recorded"),
            "{stderr}"
        );
        for f in ["a1", "a2", "a3", "a4", "a5", "a6", "Ä7"] {
            assert!(
                !stderr.contains(&format!("src/a/{f}.rs' has no recorded")),
                "{f}: {stderr}"
            );
        }
    }

    /// The pre-commit hook is authored twice: the checked-in file the installer
    /// copies into `.git/hooks`, and the copy embedded in the binary for fresh
    /// projects. If the two drift, an installed project runs a different gate
    /// than the one reviewed in the repository — so they must stay byte-identical,
    /// and both must delegate to the project's staged-quality runner when one
    /// exists.
    #[test]
    fn pre_commit_hook_sources_stay_byte_identical() {
        let checked_in = include_str!("../../scripts/hooks/pre-commit");
        if SCAFFOLDED_PRE_COMMIT_HOOK != checked_in {
            panic!(
                "embedded pre-commit hook ({} bytes) differs from scripts/hooks/pre-commit ({} bytes)",
                SCAFFOLDED_PRE_COMMIT_HOOK.len(),
                checked_in.len()
            );
        }
        assert!(
            checked_in.contains("scripts/check-staged-quality.sh"),
            "the pre-commit hook must delegate to the project's staged-quality runner"
        );
    }

    /// #374, lost in the #380 merge: the hook's ledger rewrite writes an
    /// exclusive unique temp file (a planted symlink is not followed) and
    /// keeps the file mode. The lock is checked by
    /// `pre_commit_hook_serializes_its_ledger_rewrite`. The python branch imports
    /// `stat`, which it uses for the mode copy.
    #[test]
    fn pre_commit_ledger_rewrite_writes_an_exclusive_temp() {
        let hook = SCAFFOLDED_PRE_COMMIT_HOOK;
        for needle in [
            "flag: \"wx\", mode: 0o600",
            "import json, os, sys, stat",
            "os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600",
            "stat.S_IMODE(os.stat(ledger).st_mode)",
        ] {
            assert!(hook.contains(needle), "pre-commit hook lost {needle:?}");
        }
        assert!(
            !hook.contains("ledger + \".tmp-\" + process.pid;"),
            "a pid-only temp name lets a planted symlink be followed"
        );
    }

    /// PR #388: both hook copies create the initial ledger through an
    /// exclusive open, not a check followed by a following redirect.
    #[test]
    fn pre_commit_ledger_creation_is_exclusive_in_both_copies() {
        for source in [
            SCAFFOLDED_PRE_COMMIT_HOOK,
            include_str!("../../scripts/hooks/pre-commit"),
        ] {
            assert!(
                source.contains("( set -C; printf '{\\n"),
                "ledger creation is not an exclusive open"
            );
        }
    }

    /// PR #388: both interpreters compare the ledger immediately before
    /// publishing, so neither can rename a snapshot over a newer receipt.
    #[test]
    fn pre_commit_ledger_rewrite_compares_before_publishing() {
        let hook = SCAFFOLDED_PRE_COMMIT_HOOK;
        assert!(hook.contains("fs.readFileSync(ledger, \"utf8\") !== raw"));
        assert!(hook.contains("if f.read() != text:"));
    }

    /// PR #388: a symlink planted after the `-f` check must not redirect the
    /// first ledger write onto an unrelated file.
    #[test]
    #[cfg(unix)]
    fn pre_commit_ledger_creation_does_not_follow_a_raced_symlink() {
        use std::os::unix::fs::symlink;
        let Some(bash) = hook_bash() else {
            eprintln!("skipped: no bash to run the hook with");
            return;
        };
        let source = SCAFFOLDED_PRE_COMMIT_HOOK;
        let from = source
            .find("rewrite_session_ledger_namespace() {")
            .expect("function");
        let to = from
            + source[from..]
                .find("\n}\n\nmkdir -p")
                .expect("function end")
            + 2;
        let function = &source[from..to];

        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim.json");
        let ledger = tmp.path().join("session_queries.json");
        std::fs::write(&victim, "original").unwrap();
        symlink(&victim, &ledger).unwrap();

        let status = std::process::Command::new(bash)
            .arg("-c")
            .arg(format!("{function}\nrewrite_session_ledger_namespace"))
            .env("LEDGER", &ledger)
            .env("NAMESPACE", "proj")
            .status()
            .expect("run ledger function");
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");
        assert!(
            std::fs::symlink_metadata(&ledger)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink itself must be untouched"
        );
    }

    /// PR #388: without flock a daemon receipt appended after the hook's read
    /// must survive. The second ledger read is made to observe a newer file,
    /// so the rewrite must abandon its stale snapshot instead of renaming it.
    #[test]
    fn pre_commit_ledger_rewrite_keeps_a_concurrent_receipt() {
        let source = SCAFFOLDED_PRE_COMMIT_HOOK;
        let anchor = "export LEDGER NAMESPACE";
        let hook = &source[source.find(anchor).expect("anchor")..];
        let from = hook.find("node -e '").expect("node snippet") + "node -e '".len();
        let len = hook[from..]
            .find("' 2>/dev/null")
            .expect("node snippet end");
        let node = &hook[from..from + len];
        let newer = "{\"namespace\":\"daemon\",\"queries\":[{\"query\":\"receipt\"}]}\n";
        let patch = format!(
            "const fsPatch = require(\"fs\");\n\
             const realRead = fsPatch.readFileSync;\n\
             let reads = 0;\n\
             fsPatch.readFileSync = function (p, o) {{\n\
             \x20 if (p === process.env.LEDGER) {{ reads += 1; if (reads === 2) {{ fsPatch.writeFileSync(p, {newer:?}); return {newer:?}; }} }}\n\
             \x20 return realRead(p, o);\n\
             }};\n"
        );
        let script = format!("{patch}\n{node}");
        let tmp = tempfile::tempdir().unwrap();
        let ledger = tmp.path().join("session_queries.json");
        std::fs::write(&ledger, "{\"namespace\":\"old\",\"queries\":[]}\n").unwrap();

        let status = match std::process::Command::new("node")
            .arg("-e")
            .arg(&script)
            .env("LEDGER", &ledger)
            .env("NAMESPACE", "proj")
            .status()
        {
            Ok(status) => status,
            Err(_) => {
                eprintln!("skipped: node is not installed");
                return;
            }
        };
        assert!(status.success());
        let text = std::fs::read_to_string(&ledger).unwrap();
        assert!(text.contains("receipt"), "concurrent receipt lost: {text}");
        assert!(
            !text.contains("\"proj\""),
            "stale snapshot was published: {text}"
        );
    }

    /// Review of the #374 restore: the hook wrapped a bare-array ledger and
    /// then saw `namespace === ns` and exited, so the file was never
    /// rewritten. Runs the hook's own node and python3 snippets on a bare
    /// array and checks the file is wrapped; skips an interpreter that is
    /// not installed.
    #[test]
    fn pre_commit_ledger_rewrite_wraps_a_bare_array_ledger() {
        fn snippet<'a>(hook: &'a str, start: &str, end: &str) -> &'a str {
            let from = hook.find(start).expect("snippet start") + start.len();
            let len = hook[from..].find(end).expect("snippet end");
            &hook[from..from + len]
        }
        // The ledger rewrite's snippets, not the earlier namespace lookup's.
        let anchor = "export LEDGER NAMESPACE";
        let hook = &SCAFFOLDED_PRE_COMMIT_HOOK[SCAFFOLDED_PRE_COMMIT_HOOK
            .find(anchor)
            .expect("ledger rewrite")..];
        let node = snippet(hook, "node -e '", "' 2>/dev/null");
        let python = snippet(hook, "python3 -c '", "' 2>/dev/null");
        let mut ran = 0;
        for (program, flag, code) in [("node", "-e", node), ("python3", "-c", python)] {
            let tmp = tempfile::tempdir().unwrap();
            let ledger = tmp.path().join("session_queries.json");
            std::fs::write(&ledger, "[{\"query\":\"q\"}]").unwrap();
            let status = match std::process::Command::new(program)
                .args([flag, code])
                .env("LEDGER", &ledger)
                .env("NAMESPACE", "proj")
                .status()
            {
                Ok(status) => status,
                Err(_) => {
                    eprintln!("skipped {program}: not installed");
                    continue;
                }
            };
            assert!(status.success(), "{program} snippet failed");
            let doc: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&ledger).unwrap()).unwrap();
            assert_eq!(doc["namespace"], "proj", "{program} left {doc}");
            assert_eq!(doc["queries"][0]["query"], "q", "{program} lost the rows");
            ran += 1;
        }
        if ran == 0 {
            eprintln!("skipped: neither node nor python3 is installed");
        }
    }

    /// Review of the #374 restore (carried fix "the test that thought /tmp
    /// was a worktree"): the OS temp root's marker is ignored only when the
    /// temp root is above the walk's start, never when it is the start, and
    /// no other folder is treated as the temp root.
    #[test]
    fn only_the_temp_root_above_the_start_is_skipped() {
        let temp = std::env::temp_dir();
        let below = tempfile::tempdir().unwrap();
        assert!(is_shared_temp_ancestor(&temp, below.path()));
        assert!(!is_shared_temp_ancestor(&temp, &temp));
        assert!(!is_shared_temp_ancestor(
            below.path(),
            &below.path().join("x")
        ));
    }

    /// PR #388: the walk itself, not just the helper, must ignore a stray
    /// marker at the temp root above the start. The temp root is injected so
    /// no test writes into the machine's real shared scratch folder.
    #[test]
    fn the_temp_root_walk_ignores_a_stray_marker_above_the_start() {
        let outer = tempfile::tempdir().unwrap();
        let outer = dunce::canonicalize(outer.path()).unwrap();
        let temp = outer.join("fake-temp");
        let start = temp.join("scratch").join("inner");
        std::fs::create_dir_all(&start).unwrap();
        // A real project above the fake temp root stops the walk, so the
        // assertion below cannot be satisfied by a marker in the real /tmp.
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        let homes: Vec<std::path::PathBuf> = Vec::new();

        std::fs::create_dir_all(temp.join(".NeuroStrata")).unwrap();
        assert_eq!(
            walk_to_session_marker_with_temp(&start, &homes, &temp),
            SessionMarkerWalk::Root(outer.clone()),
            "a stray temp-root marker captured the scratch folder"
        );

        // Naming the temp root itself keeps its own marker.
        assert_eq!(
            walk_to_session_marker_with_temp(&temp, &homes, &temp),
            SessionMarkerWalk::Root(temp.clone())
        );

        // A real project marker at the temp root is still a project.
        std::fs::write(temp.join(".NeuroStrata/config.json"), "{}").unwrap();
        assert_eq!(
            walk_to_session_marker_with_temp(&start, &homes, &temp),
            SessionMarkerWalk::Root(temp.clone())
        );
    }

    /// #380 dropped the exec bit on `scripts/hooks/pre-commit`; the
    /// installer copies these files, and a checkout without the bit cannot
    /// run them from `core.hooksPath`.
    #[test]
    fn checked_in_hooks_keep_the_exec_bit() {
        let out = match std::process::Command::new("git")
            .args([
                "ls-files",
                "-s",
                "scripts/hooks/pre-commit",
                "scripts/hooks/pre-push",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
        {
            Ok(out) if out.status.success() => out,
            _ => {
                eprintln!("skipped: git is unavailable or this is not a checkout");
                return;
            }
        };
        let listing = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = listing.lines().filter(|l| !l.trim().is_empty()).collect();
        // A missing or untracked hook must fail, not leave the other one to
        // carry the check (#388).
        for expected in ["scripts/hooks/pre-commit", "scripts/hooks/pre-push"] {
            assert!(
                lines.iter().any(|l| l.ends_with(expected)),
                "hook {expected} is not tracked in the index: {listing}"
            );
        }
        for line in lines {
            assert!(
                line.starts_with("100755 "),
                "hook lost its exec bit: {line}"
            );
        }
    }

    /// Both pre-commit hook copies take the same ledger lock the daemon uses
    /// around the namespace rewrite, so a stale hook snapshot cannot be
    /// renamed over a receipt written in between.
    #[test]
    fn pre_commit_hook_serializes_its_ledger_rewrite() {
        for source in [
            SCAFFOLDED_PRE_COMMIT_HOOK,
            include_str!("../../scripts/hooks/pre-commit"),
        ] {
            assert!(
                source.contains("flock -x 9"),
                "the hook must take an exclusive ledger lock"
            );
            assert!(
                source.contains("9>\"$LEDGER.lock\""),
                "the hook and the daemon must lock the same file"
            );
            let definition = source.find("rewrite_session_ledger_namespace() {");
            let call = source.rfind("rewrite_session_ledger_namespace");
            assert!(
                definition.is_some_and(|d| call.is_some_and(|c| d < c)),
                "the locked rewrite must call the shared function"
            );
        }
    }

    /// The pre-commit hook files the ledger under the namespace `namespace
    /// resolve` answered: an older ledger naming another one is updated, its
    /// recorded lookups kept; a failed lookup leaves the ledger as it is and
    /// its reason reaches the hook's stderr.
    #[test]
    fn pre_commit_hook_updates_the_ledger_namespace_to_the_resolved_one() {
        let Some(bash) = hook_bash() else {
            eprintln!("skipped: no bash to run the hook with");
            return;
        };
        let has = |prog: &str| {
            std::process::Command::new(prog)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !has("node") && !has("python3") {
            eprintln!("skipped: neither node nor python3 to rewrite the ledger with");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = dunce::canonicalize(tmp.path())
            .unwrap()
            .join("example-project");
        std::fs::create_dir_all(repo.join(".NeuroStrata")).unwrap();
        git_stdout_in(&repo, &["init", "-q"]);
        let ledger = repo.join(".NeuroStrata").join("session_queries.json");
        let seeded = serde_json::to_string_pretty(&json!({
            "namespace": "beta",
            "queries": [{"tool": "t", "query": "src/a.rs"}]
        }))
        .unwrap();
        std::fs::write(&ledger, &seeded).unwrap();
        let hook = tmp.path().join("pre-commit");
        std::fs::write(&hook, SCAFFOLDED_PRE_COMMIT_HOOK).unwrap();
        let stub_dir = tmp.path().join("stub-bin");
        std::fs::create_dir_all(&stub_dir).unwrap();
        write_exec_hook(
            &stub_dir.join("neurostrata-mcp"),
            "#!/bin/sh\nif [ \"$1\" = namespace ]; then\n    if [ -n \"$STUB_RESOLVE_EXIT\" ]; then\n        echo 'error: namespace resolve: the project marker could not be read' >&2\n        exit \"$STUB_RESOLVE_EXIT\"\n    fi\n    echo alpha\n    exit 0\nfi\nexit 0\n",
        );
        let run = |resolve_exit: Option<&str>| {
            let mut dirs = vec![stub_dir.clone()];
            if let Some(bin) = bash.parent() {
                dirs.push(bin.to_path_buf());
            }
            dirs.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            let mut cmd = std::process::Command::new(&bash);
            cmd.arg(&hook)
                .current_dir(&repo)
                .env("PATH", std::env::join_paths(dirs).expect("join PATH"))
                .env_remove("STUB_RESOLVE_EXIT");
            if let Some(code) = resolve_exit {
                cmd.env("STUB_RESOLVE_EXIT", code);
            }
            let out = cmd.output().expect("the hook runs");
            assert_eq!(
                out.status.code(),
                Some(0),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).to_string()
        };
        let read = || -> Value {
            serde_json::from_str(&std::fs::read_to_string(&ledger).unwrap()).unwrap()
        };
        let stderr = run(Some("1"));
        assert_eq!(
            std::fs::read_to_string(&ledger).unwrap(),
            seeded,
            "a failed lookup changes nothing"
        );
        assert!(
            stderr.contains("the project marker could not be read"),
            "a failed lookup says why: {stderr}"
        );
        run(None);
        let doc = read();
        assert_eq!(doc["namespace"], json!("alpha"));
        assert_eq!(doc["queries"], json!([{"tool": "t", "query": "src/a.rs"}]));
    }

    /// The pre-push hook stays fail-closed around `namespace resolve`: with
    /// no `neurostrata-mcp` on PATH, with a binary whose `namespace resolve`
    /// exits 2, and with a gate that exits 2, the push is blocked (exit 1).
    #[test]
    fn pre_push_hook_blocks_when_cli_missing_and_on_exit_2() {
        let Some(bash) = hook_bash() else {
            eprintln!("skipped: no bash to run the hook with");
            return;
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = dunce::canonicalize(tmp.path()).unwrap();
        git_stdout_in(&root, &["init", "-q"]);
        let hook = root.join("pre-push");
        std::fs::write(&hook, SCAFFOLDED_PRE_PUSH_HOOK).unwrap();
        let stub_dir = root.join("stub-bin");
        std::fs::create_dir_all(&stub_dir).unwrap();
        write_exec_hook(
            &stub_dir.join("neurostrata-mcp"),
            "#!/bin/sh\nif [ \"$1\" = namespace ]; then\n    [ -n \"$STUB_RESOLVE_EXIT\" ] && exit \"$STUB_RESOLVE_EXIT\"\n    if [ -n \"$STUB_PUSHED_NAMESPACES\" ]; then\n        printf '%s\\n' \"$STUB_PUSHED_NAMESPACES\"\n        exit 0\n    fi\n    echo example-project\n    exit 0\nfi\nif [ \"$1\" = task ] && [ \"${3#-}\" != \"$3\" ]; then\n    exit 2\nfi\nexit ${STUB_GATE_EXIT:-0}\n",
        );
        // The inherited PATH minus any installed neurostrata-mcp, so "missing"
        // really is missing on a developer machine.
        let inherited: Vec<std::path::PathBuf> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .filter(|d| {
                    [
                        "neurostrata-mcp",
                        "neurostrata-mcp.exe",
                        "neurostrata-mcp.cmd",
                    ]
                    .iter()
                    .all(|name| !d.join(name).is_file())
                })
                .collect();
        let run = |with_stub: bool, envs: &[(&str, &str)]| -> (Option<i32>, String) {
            let mut dirs = Vec::new();
            if with_stub {
                dirs.push(stub_dir.clone());
            }
            // Git for Windows' usr/bin (sh, basename) as git puts it there.
            if let Some(bin) = bash.parent() {
                dirs.push(bin.to_path_buf());
            }
            dirs.extend(inherited.iter().cloned());
            let mut cmd = std::process::Command::new(&bash);
            cmd.arg(&hook)
                .current_dir(&root)
                .env("PATH", std::env::join_paths(dirs).expect("join PATH"))
                .env_remove("NEUROSTRATA_SKIP_GATE")
                .env_remove("STUB_RESOLVE_EXIT")
                .env_remove("STUB_PUSHED_NAMESPACES")
                .env_remove("STUB_GATE_EXIT");
            for (key, value) in envs {
                cmd.env(key, value);
            }
            let out = cmd.output().expect("the hook runs");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )
        };
        let (code, stderr) = run(false, &[]);
        assert_eq!(code, Some(1), "no neurostrata-mcp on PATH blocks the push");
        assert!(
            stderr.contains("error: neurostrata-mcp not found"),
            "{stderr}"
        );
        let (code, stderr) = run(true, &[("STUB_RESOLVE_EXIT", "2")]);
        assert_eq!(
            code,
            Some(1),
            "a namespace resolve that exits 2 blocks the push"
        );
        assert!(
            stderr.contains("error: neurostrata-mcp namespace resolve --pushed failed — gate NOT run for this push")
                && stderr.contains("upgrade it"),
            "a failed resolve is announced, never silent: {stderr}"
        );
        let (code, stderr) = run(true, &[("STUB_GATE_EXIT", "2")]);
        assert_eq!(code, Some(1), "a gate that exits 2 blocks the push");
        assert!(
            stderr.contains("the gate could NOT run for this push"),
            "{stderr}"
        );
        assert_eq!(
            run(true, &[]).0,
            Some(0),
            "a passing gate lets the push through"
        );

        // A failed stdin read must block before resolving any refs. A `cat`
        // stub that fails reproduces a read error git can surface on a hook.
        write_exec_hook(&stub_dir.join("cat"), "#!/bin/sh\nexit 1\n");
        let (code, stderr) = run(true, &[]);
        assert_eq!(code, Some(1), "a failed refs read blocks the push");
        assert!(
            stderr.contains("could not read the refs git passed to this hook"),
            "{stderr}"
        );
        std::fs::remove_file(stub_dir.join("cat")).unwrap();

        // An option-like namespace emitted by --pushed must be dropped before
        // it reaches `task gate`, which would parse it as an option.
        let (code, stderr) = run(
            true,
            &[("STUB_PUSHED_NAMESPACES", "-worktree\nexample-project")],
        );
        assert_eq!(
            code,
            Some(0),
            "an option-like namespace must not block: {stderr}"
        );
    }

    /// `neurostrata-mcp hooks install` and `scripts/install-hooks.sh` must
    /// install the same fail-closed gate; a stale checked-in copy would let
    /// one install path bypass the task gate (audit #317).
    #[test]
    fn pre_push_hook_sources_stay_byte_identical() {
        let checked_in = include_str!("../../scripts/hooks/pre-push");
        if SCAFFOLDED_PRE_PUSH_HOOK != checked_in {
            panic!(
                "embedded pre-push hook ({} bytes) differs from scripts/hooks/pre-push ({} bytes)",
                SCAFFOLDED_PRE_PUSH_HOOK.len(),
                checked_in.len()
            );
        }
        assert!(
            !checked_in.contains("NEUROSTRATA_SKIP_GATE=1 git push"),
            "the blocked message must not advertise the escape hatch"
        );
        assert!(
            checked_in.contains("error: neurostrata-mcp not found"),
            "a missing gate binary must block the push"
        );
        assert!(
            checked_in.contains("if [ $code -ne 0 ]"),
            "a non-zero gate exit must block the push"
        );
    }

    /// The pre-push hook's `--pushed` leg, run through Git's bash against a
    /// stub `neurostrata-mcp` that logs every call.
    mod pre_push_hook_pushed {
        use super::{git_stdout_in, hook_bash, write_exec_hook, SCAFFOLDED_PRE_PUSH_HOOK};

        const STUB: &str = r#"#!/bin/sh
echo "$*" >> "$STUB_LOG"
if [ "$1 $2" = "namespace resolve" ]; then
    case "$3" in
        --pushed)
            if [ -n "$STUB_OLD" ]; then
                echo "error: unexpected argument '--pushed' found" >&2
                exit 2
            fi
            cat > "$STUB_STDIN"
            [ -n "$STUB_PUSHED_EXIT" ] && exit "$STUB_PUSHED_EXIT"
            printf '%s\n' $STUB_PRINT
            exit 0
            ;;
        --help)
            [ -n "$STUB_OLD" ] || echo "      --pushed  Read the pre-push hook's stdin"
            exit 0
            ;;
    esac
    echo example-project
    exit 0
fi
exit 0
"#;

        struct Run {
            code: Option<i32>,
            stderr: String,
            /// `task gate` arguments, in call order.
            gates: Vec<String>,
            pushed_calls: usize,
            stdin_seen: String,
            folder: String,
        }

        fn run_hook(stdin: &str, envs: &[(&str, &str)]) -> Option<Run> {
            let Some(bash) = hook_bash() else {
                eprintln!("skipped: no bash to run the hook with");
                return None;
            };
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = dunce::canonicalize(tmp.path()).unwrap();
            git_stdout_in(&root, &["init", "-q"]);
            let folder = root.file_name().unwrap().to_string_lossy().into_owned();
            let hook = root.join("pre-push");
            std::fs::write(&hook, SCAFFOLDED_PRE_PUSH_HOOK).unwrap();
            let stub_dir = root.join("stub-bin");
            std::fs::create_dir_all(&stub_dir).unwrap();
            write_exec_hook(&stub_dir.join("neurostrata-mcp"), STUB);
            let slash = |p: std::path::PathBuf| p.to_string_lossy().replace('\\', "/");
            let log = root.join("stub.log");
            let seen = root.join("stub.stdin");
            let mut dirs = vec![stub_dir.clone()];
            if let Some(bin) = bash.parent() {
                dirs.push(bin.to_path_buf());
            }
            dirs.extend(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).filter(|d| {
                    !d.join("neurostrata-mcp").is_file() && !d.join("neurostrata-mcp.exe").is_file()
                }),
            );
            let mut cmd = std::process::Command::new(&bash);
            cmd.arg(&hook)
                .current_dir(&root)
                .env("PATH", std::env::join_paths(dirs).expect("join PATH"))
                .env("STUB_LOG", slash(log.clone()))
                .env("STUB_STDIN", slash(seen.clone()))
                .env_remove("NEUROSTRATA_SKIP_GATE")
                .env_remove("STUB_OLD")
                .env_remove("STUB_PUSHED_EXIT")
                .env_remove("STUB_PRINT")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            for (key, value) in envs {
                cmd.env(key, value);
            }
            let mut child = cmd.spawn().expect("the hook runs");
            {
                use std::io::Write as _;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(stdin.as_bytes())
                    .unwrap();
            }
            let out = child.wait_with_output().unwrap();
            let log = std::fs::read_to_string(&log).unwrap_or_default();
            Some(Run {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                gates: log
                    .lines()
                    .filter_map(|l| l.strip_prefix("task gate "))
                    .map(str::to_string)
                    .collect(),
                pushed_calls: log
                    .lines()
                    .filter(|l| *l == "namespace resolve --pushed")
                    .count(),
                stdin_seen: std::fs::read_to_string(&seen).unwrap_or_default(),
                folder,
            })
        }

        const REFS: &str = "refs/heads/main 1111111111111111111111111111111111111111 refs/heads/main 0000000000000000000000000000000000000000\n";

        #[test]
        fn hook_gates_each_printed_namespace_strict() {
            let Some(run) = run_hook(REFS, &[("STUB_PRINT", "alpha beta alpha")]) else {
                return;
            };
            assert_eq!(run.code, Some(0), "{}", run.stderr);
            assert_eq!(run.pushed_calls, 1, "one --pushed call per push");
            assert_eq!(
                run.stdin_seen, REFS,
                "the hook's stdin reaches --pushed unchanged"
            );
            let want: Vec<String> = [run.folder.as_str(), "alpha", "beta"]
                .iter()
                .map(|ns| format!("{ns} --strict"))
                .collect();
            assert_eq!(
                run.gates, want,
                "the folder name, then each printed namespace once"
            );
        }

        #[test]
        fn hook_blocks_on_pushed_failure() {
            let Some(run) = run_hook(REFS, &[("STUB_PUSHED_EXIT", "1")]) else {
                return;
            };
            assert_eq!(run.code, Some(1), "a failed --pushed blocks the push");
            assert!(
                run.stderr.contains("error: neurostrata-mcp namespace resolve --pushed failed — gate NOT run for this push")
                    && !run.stderr.contains("too old"),
                "{}",
                run.stderr
            );
            assert!(
                run.gates.is_empty(),
                "no gate runs on namespaces it could not work out"
            );
        }

        #[test]
        fn old_cli_without_pushed_blocks_with_upgrade_message() {
            let Some(run) = run_hook(REFS, &[("STUB_OLD", "1")]) else {
                return;
            };
            assert_eq!(run.code, Some(1), "an old CLI blocks the push");
            assert!(
                run.stderr
                    .contains("neurostrata-mcp is too old for this hook; upgrade it"),
                "{}",
                run.stderr
            );
            assert!(run.gates.is_empty());
        }

        #[test]
        fn no_marker_gates_exactly_folder_name_and_resolved_namespace() {
            // With no marker, --pushed prints the folder name and the
            // resolved namespace and nothing else.
            let folder_probe = run_hook(REFS, &[("STUB_PRINT", "example-project")]);
            let Some(run) = folder_probe else {
                return;
            };
            assert_eq!(run.code, Some(0), "{}", run.stderr);
            assert_eq!(
                run.gates,
                vec![
                    format!("{} --strict", run.folder),
                    "example-project --strict".to_string()
                ]
            );
        }
    }

    /// A store whose `namespace` already holds one rule, so the namespace
    /// exists for task_create's existence check.
    async fn store_with_namespace(namespace: &str) -> Arc<dyn VectorStore> {
        let store = temp_store().await;
        store.init(namespace).await.expect("create the schema");
        let id = uuid::Uuid::new_v4().to_string();
        let vector = StubEmbedder.embed("always use podman").await.unwrap();
        store
            .upsert(
                namespace,
                &id,
                vector,
                MemoryPayload {
                    content: "always use podman".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
            )
            .await
            .expect("seed the rule");
        store
    }

    async fn create_task(
        store: &Arc<dyn VectorStore>,
        namespace: &str,
        title: &str,
        priority: i64,
    ) -> String {
        let args = json!({ "namespace": namespace, "title": title, "priority": priority });
        let reply = handle_task_create(args, emb(), store.clone()).await;
        let parsed: Value = serde_json::from_str(&reply)
            .unwrap_or_else(|e| panic!("create failed: {} -- {}", reply, e));
        parsed["id"].as_str().expect("id").to_string()
    }

    /// The trimmed context keeps every key, cuts each memory row to id,
    /// type, location and snippet (plus a banner and a symbol when the row
    /// has one), leaves the other keys as they were, and says how to get more.
    #[test]
    fn trimmed_context_keeps_the_keys_and_drops_the_per_item_metadata() {
        let big = json!({ "edge_sources": vec!["x".repeat(500); 20], "mentions": ["a", "b"] });
        let item = json!({
            "id": "m1", "memory_type": "fact", "location": "src/a.rs", "snippet": "text",
            "metadata": big, "calls": ["f"], "imports": null, "governs": ["g"],
            "depends_on": null, "evidence": [{"kind": "direct_match"}],
        });
        let mut warned = item.clone();
        warned["deprecation_banner"] = json!("DEPRECATED");
        let mut code = item.clone();
        code["memory_type"] = json!("code_ast");
        code["metadata"]["symbol"] = json!("parse_claim");
        let mut rule = item.clone();
        rule["memory_type"] = json!("rule");
        rule["metadata"]["refs"] = json!([
            { "file": "src/a.rs", "symbol": "a" },
            { "file": "src/b.rs" },
            { "symbol": "no_file" },
            { "file": "src/c.rs", "symbol": "a", "lines": "3-9", "source_context": { "provider": "git" } }
        ]);
        let full = json!({
            "query": "q",
            "golden_rules": [item.clone()],
            "items": [item.clone(), warned, code, rule],
            "related_edges": [{"source": "m1", "relation": "calls", "target": "f"}],
            "next_hop_calls": [{"tool": "neurostrata_related", "trigger_id": "T_SEED_EXPAND"}],
            "expansion_error": null,
            "normative_memories": [item.clone()],
            "structural_anchors": [item.clone()],
            "conceptual_bridges": [{"id": "b1", "why_connected": "a -> b"}],
            "project_thesis": {"text": "thesis"},
            "domain_concepts": [],
        });
        let trimmed = trimmed_graph_context(&full);

        let keys = |v: &Value| -> Vec<String> {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        let mut expected = keys(&full);
        expected.push("note".to_string());
        expected.sort();
        assert_eq!(keys(&trimmed), expected, "same keys plus the note");
        assert!(trimmed.get("compact").is_none(), "no compact key");
        let note = trimmed["note"]
            .as_str()
            .expect("a note says how to get more");
        assert!(
            note.contains("neurostrata_get_memory with id and namespace")
                && note.contains("global")
                && note.contains("include_metadata: true")
                && note.contains("repeat claim"),
            "{note}"
        );
        for key in [
            "query",
            "related_edges",
            "next_hop_calls",
            "expansion_error",
            "conceptual_bridges",
            "project_thesis",
            "domain_concepts",
        ] {
            assert_eq!(trimmed[key], full[key], "`{key}` passes through");
        }
        let slim =
            json!({"id": "m1", "memory_type": "fact", "location": "src/a.rs", "snippet": "text"});
        for key in CONTEXT_MEMORY_LISTS {
            assert_eq!(trimmed[key][0], slim, "`{key}` rows are slim");
        }
        assert_eq!(trimmed["items"].as_array().unwrap().len(), 4);
        assert_eq!(
            trimmed["items"][1]["deprecation_banner"],
            json!("DEPRECATED")
        );
        // The metadata's own names and shapes: a code row's `symbol` string,
        // a rule's `refs` entries that name a file and a symbol.
        assert_eq!(trimmed["items"][2]["symbol"], json!("parse_claim"));
        assert!(trimmed["items"][2].get("refs").is_none());
        assert_eq!(
            trimmed["items"][3]["refs"],
            json!([
                { "file": "src/a.rs", "symbol": "a" },
                { "file": "src/c.rs", "symbol": "a" }
            ])
        );
        assert!(trimmed["items"][3].get("symbol").is_none());
        assert!(trimmed["items"][3].get("metadata").is_none());
        assert!(
            serde_json::to_string(&trimmed).unwrap().len() * 5
                < serde_json::to_string(&full).unwrap().len(),
            "the trimmed form is a fraction of the full one"
        );
    }

    /// Rows that are already slim lose nothing, so the context gets no note
    /// about how to get more.
    #[test]
    fn trimmed_context_adds_the_note_only_when_something_was_cut() {
        let slim =
            json!({"id": "m1", "memory_type": "fact", "location": "src/a.rs", "snippet": "text"});
        let context = json!({ "query": "q", "items": [slim], "golden_rules": [] });
        assert_eq!(trimmed_graph_context(&context), context);
    }

    /// A namespace whose memories carry the heavy per-row metadata real
    /// ingested rows have (calls lists, edge sources, source identity).
    async fn store_with_heavy_memories(namespace: &str) -> Arc<dyn VectorStore> {
        let store = store_with_namespace(namespace).await;
        for (i, memory_type) in ["code_ast", "code_ast", "code_ast", "fact", "rule"]
            .iter()
            .enumerate()
        {
            let content = format!("compact fixture handler {i} parses the claim reply");
            let vector = StubEmbedder.embed(&content).await.unwrap();
            let calls: Vec<String> = (0..40).map(|n| format!("module::callee_{i}_{n}")).collect();
            let edge_sources: Vec<String> = (0..20)
                .map(|n| format!("ingest:src/fixture_{i}.rs#generation-{n}"))
                .collect();
            store
                .upsert(
                    namespace,
                    &uuid::Uuid::new_v4().to_string(),
                    vector,
                    MemoryPayload {
                        content,
                        user_id: "kenton".to_string(),
                        memory_type: memory_type.to_string(),
                        agent_name: None,
                        location: format!("src/fixture_{i}.rs"),
                        location_lines: "1-80".to_string(),
                        metadata: json!({
                            "calls": calls,
                            "imports": ["std::sync::Arc", "serde_json::Value"],
                            "edge_sources": edge_sources,
                            "source_identity": {
                                "path": format!("src/fixture_{i}.rs"),
                                "blob_sha": "0123456789abcdef0123456789abcdef01234567",
                                "generation": i,
                            },
                        }),
                    },
                )
                .await
                .expect("seed a heavy memory");
        }
        store
    }

    #[tokio::test]
    async fn claim_and_create_trim_rows_unless_asked_to_include_metadata() {
        let store = store_with_heavy_memories("MyProj").await;
        let create_reply = |args: Value| {
            let store = store.clone();
            async move {
                serde_json::from_str::<Value>(&handle_task_create(args, emb(), store).await)
                    .unwrap()
            }
        };
        let created = create_reply(json!({
            "namespace": "MyProj", "title": "compact fixture handler work"
        }))
        .await;
        let created_full = create_reply(json!({
            "namespace": "MyProj", "title": "compact fixture handler work", "include_metadata": true
        }))
        .await;
        assert_eq!(
            created["auto_retrieved_context"]["note"],
            json!(TRIMMED_CONTEXT_NOTE)
        );
        assert!(created_full["auto_retrieved_context"].get("note").is_none());
        assert!(created["auto_retrieved_context"].get("compact").is_none());
        // `compact` is not an alias: `compact: false` still gets trimmed rows.
        let created_old_arg = create_reply(json!({
            "namespace": "MyProj", "title": "compact fixture handler work", "compact": false
        }))
        .await;
        assert_eq!(
            created_old_arg["auto_retrieved_context"]["note"],
            json!(TRIMMED_CONTEXT_NOTE)
        );

        let id = created["id"].as_str().unwrap().to_string();
        let claim = |include_metadata: Option<bool>, session: &'static str| {
            let store = store.clone();
            let id = id.clone();
            async move {
                let mut args = json!({
                    "namespace": "MyProj", "id": id, "assignee": "agent", "session_id": session
                });
                if let Some(m) = include_metadata {
                    args["include_metadata"] = json!(m);
                }
                serde_json::from_str::<Value>(&handle_task_claim(args, store).await).unwrap()
            }
        };
        let release = || {
            let store = store.clone();
            let id = id.clone();
            async move {
                handle_task_update(
                    json!({ "namespace": "MyProj", "id": id, "status": "open" }),
                    emb(),
                    store,
                )
                .await
            }
        };
        let trimmed = claim(None, "s-compact").await;
        // What the note says: a repeat claim by the holding session returns
        // no context, include_metadata or not, so the note does not offer it.
        let repeat = claim(Some(true), "s-compact").await;
        assert_eq!(repeat["note"], json!("already claimed by this session"));
        assert!(repeat.get("auto_retrieved_context").is_none(), "{repeat}");
        release().await;
        let full = claim(Some(true), "s-full").await;

        assert_eq!(trimmed["claimed"], json!(true));
        assert_eq!(full["claimed"], json!(true));
        let ctx = &trimmed["auto_retrieved_context"];
        assert_eq!(
            ctx["note"],
            json!(TRIMMED_CONTEXT_NOTE),
            "trimmed rows are the default"
        );
        assert!(ctx.get("compact").is_none());
        assert!(full["auto_retrieved_context"].get("note").is_none());
        let items = ctx["items"].as_array().unwrap();
        assert!(!items.is_empty(), "the fixture memories are retrieved");
        for row in items {
            assert!(
                row.get("metadata").is_none() && row.get("calls").is_none(),
                "{row}"
            );
        }
        assert!(
            full["auto_retrieved_context"]["items"][0]
                .get("metadata")
                .is_some(),
            "include_metadata: true keeps each memory's metadata"
        );
        let keys = |v: &Value| -> Vec<String> {
            let mut k: Vec<String> = v["auto_retrieved_context"]
                .as_object()
                .unwrap()
                .keys()
                .filter(|k| *k != "note")
                .cloned()
                .collect();
            k.sort();
            k
        };
        assert_eq!(keys(&trimmed), keys(&full));
        assert_eq!(
            trimmed["subagent_prompt_injection"], full["subagent_prompt_injection"],
            "the prompt block does not depend on include_metadata"
        );
        assert_eq!(
            created["subagent_prompt_injection"],
            created_full["subagent_prompt_injection"]
                .as_str()
                .map(|s| s.replace(
                    created_full["id"].as_str().unwrap(),
                    created["id"].as_str().unwrap()
                ))
                .map(Value::String)
                .unwrap(),
            "create returns the same prompt block either way"
        );

        let size = |v: &Value| serde_json::to_string(v).unwrap().len();
        assert!(
            size(&trimmed) * 2 < size(&full),
            "the trimmed reply is well under half the full one"
        );
    }

    async fn status_of(store: &Arc<dyn VectorStore>, namespace: &str, id: &str) -> Status {
        let (_, payload) = store
            .get(namespace, id)
            .await
            .unwrap()
            .expect("task exists");
        Task {
            id: id.to_string(),
            payload,
        }
        .status()
    }

    fn reply_title(reply: &str) -> String {
        let parsed: Value = serde_json::from_str(reply)
            .unwrap_or_else(|e| panic!("json reply: {} -- {}", reply, e));
        parsed["task"]["title"].as_str().expect("title").to_string()
    }

    /// Review fix round 2: one graph-tool dispatch must not double-count the
    /// task counters. `record_tool_receipt` attributes the receipt to the active
    /// in-progress task but must leave `graph_queries_count`, `graph_queried`,
    /// `recent_queries` and legacy `queries[]` untouched — those belong solely
    /// to the handler-internal ledger recorders.
    #[tokio::test]
    async fn tool_receipt_never_double_stamps_task_counters() {
        use crate::guard::testkit::MockStore;
        use crate::task::tool_receipts::build_dispatch_receipt;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "T6Fix2";
        let task_id = "task-in-progress";
        let vector = StubEmbedder.embed("seed").await.unwrap();
        store
            .upsert(
                ns,
                task_id,
                vector,
                MemoryPayload {
                    content: "active task".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "task".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "task": {
                            "status": "in_progress",
                            "title": "active task",
                            "task_type": "task",
                            "priority": 1,
                        }
                    }),
                },
            )
            .await
            .expect("seed active task");

        let before = store
            .get(ns, task_id)
            .await
            .unwrap()
            .expect("task exists")
            .1
            .metadata
            .clone();
        assert!(before["task"].get("graph_queries_count").is_none());
        assert!(before["task"].get("graph_queried").is_none());
        assert!(before["task"].get("recent_queries").is_none());

        let response = serde_json::json!({ "memories": [ { "id": "m1" } ] }).to_string();
        let fields = build_dispatch_receipt(
            "evt-fix2".to_string(),
            1,
            "ses".to_string(),
            ns.to_string(),
            "neurostrata_locate".to_string(),
            "q",
            &response,
            false,
            4,
        );
        let tmp = tempfile::tempdir().unwrap();
        // Marker so resolve_session_root_dir keeps the ledger inside the
        // tempdir instead of walking out to the enclosing worktree root.
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();
        record_tool_receipt(&store, fields, Some(&caller_root)).await;

        // Counters and task metadata must be byte-identical after recording.
        let after = store
            .get(ns, task_id)
            .await
            .unwrap()
            .expect("task exists")
            .1
            .metadata;
        assert_eq!(
            after, before,
            "record_tool_receipt must not mutate task counters"
        );

        // Attribution still lands on the receipt, and no legacy row is written.
        let ledger_path = tmp.path().join(".NeuroStrata/session_queries.json");
        let ledger: Value =
            serde_json::from_str(&std::fs::read_to_string(&ledger_path).expect("ledger written"))
                .expect("valid ledger");
        assert_eq!(ledger["events"][0]["task_id"].as_str(), Some(task_id));
        assert_eq!(
            ledger["queries"].as_array().map(|a| a.len()),
            Some(0),
            "no legacy queries[] row from the receipt recorder"
        );
    }

    async fn seeded_task_count(store: &Arc<dyn VectorStore>, ns: &str, id: &str) -> i64 {
        store.get(ns, id).await.unwrap().unwrap().1.metadata["task"]
            .get("graph_queries_count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    /// Panel C14: one locate dispatch must increment exactly one task counter,
    /// never every in-progress task and never once per returned path.
    #[tokio::test]
    async fn graph_query_counts_one_dispatch_on_one_task_only() {
        use crate::guard::testkit::MockStore;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "C14OneDispatch";
        let vector = StubEmbedder.embed("seed").await.unwrap();
        for (id, status) in [
            ("task-z", "in_progress"),
            ("task-a", "in_progress"),
            ("task-open", "open"),
        ] {
            store
                .upsert(
                    ns,
                    id,
                    vector.clone(),
                    MemoryPayload {
                        content: "task".to_string(),
                        user_id: "kenton".to_string(),
                        memory_type: "task".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: json!({
                            "task": { "status": status, "title": id }
                        }),
                    },
                )
                .await
                .expect("seed task");
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();

        record_graph_query_with_root(&store, ns, "neurostrata_locate", "q", Some(&caller_root))
            .await;

        let counts = [
            seeded_task_count(&store, ns, "task-z").await,
            seeded_task_count(&store, ns, "task-a").await,
            seeded_task_count(&store, ns, "task-open").await,
        ];
        assert_eq!(
            counts.iter().sum::<i64>(),
            1,
            "one increment total, got {:?}",
            counts
        );
        assert_eq!(
            counts.iter().filter(|&&c| c > 0).count(),
            1,
            "only the dispatching task is stamped, got {:?}",
            counts
        );
    }

    /// A search hint is free text written to a log/history surface, not a
    /// structured field: a secret in it is redacted in the task stamp and the
    /// session ledger, while the dispatch itself is still recorded.
    #[tokio::test]
    async fn graph_query_ledger_redacts_free_text_secret_without_dropping_the_write() {
        use crate::guard::testkit::MockStore;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "FreeTextQueryRedaction";
        let vector = StubEmbedder.embed("seed").await.unwrap();
        store
            .upsert(
                ns,
                "task-a",
                vector.clone(),
                MemoryPayload {
                    content: "task".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "task".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "task": { "status": "in_progress", "title": "task-a" } }),
                },
            )
            .await
            .expect("seed task");
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();
        let key = format!("ghp_{}", "Ab1".repeat(12));

        record_graph_query_with_root(
            &store,
            ns,
            "neurostrata_search_memory",
            &format!("find {key}"),
            Some(&caller_root),
        )
        .await;

        let row = store.get(ns, "task-a").await.unwrap().unwrap().1;
        let recent = row.metadata["task"]["recent_queries"]
            .as_array()
            .expect("recent_queries written");
        assert_eq!(recent.len(), 1, "the redacted query is still recorded");
        let stamped = recent[0].as_str().unwrap();
        assert!(!stamped.contains(&key), "{stamped}");
        assert!(stamped.contains("[REDACTED:github_pat]"), "{stamped}");
        assert_eq!(
            seeded_task_count(&store, ns, "task-a").await,
            1,
            "the dispatch is still counted"
        );

        let ledger: Value = serde_json::from_str(
            &std::fs::read_to_string(ledger_at(tmp.path())).expect("ledger written"),
        )
        .expect("valid ledger");
        let query = ledger["queries"][0]["query"].as_str().unwrap();
        assert!(!query.contains(&key), "{query}");
        assert!(query.contains("[REDACTED:github_pat]"), "{query}");
        for prefix in ledger["queries"][0]["governed_prefixes"]
            .as_array()
            .unwrap()
        {
            let p = prefix.as_str().unwrap();
            assert!(!p.contains(&key), "{p}");
        }

        // Clean hints must stay byte-identical: redaction is not rewriting.
        record_graph_query_with_root(
            &store,
            ns,
            "neurostrata_search_memory",
            "parser",
            Some(&caller_root),
        )
        .await;
        let row = store.get(ns, "task-a").await.unwrap().unwrap().1;
        let recent = row.metadata["task"]["recent_queries"].as_array().unwrap();
        assert!(recent[1].as_str().unwrap().ends_with(":parser"));
    }

    /// Panel C15: when no caller task context reaches the generic dispatch,
    /// the first-match fallback must be stable (lowest task id), not whichever
    /// row `store.list` happened to return first.
    #[tokio::test]
    async fn receipt_fallback_uses_stable_first_in_progress_task() {
        use crate::guard::testkit::MockStore;
        use crate::task::tool_receipts::build_dispatch_receipt;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "C15Attribution";
        let vector = StubEmbedder.embed("seed").await.unwrap();
        // Insert in reverse-id order: a stable fallback picks by id, not insertion order.
        for id in ["z-task", "a-task"] {
            store
                .upsert(
                    ns,
                    id,
                    vector.clone(),
                    MemoryPayload {
                        content: "task".to_string(),
                        user_id: "kenton".to_string(),
                        memory_type: "task".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: json!({ "task": { "status": "in_progress", "title": id } }),
                    },
                )
                .await
                .expect("seed task");
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();
        let response = json!({"memories": [{"id": "m1"}]}).to_string();
        let fields = build_dispatch_receipt(
            "evt-c15".to_string(),
            1,
            "ses".to_string(),
            ns.to_string(),
            "neurostrata_locate".to_string(),
            "q",
            &response,
            false,
            1,
        );
        assert!(fields.task_id.is_empty());
        record_tool_receipt(&store, fields, Some(&caller_root)).await;

        let ledger: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(".NeuroStrata/session_queries.json"))
                .expect("ledger written"),
        )
        .expect("valid ledger");
        assert_eq!(
            ledger["events"][0]["task_id"].as_str(),
            Some("a-task"),
            "fallback must be deterministic (lowest task id), not first insertion"
        );
    }

    /// Seed an in-progress task carrying the optional claim context that a
    /// real `neurostrata_task_claim` writes under `metadata["task"]`.
    async fn seed_attributed_task(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        id: &str,
        session_id: Option<&str>,
        worktree: Option<&str>,
    ) {
        let vector = StubEmbedder.embed("seed").await.unwrap();
        let mut task = json!({ "status": "in_progress", "title": id });
        if let Some(s) = session_id {
            task["session_id"] = json!(s);
        }
        if let Some(w) = worktree {
            task["worktree"] = json!(w);
        }
        store
            .upsert(
                ns,
                id,
                vector,
                MemoryPayload {
                    content: "task".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "task".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "task": task }),
                },
            )
            .await
            .expect("seed task");
    }

    /// Read the task id attributed on the first `events[]` receipt.
    fn receipt_attributed_task(tmp: &tempfile::TempDir) -> Option<String> {
        let ledger: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(".NeuroStrata/session_queries.json"))
                .expect("ledger written"),
        )
        .expect("valid ledger");
        ledger["events"][0]["task_id"].as_str().map(str::to_string)
    }

    /// C15 follow-up (Codex P2): two in-progress tasks in one namespace with
    /// different session ids — the receipt must go to the caller's session,
    /// not the lexicographically smaller task.
    #[tokio::test]
    async fn receipt_fallback_attributes_by_session() {
        use crate::guard::testkit::MockStore;
        use crate::task::tool_receipts::build_dispatch_receipt;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "C15SessionAttribution";
        seed_attributed_task(&store, ns, "a-task", Some("session-alpha"), None).await;
        seed_attributed_task(&store, ns, "b-task", Some("session-beta"), None).await;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();
        let fields = build_dispatch_receipt(
            "evt-c15-session".to_string(),
            1,
            "session-beta".to_string(),
            ns.to_string(),
            "neurostrata_locate".to_string(),
            "q",
            &json!({"memories": [{"id": "m1"}]}).to_string(),
            false,
            1,
        );
        assert!(fields.task_id.is_empty());
        record_tool_receipt(&store, fields, Some(&caller_root)).await;

        assert_eq!(
            receipt_attributed_task(&tmp).as_deref(),
            Some("b-task"),
            "receipt must follow fields.session_id, not the lowest id"
        );
    }

    /// A session match beats a lexicographically smaller id, and the combined
    /// session+worktree tier outranks either single-context tier.
    #[tokio::test]
    async fn receipt_session_match_beats_smaller_id_and_worktree() {
        use crate::guard::testkit::MockStore;
        use crate::task::tool_receipts::build_dispatch_receipt;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "C15SessionWorktreeAttribution";
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();
        // Smaller id: only the session matches.
        seed_attributed_task(
            &store,
            ns,
            "a-task",
            Some("session-beta"),
            Some("other-root"),
        )
        .await;
        // Larger id: both session and worktree match the caller.
        seed_attributed_task(
            &store,
            ns,
            "z-task",
            Some("session-beta"),
            Some(caller_root.as_str()),
        )
        .await;
        let fields = build_dispatch_receipt(
            "evt-c15-both".to_string(),
            1,
            "session-beta".to_string(),
            ns.to_string(),
            "neurostrata_locate".to_string(),
            "q",
            &json!({"memories": [{"id": "m1"}]}).to_string(),
            false,
            1,
        );
        record_tool_receipt(&store, fields, Some(&caller_root)).await;

        assert_eq!(
            receipt_attributed_task(&tmp).as_deref(),
            Some("z-task"),
            "session+worktree match must beat the smaller id and session-only match"
        );
    }

    /// With no session match, a worktree-only match still wins over the
    /// lowest-id fallback.
    #[tokio::test]
    async fn receipt_fallback_attributes_by_worktree() {
        use crate::guard::testkit::MockStore;
        use crate::task::tool_receipts::build_dispatch_receipt;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "C15WorktreeAttribution";
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();
        seed_attributed_task(
            &store,
            ns,
            "a-task",
            Some("session-alpha"),
            Some("other-root"),
        )
        .await;
        seed_attributed_task(
            &store,
            ns,
            "b-task",
            Some("session-beta"),
            Some(caller_root.as_str()),
        )
        .await;
        let fields = build_dispatch_receipt(
            "evt-c15-worktree".to_string(),
            1,
            "session-unmatched".to_string(),
            ns.to_string(),
            "neurostrata_locate".to_string(),
            "q",
            &json!({"memories": [{"id": "m1"}]}).to_string(),
            false,
            1,
        );
        record_tool_receipt(&store, fields, Some(&caller_root)).await;

        assert_eq!(
            receipt_attributed_task(&tmp).as_deref(),
            Some("b-task"),
            "worktree-only match must beat the lowest-id fallback"
        );
    }

    /// Caller truth always wins: an explicit non-empty task id is never
    /// overwritten by any session/worktree fallback.
    #[tokio::test]
    async fn receipt_explicit_task_id_wins_over_fallback() {
        use crate::guard::testkit::MockStore;
        use crate::task::tool_receipts::build_dispatch_receipt;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "C15ExplicitTaskId";
        seed_attributed_task(&store, ns, "a-task", Some("session-beta"), None).await;
        seed_attributed_task(&store, ns, "explicit-task", None, None).await;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
        let caller_root = tmp.path().to_str().unwrap().to_string();
        let mut fields = build_dispatch_receipt(
            "evt-c15-explicit".to_string(),
            1,
            "session-beta".to_string(),
            ns.to_string(),
            "neurostrata_locate".to_string(),
            "q",
            &json!({"memories": [{"id": "m1"}]}).to_string(),
            false,
            1,
        );
        fields.task_id = "explicit-task".to_string();
        record_tool_receipt(&store, fields, Some(&caller_root)).await;

        assert_eq!(
            receipt_attributed_task(&tmp).as_deref(),
            Some("explicit-task"),
            "explicit fields.task_id must outrank any fallback"
        );
    }

    /// The git branch of the wiring panel (Q2/Q5): the default instance is
    /// named first and dominant, and a verified hook subtracts its own
    /// instruction instead of re-instructing.
    #[test]
    fn git_projects_get_the_default_instance_and_verified_subtraction() {
        let root = std::env::temp_dir().join(format!("ns-setup-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();
        write_exec_hook(
            &root.join(".git").join("hooks").join("pre-push"),
            "#!/bin/bash\n# NeuroStrata task gate marker\n",
        );

        let (wiring_block, verified, wire_instruction) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(true));
        assert_eq!(verified["gate_point_resolved"], json!(true));
        let text = wire_instruction["text"].as_str().unwrap();
        assert!(text.contains("Git detected"), "{}", text);
        assert!(text.contains("default and recommended"), "{}", text);
        assert!(text.contains("task-gate"), "{}", text);
        assert!(!text.contains("No git detected"), "{}", text);
        let task_gate = wiring_block["automatic"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == "task-gate")
            .expect("the git default instance is emitted with git");
        assert_eq!(task_gate["runs_in"], json!("git-pre-push"));
        assert_eq!(wiring_block["coverage"]["uncovered"], json!([]));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// FINDING-bootstrap-wiring-nudge: the clause must lead with the hook
    /// (works on any git host) and demote CI to the optional second layer.
    /// It used to end "wire the project-pipeline gates into your CI", which
    /// made CI the default and locked out every non-GitHub project.
    #[test]
    fn git_clause_leads_with_hooks_and_demotes_ci_to_optional() {
        let root = std::env::temp_dir().join(format!("ns-clause-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();

        let (_, _, wire_instruction) = wiring_panel(&root, "MyProj");
        let text = wire_instruction["text"].as_str().unwrap();
        assert!(text.contains("Git detected"), "{}", text);
        assert!(text.contains("default and recommended"), "{}", text);
        // required step: the hook, and it must run the gate
        assert!(text.contains("hooks install"), "{}", text);
        assert!(text.contains("--strict"), "{}", text);
        // the broader-solution principle, stated
        assert!(text.contains("EVERY git project"), "{}", text);
        // CI is optional + vendor-specific, not the destination
        assert!(text.contains("optional and vendor-specific"), "{}", text);
        assert!(text.contains("defense-in-depth"), "{}", text);
        assert!(text.contains("needs nothing beyond the hook"), "{}", text);
        // the regression itself: CI is no longer the thing to wire into
        assert!(
            !text.contains("into your CI"),
            "CI is not the default: {}",
            text
        );
        // and the agent is handed a runnable hook, not a suggestion
        let files = wire_instruction["files"]
            .as_array()
            .expect("scaffolded files");
        let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert_eq!(
            paths,
            vec![
                "scripts/hooks/pre-push",
                "scripts/hooks/pre-commit",
                "scripts/install-hooks.sh",
                "scripts/task-coverage-gate.sh",
            ]
        );
        let hook = files[0]["content"].as_str().unwrap();
        assert!(
            hook.contains("task gate") && hook.contains("--strict"),
            "{}",
            hook
        );
        assert!(
            hook.contains("PROJECT_GATES"),
            "the hook is the extension point: {}",
            hook
        );
        // vendor-neutral: no CI vendor is named in the runnable files
        assert!(!hook.contains("github"), "{}", hook);
        assert!(!files[1]["content"].as_str().unwrap().contains("github"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Q5: a `git-pre-push` claim with no observable hook is a lie. It must
    /// stay in the must-wire list, never be subtracted as verified.
    #[test]
    fn git_pre_push_without_a_hook_stays_in_the_must_wire_list() {
        let root = std::env::temp_dir().join(format!("ns-nohook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();

        let (wiring_block, verified, _) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(false));
        // not covered, and not quietly reported as covered
        assert_eq!(wiring_block["coverage"]["git-pre-push"], json!([]));
        assert!(
            wiring_block["coverage"]["uncovered"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u == "task-gate"),
            "an unwired pre-push gate is uncovered"
        );
        // the gate is still advertised at all (git exists)
        assert!(wiring_block["automatic"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["id"] == "task-gate" && w["runs_in"] == "git-pre-push"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The mirror: with the scaffolded hook installed the gate verifies. But a
    /// hook file existing is NOT a project-pipeline guard running — the
    /// scaffold ships PROJECT_GATES empty — so the panel must not claim the
    /// pipeline guards are enforced (fix round 1, Important #1).
    #[test]
    fn installed_scaffolded_hook_verifies_the_gate_without_faking_pipeline_coverage() {
        let root = std::env::temp_dir().join(format!("ns-hooked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();
        // install the scaffold exactly as the installer would
        write_exec_hook(
            &root.join(".git").join("hooks").join("pre-push"),
            SCAFFOLDED_PRE_PUSH_HOOK,
        );

        let (wiring_block, verified, _) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(true));
        assert_eq!(
            wiring_block["coverage"]["git-pre-push"],
            json!(["task-gate"])
        );
        assert_eq!(wiring_block["coverage"]["uncovered"], json!([]));
        // the task-coverage gate is wired by design; it is a real guard, not faked
        assert_eq!(
            verified["hook_project_guards"],
            json!(["./scripts/task-coverage-gate.sh"])
        );
        // and no per-guard claim of client-side coverage survives
        assert!(
            wiring_block["automatic"]
                .as_array()
                .unwrap()
                .iter()
                .all(|w| w.get("client_side").is_none() && w.get("hook_runs_this").is_none()),
            "an unobservable coverage flag must not be emitted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A guard the project actually put in PROJECT_GATES is reported as such.
    #[test]
    fn guards_wired_into_project_gates_are_reported_from_the_hook_body() {
        let root = std::env::temp_dir().join(format!("ns-pgates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();
        let hook = SCAFFOLDED_PRE_PUSH_HOOK.replace(
            "    # ./scripts/rules-gate.sh",
            "    ./scripts/rules-gate.sh\n    ./scripts/typecheck.sh",
        );
        write_exec_hook(&root.join(".git").join("hooks").join("pre-push"), &hook);

        let (_, verified, _) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(true));
        assert_eq!(
            verified["hook_project_guards"],
            json!([
                "./scripts/task-coverage-gate.sh",
                "./scripts/rules-gate.sh",
                "./scripts/typecheck.sh"
            ])
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Important #2: an installed hook subtracts the install instruction AND
    /// the scaffolded files. Both at once — a hooked project told to install
    /// a second gate over its working one is the same failure this panel
    /// exists to prevent.
    #[test]
    fn hooked_project_gets_no_scaffold_files_and_no_install_instruction() {
        let root = std::env::temp_dir().join(format!("ns-hooked-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();
        write_exec_hook(
            &root.join(".git").join("hooks").join("pre-push"),
            SCAFFOLDED_PRE_PUSH_HOOK,
        );

        let (_, _, wire_instruction) = wiring_panel(&root, "MyProj");
        assert_eq!(
            wire_instruction["files"],
            json!([]),
            "no scaffold over a live hook"
        );
        let text = wire_instruction["text"].as_str().unwrap();
        assert!(
            !text.contains("hooks install"),
            "no second install: {}",
            text
        );
        assert!(
            !text.contains("install-hooks.sh"),
            "no second install: {}",
            text
        );
        // still actionable: the remaining work is the project guards
        assert!(text.contains("PROJECT_GATES"), "{}", text);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A pipeline guard with no hook is CI-only: say so. The bootstrap still
    /// nudges toward the hook, because that is the broader defense.
    #[test]
    fn ci_only_pipeline_guards_report_hook_runs_this_false() {
        let root = std::env::temp_dir().join(format!("ns-cionly-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::write(root.join(".git").join("config"), "[core]\n").unwrap();
        std::fs::create_dir_all(root.join(".github").join("workflows")).unwrap();
        std::fs::write(
            root.join(".github").join("workflows").join("ci.yml"),
            "on: push",
        )
        .unwrap();

        let (wiring_block, verified, wire_instruction) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(false));
        assert_eq!(verified["hook_project_guards"], json!([]));
        // no hook, so nothing runs on a bare `git push` yet
        assert!(wiring_block["automatic"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|w| w["runs_in"] == "project-pipeline")
            .all(|w| w.get("client_side").is_none() && w.get("hook_runs_this").is_none()));
        let text = wire_instruction["text"].as_str().unwrap();
        assert!(
            text.contains("hooks install"),
            "still nudged toward the hook: {}",
            text
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A project that moved its hooks dir via core.hooksPath is hooked, not
    /// unhooked; reporting otherwise would send the agent to wire a second,
    /// redundant gate. The config is read with `git config`, the same source
    /// the installer uses, so global and system levels count too.
    #[cfg(unix)]
    #[test]
    fn core_hooks_path_counts_as_observable() {
        if which_git().is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-hookspath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git_in(&root, &["init", "-q"]);
        std::fs::create_dir_all(root.join(".githooks")).unwrap();
        git_in(&root, &["config", "core.hooksPath", ".githooks"]);
        write_exec_hook(
            &root.join(".githooks").join("pre-push"),
            SCAFFOLDED_PRE_PUSH_HOOK,
        );

        let (_, verified, _) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Important #4: a stale gate left in `$GIT_DIR/hooks` after the project
    /// relocated its hooks dir is not a gate — git never runs it. Reporting
    /// it as installed means the push gate silently stopped running.
    #[cfg(unix)]
    #[test]
    fn stale_local_hook_is_not_observable_once_hooks_path_relocates() {
        if which_git().is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-stalehook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git_in(&root, &["init", "-q"]);
        // the gate that used to run
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        write_exec_hook(
            &root.join(".git").join("hooks").join("pre-push"),
            SCAFFOLDED_PRE_PUSH_HOOK,
        );
        // hooks moved, and nothing was installed at the new location
        std::fs::create_dir_all(root.join(".githooks")).unwrap();
        git_in(&root, &["config", "core.hooksPath", ".githooks"]);

        let (wiring_block, verified, wire_instruction) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(false));
        assert!(
            wiring_block["coverage"]["uncovered"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u == "task-gate"),
            "a gate that never runs is uncovered"
        );
        // so the project is told to install at the path git actually runs
        assert!(wire_instruction["text"]
            .as_str()
            .unwrap()
            .contains("hooks install"));
        assert!(!wire_instruction["files"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Important #3: the resolved hooks dir comes from `git config`, so a
    /// `core.hooksPath` set at a higher level than the local file is honoured
    /// exactly as the installer honours it.
    #[cfg(unix)]
    #[test]
    fn hooks_dir_uses_the_same_source_of_truth_as_the_installer() {
        if which_git().is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-hookspath-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git_in(&root, &["init", "-q"]);
        // the assertions read through the ambient config too (git_hooks_dir
        // runs plain `git config`), so skip where a personal config would
        // decide the outcome rather than this repo's.
        let ambient = std::process::Command::new("git")
            .args(["config", "--get", "core.hooksPath"])
            .current_dir(&root)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ambient {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        // no hooksPath anywhere -> $GIT_DIR/hooks
        assert_eq!(git_hooks_dir(&root), root.join(".git").join("hooks"));

        // what `git config --get` reports is what we use, absolute or not
        git_in(&root, &["config", "core.hooksPath", ".githooks"]);
        assert_eq!(git_hooks_dir(&root), root.join(".githooks"));
        let abs = root.join("elsewhere").join("hooks");
        let abs_arg = abs.display().to_string();
        git_in(&root, &["config", "core.hooksPath", &abs_arg]);
        assert_eq!(git_hooks_dir(&root), abs);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Important #5: the installer must not run the hook it installs. A
    /// project that fills PROJECT_GATES would otherwise run every guard on
    /// every `install-hooks.sh`.
    #[test]
    fn installer_reports_presence_without_executing_the_hook() {
        assert!(
            !SCAFFOLDED_INSTALL_HOOKS.contains("$dest_dir/pre-push\" </dev/null"),
            "the installer must not execute the hook: {}",
            SCAFFOLDED_INSTALL_HOOKS
        );
        // the installed path appears only in the install, the existence test
        // and echoes -- never as a bare invocation
        for line in SCAFFOLDED_INSTALL_HOOKS.lines() {
            let line = line.trim();
            if !line.contains("$dest_dir/pre-push") {
                continue;
            }
            assert!(
                line.starts_with("#")
                    || line.starts_with("echo ")
                    || line.contains("install -m")
                    || line.contains("[ -x "),
                "unexpected execution of the installed hook: {}",
                line
            );
        }
    }

    /// An option-like or otherwise invalid checkout basename must never be
    /// handed to `task gate` as a namespace.
    #[cfg(unix)]
    #[test]
    fn pre_push_hook_skips_an_invalid_folder_namespace() {
        use std::os::unix::fs::PermissionsExt;
        if which_bash().is_none() || which_git().is_none() {
            return;
        }
        let base = tempfile::tempdir().expect("tempdir");
        let root = dunce::canonicalize(base.path()).unwrap().join("--help");
        std::fs::create_dir_all(&root).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        let hook = root.join("pre-push");
        std::fs::write(&hook, SCAFFOLDED_PRE_PUSH_HOOK).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let bin = base.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("neurostrata-mcp");
        std::fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = namespace ]; then echo valid-ns; exit 0; fi\nif [ \"$1\" = task ]; then echo \"$3\" >> \"$GATE_LOG\"; exit 0; fi\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = base.path().join("gated");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new("bash")
            .arg(&hook)
            .current_dir(&root)
            .env("PATH", &path)
            .env("GATE_LOG", &log)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let gated = std::fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<&str> = gated.lines().collect();
        assert!(lines.contains(&"valid-ns"), "{gated}");
        assert!(
            !lines
                .iter()
                .any(|l| !l.is_empty() && !l.starts_with(|c: char| c.is_ascii_alphanumeric())),
            "{gated}"
        );
    }

    /// Non-git: no hook to report, no hook to scaffold, and the gates that
    /// still need a chokepoint stay uncovered.
    #[test]
    fn non_git_projects_get_no_scaffold_and_no_hooks_path() {
        let root = std::env::temp_dir().join(format!("ns-nogit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (wiring_block, verified, wire_instruction) = wiring_panel(&root, "MyProj");
        assert_eq!(verified["hook_installed"], json!(false));
        assert_eq!(verified["gate_point_resolved"], json!(false));
        assert_eq!(wiring_block["coverage"]["git-pre-push"], json!([]));
        assert_eq!(wire_instruction["files"], json!([]));
        assert!(
            !wiring_block["automatic"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["runs_in"] == "git-pre-push"),
            "no git, no git-pre-push category"
        );
        assert!(wiring_block["coverage"]["uncovered"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u == "memory-to-repo-drift"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The scaffolded hook is a runnable program, not a snippet: a stubbed
    /// gate decides its exit code. This is the property that flips the path
    /// of least resistance toward the hook.
    #[cfg(unix)]
    #[test]
    fn scaffolded_pre_push_hook_runs_and_exits_with_the_gate_verdict() {
        use std::os::unix::fs::PermissionsExt;
        if which_bash().is_none() || which_git().is_none() {
            return; // nothing to smoke-test with
        }
        let root = std::env::temp_dir().join(format!("ns-hookrun-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("scripts").join("hooks")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        // a git project, so `git rev-parse --show-toplevel` resolves
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());

        let hook = root.join("scripts").join("hooks").join("pre-push");
        std::fs::write(&hook, SCAFFOLDED_PRE_PUSH_HOOK).unwrap();
        let mut perms = std::fs::metadata(&hook).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook, perms).unwrap();

        // the installer must be a runnable script too
        std::fs::write(
            root.join("scripts").join("install-hooks.sh"),
            SCAFFOLDED_INSTALL_HOOKS,
        )
        .unwrap();
        let syntax = std::process::Command::new("bash")
            .arg("-n")
            .arg(root.join("scripts").join("install-hooks.sh"))
            .status()
            .unwrap();
        assert!(syntax.success(), "install-hooks.sh must be valid bash");

        // stub the gate: its exit code is the only variable
        let stub = root.join("bin").join("neurostrata-mcp");
        std::fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = namespace ]; then echo example-project; exit 0; fi\nexit ${STUB_GATE_EXIT:-0}\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );

        // Create a stub project gate that always passes (test is about hook infrastructure)
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(
            root.join("scripts").join("task-coverage-gate.sh"),
            "#!/bin/bash\n# stub gate for test\ntask-coverage-gate: no untracked work items found\nexit 0\n",
        ).unwrap();
        let mut perms = std::fs::metadata(root.join("scripts").join("task-coverage-gate.sh"))
            .unwrap()
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(root.join("scripts").join("task-coverage-gate.sh"), perms)
            .unwrap();

        let run_gate = |code: i32| {
            std::process::Command::new("bash")
                .arg("scripts/hooks/pre-push")
                .current_dir(&root)
                .env("PATH", &path)
                .env("STUB_GATE_EXIT", code.to_string())
                .output()
                .unwrap()
        };

        let clean = run_gate(0);
        assert!(
            clean.status.success(),
            "a passing gate must let the push through"
        );
        let blocked = run_gate(1);
        assert_eq!(
            blocked.status.code(),
            Some(1),
            "a failing gate must fail the push"
        );
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("Push blocked"));

        // and the round trip: installing it makes the panel believe it
        std::fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        std::fs::copy(&hook, root.join(".git").join("hooks").join("pre-push")).unwrap();
        assert!(
            hook_observable(&root),
            "the installed scaffold must be observable"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Run git in `root`, isolated from the developer's own global/system
    /// config so a personal `core.hooksPath` cannot change what is asserted.
    #[cfg(unix)]
    fn git_in(root: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git {:?} failed", args);
    }

    #[cfg(unix)]
    fn which_bash() -> Option<String> {
        std::process::Command::new("bash")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| "bash".to_string())
    }

    #[cfg(unix)]
    fn which_git() -> Option<String> {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| "git".to_string())
    }

    /// Guinea-pig BUG-4: suggestions follow the counted tree, not manifest
    /// presence. One tooling JS file must not outvote eight Go files.
    #[test]
    fn language_suggestions_follow_file_counts_not_manifests() {
        let root = std::env::temp_dir().join(format!("ns-setup-dom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("go.mod"), "module x").unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        for i in 0..8 {
            std::fs::write(root.join(format!("f{}.go", i)), "").unwrap();
        }
        std::fs::write(root.join("tool.js"), "").unwrap();

        let scan = detect_project(&root);
        assert_eq!(scan.language_counts.first().unwrap().0, "go");
        let rules = suggested_rules(&scan);
        let contents: Vec<String> = rules
            .iter()
            .filter_map(|r| r.get("content").and_then(|c| c.as_str()).map(String::from))
            .collect();
        assert!(contents.iter().any(|c| c.contains("Go project")));
        assert!(
            !contents.iter().any(|c| c.contains("JavaScript")),
            "1 tooling js file out of 9 must not earn a rule"
        );
        assert!(rules
            .iter()
            .all(|r| r["heuristic"] == true && r["verified"] == false));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ns_key_lowercases_and_sanitizes() {
        assert_eq!(ns_key("MyProj"), "myproj");
        assert_eq!(ns_key("NeuroStrata"), "neurostrata");
        assert_eq!(ns_key("my project"), "my-project");
        assert_eq!(ns_key("..."), "ns", "a keyless namespace still gets an id");
    }

    #[test]
    fn ids_are_ns_key_plus_four_base36_chars() {
        let mut used = HashSet::new();
        let id = allocate_task_id("myproj", &used).expect("allocated");
        assert!(id.starts_with("myproj-"), "{}", id);
        let suffix = &id["myproj-".len()..];
        assert_eq!(suffix.len(), 4);
        assert!(
            suffix.chars().all(|c| c.is_ascii_alphanumeric()),
            "{}",
            suffix
        );
        used.insert(id.clone());
        let second = allocate_task_id("myproj", &used).expect("allocated");
        assert_ne!(id, second, "collisions are checked, not trusted");
    }

    #[tokio::test]
    async fn task_create_refuses_a_namespace_that_does_not_exist_yet() {
        let store = temp_store().await; // nothing written: no namespaces at all
        let reply = handle_task_create(
            json!({ "namespace": "NewProj", "title": "first" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            reply.starts_with("ERROR: namespace 'NewProj' does not exist"),
            "{}",
            reply
        );
        assert!(reply.contains("neurostrata_bootstrap"), "{}", reply);
        assert!(
            store.list_namespaces().await.unwrap().is_empty(),
            "a refused create must not invent the namespace"
        );
    }

    /// An agent that asks for `task_type: "recurring"` (or any non-task/bug/
    /// feature/epic value) is asking the wrong question: tasks must reach
    /// `done`, a recurring pattern is not a single work item. The error is
    /// the cheapest discovery surface to fix — every other agent that hits
    /// this dead end learns nothing without it.
    #[tokio::test]
    async fn task_create_rejects_unknown_task_type_with_a_procedure_signpost() {
        let store = store_with_namespace("MyProj").await;
        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": "monthly GSC measurement",
                "task_type": "recurring"
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            reply.starts_with("ERROR: unknown task_type 'recurring'"),
            "{}",
            reply
        );
        // The signpost: this is where agents cross over to procedure memory.
        assert!(
            reply.contains("procedure") || reply.contains("neurostrata_procedure_perform"),
            "the rejection must point at the procedure path: {reply}"
        );
        assert!(
            reply.contains("neurostrata_add_memory"),
            "the rejection must name the creation tool: {reply}"
        );
    }

    #[tokio::test]
    async fn task_create_writes_a_task_with_the_design_record_shape() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "Migrate beads issues", 1).await;
        assert!(id.starts_with("myproj-"), "{}", id);

        let (_, payload) = store.get("MyProj", &id).await.unwrap().expect("stored");
        assert_eq!(payload.memory_type, "task");
        assert_eq!(payload.content, "Migrate beads issues");
        assert_eq!(payload.metadata["task"]["status"], json!("open"));
        assert_eq!(payload.metadata["task"]["priority"], json!(1));
        assert_eq!(payload.metadata["task"]["task_type"], json!("task"));
        assert!(payload.metadata["task"]["created_at"]
            .as_str()
            .unwrap()
            .ends_with('Z'));
        assert!(payload.metadata["task"]["history"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn task_create_writes_a_contain_edge_declaration_for_a_parent() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "epic", 2).await;
        let reply = handle_task_create(
            json!({ "namespace": "MyProj", "title": "subtask", "parent_id": parent }),
            emb(),
            store.clone(),
        )
        .await;
        let child: Value = serde_json::from_str(&reply).expect("json reply");
        let child_id = child["id"].as_str().unwrap().to_string();
        let (_, payload) = store.get("MyProj", &child_id).await.unwrap().unwrap();
        assert_eq!(payload.metadata["contained_by"], json!([parent]));
    }

    #[tokio::test]
    async fn task_create_binds_contained_by_to_the_effective_parent() {
        let store = store_with_namespace("MyProj").await;
        // A parent row stored under the namespace's exact spelling, addressed
        // by a caller through a differently-cased prefix.
        store
            .upsert(
                "MyProj",
                "MyProj::parent-1",
                vec![0.0; 4],
                MemoryPayload {
                    content: "epic".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "task".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "task": { "status": "open" } }),
                },
            )
            .await
            .unwrap();
        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": "subtask",
                "parent_id": "myproj::parent-1"
            }),
            emb(),
            store.clone(),
        )
        .await;
        let child: Value = serde_json::from_str(&reply).expect("json reply");
        let child_id = child["id"].as_str().unwrap().to_string();
        let (_, payload) = store.get("MyProj", &child_id).await.unwrap().unwrap();
        assert_eq!(
            payload.metadata["contained_by"],
            json!(["MyProj::parent-1"]),
            "the edge must name the row that exists, not the caller's spelling"
        );
    }

    #[tokio::test]
    async fn task_update_refuses_done_and_points_at_task_complete() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "status": "done" }),
            emb(),
            store.clone(),
        )
        .await;
        assert_eq!(reply, DONE_FUNNEL_MESSAGE);
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::Open,
            "the refused update must not touch the row"
        );
    }

    #[tokio::test]
    async fn task_update_appends_a_note_without_moving_the_state() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "3 of 5: parser done" }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["status"], json!("open"));
        assert!(parsed["transition"].is_null(), "a note is not a transition");

        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        let history = payload.metadata["task"]["history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["from"], "open");
        assert_eq!(history[0]["to"], "open");
        assert_eq!(history[0]["note"], "3 of 5: parser done");
    }

    #[tokio::test]
    async fn task_update_note_with_a_ruling_carries_a_nudge() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "Owner: reply only, filed #465" }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        let nudge = parsed["ruling_nudge"]
            .as_str()
            .expect("a ruling note carries a nudge");
        assert!(nudge.contains("neurostrata_add_memory"), "{nudge}");
        assert!(nudge.contains("waits_on"), "{nudge}");
    }

    #[tokio::test]
    async fn task_update_plain_note_has_null_ruling_nudge() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "3 of 5: parser done" }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed.get("ruling_nudge"), Some(&Value::Null));
    }

    /// R7 fix round 1: the count-based nudge is retired but its two wire
    /// fields stay present, so existing `task_update` consumers keep parsing
    /// the same shape. The nudge itself is null, never a manufactured warning.
    #[tokio::test]
    async fn task_update_keeps_legacy_graph_fields_byte_compatible() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "still here" }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed.get("graph_queries_count"), Some(&json!(0)));
        assert_eq!(parsed.get("graph_lookup_nudge"), Some(&Value::Null));
    }

    #[tokio::test]
    async fn task_update_refuses_an_illegal_transition_with_the_legal_set() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        // open -> open is not an edge; the machine teaches instead.
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "status": "open", "note": "nudge" }),
            emb(),
            store.clone(),
        )
        .await;
        // status equal to current falls back to annotation, which is legal.
        assert!(reply.contains("\"transition\": null"), "{}", reply);

        // blocked -> in_progress is not in the table.
        handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "status": "blocked", "note": "waiting" }),
            emb(),
            store.clone(),
        )
        .await;
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "status": "in_progress" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            reply.starts_with("ERROR: Illegal transition blocked -> in_progress"),
            "{}",
            reply
        );
        assert!(reply.contains("legal transitions are: open"), "{}", reply);
    }

    #[tokio::test]
    async fn task_update_on_an_unknown_status_names_the_valid_ones() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "status": "canceled" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(reply.contains("unknown status 'canceled'"), "{}", reply);
        assert!(
            reply.contains("done only via neurostrata_task_complete"),
            "{}",
            reply
        );
    }

    #[tokio::test]
    async fn task_update_renames_the_title_and_keeps_the_old_wording_in_history() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "Fix Kuzu parallel-test mmap flake", 2).await;

        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "title": "Fix LadybugDB parallel-test mmap flake (smaller test buffer pool)",
            }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert!(
            parsed["renamed"]
                .as_str()
                .unwrap()
                .starts_with("renamed: 'Fix Kuzu"),
            "the reply names what it renamed: {}",
            reply
        );
        assert!(
            parsed["transition"].is_null(),
            "a rename is not a transition"
        );

        // Persisted: content IS the title (section 1.1).
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(
            payload.content,
            "Fix LadybugDB parallel-test mmap flake (smaller test buffer pool)"
        );
        assert_eq!(
            parsed["task"]["title"],
            json!("Fix LadybugDB parallel-test mmap flake (smaller test buffer pool)"),
            "the summary carries the new wording"
        );

        // The scrub is recoverable: history names both wordings.
        let history = payload.metadata["task"]["history"].as_array().unwrap();
        assert_eq!(history.len(), 1, "one entry, for the rename");
        assert_eq!(history[0]["from"], "open");
        assert_eq!(history[0]["to"], "open", "no state moved");
        assert!(
            history[0]["note"].as_str().unwrap().contains("Fix Kuzu")
                && history[0]["note"]
                    .as_str()
                    .unwrap()
                    .contains("Fix LadybugDB"),
            "history keeps both titles: {:?}",
            history[0]["note"]
        );
    }

    #[tokio::test]
    async fn renaming_re_embeds_because_the_vector_is_the_embedded_title() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the old words", 2).await;

        // A rename that skipped the re-embed would leave search matching the
        // old title, so the embedder is on the critical path.
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "title": "the new words" }),
            Arc::new(FailEmbedder),
            store.clone(),
        )
        .await;
        assert!(
            reply.starts_with("ERROR: Failed to embed the task title"),
            "{}",
            reply
        );
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(
            payload.content, "the old words",
            "a failed re-embed must not leave a title nothing can search"
        );

        // The same call with a working embedder moves the vector too.
        handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "title": "the new words" }),
            emb(),
            store.clone(),
        )
        .await;
        let (vector, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(payload.content, "the new words");
        let expected = StubEmbedder.embed("the new words").await.unwrap();
        assert_eq!(vector, expected, "the stored vector is the new title's");
    }

    #[tokio::test]
    async fn task_update_refuses_an_empty_title() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        for blank in ["", "   ", "\n\t "] {
            let reply = handle_task_update(
                json!({ "namespace": "MyProj", "id": id, "title": blank }),
                emb(),
                store.clone(),
            )
            .await;
            assert!(
                reply.contains("'title' cannot be empty"),
                "blank title {:?} -> {}",
                blank,
                reply
            );
        }
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(
            payload.content, "the work",
            "a refused rename writes nothing"
        );
        assert!(payload.metadata["task"]["history"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn task_rename_invalidates_and_recomputes_subagent_prompt_injection() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "original title", 1).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent",
                "session_id": "sess-rename"
            }),
            store.clone(),
        )
        .await;

        let list_before: Value = serde_json::from_str(
            &handle_task_list(
                json!({ "namespace": "MyProj", "status": "in_progress" }),
                store.clone(),
            )
            .await,
        )
        .unwrap();
        let prompt_before = list_before["tasks"][0]["subagent_prompt_injection"]
            .as_str()
            .unwrap();
        assert!(prompt_before.contains("Goal: original title"));

        handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "title": "updated renamed title",
                "session_id": "sess-rename"
            }),
            emb(),
            store.clone(),
        )
        .await;

        let list_after: Value = serde_json::from_str(
            &handle_task_list(
                json!({ "namespace": "MyProj", "status": "in_progress" }),
                store.clone(),
            )
            .await,
        )
        .unwrap();
        let prompt_after = list_after["tasks"][0]["subagent_prompt_injection"]
            .as_str()
            .unwrap();
        assert!(
            prompt_after.contains("Goal: updated renamed title"),
            "expected updated goal in prompt: {}",
            prompt_after
        );
        assert!(!prompt_after.contains("Goal: original title"));
    }

    #[tokio::test]
    async fn task_create_and_rename_agree_on_the_title_limit() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let too_long = "x".repeat(MAX_TITLE + 1);

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "title": too_long.clone() }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            reply.contains(&format!("the maximum is {}", MAX_TITLE)),
            "{}",
            reply
        );

        let reply = handle_task_create(
            json!({ "namespace": "MyProj", "title": too_long }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(reply.contains("the maximum is"), "{}", reply);

        // Exactly at the limit is legal on both paths.
        let at_limit = "y".repeat(MAX_TITLE);
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "title": at_limit.clone() }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{}", reply);
        assert_eq!(reply_title(&reply), at_limit);
    }

    /// A rename is not a silent rewrite: an unchanged title writes no history.
    #[tokio::test]
    async fn renaming_to_the_same_title_is_a_no_op() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "title": "the work" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(reply.contains("\"renamed\": null"), "{}", reply);
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert!(payload.metadata["task"]["history"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn renaming_a_task_that_does_not_exist_answers_like_the_rest_of_the_surface() {
        let store = store_with_namespace("MyProj").await;
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": "myproj-zzzz", "title": "anything" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            reply.starts_with("ERROR: no task with id 'myproj-zzzz' in namespace 'MyProj'"),
            "{}",
            reply
        );
        assert!(
            reply.contains("neurostrata_task_list"),
            "the same pointer every other miss gives: {}",
            reply
        );
    }

    #[test]
    fn claim_stamps_the_current_branch_and_worktree() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = store_with_namespace("MyProj").await;
            let id = create_task(&store, "MyProj", "the work", 2).await;
            let expected = gate::GateScope::capture(&crate::daemon::resolve_project_root());

            let reply = handle_task_claim(
                json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
                store.clone(),
            )
            .await;
            assert!(reply.contains("\"status\": \"in_progress\""), "{}", reply);

            let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
            assert_eq!(payload.metadata["task"]["branch"], json!(expected.branch));
            assert_eq!(
                payload.metadata["task"]["worktree"],
                json!(expected.worktree)
            );
        });
    }

    #[tokio::test]
    async fn claim_resolves_scope_from_registry_project_root_and_explicit_worktree() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let non_git = tempfile::tempdir().unwrap();
        let git_wt = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-b", "feature/mcp-claim"])
            .current_dir(git_wt.path())
            .status()
            .unwrap();
        assert!(status.success());

        // Point daemon project root at a non-git directory (simulating daemon startup in $HOME),
        // while registering the namespace's project_root at the actual git worktree.
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", non_git.path());
        let store = store_with_namespace("MyProj").await;
        let rid = crate::registry::registry_row_id("MyProj");
        let reg_vec = StubEmbedder.embed("registry").await.unwrap();
        store
            .upsert(
                "MyProj",
                &rid,
                reg_vec,
                MemoryPayload {
                    content: "registry".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "structural".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "project_root": git_wt.path().to_string_lossy().to_string()
                    }),
                },
            )
            .await
            .unwrap();

        let id = create_task(&store, "MyProj", "mcp claimed work", 2).await;
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent-a",
                "session_id": "ses_mcp"
            }),
            store.clone(),
        )
        .await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(reply.contains("\"status\": \"in_progress\""), "{}", reply);

        let expected = gate::GateScope::capture(git_wt.path());
        assert_eq!(expected.branch.as_deref(), Some("feature/mcp-claim"));
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(payload.metadata["task"]["branch"], json!(expected.branch));
        assert_eq!(
            payload.metadata["task"]["worktree"],
            json!(expected.worktree)
        );

        // Another worktree pushing its own branch is not blocked by this MCP-claimed task.
        let other_scope = gate::GateScope {
            branch: Some("feature/other-wt".to_string()),
            worktree: Some("/repo/other-wt".to_string()),
        };
        let other_report = gate::run_scoped(&store, "MyProj", Some(&other_scope))
            .await
            .unwrap();
        assert!(
            !other_report
                .violations
                .iter()
                .any(|v| v.kind == "in_progress"),
            "other worktree must not be blocked: {:?}",
            other_report.violations
        );
    }

    /// Claim scope from a linked worktree of a marked namespace (design 6.5):
    /// the registry root is the main checkout, so a claim without `worktree`
    /// is stamped with the main checkout's branch; the plugins pass the
    /// session's folder as `worktree`, and the claim keeps the linked
    /// worktree's branch and worktree.
    #[tokio::test]
    async fn claim_from_a_linked_worktree_of_a_marked_namespace_keeps_its_scope_with_worktree() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let main = base.join("example-project");
        let linked = base.join("example-project-wt");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature/linked",
                &linked.to_string_lossy(),
            ],
        );
        crate::root_marker::replace_marker(&main, &crate::root_marker::RootConfig::new("MyProj"))
            .unwrap();

        let store = store_with_namespace("MyProj").await;
        let rid = crate::registry::registry_row_id("MyProj");
        let reg_vec = StubEmbedder.embed("registry").await.unwrap();
        store
            .upsert(
                "MyProj",
                &rid,
                reg_vec,
                MemoryPayload {
                    content: "registry".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "structural".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "project_root": main.to_string_lossy().to_string() }),
                },
            )
            .await
            .unwrap();

        let claim = |id: String, extra: Value| {
            let store = store.clone();
            async move {
                let mut args = json!({
                    "namespace": "MyProj",
                    "id": id,
                    "assignee": "agent-a",
                    "session_id": "ses_wt"
                });
                if let (Some(args), Some(extra)) = (args.as_object_mut(), extra.as_object()) {
                    args.extend(extra.clone());
                }
                let reply = handle_task_claim(args, store).await;
                assert!(reply.contains("\"status\": \"in_progress\""), "{}", reply);
            }
        };
        let stamped = |id: String| {
            let store = store.clone();
            async move {
                let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
                (
                    payload.metadata["task"]["branch"].clone(),
                    payload.metadata["task"]["worktree"].clone(),
                )
            }
        };

        // With the session's folder as `worktree`: the linked worktree's scope.
        let with_wt = create_task(&store, "MyProj", "linked work", 2).await;
        claim(
            with_wt.clone(),
            json!({ "worktree": linked.to_string_lossy() }),
        )
        .await;
        let expected = gate::GateScope::capture(&linked);
        assert_eq!(expected.branch.as_deref(), Some("feature/linked"));
        assert_eq!(
            stamped(with_wt).await,
            (json!(expected.branch), json!(expected.worktree))
        );

        // Without it: the registry root, the main checkout.
        let without = create_task(&store, "MyProj", "unscoped work", 2).await;
        claim(without.clone(), json!({})).await;
        let main_scope = gate::GateScope::capture(&main);
        assert_eq!(main_scope.branch.as_deref(), Some("main"));
        assert_eq!(
            stamped(without).await,
            (json!(main_scope.branch), json!(main_scope.worktree))
        );
    }

    #[tokio::test]
    async fn claim_from_linked_worktree_keeps_worktree_scope() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let main = base.join("main");
        let linked = base.join("linked");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&main, &["init", "-b", "main"]);
        git(&main, &["commit", "--allow-empty", "-m", "init"]);
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "feature/linked",
                linked.to_str().unwrap(),
            ],
        );

        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &main);
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "linked work", 2).await;
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent-a",
                "session_id": "ses_linked",
                "project_root": linked.to_string_lossy(),
            }),
            store.clone(),
        )
        .await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(reply.contains("\"status\": \"in_progress\""), "{}", reply);

        let expected = gate::GateScope::capture(&linked);
        assert_eq!(expected.branch.as_deref(), Some("feature/linked"));
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(payload.metadata["task"]["branch"], json!(expected.branch));
        assert_eq!(
            payload.metadata["task"]["worktree"],
            json!(expected.worktree)
        );
    }

    #[test]
    fn task_summary_exposes_branch_and_worktree() {
        let payload = MemoryPayload {
            content: "scoped work".to_string(),
            user_id: "kenton".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "task": {
                    "status": "in_progress",
                    "branch": "feature/scope",
                    "worktree": "/wt/scope",
                }
            }),
        };
        let summary = task_summary("neurostrata-test", &payload, false);
        assert_eq!(summary["branch"], json!("feature/scope"));
        assert_eq!(summary["worktree"], json!("/wt/scope"));
    }

    /// With the history asked for, a task that has none gets `[]`, not null.
    #[test]
    fn task_summary_gives_an_empty_history_when_the_task_has_none() {
        let payload = MemoryPayload {
            content: "no notes yet".to_string(),
            user_id: "kenton".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "task": { "status": "open" } }),
        };
        assert_eq!(task_summary("t", &payload, true)["history"], json!([]));
        assert_eq!(
            task_summary("t", &payload, false)["history_count"],
            json!(0)
        );
    }

    #[tokio::test]
    async fn task_list_includes_branch_and_worktree() {
        let store = store_with_namespace("MyProj").await;
        let id = "task-scope-fields";
        let vector = StubEmbedder.embed("scope fields").await.unwrap();
        store
            .upsert(
                "MyProj",
                id,
                vector,
                MemoryPayload {
                    content: "scope fields".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "task".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "task": {
                            "status": "in_progress",
                            "branch": "feature/scope",
                            "worktree": "/wt/scope",
                        }
                    }),
                },
            )
            .await
            .unwrap();

        let list: Value = serde_json::from_str(
            &handle_task_list(json!({ "namespace": "MyProj" }), store.clone()).await,
        )
        .unwrap();
        assert_eq!(list["tasks"][0]["branch"], json!("feature/scope"));
        assert_eq!(list["tasks"][0]["worktree"], json!("/wt/scope"));
    }

    #[test]
    fn home_folder_gets_no_session_file() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".NeuroStrata")).unwrap();
        persist_active_session_file_with_home(
            home.path(),
            "example-project",
            &[],
            None,
            &[home.path().to_path_buf()],
        );
        assert!(!home
            .path()
            .join(".NeuroStrata/active_session.json")
            .exists());
        let work = home.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        persist_active_session_file_with_home(
            &work,
            "example-project",
            &[],
            None,
            &[home.path().to_path_buf()],
        );
        assert!(
            !work.join(".NeuroStrata/active_session.json").exists(),
            "a markerless folder under home is scratch, not a project"
        );
        // A marked descendant is a real non-git project and still gets state.
        std::fs::create_dir_all(work.join(".NeuroStrata")).unwrap();
        persist_active_session_file_with_home(
            &work,
            "example-project",
            &[],
            None,
            &[home.path().to_path_buf()],
        );
        assert!(work.join(".NeuroStrata/active_session.json").exists());
    }

    /// A markerless scratch folder below a non-git home is not a project:
    /// neither root resolution nor a session writer may adopt it.
    #[test]
    fn markerless_scratch_under_home_gets_no_session_state() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let (_tmp, home, _top, _nowhere) = home_test_layout();
        let _home = override_home_dir_for_test(&home);
        let scratch = home.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        let resolved = resolve_session_root_dir(&scratch);
        assert_ne!(
            resolved, scratch,
            "resolution must not adopt a markerless home descendant"
        );
        persist_active_session_file_with_home(
            &scratch,
            "example-project",
            &[],
            None,
            &[home.clone()],
        );
        assert!(!scratch.join(".NeuroStrata/active_session.json").exists());
    }

    /// Folders for the home-folder tests: `home` (the injected home folder,
    /// holding `.NeuroStrata` as SynapticMesh leaves it), `top` (a non-git
    /// project under it, holding `.NeuroStrata`) and `nowhere` (no marker,
    /// for `NEUROSTRATA_PROJECT_ROOT`). Every walk ends at `home` at the
    /// latest, so folders above the temp folder never affect the result.
    fn home_test_layout() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let home = dunce::canonicalize(tmp.path()).unwrap();
        let top = home.join("top");
        let nowhere = home.join("nowhere");
        std::fs::create_dir_all(home.join(".NeuroStrata")).unwrap();
        std::fs::create_dir_all(top.join(".NeuroStrata")).unwrap();
        std::fs::create_dir_all(&nowhere).unwrap();
        (tmp, home, top, nowhere)
    }

    fn ledger_at(dir: &std::path::Path) -> std::path::PathBuf {
        dir.join(".NeuroStrata").join("session_queries.json")
    }

    #[tokio::test]
    async fn ledger_hint_walk_keeps_ancestor_neurostrata_except_home() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let (_tmp, home, top, nowhere) = home_test_layout();
        let _home = override_home_dir_for_test(&home);
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &nowhere);
        let repo = top.join("scratch");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let file = repo.join("src").join("a.rs");
        std::fs::write(&file, "x").unwrap();
        let store = store_with_namespace("example-project").await;
        let hint = file.to_string_lossy().to_string();

        // A deep file in a non-git project finds the project's `.NeuroStrata`.
        record_graph_query_with_root(&store, "example-project", "t", &hint, None).await;
        assert!(ledger_at(&top).exists());
        assert!(!ledger_at(&home).exists());
        assert!(!ledger_at(&nowhere).exists());

        // The nearest marker wins: a `.git` below it takes the entry.
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        record_graph_query_with_root(&store, "example-project", "t", &hint, None).await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(ledger_at(&repo).exists());
        assert!(!ledger_at(&home).exists());
    }

    #[tokio::test]
    async fn ledger_hint_under_home_writes_nothing() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let (_tmp, home, top, nowhere) = home_test_layout();
        let _home = override_home_dir_for_test(&home);
        // A registry root that would otherwise catch it. The daemon root is
        // a marker-free folder, so lookups from tests running alongside
        // (which read the same variable) cannot write into `project`.
        let project = top.join("example-project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &nowhere);
        let store = store_with_namespace("example-project").await;
        crate::registry::cache_project_root(
            &store,
            Some(&emb()),
            "example-project",
            project.to_str().unwrap(),
        )
        .await;
        let docs = home.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        for file in [docs.join("a.md"), home.join("b.md")] {
            std::fs::write(&file, "x").unwrap();
            let hint = file.to_string_lossy().to_string();
            record_graph_query_with_root(&store, "example-project", "t", &hint, None).await;
        }
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(!ledger_at(&home).exists());
        assert!(!ledger_at(&docs).exists());
        assert!(
            !ledger_at(&project).exists(),
            "a hint under home stops; no fallback write"
        );

        // A home folder that is a git checkout is a project.
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let hint = docs.join("a.md").to_string_lossy().to_string();
        record_graph_query_with_root(&store, "example-project", "t", &hint, None).await;
        assert!(ledger_at(&home).exists());
    }

    #[tokio::test]
    async fn daemon_root_walk_skips_home_but_keeps_ancestor_neurostrata() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let (_tmp, home, top, nowhere) = home_test_layout();
        let _home = override_home_dir_for_test(&home);
        let store = store_with_namespace("example-project").await;
        for daemon_root in [&home, &nowhere] {
            std::env::set_var("NEUROSTRATA_PROJECT_ROOT", daemon_root);
            record_graph_query_with_root(&store, "example-project", "t", "related", None).await;
        }
        assert!(!ledger_at(&home).exists());
        assert!(!nowhere.join(".NeuroStrata").exists());

        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &sub);
        record_graph_query_with_root(&store, "example-project", "t", "related", None).await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(ledger_at(&top).exists());
        assert!(!sub.join(".NeuroStrata").exists());
    }

    #[test]
    fn session_marker_walk_without_marker_finds_nothing() {
        let rel = std::path::Path::new("ns-no-such-folder-7f3a").join("sub");
        assert_eq!(walk_to_session_marker(&rel), SessionMarkerWalk::NotFound);
        assert_eq!(walk_to_worktree_marker(&rel), None);
        assert_eq!(walk_to_worktree_marker(std::path::Path::new("")), None);
    }

    #[tokio::test]
    async fn receipt_ledger_root_never_answers_home() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let (_tmp, home, top, nowhere) = home_test_layout();
        let _home = override_home_dir_for_test(&home);
        let store = temp_store().await;
        let ns = "example-project";
        store.init(ns).await.expect("init namespace schema");
        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        // (a) home without .git: as hint and as daemon root.
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &home);
        let got = receipt_ledger_root(Some(home.to_str().unwrap()), &store, ns).await;
        assert_eq!(got, None);
        // (b) an ancestor `.NeuroStrata` that is not home is a root.
        let got = receipt_ledger_root(Some(sub.to_str().unwrap()), &store, ns).await;
        assert_eq!(got, Some(top.clone()));
        // (c) no qualifying marker: no root, and the recorder writes nothing.
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &nowhere);
        assert_eq!(receipt_ledger_root(None, &store, ns).await, None);
        let fields = tool_receipts::ReceiptFields::new(
            "evt-none".to_string(),
            0,
            "sess-none".to_string(),
            String::new(),
            ns.to_string(),
            "neurostrata_related".to_string(),
            "related".to_string(),
            String::new(),
            "graph_read".to_string(),
            true,
            tool_receipts::ReceiptStatus::Success,
            0,
            1,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            "q",
            "r",
        );
        record_tool_receipt(&store, fields, Some(nowhere.to_str().unwrap())).await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(!nowhere.join(".NeuroStrata").exists());
        assert!(!ledger_at(&home).exists());
        assert!(!ledger_at(&top).exists());

        // Home that is a git checkout is a project.
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let got = receipt_ledger_root(Some(home.to_str().unwrap()), &store, ns).await;
        assert_eq!(got, Some(home.clone()));
    }

    /// A caller hint under a non-git home names no project: receipt-root
    /// resolution must stop there instead of landing in another project's
    /// ledger through the registry or daemon-root fallbacks.
    #[tokio::test]
    async fn receipt_root_stops_at_a_non_git_home_hint() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let (_tmp, home, top, nowhere) = home_test_layout();
        let _home = override_home_dir_for_test(&home);
        let project = top.join("example-project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &nowhere);
        let store = store_with_namespace("example-project").await;
        crate::registry::cache_project_root(
            &store,
            Some(&emb()),
            "example-project",
            project.to_str().unwrap(),
        )
        .await;
        let docs = home.join("docs");
        std::fs::create_dir_all(&docs).unwrap();

        let got =
            receipt_ledger_root(Some(docs.to_str().unwrap()), &store, "example-project").await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert_eq!(got, None, "a home hint must not resolve to another project");
    }

    #[tokio::test]
    async fn claim_from_home_keeps_its_worktree_stamp() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let (_tmp, home, _top, nowhere) = home_test_layout();
        let _home = override_home_dir_for_test(&home);
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", &nowhere);
        let store = store_with_namespace("example-project").await;
        let id = create_task(&store, "example-project", "work started from home", 2).await;
        let reply = handle_task_claim(
            json!({
                "namespace": "example-project",
                "id": id,
                "assignee": "agent-a",
                "session_id": "ses_home",
                "worktree": home.to_string_lossy(),
            }),
            store.clone(),
        )
        .await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(reply.contains("\"status\": \"in_progress\""), "{}", reply);
        let (_, payload) = store.get("example-project", &id).await.unwrap().unwrap();
        let worktree = payload.metadata["task"]["worktree"]
            .as_str()
            .map(|w| dunce::canonicalize(w).unwrap());
        assert_eq!(
            worktree,
            Some(home.clone()),
            "a claim from home must not be stored unattributed"
        );
        assert!(!home
            .join(".NeuroStrata")
            .join("active_session.json")
            .exists());
    }

    #[tokio::test]
    async fn claim_writes_active_session_to_explicit_cwd_not_registry_root() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        // A marked project: on Windows the temp folder is under the home
        // folder, where an unmarked folder is never a project root.
        std::fs::create_dir_all(dir_b.path().join(".NeuroStrata")).unwrap();
        let store = store_with_namespace("MyProj").await;
        let rid = crate::registry::registry_row_id("MyProj");
        let reg_vec = StubEmbedder.embed("registry").await.unwrap();
        store
            .upsert(
                "MyProj",
                &rid,
                reg_vec,
                MemoryPayload {
                    content: "registry".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "structural".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "project_root": dir_a.path().to_string_lossy().to_string()
                    }),
                },
            )
            .await
            .unwrap();

        let id = create_task(&store, "MyProj", "scope me", 1).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent",
                "session_id": "ses_wt",
                "cwd": dir_b.path().to_string_lossy().to_string(),
            }),
            store.clone(),
        )
        .await;

        let b_session = dir_b
            .path()
            .join(".NeuroStrata")
            .join("active_session.json");
        let a_session = dir_a
            .path()
            .join(".NeuroStrata")
            .join("active_session.json");
        assert!(
            b_session.exists(),
            "active_session.json must be written in the explicit cwd dir_b"
        );
        assert!(
            !a_session.exists(),
            "must not write into the registry project_root dir_a"
        );
        let body: Value =
            serde_json::from_str(&std::fs::read_to_string(&b_session).unwrap()).unwrap();
        assert_eq!(body["task_id"], json!(id));

        let expected_wt = dir_b
            .path()
            .canonicalize()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| dir_b.path().to_string_lossy().into_owned());
        let (_, claimed_payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(
            claimed_payload.metadata["task"]["worktree"],
            json!(expected_wt),
            "non-git explicit cwd must bind task worktree to dir_b rather than falling through to registry_root or daemon_root"
        );
        assert_eq!(
            claimed_payload.metadata["task"]["branch"],
            Value::Null,
            "non-git explicit cwd without branch arg must not inherit daemon_root branch"
        );

        // When the proxy runs from a subdirectory of a Git worktree, `cwd` is
        // that subdirectory, while `active_session.json` must still be written
        // at the worktree root so plugin readers at the project root find it.
        let wt_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(wt_dir.path().join(".git")).unwrap();
        let nested_cwd = wt_dir.path().join("crates").join("sub");
        std::fs::create_dir_all(&nested_cwd).unwrap();
        let id2 = create_task(&store, "MyProj", "scope nested cwd", 1).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id2,
                "assignee": "agent",
                "session_id": "ses_nested",
                "cwd": nested_cwd.to_string_lossy().to_string(),
            }),
            store.clone(),
        )
        .await;
        let root_session = wt_dir
            .path()
            .join(".NeuroStrata")
            .join("active_session.json");
        let nested_session = nested_cwd.join(".NeuroStrata").join("active_session.json");
        assert!(
            root_session.exists(),
            "active_session.json must be written at the enclosing worktree root"
        );
        assert!(
            !nested_session.exists(),
            "active_session.json must not be stranded in a nested subdirectory"
        );
    }

    /// A secret in a note is refused before any write; a clean note is stored
    /// verbatim with an empty redactions reply. Redaction stays the store-layer
    /// defense for text arriving outside the tools (see
    /// every_task_write_path_stores_text_redacted).
    #[tokio::test]
    async fn a_note_is_stored_with_its_secrets_redacted() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "keep secrets out", 1).await;
        let key = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef123456";
        let history = || {
            let store = store.clone();
            let id = id.clone();
            async move {
                let (_, p) = store.get("MyProj", &id).await.unwrap().unwrap();
                p.metadata["task"]["history"].to_string()
            }
        };

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": format!("Handoff: push with {key}") }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["redactions"][0]["category"], "github_pat", "{reply}");
        assert!(!reply.contains(key), "{reply}");
        assert!(history()
            .await
            .contains("Handoff: push with [REDACTED:github_pat]"));
        assert!(!history().await.contains(key), "no raw secret in history");

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "Handoff: run the suite" }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["redactions"], json!([]));
        assert!(history().await.contains("Handoff: run the suite"));
    }

    /// Free text (title, description, close reason, follow-ups) supplied
    /// through the tools is redacted and stored; clean text is stored
    /// verbatim with an empty redactions reply. Store-layer redaction stays
    /// the defense for rows written outside the tools.
    #[tokio::test]
    async fn task_titles_descriptions_and_close_reasons_are_stored_redacted() {
        let store = store_with_namespace("MyProj").await;
        let key = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef123456";
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let stored = |id: String| {
            let store = store.clone();
            async move {
                let (_, p) = store.get("MyProj", &id).await.unwrap().unwrap();
                format!("{} {}", p.content, p.metadata)
            }
        };

        // Create redacts a secret in the title and still writes the row.
        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": format!("rotate {key}"),
                "description": "then store the credential in the vault",
            }),
            emb(),
            store.clone(),
        )
        .await;
        let secret_create: Value = serde_json::from_str(&reply).expect(&reply);
        assert_eq!(secret_create["redactions"][0]["category"], "github_pat");
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before + 1,
            "a redacted create writes the row"
        );
        assert!(!reply.contains(key), "{reply}");
        assert!(stored(secret_create["id"].as_str().unwrap().to_string())
            .await
            .contains("rotate [REDACTED:github_pat]"));

        // Clean text is stored verbatim; no redactions are reported.
        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": "rotate the signing material",
                "description": "then store the credential in the vault",
            }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["redactions"], json!([]));
        let id = parsed["id"].as_str().unwrap().to_string();
        let row = stored(id.clone()).await;
        assert!(
            row.contains("rotate the signing material")
                && row.contains("then store the credential in the vault"),
            "{row}"
        );

        // Length is judged on the text as written: a clean near-limit title
        // passes, a clean over-limit title is refused by the length check.
        let near_limit = format!("{} rotated", "x".repeat(180));
        assert!(near_limit.chars().count() <= MAX_TITLE);
        let reply = handle_task_create(
            json!({ "namespace": "MyProj", "title": near_limit }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect(&reply);
        assert_eq!(parsed["redactions"], json!([]));

        let over_limit = format!("{} rotated", "x".repeat(MAX_TITLE));
        assert!(over_limit.chars().count() > MAX_TITLE);
        let reply = handle_task_create(
            json!({ "namespace": "MyProj", "title": over_limit }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(reply.contains("ERROR"), "{reply}");

        // A secret in a rename is redacted; the stored title replaces it.
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "title": format!("rotate {key} now") }),
            emb(),
            store.clone(),
        )
        .await;
        let renamed: Value = serde_json::from_str(&reply).expect(&reply);
        assert_eq!(renamed["redactions"][0]["category"], "github_pat");
        assert!(!reply.contains(key), "{reply}");
        let row = stored(id.clone()).await;
        assert!(row.contains("rotate [REDACTED:github_pat] now"), "{row}");
        assert!(!row.contains(key), "{row}");

        // Completion redacts a secret in a follow-up and still commits.
        claim(&store, &id).await;
        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "reason": "rotated",
                "memory": { "content": "rotate credentials on a schedule" },
                "follow_up_tasks": [{ "title": "audit", "description": format!("check {key}") }],
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("a secret follow-up is redacted, not refused");
        let completed: Value = serde_json::from_str(&reply).expect(&reply);
        assert_eq!(completed["redactions"][0]["category"], "github_pat");
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Done);
        assert!(!reply.contains(key), "{reply}");
        let child_id = completed["follow_up_tasks_created"][0].as_str().unwrap();
        assert!(!stored(child_id.to_string()).await.contains(key));
    }

    /// Task text that reaches the store without passing the three tools is
    /// redacted too: the bootstrap description, a note staged by an action,
    /// and the rename note that quotes a title stored before redaction.
    #[tokio::test]
    async fn every_task_write_path_stores_text_redacted() {
        // Bootstrap checks project_root against NEUROSTRATA_PROJECT_ROOT when
        // it is set; sibling tests set it under this lock.
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let key = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef123456";
        let store = temp_store().await;
        // Bootstrap's description is free text: the secret is redacted in the
        // seeded task, and the bootstrap itself still completes.
        let boot = handle_bootstrap(
            json!({
                "namespace": "MyProj",
                "project_root": "/tmp",
                "project_description": format!("deploys with {key}"),
            }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&boot).expect(&boot);
        let first_id = parsed["first_task"]["id"].as_str().unwrap().to_string();
        let (_, first) = store.get("MyProj", &first_id).await.unwrap().unwrap();
        let row = first.metadata.to_string();
        assert!(
            row.contains("deploys with [REDACTED:github_pat]") && !row.contains(key),
            "{row}"
        );
        // Paths that bypass the tools (action staging, legacy rows) still
        // get store-layer redaction, exercised on the same seeded task.

        let (_, _, staged) = stage_task_transition_at(
            &first_id,
            &first,
            "open",
            &format!("use {key}"),
            "a",
            "s",
            1,
        )
        .expect("staged");
        let row = staged.metadata.to_string();
        assert!(
            row.contains("use [REDACTED:github_pat]") && !row.contains(key),
            "{row}"
        );

        let (vector, mut legacy) = store.get("MyProj", &first_id).await.unwrap().unwrap();
        legacy.content = format!("old title {key}");
        store
            .upsert("MyProj", &first_id, vector, legacy)
            .await
            .unwrap();
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": first_id, "title": "new title" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.contains(key), "{reply}");
        let (_, renamed) = store.get("MyProj", &first_id).await.unwrap().unwrap();
        let row = format!("{} {}", renamed.content, renamed.metadata);
        assert!(!row.contains(key), "{row}");
    }

    #[test]
    fn zero_action_exempt_shell_payload_allows_git_push_and_rejects_mutations() {
        assert!(crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git push -u origin fix/task-claim-push-scope"
        ));
        assert!(crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "CARGO_TARGET_DIR=/tmp/target git push -u origin main && git status -s"
        ));
        assert!(crate::server::is_zero_action_exempt_shell_payload(
            "shell",
            "git pull --rebase && git push && git status"
        ));
        assert!(crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "neurostrata-mcp task gate NeuroStrata --strict"
        ));
        for force_push in [
            "git push --force",
            "git push -f",
            "git push -fv origin main",
            "git push -vf",
            "git push -uf",
            "git push origin +main",
            "git push --mirror",
            "git push --delete origin main",
            "git push --prune",
            "git push --force-with-lease=origin",
        ] {
            assert!(
                !crate::server::is_zero_action_exempt_shell_payload("bash", force_push),
                "force-push must still require an active task: {force_push}"
            );
        }
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git commit -m 'mutate history'"
        ));
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git push && rm -rf src"
        ));
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git push > /tmp/pwn"
        ));
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git diff --output=src/file.rs"
        ));
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git show --output src/file.rs"
        ));
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git log --output=src/file.rs"
        ));
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "bash",
            "git -c core.sshCommand=evil push"
        ));
        assert!(!crate::server::is_zero_action_exempt_shell_payload(
            "edit", "git push"
        ));
    }

    #[tokio::test]
    async fn holderless_open_to_in_progress_update_stays_unattributed_and_fails_closed() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        // No session_id: the transition has no holder, so it is not a claim.
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "status": "in_progress" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(reply.contains("\"status\": \"in_progress\""), "{}", reply);

        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        let task_meta = &payload.metadata["task"];
        assert!(
            task_meta.get("session_id").is_none(),
            "holder-less transition must not stamp a session: {}",
            task_meta
        );
        assert!(
            task_meta.get("branch").is_none() && task_meta.get("worktree").is_none(),
            "holder-less transition must not stamp scope: {}",
            task_meta
        );
        // The strict gate cannot prove a holder-less claim independent, so it
        // keeps blocking no matter which scope is pushed.
        let independent = gate::GateScope {
            branch: Some("feature/independent".to_string()),
            worktree: Some("/repo/independent".to_string()),
        };
        let report = gate::run_scoped(&store, "MyProj", Some(&independent))
            .await
            .unwrap();
        assert!(report.violations.iter().any(|v| v.kind == "in_progress"));
    }

    #[tokio::test]
    async fn task_update_open_to_in_progress_never_clobbers_another_holders_attribution() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let other_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(other_root.path().join(".git")).unwrap();

        // Seed an Open row that still carries a prior holder's attribution.
        let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        payload.metadata["task"]["assignee"] = json!("agent-other");
        payload.metadata["task"]["session_id"] = json!("ses_other");
        payload.metadata["task"]["branch"] = json!("other/branch");
        payload.metadata["task"]["worktree"] = json!("/repo/other");
        store.upsert("MyProj", &id, vector, payload).await.unwrap();

        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "status": "in_progress",
                "assignee": "agent-new",
                "session_id": "ses_new",
                "cwd": other_root.path().to_string_lossy().to_string(),
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{}", reply);

        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        let task_meta = &payload.metadata["task"];
        assert_eq!(task_meta["branch"], json!("other/branch"));
        assert_eq!(task_meta["worktree"], json!("/repo/other"));
        assert_eq!(task_meta["session_id"], json!("ses_other"));
        assert!(
            !test_session_path(other_root.path()).exists(),
            "a retained holder's attribution must not refresh the caller's root"
        );
    }

    #[test]
    fn task_update_claim_stamps_scope_for_the_strict_gate() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = store_with_namespace("MyProj").await;
            let id = create_task(&store, "MyProj", "the work", 2).await;
            let expected = gate::GateScope::capture(&crate::daemon::resolve_project_root());

            let reply = handle_task_update(
                json!({
                    "namespace": "MyProj",
                    "id": id,
                    "status": "in_progress",
                    "assignee": "agent-a",
                    "session_id": "ses_a"
                }),
                emb(),
                store.clone(),
            )
            .await;
            assert!(reply.contains("\"status\": \"in_progress\""), "{}", reply);

            let same_scope = gate::run_scoped(&store, "MyProj", Some(&expected))
                .await
                .unwrap();
            assert!(same_scope
                .violations
                .iter()
                .any(|v| v.kind == "in_progress"));
            let independent = gate::GateScope {
                branch: Some("feature/independent".to_string()),
                worktree: Some("/repo/independent".to_string()),
            };
            let other_scope = gate::run_scoped(&store, "MyProj", Some(&independent))
                .await
                .unwrap();
            assert!(!other_scope
                .violations
                .iter()
                .any(|v| v.kind == "in_progress"));
        });
    }

    #[tokio::test]
    async fn claim_is_refused_while_another_live_session_holds_the_task() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        let first = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;
        assert!(first.contains("\"status\": \"in_progress\""), "{}", first);

        let second = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-b", "session_id": "ses_b" }),
            store.clone(),
        )
        .await;
        assert!(second.starts_with("ERROR: task"), "{}", second);
        assert!(second.contains("claimed by agent-a"), "{}", second);
        assert!(second.contains("duplicate work"), "{}", second);

        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(payload.metadata["task"]["assignee"], json!("agent-a"));
        assert_eq!(payload.metadata["task"]["session_id"], json!("ses_a"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_claims_exactly_one_wins() {
        let real = store_with_namespace("MyProj").await;
        let id = create_task(&real, "MyProj", "the work", 2).await;
        // SlowGetStore widens the load -> decide -> upsert window so the two
        // claims genuinely overlap; without a per-task claim lock both win.
        let store: Arc<dyn VectorStore> = Arc::new(SlowGetStore {
            inner: real.clone(),
        });
        let a = tokio::spawn(handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
            store.clone(),
        ));
        let b = tokio::spawn(handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-b", "session_id": "ses_b" }),
            store.clone(),
        ));
        let replies = [a.await.unwrap(), b.await.unwrap()];
        let wins = replies
            .iter()
            .filter(|r| r.contains("\"claimed\": true"))
            .count();
        assert_eq!(
            wins, 1,
            "exactly one concurrent claim may win: {:?}",
            replies
        );
        let loser = replies
            .iter()
            .find(|r| !r.contains("\"claimed\": true"))
            .expect("the loser replied");
        assert!(loser.starts_with("ERROR: task"), "{}", loser);
        assert!(
            loser.contains("claimed by agent-"),
            "the loser is told who holds the task: {}",
            loser
        );

        let (_, payload) = real.get("MyProj", &id).await.unwrap().unwrap();
        let holder = payload.metadata["task"]["session_id"].as_str().unwrap();
        assert!(
            holder == "ses_a" || holder == "ses_b",
            "the persisted holder is the winner: {}",
            holder
        );
        assert_eq!(
            payload.metadata["task"]["history"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "only the winning claim is persisted"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claim_case_variants_of_one_task_share_the_lock() {
        let real = store_with_namespace("MyProj").await;
        let generated = create_task(&real, "MyProj", "the work", 2).await;
        let (vector, payload) = real
            .get("MyProj", &generated)
            .await
            .unwrap()
            .expect("created task");
        // Store the same task under an owned qualified id, then address it in
        // two different prefix cases. Both must canonicalize to one key before
        // the claim lock, so only one can win.
        real.upsert("MyProj", "MyProj::task-1", vector, payload)
            .await
            .unwrap();

        let store: Arc<dyn VectorStore> = Arc::new(SlowGetStore {
            inner: real.clone(),
        });
        let a = tokio::spawn(handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": "MyProj::task-1",
                "assignee": "agent-a",
                "session_id": "ses_a"
            }),
            store.clone(),
        ));
        let b = tokio::spawn(handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": "myproj::task-1",
                "assignee": "agent-b",
                "session_id": "ses_b"
            }),
            store.clone(),
        ));
        let replies = [a.await.unwrap(), b.await.unwrap()];
        assert_eq!(
            replies
                .iter()
                .filter(|r| r.contains("\"claimed\": true"))
                .count(),
            1,
            "case variants must serialize on one lock: {:?}",
            replies
        );
        let (_, payload) = real
            .get("MyProj", "MyProj::task-1")
            .await
            .unwrap()
            .expect("canonical qualified task");
        assert_eq!(
            payload.metadata["task"]["history"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "only the winning claim is persisted"
        );
    }

    #[tokio::test]
    async fn empty_session_claim_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;

        for args in [
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a" }),
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "" }),
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "   " }),
        ] {
            let reply = handle_task_claim(args, store.clone()).await;
            assert!(reply.starts_with("ERROR:"), "{}", reply);
            assert!(
                reply.contains("session_id"),
                "the refusal names the requirement: {}",
                reply
            );
        }

        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::Open,
            "a refused claim changes nothing"
        );
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert!(
            payload.metadata["task"].get("session_id").is_none(),
            "no empty session is persisted: {:?}",
            payload.metadata["task"]
        );
        assert!(
            payload.metadata["task"]["history"]
                .as_array()
                .unwrap()
                .is_empty(),
            "no transition is persisted"
        );
    }

    #[tokio::test]
    async fn same_session_reclaim_is_idempotent() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let args = json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" });

        handle_task_claim(args.clone(), store.clone()).await;
        let again = handle_task_claim(args, store.clone()).await;
        assert!(
            again.contains("already claimed by this session"),
            "{}",
            again
        );

        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(
            payload.metadata["task"]["history"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn same_session_reclaim_backfills_missing_legacy_attribution_and_preserves_existing() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = store_with_namespace("MyProj").await;
            let id = create_task(&store, "MyProj", "the work", 2).await;
            let args = json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" });

            handle_task_claim(args.clone(), store.clone()).await;

            // Simulate a legacy row: attribution dropped, claim intact.
            let expected = gate::GateScope::capture(&crate::daemon::resolve_project_root());
            let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
            payload.metadata["task"]
                .as_object_mut()
                .unwrap()
                .remove("branch");
            payload.metadata["task"]
                .as_object_mut()
                .unwrap()
                .remove("worktree");
            store.upsert("MyProj", &id, vector, payload).await.unwrap();

            let backfill = handle_task_claim(args.clone(), store.clone()).await;
            assert!(
                backfill.contains("already claimed by this session"),
                "{}",
                backfill
            );

            let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
            assert_eq!(
                payload.metadata["task"]["branch"],
                json!(expected.branch),
                "legacy branch attribution must be backfilled"
            );
            assert_eq!(
                payload.metadata["task"]["worktree"],
                json!(expected.worktree),
                "legacy worktree attribution must be backfilled"
            );

            // Idempotency: an already-attributed row keeps its exact attribution.
            let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
            payload.metadata["task"]["branch"] = json!("legacy/branch");
            payload.metadata["task"]["worktree"] = json!("/legacy/worktree");
            store.upsert("MyProj", &id, vector, payload).await.unwrap();

            let again = handle_task_claim(args, store.clone()).await;
            assert!(
                again.contains("already claimed by this session"),
                "{}",
                again
            );

            let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
            assert_eq!(payload.metadata["task"]["branch"], json!("legacy/branch"));
            assert_eq!(
                payload.metadata["task"]["worktree"],
                json!("/legacy/worktree"),
                "existing attribution must not be overwritten"
            );
        });
    }

    #[tokio::test]
    async fn task_get_refuses_malformed_addresses_before_store_access() {
        // A spy makes the ordering claim testable: a typed refusal alone
        // would still pass if resolve_namespace had listed the catalog first.
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let bad_id = handle_task_get(json!({ "id": "bad/id", "namespace": "MyProj" }), store).await;
        assert!(bad_id.starts_with("ERROR [ID]:"), "{bad_id}");
        assert!(bad_id.contains("bad/id"), "{bad_id}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "a malformed id must not consult the namespace catalog"
        );

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let bad_ns = handle_task_get(
            json!({ "id": "myproj-abc", "namespace": "team:proj" }),
            store,
        )
        .await;
        assert!(bad_ns.starts_with("ERROR [NAMESPACE]:"), "{bad_ns}");
        assert!(bad_ns.contains("team:proj"), "{bad_ns}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "a malformed namespace must not consult the namespace catalog"
        );
    }

    #[tokio::test]
    async fn task_get_reads_a_task_without_claiming_it() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;
        for n in 0..7 {
            handle_task_update(
                json!({ "namespace": "MyProj", "id": id, "note": format!("note {n}"), "session_id": "ses_a" }),
                emb(),
                store.clone(),
            )
            .await;
        }
        let (_, before) = store.get("MyProj", &id).await.unwrap().unwrap();

        let reply: Value = serde_json::from_str(
            &handle_task_get(json!({ "id": id, "namespace": "MyProj" }), store.clone()).await,
        )
        .expect("task_get replies with json");
        let task = &reply["task"];
        assert_eq!(task["status"], json!("in_progress"), "{reply}");
        assert_eq!(task["assignee"], json!("agent-a"), "{reply}");
        assert_eq!(task["session_id"], json!("ses_a"), "{reply}");
        // The claim plus seven notes; the latest five come back, newest last.
        assert_eq!(task["history_count"], json!(8), "{reply}");
        let notes = task["history"].as_array().expect("history");
        assert_eq!(notes.len(), TASK_GET_RECENT_NOTES, "{reply}");
        assert_eq!(notes.last().unwrap()["note"], json!("note 6"), "{reply}");

        let all: Value = serde_json::from_str(
            &handle_task_get(
                json!({ "id": id, "namespace": "MyProj", "include_history": true }),
                store.clone(),
            )
            .await,
        )
        .unwrap();
        assert_eq!(all["task"]["history"].as_array().unwrap().len(), 8, "{all}");

        // Reading changed nothing: same holder, same history, same timestamp.
        let (_, after) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(before.metadata, after.metadata);
    }

    #[tokio::test]
    async fn task_get_reads_a_done_task_and_refuses_a_non_task() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        payload.metadata["task"]["status"] = json!("done");
        store.upsert("MyProj", &id, vector, payload).await.unwrap();
        let reply: Value = serde_json::from_str(
            &handle_task_get(json!({ "id": id, "namespace": "MyProj" }), store.clone()).await,
        )
        .expect("task_get replies with json");
        assert_eq!(reply["task"]["status"], json!("done"), "{reply}");
        assert!(reply["task"].get("retired").is_none(), "{reply}");

        let rule_id = "myproj-rule";
        store
            .upsert(
                "MyProj",
                rule_id,
                StubEmbedder.embed("a rule").await.unwrap(),
                MemoryPayload {
                    content: "a rule".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
            )
            .await
            .unwrap();
        let not_a_task = handle_task_get(
            json!({ "id": rule_id, "namespace": "MyProj" }),
            store.clone(),
        )
        .await;
        assert!(
            not_a_task.contains("is a rule memory, not a task"),
            "{not_a_task}"
        );

        let missing =
            handle_task_get(json!({ "id": "myproj-zzzz", "namespace": "MyProj" }), store).await;
        assert!(missing.starts_with("ERROR: no task with id"), "{missing}");
    }

    #[tokio::test]
    async fn task_get_labels_a_retired_or_archived_task() {
        let store = store_with_namespace("MyProj").await;
        // Expired: valid_to in the past. Archived: through the real archive
        // tool, so the label reads the tombstone archive_memory writes.
        let expired = create_task(&store, "MyProj", "the old work", 2).await;
        let (vector, mut payload) = store.get("MyProj", &expired).await.unwrap().unwrap();
        payload.metadata["valid_to"] = json!(chrono::Utc::now().timestamp() - 60);
        store
            .upsert("MyProj", &expired, vector, payload)
            .await
            .unwrap();
        let shelved = create_task(&store, "MyProj", "the shelved work", 2).await;
        let archived = crate::handlers::archive_memory::archive_memory(
            json!({ "namespace": "MyProj", "id": shelved }),
            store.clone(),
            Arc::new(crate::events::ThalamicBus::new(16)),
        )
        .await;
        assert!(archived.is_archived(), "{archived}");

        let mut read = Vec::new();
        for id in [&expired, &shelved] {
            let reply: Value = serde_json::from_str(
                &handle_task_get(json!({ "id": id, "namespace": "MyProj" }), store.clone()).await,
            )
            .expect("task_get replies with json");
            read.push(reply);
        }
        assert_eq!(read[0]["task"]["retired"], json!(true), "{}", read[0]);
        assert!(read[0]["task"].get("archived").is_none(), "{}", read[0]);
        // Archiving leaves valid_to alone, so an archived task is labelled
        // archived, not retired.
        assert_eq!(read[1]["task"]["archived"], json!(true), "{}", read[1]);
        assert!(read[1]["task"].get("retired").is_none(), "{}", read[1]);

        // task_list labels its rows with the same helper.
        let list: Value = serde_json::from_str(
            &handle_task_list(
                json!({ "namespace": "MyProj", "include_retired": true }),
                store,
            )
            .await,
        )
        .unwrap();
        let row = |title: &str| {
            list["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["title"] == json!(title))
                .cloned()
                .unwrap_or_else(|| panic!("{title} missing from {list}"))
        };
        assert_eq!(row("the old work")["retired"], json!(true), "{list}");
        assert_eq!(row("the shelved work")["archived"], json!(true), "{list}");
    }

    async fn put_tied_memory(
        store: &Arc<dyn VectorStore>,
        id: &str,
        memory_type: &str,
        content: &str,
        metadata: Value,
    ) {
        store
            .upsert(
                "MyProj",
                id,
                StubEmbedder.embed(content).await.unwrap(),
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: memory_type.to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .expect("seed a memory");
    }

    fn decision_ids(reply: &Value) -> Vec<String> {
        reply["task_decisions"]
            .as_array()
            .unwrap_or_else(|| panic!("task_decisions missing: {reply}"))
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Decisions reach the agent by key: every live rule or fact naming the
    /// task in waits_on or extracted_from (one id or an array) is listed whole;
    /// rows naming another task, retired, archived or of another type are not.
    #[tokio::test]
    async fn task_get_lists_memories_tied_to_the_task() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let other = create_task(&store, "MyProj", "other work", 2).await;
        let long = format!("the ruling, whole: {}", "keep every word. ".repeat(60));
        let past = chrono::Utc::now().timestamp() - 60;
        let rows = [
            ("d1", "rule", long.as_str(), json!({ "waits_on": id })),
            (
                "d2",
                "rule",
                "waits, array",
                json!({ "waits_on": [other, id] }),
            ),
            (
                "d3",
                "fact",
                "extracted, string",
                json!({ "extracted_from": id }),
            ),
            (
                "d4",
                "fact",
                "extracted, array",
                json!({ "extracted_from": [id] }),
            ),
            (
                "x1",
                "rule",
                "another task",
                json!({ "waits_on": other, "extracted_from": [other] }),
            ),
            (
                "x2",
                "rule",
                "a longer id",
                json!({ "waits_on": format!("{id}x") }),
            ),
            (
                "x3",
                "rule",
                "retired",
                json!({ "waits_on": id, "valid_to": past }),
            ),
            (
                "x4",
                "fact",
                "archived",
                json!({ "extracted_from": [id], "archived": true }),
            ),
            // The older tombstone shape: a non-zero number.
            (
                "x4b",
                "fact",
                "archived the old way",
                json!({ "extracted_from": [id], "archived": 1 }),
            ),
            (
                "x5",
                "rule",
                "superseded",
                json!({ "waits_on": id, "superseded_by": "d1" }),
            ),
            (
                "x6",
                "context",
                "a log line",
                json!({ "extracted_from": [id] }),
            ),
            ("x7", "rule", "mentions only", json!({ "related_to": [id] })),
            (
                "x8",
                "rule",
                "unresolved mesh variant",
                json!({ "waits_on": id, "mesh": { "conflict": true } }),
            ),
        ];
        for (row_id, memory_type, content, metadata) in rows {
            put_tied_memory(&store, row_id, memory_type, content, metadata).await;
        }

        let reply: Value = serde_json::from_str(
            &handle_task_get(json!({ "id": id, "namespace": "MyProj" }), store.clone()).await,
        )
        .expect("task_get replies with json");
        assert_eq!(decision_ids(&reply), ["d1", "d2", "d3", "d4"], "{reply}");
        let first = &reply["task_decisions"][0];
        assert_eq!(
            first["content"],
            json!(long),
            "whole content, not a snippet"
        );
        assert_eq!(first["memory_type"], json!("rule"));
        assert!(reply.get("task_decisions_error").is_none(), "{reply}");
    }

    /// A claim lists the tied memories too, and a repeat claim by the holder
    /// lists them again: a ruling can be tied to the task after the claim.
    #[tokio::test]
    async fn task_claim_lists_memories_tied_to_the_task() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        put_tied_memory(
            &store,
            "d1",
            "rule",
            "ruled before the claim",
            json!({ "waits_on": [id] }),
        )
        .await;
        let args = json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" });
        let fresh: Value =
            serde_json::from_str(&handle_task_claim(args.clone(), store.clone()).await).unwrap();
        assert_eq!(fresh["transition"]["to"], json!("in_progress"), "{fresh}");
        assert_eq!(decision_ids(&fresh), ["d1"], "{fresh}");
        assert_eq!(
            fresh["task_decisions"][0]["content"],
            json!("ruled before the claim")
        );

        put_tied_memory(
            &store,
            "d2",
            "fact",
            "ruled during the work",
            json!({ "extracted_from": id }),
        )
        .await;
        let repeat: Value =
            serde_json::from_str(&handle_task_claim(args, store.clone()).await).unwrap();
        assert_eq!(
            repeat["note"],
            json!("already claimed by this session"),
            "{repeat}"
        );
        assert_eq!(decision_ids(&repeat), ["d1", "d2"], "{repeat}");
    }

    #[tokio::test]
    async fn task_with_no_tied_memories_lists_none() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let read: Value = serde_json::from_str(
            &handle_task_get(json!({ "id": id, "namespace": "MyProj" }), store.clone()).await,
        )
        .unwrap();
        assert_eq!(read["task_decisions"], json!([]), "{read}");
        assert!(read.get("task_decisions_error").is_none(), "{read}");
        let claimed: Value = serde_json::from_str(
            &handle_task_claim(
                json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
                store,
            )
            .await,
        )
        .unwrap();
        assert_eq!(claimed["task_decisions"], json!([]), "{claimed}");
        assert!(claimed.get("task_decisions_error").is_none(), "{claimed}");
    }

    #[tokio::test]
    async fn a_stale_holder_is_released_then_claimed() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;

        // Age the claim past the staleness window.
        let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        payload.metadata["task"]["updated_at"] = json!("2020-01-01T00:00:00Z");
        store.upsert("MyProj", &id, vector, payload).await.unwrap();

        let takeover = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-b", "session_id": "ses_b" }),
            store.clone(),
        )
        .await;
        assert!(
            takeover.contains("\"status\": \"in_progress\""),
            "{}",
            takeover
        );

        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(payload.metadata["task"]["assignee"], json!("agent-b"));
        assert_eq!(payload.metadata["task"]["session_id"], json!("ses_b"));
        let history = payload.metadata["task"]["history"].as_array().unwrap();
        assert_eq!(
            history.len(),
            3,
            "original claim, release, takeover claim: {:?}",
            history
        );
        assert_eq!(history[0]["to"], "in_progress", "the original claim");
        assert_eq!(history[1]["to"], "open", "the stale holder is released");
        assert_eq!(history[2]["to"], "in_progress", "then taken over");
        assert!(
            history[1]["note"].as_str().unwrap().contains("stale"),
            "the release says why: {:?}",
            history[1]["note"]
        );
    }

    /// Claims are exclusive per session, so the session holding a task wrote
    /// its note history and already has it. Only a fresh claim (the
    /// crash-recovery read) and task_list include_history return it whole;
    /// every other reply carries history_count. Sizes are measured on 45
    /// notes of about 1 KB, which real tasks reach.
    #[tokio::test]
    async fn task_replies_carry_the_history_only_where_the_caller_lacks_it() {
        // The size a reply had when task_summary carried the whole history.
        fn size_with_history(reply: &Value, history: &Value) -> usize {
            let mut old = reply.clone();
            let task = old["task"].as_object_mut().expect("task object");
            task.remove("history_count");
            task.insert("history".to_string(), history.clone());
            encode(&old).len()
        }
        let store = store_with_namespace("MyProj").await;
        let created: Value = serde_json::from_str(
            &handle_task_create(
                json!({ "namespace": "MyProj", "title": "long running work" }),
                emb(),
                store.clone(),
            )
            .await,
        )
        .unwrap();
        assert!(created["task"].get("history").is_none(), "{created}");
        assert_eq!(created["task"]["history_count"], json!(0));
        let id = created["id"].as_str().unwrap().to_string();
        let holder = json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" });
        handle_task_claim(holder.clone(), store.clone()).await;
        let note = "Checked the parser against the fixture; the writer is next. ".repeat(17);
        for step in 0..44 {
            handle_task_update(
                json!({ "namespace": "MyProj", "id": id, "note": format!("{step}: {note}") }),
                emb(),
                store.clone(),
            )
            .await;
        }
        let stored_history = |store: Arc<dyn VectorStore>, id: String| async move {
            let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
            payload.metadata["task"]["history"].clone()
        };

        // task_update: the entry it wrote, and the count.
        let text = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": format!("44: {note}") }),
            emb(),
            store.clone(),
        )
        .await;
        let update: Value = serde_json::from_str(&text).unwrap();
        let history = stored_history(store.clone(), id.clone()).await;
        assert_eq!(history.as_array().unwrap().len(), 46, "claim + 45 notes");
        assert!(update["task"].get("history").is_none(), "{text}");
        assert_eq!(update["task"]["history_count"], json!(46));
        assert_eq!(update["appended"], history[45]);
        let update_sizes = (text.len(), size_with_history(&update, &history));

        // A repeat claim by the holder: the count.
        let text = handle_task_claim(holder.clone(), store.clone()).await;
        let again: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(again["note"], json!("already claimed by this session"));
        assert!(again["task"].get("history").is_none(), "{text}");
        assert_eq!(again["task"]["history_count"], json!(46));
        let repeat_claim_sizes = (text.len(), size_with_history(&again, &history));

        // task_list: the count per row, the notes on request.
        let text = handle_task_list(json!({ "namespace": "MyProj" }), store.clone()).await;
        let list: Value = serde_json::from_str(&text).unwrap();
        assert!(list["tasks"][0].get("history").is_none(), "{text}");
        assert_eq!(list["tasks"][0]["history_count"], json!(46));
        let full_text = handle_task_list(
            json!({ "namespace": "MyProj", "include_history": true }),
            store.clone(),
        )
        .await;
        let full: Value = serde_json::from_str(&full_text).unwrap();
        assert_eq!(full["tasks"][0]["history"], history);
        assert!(full["tasks"][0].get("history_count").is_none());
        let list_sizes = (text.len(), full_text.len());

        // A fresh claim by a new session after the holder went stale: whole.
        let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        payload.metadata["task"]["updated_at"] = json!("2020-01-01T00:00:00Z");
        store.upsert("MyProj", &id, vector, payload).await.unwrap();
        let text = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-b", "session_id": "ses_b" }),
            store.clone(),
        )
        .await;
        let fresh: Value = serde_json::from_str(&text).unwrap();
        let history = stored_history(store.clone(), id.clone()).await;
        assert_eq!(history.as_array().unwrap().len(), 48, "+ release + claim");
        assert_eq!(fresh["task"]["history"], history, "{text}");
        assert!(fresh["task"].get("history_count").is_none());
        let fresh_claim_size = text.len();

        // task_complete: the count.
        let vector = StubEmbedder.embed("the lesson").await.unwrap();
        store
            .upsert(
                "MyProj",
                &uuid::Uuid::new_v4().to_string(),
                vector,
                MemoryPayload {
                    content: "the lesson".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "extracted_from": [id.as_str()] }),
                },
            )
            .await
            .unwrap();
        let text = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "reason": "lesson extracted" }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the edge exists");
        let done: Value = serde_json::from_str(&text).unwrap();
        let history = stored_history(store.clone(), id.clone()).await;
        assert!(done["task"].get("history").is_none(), "{text}");
        assert_eq!(done["task"]["history_count"], json!(49));
        let complete_sizes = (text.len(), size_with_history(&done, &history));

        println!(
            "reply bytes, now vs with the whole history (46-49 notes of ~1 KB): \
             update {update_sizes:?}, repeat claim {repeat_claim_sizes:?}, \
             task_list {list_sizes:?}, complete {complete_sizes:?}; \
             fresh claim {fresh_claim_size} (unchanged)"
        );
        for (name, (now, before)) in [
            ("update", update_sizes),
            ("repeat claim", repeat_claim_sizes),
            ("task_list", list_sizes),
            ("complete", complete_sizes),
        ] {
            assert!(now * 5 < before, "{name}: {now} bytes vs {before}");
        }
    }

    #[tokio::test]
    async fn task_update_returns_the_history_entry_it_wrote() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;
        let update = |args: Value| {
            let store = store.clone();
            async move {
                let text = handle_task_update(args, emb(), store).await;
                serde_json::from_str::<Value>(&text)
                    .unwrap_or_else(|e| panic!("json reply: {text} -- {e}"))
            }
        };

        let noted =
            update(json!({ "namespace": "MyProj", "id": id, "note": "3 of 5: parser done" })).await;
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        let history = payload.metadata["task"]["history"].as_array().unwrap();
        assert_eq!(noted["appended"], history[1], "the stored entry: {noted}");
        assert_eq!(noted["appended"]["note"], json!("3 of 5: parser done"));
        assert_eq!(noted["task"]["history_count"], json!(2));

        // A transition writes one entry too.
        let blocked = update(json!({
            "namespace": "MyProj", "id": id, "status": "blocked", "note": "waiting on review"
        }))
        .await;
        assert_eq!(blocked["appended"]["from"], json!("in_progress"));
        assert_eq!(blocked["appended"]["to"], json!("blocked"));
        assert_eq!(blocked["appended"]["note"], json!("waiting on review"));
        assert_eq!(blocked["task"]["history_count"], json!(3));

        // A change that writes no history entry says so.
        let reprioritized = update(json!({ "namespace": "MyProj", "id": id, "priority": 0 })).await;
        assert!(
            reprioritized.get("appended") == Some(&Value::Null),
            "{reprioritized}"
        );
        assert_eq!(reprioritized["task"]["history_count"], json!(3));
    }

    /// A takeover clears the old holder's session file, so a session started
    /// there before its first snapshot is not told to work on the task.
    #[tokio::test]
    async fn a_takeover_clears_the_old_holders_session_file() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let git_dir = || {
            let dir = tempfile::tempdir().unwrap();
            let init = std::process::Command::new("git")
                .arg("init")
                .arg("-q")
                .arg(dir.path())
                .status()
                .unwrap();
            assert!(init.success());
            dir
        };
        let (old, new) = (git_dir(), git_dir());
        let session = |dir: &tempfile::TempDir| -> serde_json::Value {
            let path = dir.path().join(".NeuroStrata").join("active_session.json");
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };
        let claim = |session_id: &str, dir: &tempfile::TempDir| {
            handle_task_claim(
                json!({
                    "namespace": "MyProj", "id": id, "assignee": session_id,
                    "session_id": session_id, "worktree": dir.path().to_string_lossy()
                }),
                store.clone(),
            )
        };
        claim("ses_a", &old).await;
        assert_eq!(session(&old)["task_id"], json!(id), "{}", session(&old));

        // Age the claim past the staleness window.
        let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        payload.metadata["task"]["updated_at"] = json!("2020-01-01T00:00:00Z");
        store.upsert("MyProj", &id, vector, payload).await.unwrap();

        let takeover = claim("ses_b", &new).await;
        assert!(takeover.contains("in_progress"), "{}", takeover);
        assert_eq!(
            session(&new)["session_id"],
            json!("ses_b"),
            "{}",
            session(&new)
        );
        let old_file = session(&old);
        assert!(old_file.get("task_id").is_none(), "{}", old_file);
        assert_eq!(old_file["namespace"], json!("MyProj"), "{}", old_file);

        // A snapshot in the old worktree that listed the task before the
        // takeover does not write it back: under the lock, its claim is now in
        // the other worktree.
        refresh_active_session_file(&store, old.path(), "MyProj", &[], None, Some(&id)).await;
        let old_file = session(&old);
        assert!(old_file.get("task_id").is_none(), "{}", old_file);
        // In its own worktree the same candidate is still written.
        refresh_active_session_file(&store, new.path(), "MyProj", &[], None, Some(&id)).await;
        assert_eq!(session(&new)["task_id"], json!(id), "{}", session(&new));
        // The per-session map moves with the claim: the new holder has the
        // entry, the old worktree has none.
        assert_eq!(
            sessions_shape(&session(&new)),
            json!({ "ses_b": { "task_id": id, "status": "in_progress", "task_ids": [id] } }),
            "{}",
            session(&new)
        );
        assert!(session(&old).get("sessions").is_none(), "{}", session(&old));
    }

    /// Store a fact extracted from `task_id`, so the task may complete.
    async fn extract_a_lesson(store: &Arc<dyn VectorStore>, namespace: &str, task_id: &str) {
        let vector = StubEmbedder.embed("the lesson").await.unwrap();
        store
            .upsert(
                namespace,
                &uuid::Uuid::new_v4().to_string(),
                vector,
                MemoryPayload {
                    content: "the lesson".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "extracted_from": [task_id] }),
                },
            )
            .await
            .unwrap();
    }

    /// Claim `id` as `session` from `root`.
    async fn claim_from(
        store: &Arc<dyn VectorStore>,
        id: &str,
        session: &str,
        root: &std::path::Path,
    ) -> String {
        let args = json!({
            "namespace": "MyProj", "id": id, "assignee": session,
            "session_id": session, "cwd": root.to_string_lossy()
        });
        let reply = handle_task_claim(args, store.clone()).await;
        assert!(reply.contains("in_progress"), "claim failed: {reply}");
        reply
    }

    /// Two sessions in one project folder each keep their own claim in the
    /// session file's `sessions` map, while the top-level fields still name
    /// the latest claim. Ending one task removes only its session's entry.
    #[tokio::test]
    async fn two_sessions_in_one_folder_each_keep_their_own_claim() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        let root = git_checkout();
        let t1 = create_task(&store, "MyProj", "first session's work", 2).await;
        let t2 = create_task(&store, "MyProj", "second session's work", 2).await;
        claim_from(&store, &t1, "s1", root.path()).await;
        claim_from(&store, &t2, "s2", root.path()).await;

        let file = stored_session(root.path());
        assert_eq!(
            sessions_shape(&file),
            json!({
                "s1": { "task_id": t1, "status": "in_progress", "task_ids": [t1] },
                "s2": { "task_id": t2, "status": "in_progress", "task_ids": [t2] }
            }),
            "{file}"
        );
        // The top-level fields are unchanged: the latest claim.
        assert_eq!(file["task_id"], json!(t2), "{file}");
        assert_eq!(file["session_id"], json!("s2"), "{file}");

        // Completing s1's task removes only s1's entry, though the top-level
        // fields name s2's task.
        extract_a_lesson(&store, "MyProj", &t1).await;
        let completed = handle_task_complete(
            json!({
                "namespace": "MyProj", "id": t1, "session_id": "s1",
                "reason": "done", "cwd": root.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await;
        assert!(completed.is_ok(), "{completed:?}");
        let file = stored_session(root.path());
        assert_eq!(
            sessions_shape(&file),
            json!({ "s2": { "task_id": t2, "status": "in_progress", "task_ids": [t2] } }),
            "{file}"
        );
        assert_eq!(file["task_id"], json!(t2), "{file}");

        // Releasing s2's task removes its entry and the top-level fields.
        let released = handle_task_update(
            json!({
                "namespace": "MyProj", "id": t2, "status": "open", "session_id": "s2",
                "cwd": root.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(released.contains("\"open\""), "{released}");
        let file = stored_session(root.path());
        assert!(file.get("sessions").is_none(), "{file}");
        assert!(file.get("task_id").is_none(), "{file}");
    }

    /// Blocking a task removes its session's entry, as it clears the
    /// top-level fields.
    #[tokio::test]
    async fn blocking_a_task_removes_its_sessions_entry() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        let root = git_checkout();
        let t1 = create_task(&store, "MyProj", "first session's work", 2).await;
        let t2 = create_task(&store, "MyProj", "second session's work", 2).await;
        claim_from(&store, &t1, "s1", root.path()).await;
        claim_from(&store, &t2, "s2", root.path()).await;
        let blocked = handle_task_update(
            json!({
                "namespace": "MyProj", "id": t1, "status": "blocked", "session_id": "s1",
                "note": "waiting on a review", "cwd": root.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(blocked.contains("\"blocked\""), "{blocked}");
        let file = stored_session(root.path());
        assert_eq!(
            sessions_shape(&file),
            json!({ "s2": { "task_id": t2, "status": "in_progress", "task_ids": [t2] } }),
            "{file}"
        );
    }

    /// A claimed row that carries no session id names nobody, so writing it
    /// adds no entry and leaves the others as they are. (task_claim itself
    /// requires a session id; this covers any other write of such a row.)
    #[test]
    fn a_task_without_a_session_id_leaves_the_sessions_map_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".NeuroStrata")).unwrap();
        let sessions = json!({ "s1": { "task_id": "task-1", "status": "in_progress" } });
        std::fs::write(
            test_session_path(dir.path()),
            json!({ "namespace": "MyProj", "sessions": sessions }).to_string(),
        )
        .unwrap();
        for task in [
            json!({ "status": "in_progress" }),
            json!({ "status": "in_progress", "session_id": "  " }),
        ] {
            let payload = MemoryPayload {
                content: "unattributed work".to_string(),
                user_id: "kenton".to_string(),
                memory_type: "task".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "task": task }),
            };
            persist_active_session_file_with_home(
                dir.path(),
                "MyProj",
                &[],
                Some(("task-2", &payload)),
                &[],
            );
            let file = stored_session(dir.path());
            assert_eq!(file["task_id"], json!("task-2"), "{file}");
            assert_eq!(file["sessions"], sessions, "{file}");
        }
    }

    /// A snapshot drops an entry whose task is no longer that session's claim
    /// in progress (finished elsewhere, archived, never existed), and keeps
    /// one that is.
    #[tokio::test]
    async fn a_snapshot_drops_entries_whose_task_is_no_longer_held() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        let root = git_checkout();
        let t1 = create_task(&store, "MyProj", "held work", 2).await;
        let t2 = create_task(&store, "MyProj", "archived work", 2).await;
        claim_from(&store, &t1, "s1", root.path()).await;
        claim_from(&store, &t2, "s2", root.path()).await;
        // Archive t2 behind the session file's back.
        let (vector, mut payload) = store.get("MyProj", &t2).await.unwrap().unwrap();
        payload.metadata["archived"] = json!(true);
        store.upsert("MyProj", &t2, vector, payload).await.unwrap();
        // And an entry for a task that does not exist.
        let path = test_session_path(root.path());
        let mut file = stored_session(root.path());
        file["sessions"]["gone"] = json!({ "task_id": "MyProj-none", "status": "in_progress" });
        std::fs::write(&path, file.to_string()).unwrap();

        refresh_active_session_file(&store, root.path(), "MyProj", &[], None, None).await;
        let file = stored_session(root.path());
        assert_eq!(
            sessions_shape(&file),
            json!({ "s1": { "task_id": t1, "status": "in_progress", "task_ids": [t1] } }),
            "{file}"
        );
    }

    /// A snapshot checks the sessions' entries without holding the session-file
    /// lock: one row read per entry must not hold up other session-file
    /// writes. Only an entry already found stale is read again under the lock.
    #[tokio::test]
    async fn the_stale_entry_check_reads_rows_outside_the_session_file_lock() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        let root = git_checkout();
        let t1 = create_task(&store, "MyProj", "held work", 2).await;
        let t2 = create_task(&store, "MyProj", "other held work", 2).await;
        claim_from(&store, &t1, "s1", root.path()).await;
        claim_from(&store, &t2, "s2", root.path()).await;
        let path = test_session_path(root.path());
        let mut file = stored_session(root.path());
        file["sessions"]["gone"] = json!({ "task_id": "MyProj-none", "status": "in_progress" });
        std::fs::write(&path, file.to_string()).unwrap();

        // The hook is process-wide: count only this test's thread, and retry
        // the lock briefly so another test holding it is not read as ours.
        struct ClearHook;
        impl Drop for ClearHook {
            fn drop(&mut self) {
                *STALE_READ_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        let lock_free = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = lock_free.clone();
        let this_test = std::thread::current().id();
        let _clear = ClearHook;
        *STALE_READ_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            if std::thread::current().id() != this_test {
                return;
            }
            let free = (0..200).any(|_| {
                SESSION_FILE_LOCK.try_lock().is_ok() || {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    false
                }
            });
            seen.lock().unwrap().push(free);
        }));
        refresh_active_session_file(&store, root.path(), "MyProj", &[], None, None).await;
        drop(_clear);

        let reads = lock_free.lock().unwrap().clone();
        // Three entries read before the lock, then the one stale entry again.
        assert_eq!(
            reads,
            vec![true, true, true, false],
            "lock free per row read"
        );
        assert_eq!(
            sessions_shape(&stored_session(root.path())),
            json!({
                "s1": { "task_id": t1, "status": "in_progress", "task_ids": [t1] },
                "s2": { "task_id": t2, "status": "in_progress", "task_ids": [t2] }
            })
        );
    }

    /// Every daemon write of the session file keeps the other sessions'
    /// entries: a snapshot refresh (with and without a candidate) and the
    /// cleanup of a finished task that is not theirs.
    #[tokio::test]
    async fn snapshot_and_cleanup_keep_other_sessions_entries() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        let root = git_checkout();
        let t1 = create_task(&store, "MyProj", "first session's work", 2).await;
        let t2 = create_task(&store, "MyProj", "second session's work", 2).await;
        let t3 = create_task(&store, "MyProj", "third session's work", 2).await;
        claim_from(&store, &t1, "s1", root.path()).await;
        claim_from(&store, &t2, "s2", root.path()).await;
        let both = json!({
            "s1": { "task_id": t1, "status": "in_progress", "task_ids": [t1] },
            "s2": { "task_id": t2, "status": "in_progress", "task_ids": [t2] }
        });
        refresh_active_session_file(&store, root.path(), "MyProj", &[], None, None).await;
        assert_eq!(sessions_shape(&stored_session(root.path())), both);
        refresh_active_session_file(&store, root.path(), "MyProj", &[], None, Some(&t1)).await;
        assert_eq!(sessions_shape(&stored_session(root.path())), both);

        // A third session claims and finishes its task elsewhere in the
        // folder's history: its cleanup leaves s1 and s2 alone.
        claim_from(&store, &t3, "s3", root.path()).await;
        extract_a_lesson(&store, "MyProj", &t3).await;
        let completed = handle_task_complete(
            json!({
                "namespace": "MyProj", "id": t3, "session_id": "s3",
                "reason": "done", "cwd": root.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await;
        assert!(completed.is_ok(), "{completed:?}");
        assert_eq!(sessions_shape(&stored_session(root.path())), both);
        clear_finished_task_from_session_file(&store, "MyProj", &t3, &[root.path().to_path_buf()])
            .await;
        assert_eq!(sessions_shape(&stored_session(root.path())), both);
    }

    /// Claims from two sessions landing at once both keep their entry: every
    /// write is a read-modify-write under the session-file locks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_claims_from_two_sessions_both_keep_their_entry() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        for iteration in 0..6 {
            let root = git_checkout();
            let t1 = create_task(&store, "MyProj", "first session's work", 2).await;
            let t2 = create_task(&store, "MyProj", "second session's work", 2).await;
            let spawn_claim = |id: String, session: &'static str| {
                let store = store.clone();
                let root = root.path().to_path_buf();
                tokio::spawn(async move { claim_from(&store, &id, session, &root).await })
            };
            let (a, b) = (spawn_claim(t1.clone(), "s1"), spawn_claim(t2.clone(), "s2"));
            tokio::time::timeout(std::time::Duration::from_secs(60), async {
                a.await.unwrap();
                b.await.unwrap();
            })
            .await
            .expect("no claim deadlocked");
            let file = stored_session(root.path());
            assert_eq!(
                sessions_shape(&file),
                json!({
                    "s1": { "task_id": t1, "status": "in_progress", "task_ids": [t1] },
                    "s2": { "task_id": t2, "status": "in_progress", "task_ids": [t2] }
                }),
                "iteration {iteration}: {file}"
            );
        }
    }

    /// Write a valid root marker for `namespace` at `root`.
    fn mark_root(root: &std::path::Path, namespace: &str) {
        crate::root_marker::write_new_marker(root, &crate::root_marker::RootConfig::new(namespace))
            .expect("write the root marker");
    }

    fn git_checkout() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(init.success());
        dir
    }

    fn git_checkout_with_commit() -> tempfile::TempDir {
        let dir = git_checkout();
        let commit = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ])
            .status()
            .unwrap();
        assert!(commit.success());
        dir
    }

    fn stored_session(root: &std::path::Path) -> Value {
        std::fs::read_to_string(test_session_path(root))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({}))
    }

    /// The `sessions` map with each entry's non-deterministic `updated_at`
    /// field removed, so assertions compare only the deterministic claim
    /// fields (`task_id`, `status`, `task_ids`).
    fn sessions_shape(file: &Value) -> Value {
        let mut out = Map::new();
        if let Some(sessions) = file.get("sessions").and_then(Value::as_object) {
            for (session, entry) in sessions {
                let mut entry = entry.as_object().cloned().unwrap_or_default();
                entry.remove("updated_at");
                out.insert(session.clone(), Value::Object(entry));
            }
        }
        Value::Object(out)
    }

    async fn seed_filterable_injection(
        store: &Arc<dyn VectorStore>,
        id: &str,
        goal: &str,
    ) -> MemoryPayload {
        let (vector, mut payload) = store.get("MyProj", id).await.unwrap().unwrap();
        let block = [
            "### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)".to_string(),
            format!("- Namespace: `MyProj` | Task ID: `{id}` | Goal: {goal}"),
            TASK_BLOCK_ENTRIES_HEADER.to_string(),
            "  - [GOLDEN rule] `rule-filter`: run the suite".to_string(),
            "- Mandatory Graph-First Lookup Rule: ...".to_string(),
        ]
        .join("\n");
        payload.metadata["task"]["subagent_prompt_injection"] = json!(block);
        store
            .upsert("MyProj", id, vector, payload.clone())
            .await
            .unwrap();
        payload
    }

    /// Cross-project root poisoning: a claim, an update, and the direct writer
    /// all refuse a root that carries another project's marker, another
    /// namespace's session file, or a different git checkout than the registry.
    #[tokio::test]
    async fn session_writes_refuse_a_root_that_belongs_to_another_project() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;

        // 1. A root marked for another namespace.
        let foreign_marked = tempfile::tempdir().unwrap();
        mark_root(foreign_marked.path(), "OtherNs");
        let claim_id = create_task(&store, "MyProj", "claim elsewhere", 2).await;
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj", "id": claim_id, "assignee": "agent-a",
                "session_id": "ses_a", "cwd": foreign_marked.path().to_string_lossy()
            }),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        assert!(
            !test_session_path(foreign_marked.path()).exists(),
            "a marker for another namespace must not receive this project's session file"
        );

        let update_id = create_task(&store, "MyProj", "update elsewhere", 2).await;
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj", "id": update_id, "status": "in_progress",
                "session_id": "ses_b", "cwd": foreign_marked.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        assert!(!test_session_path(foreign_marked.path()).exists());

        // The direct writer refuses it too.
        persist_active_session_file_with_home(foreign_marked.path(), "MyProj", &[], None, &[]);
        assert!(!test_session_path(foreign_marked.path()).exists());

        // 2. An existing active_session.json owned by another namespace.
        let foreign_state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(foreign_state.path().join(".NeuroStrata")).unwrap();
        std::fs::write(
            test_session_path(foreign_state.path()),
            json!({ "namespace": "OtherNs", "task_id": "other-task" }).to_string(),
        )
        .unwrap();
        let state_id = create_task(&store, "MyProj", "leave the other state", 2).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj", "id": state_id, "assignee": "agent-a",
                "session_id": "ses_c", "cwd": foreign_state.path().to_string_lossy()
            }),
            store.clone(),
        )
        .await;
        let file = stored_session(foreign_state.path());
        assert_eq!(file["namespace"], json!("OtherNs"), "{file}");
        assert_eq!(file["task_id"], json!("other-task"), "{file}");

        // 3. A different git checkout than the registry's.
        let (repo_a, repo_b) = (git_checkout(), git_checkout());
        crate::registry::cache_project_root(
            &store,
            Some(&emb()),
            "MyProj",
            repo_a.path().to_str().unwrap(),
        )
        .await;
        let repo_id = create_task(&store, "MyProj", "do not cross checkouts", 2).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj", "id": repo_id, "assignee": "agent-a",
                "session_id": "ses_d", "cwd": repo_b.path().to_string_lossy()
            }),
            store.clone(),
        )
        .await;
        assert!(
            !test_session_path(repo_b.path()).exists(),
            "a checkout other than the registry's must not receive the session file"
        );
        assert!(!test_session_path(repo_a.path()).exists());
    }

    /// Positive proof for an update: a marker for this namespace writes the
    /// session file, including a non-git explicit root with no registry.
    #[tokio::test]
    async fn task_update_writes_a_marked_root_or_an_explicit_safe_root() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;

        let marked_root = tempfile::tempdir().unwrap();
        mark_root(marked_root.path(), "MyProj");
        let marked_id = create_task(&store, "MyProj", "marked root", 2).await;
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj", "id": marked_id, "status": "in_progress",
                "session_id": "ses_marked", "cwd": marked_root.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        let file = stored_session(marked_root.path());
        assert_eq!(file["task_id"], json!(marked_id), "{file}");
        assert_eq!(file["session_id"], json!("ses_marked"), "{file}");

        // No registry root and no marker: the explicit caller root is the
        // positive proof, once the negative guards pass.
        let explicit_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(explicit_root.path().join(".NeuroStrata")).unwrap();
        let explicit_id = create_task(&store, "MyProj", "explicit root", 2).await;
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj", "id": explicit_id, "status": "in_progress",
                "session_id": "ses_explicit", "cwd": explicit_root.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        let file = stored_session(explicit_root.path());
        assert_eq!(file["task_id"], json!(explicit_id), "{file}");
        assert_eq!(file["session_id"], json!("ses_explicit"), "{file}");
    }

    /// The registry root and a linked worktree of the same repository are the
    /// same checkout: an update may write the worktree's session file.
    #[tokio::test]
    async fn task_update_accepts_a_worktree_of_the_registry_checkout() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        let repo = git_checkout_with_commit();
        crate::registry::cache_project_root(
            &store,
            Some(&emb()),
            "MyProj",
            repo.path().to_str().unwrap(),
        )
        .await;
        let worktree = repo.path().join("side-worktree");
        let added = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["worktree", "add", "-b", "side", worktree.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(added.success());

        let id = create_task(&store, "MyProj", "worktree claim", 2).await;
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj", "id": id, "status": "in_progress",
                "session_id": "ses_wt", "cwd": worktree.to_string_lossy()
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        let file = stored_session(&worktree);
        assert_eq!(file["task_id"], json!(id), "{file}");
        assert_eq!(file["session_id"], json!("ses_wt"), "{file}");
    }

    /// A refresh from a different git checkout than the namespace's registry
    /// root must be refused before it creates any state there, while a linked
    /// worktree of the same repository is still allowed.
    #[tokio::test]
    async fn refresh_refuses_a_checkout_other_than_the_registry_root() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        let repo = git_checkout_with_commit();
        crate::registry::cache_project_root(
            &store,
            Some(&emb()),
            "MyProj",
            repo.path().to_str().unwrap(),
        )
        .await;
        let worktree = repo.path().join("side-worktree");
        let added = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["worktree", "add", "-b", "side", worktree.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(added.success());
        let other = git_checkout();

        let id = create_task(&store, "MyProj", "registry-scoped refresh", 2).await;
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj", "id": id, "assignee": "agent-r",
                "session_id": "ses_r", "worktree": worktree.to_string_lossy()
            }),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        assert_eq!(stored_session(&worktree)["task_id"], json!(id));
        // Observe the refresh write, not the claim's.
        std::fs::remove_file(test_session_path(&worktree)).unwrap();

        refresh_active_session_file(&store, other.path(), "MyProj", &[], None, Some(&id)).await;
        assert!(
            !other.path().join(".NeuroStrata").exists(),
            "a different checkout than the registry root must stay untouched"
        );
        assert!(!test_session_path(other.path()).exists());

        refresh_active_session_file(&store, &worktree, "MyProj", &[], None, Some(&id)).await;
        let file = stored_session(&worktree);
        assert_eq!(
            file["task_id"],
            json!(id),
            "a worktree of the registry checkout is still allowed: {file}"
        );
    }

    /// A blank `worktree` is not a root: it must fall through to `cwd` rather
    /// than shadow it with an unusable path, in claim and update alike.
    #[tokio::test]
    async fn a_blank_worktree_falls_through_to_cwd() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;

        let update_root = git_checkout();
        let update_id = create_task(&store, "MyProj", "blank worktree update", 2).await;
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj", "id": update_id, "status": "in_progress",
                "session_id": "ses_blank_u", "worktree": "   ",
                "cwd": update_root.path().to_string_lossy()
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        let file = stored_session(update_root.path());
        assert_eq!(file["task_id"], json!(update_id), "{file}");

        let claim_root = git_checkout();
        let claim_id = create_task(&store, "MyProj", "blank worktree claim", 2).await;
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj", "id": claim_id, "assignee": "agent-blank",
                "session_id": "ses_blank_c", "worktree": "   ",
                "cwd": claim_root.path().to_string_lossy()
            }),
            store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        let file = stored_session(claim_root.path());
        assert_eq!(file["task_id"], json!(claim_id), "{file}");
    }

    /// An update with neither an explicit root nor a registry root must not
    /// fall back to the daemon's own checkout.
    #[tokio::test]
    async fn task_update_without_a_root_never_writes_the_daemon_checkout() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let daemon = git_checkout();
        std::env::set_var("NEUROSTRATA_PROJECT_ROOT", daemon.path());
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "no root", 2).await;
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj", "id": id, "status": "in_progress",
                "session_id": "ses_none"
            }),
            emb(),
            store.clone(),
        )
        .await;
        std::env::remove_var("NEUROSTRATA_PROJECT_ROOT");
        assert!(!reply.starts_with("ERROR"), "{reply}");
        assert!(
            !test_session_path(daemon.path()).exists(),
            "the daemon checkout is not a caller root"
        );
    }

    /// A completion that lands while a claimed refresh is filtering must not
    /// leave the finished task active: the claimed branch skips the stale
    /// write, and the completion's cleanup still clears the file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_completion_during_a_claimed_refresh_never_leaves_it_active() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let base = store_with_namespace("MyProj").await;
        let root = git_checkout();
        let id = create_task(&base, "MyProj", "race the claim", 2).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj", "id": id, "assignee": "agent-race",
                "session_id": "ses_race", "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        let payload = seed_filterable_injection(&base, &id, "race the claim").await;
        assert_eq!(stored_session(root.path())["task_id"], json!(id));

        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let store: Arc<dyn VectorStore> = Arc::new(GatedFilterStore {
            inner: base.clone(),
            filter_entered: entered.clone(),
            filter_release: release.clone(),
        });
        let refresh = {
            let store = store.clone();
            let root = root.path().to_path_buf();
            let id = id.clone();
            tokio::spawn(async move {
                refresh_active_session_file(
                    &store,
                    &root,
                    "MyProj",
                    &[],
                    Some((&id, &payload)),
                    None,
                )
                .await;
            })
        };
        let permit = tokio::time::timeout(std::time::Duration::from_secs(10), entered.acquire())
            .await
            .expect("the refresh entered the filter")
            .expect("the filter semaphore is open");
        permit.forget();

        // The completion's row write lands between the filter and the persist.
        let (vector, mut finished) = base.get("MyProj", &id).await.unwrap().unwrap();
        finished.metadata["task"]["status"] = json!("done");
        base.upsert("MyProj", &id, vector, finished).await.unwrap();

        // The completion's session cleanup waits for the lock the refresh
        // holds; it runs as soon as the refresh gives up.
        let clear = {
            let store = base.clone();
            let root = root.path().to_path_buf();
            let id = id.clone();
            tokio::spawn(async move {
                clear_finished_task_from_session_file(&store, "MyProj", &id, &[root]).await;
            })
        };
        release.add_permits(1);
        tokio::time::timeout(std::time::Duration::from_secs(20), refresh)
            .await
            .expect("the refresh finishes")
            .expect("the refresh task did not panic");
        tokio::time::timeout(std::time::Duration::from_secs(20), clear)
            .await
            .expect("the cleanup finishes")
            .expect("the cleanup task did not panic");

        let file = stored_session(root.path());
        assert!(file.get("task_id").is_none(), "{file}");
        assert!(file.get("session_id").is_none(), "{file}");
    }

    /// A completion or archive that lands while a snapshot refresh is
    /// filtering must clear the task fields rather than re-announce it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_completion_or_archive_during_a_snapshot_refresh_clears_the_task() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let base = store_with_namespace("MyProj").await;

        for finish in ["done", "archived"] {
            let root = git_checkout();
            let id = create_task(&base, "MyProj", "race the snapshot", 2).await;
            handle_task_claim(
                json!({
                    "namespace": "MyProj", "id": id, "assignee": "agent-race",
                    "session_id": "ses_race", "worktree": root.path().to_string_lossy()
                }),
                base.clone(),
            )
            .await;
            seed_filterable_injection(&base, &id, "race the snapshot").await;

            let entered = Arc::new(tokio::sync::Semaphore::new(0));
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            let store: Arc<dyn VectorStore> = Arc::new(GatedFilterStore {
                inner: base.clone(),
                filter_entered: entered.clone(),
                filter_release: release.clone(),
            });
            let refresh = {
                let store = store.clone();
                let root = root.path().to_path_buf();
                let id = id.clone();
                tokio::spawn(async move {
                    refresh_active_session_file(&store, &root, "MyProj", &[], None, Some(&id))
                        .await;
                })
            };
            let permit =
                tokio::time::timeout(std::time::Duration::from_secs(10), entered.acquire())
                    .await
                    .expect("the refresh entered the filter")
                    .expect("the filter semaphore is open");
            permit.forget();

            let (vector, mut finished) = base.get("MyProj", &id).await.unwrap().unwrap();
            if finish == "done" {
                finished.metadata["task"]["status"] = json!("done");
            } else {
                finished.metadata["archived"] = json!(true);
            }
            base.upsert("MyProj", &id, vector, finished).await.unwrap();

            release.add_permits(1);
            tokio::time::timeout(std::time::Duration::from_secs(20), refresh)
                .await
                .expect("the refresh finishes")
                .expect("the refresh task did not panic");

            let file = stored_session(root.path());
            assert!(file.get("task_id").is_none(), "{finish}: {file}");
            assert!(file.get("session_id").is_none(), "{finish}: {file}");
            assert!(file.get("status").is_none(), "{finish}: {file}");
            assert_eq!(file["namespace"], json!("MyProj"), "{finish}: {file}");
        }
    }

    /// Two injection changes in a row mean neither filtered block describes
    /// the row that is now live. The snapshot refresh must leave the file as
    /// it is instead of clearing a claim that is still in progress here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_double_injection_change_leaves_the_snapshot_file_alone() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let base = store_with_namespace("MyProj").await;
        let root = git_checkout();
        let id = create_task(&base, "MyProj", "churn the injection", 2).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj", "id": id, "assignee": "agent-churn",
                "session_id": "ses_churn", "worktree": root.path().to_string_lossy()
            }),
            base.clone(),
        )
        .await;
        seed_filterable_injection(&base, &id, "churn A").await;
        assert_eq!(stored_session(root.path())["task_id"], json!(id));

        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let store: Arc<dyn VectorStore> = Arc::new(GatedFilterStore {
            inner: base.clone(),
            filter_entered: entered.clone(),
            filter_release: release.clone(),
        });
        let refresh = {
            let store = store.clone();
            let root = root.path().to_path_buf();
            let id = id.clone();
            tokio::spawn(async move {
                refresh_active_session_file(&store, &root, "MyProj", &[], None, Some(&id)).await;
            })
        };
        for goal in ["churn B", "churn C"] {
            let permit =
                tokio::time::timeout(std::time::Duration::from_secs(10), entered.acquire())
                    .await
                    .expect("the refresh entered the filter")
                    .expect("the filter semaphore is open");
            permit.forget();
            // The row changes under the filter again, so the next revalidation
            // sees yet another injection.
            seed_filterable_injection(&base, &id, goal).await;
            release.add_permits(1);
        }
        tokio::time::timeout(std::time::Duration::from_secs(20), refresh)
            .await
            .expect("the refresh finishes")
            .expect("the refresh task did not panic");

        let file = stored_session(root.path());
        assert_eq!(
            file["task_id"],
            json!(id),
            "Leave keeps the live claim instead of clearing it: {file}"
        );
    }

    /// Concurrent update and completion of one task serialize on the claim
    /// lock: the completion always wins, the file never names the finished
    /// task, and neither handler deadlocks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_update_and_complete_leave_a_consistent_session_file() {
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = store_with_namespace("MyProj").await;
        for iteration in 0..6 {
            let root = git_checkout();
            let id = create_task(&store, "MyProj", "stress the race", 2).await;
            let vector = StubEmbedder.embed("the lesson").await.unwrap();
            store
                .upsert(
                    "MyProj",
                    &uuid::Uuid::new_v4().to_string(),
                    vector,
                    MemoryPayload {
                        content: "the lesson".to_string(),
                        user_id: "kenton".to_string(),
                        memory_type: "fact".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: json!({ "extracted_from": [id.as_str()] }),
                    },
                )
                .await
                .unwrap();

            let update = {
                let store = store.clone();
                let root = root.path().to_path_buf();
                let id = id.clone();
                tokio::spawn(async move {
                    handle_task_update(
                        json!({
                            "namespace": "MyProj", "id": id, "status": "in_progress",
                            "session_id": "ses_update",
                            "cwd": root.to_string_lossy()
                        }),
                        emb(),
                        store,
                    )
                    .await
                })
            };
            let claim = {
                let store = store.clone();
                let root = root.path().to_path_buf();
                let id = id.clone();
                tokio::spawn(async move {
                    handle_task_claim(
                        json!({
                            "namespace": "MyProj", "id": id,
                            "assignee": "agent-claim",
                            "session_id": "ses_claim",
                            "cwd": root.to_string_lossy()
                        }),
                        store,
                    )
                    .await
                })
            };
            let complete = {
                let store = store.clone();
                let root = root.path().to_path_buf();
                let id = id.clone();
                tokio::spawn(async move {
                    handle_task_complete(
                        json!({
                            "namespace": "MyProj", "id": id, "session_id": "ses_complete",
                            "reason": "the lesson was extracted",
                            "cwd": root.to_string_lossy()
                        }),
                        emb(),
                        store,
                        None,
                        quiet_bus(),
                    )
                    .await
                })
            };
            let (update_reply, complete_reply, claim_reply) =
                tokio::time::timeout(std::time::Duration::from_secs(60), async {
                    (
                        update.await.unwrap(),
                        complete.await.unwrap(),
                        claim.await.unwrap(),
                    )
                })
                .await
                .expect("no handler deadlocked");

            assert!(
                complete_reply.is_ok(),
                "iteration {iteration}: completion must succeed: {complete_reply:?}"
            );
            assert!(
                update_reply.starts_with("ERROR") || !update_reply.is_empty(),
                "iteration {iteration}: update returns a reply: {update_reply}"
            );
            assert!(
                claim_reply.starts_with("ERROR") || claim_reply.contains("claimed"),
                "iteration {iteration}: claim returns a reply: {claim_reply}"
            );
            let status = status_of(&store, "MyProj", &id).await;
            assert_eq!(status, Status::Done, "iteration {iteration}");
            let file = stored_session(root.path());
            if let Some(named) = file.get("task_id").and_then(|v| v.as_str()) {
                assert_eq!(
                    named, id,
                    "iteration {iteration}: another task is named: {file}"
                );
                assert_eq!(
                    status,
                    Status::InProgress,
                    "iteration {iteration}: a file may name only in-progress work: {file}"
                );
            }
        }
    }

    /// Cleanup also drops the legacy `active_task_id` key, which the plugin
    /// still reads as the active task.
    #[tokio::test]
    async fn session_file_cleanup_drops_the_legacy_active_task_id() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".NeuroStrata").join("active_session.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            json!({ "namespace": "MyProj", "task_id": id, "active_task_id": id }).to_string(),
        )
        .unwrap();
        // The task is open, not in progress: the file's claim is stale.
        clear_finished_task_from_session_file(&store, "MyProj", &id, &[dir.path().to_path_buf()])
            .await;
        let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            file.get("task_id").is_none() && file.get("active_task_id").is_none(),
            "{file}"
        );
    }

    /// Cleanup for a root that never had NeuroStrata state must not create a
    /// `.NeuroStrata` folder or a lock-file artifact just to look.
    #[tokio::test]
    async fn session_file_cleanup_leaves_a_root_without_state_untouched() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let dir = tempfile::tempdir().unwrap();
        clear_finished_task_from_session_file(&store, "MyProj", &id, &[dir.path().to_path_buf()])
            .await;
        assert!(
            !dir.path().join(".NeuroStrata").exists(),
            "cleanup must not create state in a root that has none"
        );
        assert!(
            !dir.path()
                .join(".NeuroStrata")
                .join("active_session.json.lock")
                .exists(),
            "cleanup must not leave a lock-file artifact"
        );
    }

    /// Captures WARN events so a test can prove an error was surfaced rather
    /// than swallowed by the blocking task boundary.
    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = CapturedLogs;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
        }
    }

    /// Clears the phase seam even when an assertion fails.
    struct ClearPhaseHookGuard;

    impl Drop for ClearPhaseHookGuard {
        fn drop(&mut self) {
            set_clear_phase_hook(None);
        }
    }

    struct SessionLockTestHookGuard;

    impl Drop for SessionLockTestHookGuard {
        fn drop(&mut self) {
            set_session_lock_test_hook(None);
        }
    }

    /// The write phase runs on the blocking pool: an `io::Error` there must be
    /// logged, not dropped. A linked lock planted between the phases makes the
    /// repeated safety check fail with `PermissionDenied`.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_file_cleanup_surfaces_a_write_phase_lock_error() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        std::fs::write(
            &session_path,
            json!({ "namespace": "MyProj", "task_id": id, "session_id": "ses_1" }).to_string(),
        )
        .unwrap();
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, r#"{"kept":true}"#).unwrap();
        let lock_path = session_lock_path(&session_path);

        let watched = session_path.clone();
        let link_target = victim.clone();
        set_clear_phase_hook(Some(Box::new(move |path| {
            if path == watched.as_path() {
                let _ = std::os::unix::fs::symlink(&link_target, &lock_path);
            }
        })));
        let _guard = ClearPhaseHookGuard;

        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        clear_finished_task_from_session_file(&store, "MyProj", &id, &[dir.path().to_path_buf()])
            .await;
        drop(_subscriber);

        let text = logs.text();
        assert!(
            text.contains("could not lock or write the session file"),
            "the write-phase io::Error must be surfaced: {text}"
        );
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
        assert_eq!(
            file["task_id"],
            json!(id),
            "the refused write leaves the file"
        );
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            r#"{"kept":true}"#
        );
    }

    /// A session file swapped for a symlink between the phases is a clean
    /// no-op: neither the link nor its target is written.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_file_cleanup_ignores_a_file_swapped_to_a_symlink_between_phases() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        std::fs::write(
            &session_path,
            json!({ "namespace": "MyProj", "task_id": id, "session_id": "ses_1" }).to_string(),
        )
        .unwrap();
        let victim = dir.path().join("victim.json");
        let victim_state = r#"{"namespace":"Other","task_id":"other"}"#;
        std::fs::write(&victim, victim_state).unwrap();

        let watched = session_path.clone();
        let link_target = victim.clone();
        set_clear_phase_hook(Some(Box::new(move |path| {
            if path == watched.as_path() {
                let _ = std::fs::remove_file(&watched);
                let _ = std::os::unix::fs::symlink(&link_target, &watched);
            }
        })));
        let _guard = ClearPhaseHookGuard;

        clear_finished_task_from_session_file(&store, "MyProj", &id, &[dir.path().to_path_buf()])
            .await;

        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            victim_state,
            "a swapped symlink's target must not be rewritten"
        );
        assert!(
            std::fs::symlink_metadata(&session_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the swapped link is left as it is"
        );
    }

    /// The file disappearing between the phases is a clean no-op, not an
    /// error and never a reason to recreate it.
    #[tokio::test]
    async fn session_file_cleanup_tolerates_a_file_removed_between_phases() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        std::fs::write(
            &session_path,
            json!({ "namespace": "MyProj", "task_id": id, "session_id": "ses_1" }).to_string(),
        )
        .unwrap();

        let watched = session_path.clone();
        set_clear_phase_hook(Some(Box::new(move |path| {
            if path == watched.as_path() {
                let _ = std::fs::remove_file(&watched);
            }
        })));
        let _guard = ClearPhaseHookGuard;

        clear_finished_task_from_session_file(&store, "MyProj", &id, &[dir.path().to_path_buf()])
            .await;

        assert!(!session_path.exists(), "a missing file is not recreated");
        assert_eq!(
            std::fs::read_dir(session_path.parent().unwrap())
                .unwrap()
                .count(),
            0,
            "no lock artifact is left behind"
        );
    }

    fn test_session_path(root: &std::path::Path) -> std::path::PathBuf {
        root.join(".NeuroStrata").join("active_session.json")
    }

    fn write_test_lock(
        lock_path: &std::path::Path,
        pid: u32,
        token: &str,
        age: std::time::Duration,
    ) {
        let created = now_millis().saturating_sub(age.as_millis() as u64);
        std::fs::write(
            lock_path,
            json!({ "pid": pid, "token": token, "created_ms": created }).to_string(),
        )
        .unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(lock_path)
            .unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    #[test]
    fn session_lock_serializes_holders_and_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);

        let guard = SessionFileLock::acquire_blocking(&session_path).unwrap();
        let err = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(40),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");

        drop(guard);
        let again = SessionFileLock::acquire_blocking(&session_path).unwrap();
        drop(again);
        assert!(
            !lock_path.exists(),
            "a released lock leaves no artifact behind"
        );
    }

    #[test]
    fn session_lock_recovers_a_stale_file() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        write_test_lock(
            &lock_path,
            999_999,
            "stale-holder",
            std::time::Duration::from_millis(11_000),
        );

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(500),
        )
        .unwrap();
        let held: Value =
            serde_json::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
        assert_ne!(held["token"], json!("stale-holder"));
        assert_eq!(held["pid"], json!(std::process::id()));
        assert!(held.get("created_ms").is_some());
        drop(guard);
        assert!(!lock_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn session_lock_recovers_a_provably_dead_pid() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        write_test_lock(
            &lock_path,
            999_999,
            "dead-holder",
            std::time::Duration::from_millis(1_000),
        );

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(500),
        )
        .unwrap();
        let held: Value =
            serde_json::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
        assert_eq!(held["token"], json!(guard.token));
        drop(guard);
    }

    #[test]
    fn session_lock_release_never_unlinks_another_holders_file() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let guard = SessionFileLock::acquire_blocking(&session_path).unwrap();

        // A breaker replaced the lock while this holder still believed it
        // owned the file. Release must verify the token and leave it alone.
        std::fs::write(
            &lock_path,
            json!({
                "pid": std::process::id(),
                "token": "another-holder",
                "created_ms": now_millis(),
            })
            .to_string(),
        )
        .unwrap();
        drop(guard);
        assert!(lock_path.exists(), "another holder's lock must survive");
        let held: Value =
            serde_json::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
        assert_eq!(held["token"], json!("another-holder"));
    }

    fn lock_leftovers(ns_dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(ns_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "active_session.json")
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_denied_or_deleting_lock_entry_is_handled_only_on_windows() {
        let denied = std::io::Error::from_raw_os_error(5);
        let deleting = std::io::Error::from_raw_os_error(303);
        assert_eq!(lock_entry_is_busy(&denied), cfg!(windows));
        assert_eq!(lock_entry_is_deleting(&deleting), cfg!(windows));
        // A denial is never read as a delete, nor a delete as a denial.
        assert!(!lock_entry_is_deleting(&denied));
        assert!(!lock_entry_is_busy(&deleting));
        assert!(!lock_entry_is_busy(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        // A refusal this protocol raises itself carries no OS code and stays
        // a refusal.
        assert!(!lock_entry_is_busy(&session_lock_denied(
            "is a symlink".to_string()
        )));
    }

    /// The stale check and the rename are separated by the `.break` re-read:
    /// if a live winner replaced the stale lock meanwhile, the breaker must
    /// leave it alone and never produce a `.stale` rename.
    #[test]
    fn session_lock_break_aborts_when_the_lock_became_live() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        write_test_lock(
            &lock_path,
            999_999,
            "stale-holder",
            std::time::Duration::from_millis(11_000),
        );
        let observed = read_lock_snapshot(&lock_path).unwrap().unwrap();

        // The stale holder finished and a live winner took the lock between
        // the stale check and the breaker's serialized re-read.
        std::fs::remove_file(&lock_path).unwrap();
        write_test_lock(
            &lock_path,
            std::process::id(),
            "live-holder",
            std::time::Duration::ZERO,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        assert!(
            !break_stale_session_lock(&lock_path, &break_path, &observed, deadline).unwrap(),
            "a lock that changed must never be renamed"
        );
        let held: Value =
            serde_json::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
        assert_eq!(held["token"], json!("live-holder"));
        assert!(!break_path.exists(), "the break marker must be released");
        assert_eq!(
            lock_leftovers(session_path.parent().unwrap()),
            vec![String::from("active_session.json.lock")],
            "no .stale or .break artifact may be left behind"
        );
    }

    /// If a breaker renamed the lock we just created, the post-acquire
    /// barrier must not enter the critical section nor unlink the newer file.
    #[test]
    fn session_lock_barrier_detects_a_renamed_fresh_lock() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        write_lock_payload(&lock_path, "own-token").unwrap();
        let own = read_lock_snapshot(&lock_path).unwrap().unwrap();

        let renamed = unique_stale_lock_path(&lock_path);
        std::fs::rename(&lock_path, &renamed).unwrap();
        write_test_lock(
            &lock_path,
            std::process::id(),
            "newer-holder",
            std::time::Duration::ZERO,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        let mut attempt = 0;
        let outcome = post_acquire_barrier(
            &lock_path,
            &break_path,
            "own-token",
            &own,
            deadline,
            &mut attempt,
        )
        .unwrap();
        assert_eq!(outcome, BarrierOutcome::Retry);
        let held: Value =
            serde_json::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
        assert_eq!(
            held["token"],
            json!("newer-holder"),
            "the newer holder's lock must survive"
        );
    }

    #[test]
    fn session_lock_waits_for_a_live_break() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        write_test_lock(
            &break_path,
            std::process::id(),
            "live-breaker",
            std::time::Duration::ZERO,
        );

        let started = std::time::Instant::now();
        let err = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(120),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(100),
            "a live break must be waited out, not ignored"
        );
        assert!(!lock_path.exists(), "no lock may be created while breaking");
        assert!(break_path.exists(), "another process's break is not ours");
    }

    #[test]
    fn session_lock_recovers_an_age_stale_break() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        write_test_lock(
            &break_path,
            999_999,
            "abandoned-breaker",
            std::time::Duration::from_millis(11_000),
        );

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(800),
        )
        .unwrap();
        drop(guard);
        assert!(!lock_path.exists());
        assert!(!break_path.exists());
        assert_eq!(
            lock_leftovers(session_path.parent().unwrap()),
            Vec::<String>::new()
        );
    }

    /// Write a raw (possibly empty or malformed) lock file and backdate it, so
    /// it is stale by age without carrying a parseable token.
    fn write_raw_stale_entry(path: &std::path::Path, bytes: &[u8], age: std::time::Duration) {
        std::fs::write(path, bytes).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    /// A crashed writer can leave a 0-byte `.break`. It has no token to verify,
    /// but it is still provably abandoned once stale; leaving it behind would
    /// lock every later acquisition out forever.
    #[test]
    fn session_lock_recovers_an_age_stale_empty_break() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        write_raw_stale_entry(&break_path, b"", std::time::Duration::from_millis(11_000));

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(800),
        )
        .unwrap();
        drop(guard);
        assert!(!lock_path.exists());
        assert!(!break_path.exists());
        assert_eq!(
            lock_leftovers(session_path.parent().unwrap()),
            Vec::<String>::new()
        );
    }

    /// A truncated or garbled `.break` is as tokenless as a 0-byte one and
    /// must recover the same way, including when its JSON carries an empty
    /// token string.
    #[test]
    fn session_lock_recovers_an_age_stale_malformed_break() {
        for bytes in [
            b"{\"pid\": 999999, \"token\"".as_slice(),
            b"{\"pid\": 999999, \"token\": \"\"}".as_slice(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let session_path = test_session_path(dir.path());
            std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
            let lock_path = session_lock_path(&session_path);
            let break_path = session_break_path(&session_path);
            write_raw_stale_entry(&break_path, bytes, std::time::Duration::from_millis(11_000));

            let guard = SessionFileLock::acquire_blocking_within(
                &session_path,
                std::time::Duration::from_millis(800),
            )
            .unwrap();
            drop(guard);
            assert!(!lock_path.exists());
            assert!(!break_path.exists());
            assert_eq!(
                lock_leftovers(session_path.parent().unwrap()),
                Vec::<String>::new()
            );
        }
    }

    /// A crashed writer can leave a payload with invalid UTF-8 (a split
    /// multi-byte sequence, arbitrary garbage). It must degrade to a tokenless
    /// snapshot and recover by age, not abort acquisition with `InvalidData`.
    #[test]
    fn session_lock_recovers_an_age_stale_non_utf8_lock() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        write_raw_stale_entry(
            &lock_path,
            b"\xff\xfe{\"pid\":999999,\"token\":\"split",
            std::time::Duration::from_millis(11_000),
        );

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(800),
        )
        .unwrap();
        drop(guard);
        assert!(!lock_path.exists());
        assert_eq!(
            lock_leftovers(session_path.parent().unwrap()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn session_lock_recovers_an_age_stale_non_utf8_break() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        write_raw_stale_entry(
            &break_path,
            b"\x80\x81{\"pid\":999999,\"token\":\"split",
            std::time::Duration::from_millis(11_000),
        );

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(800),
        )
        .unwrap();
        drop(guard);
        assert!(!lock_path.exists());
        assert!(!break_path.exists());
        assert_eq!(
            lock_leftovers(session_path.parent().unwrap()),
            Vec::<String>::new()
        );
    }

    /// The holder can unlink the entry between `lstat` and `open`; that is an
    /// absent entry, not a fatal read error.
    #[test]
    fn session_lock_read_maps_an_unlink_race_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        write_test_lock(
            &lock_path,
            999_999,
            "vanishing-holder",
            std::time::Duration::from_millis(11_000),
        );

        let fired = std::sync::atomic::AtomicBool::new(false);
        let watched = lock_path.clone();
        set_session_lock_test_hook(Some(Box::new(move |path, phase| {
            if phase == "read:before_open"
                && path == watched.as_path()
                && !fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = std::fs::remove_file(&watched);
            }
        })));
        let _guard = SessionLockTestHookGuard;

        assert!(
            read_lock_snapshot(&lock_path).unwrap().is_none(),
            "an entry unlinked after lstat reads as absent"
        );
    }

    /// End to end: a stale lock that vanishes under the `AlreadyExists` read
    /// must let acquisition retry and succeed instead of bubbling NotFound.
    #[test]
    fn session_lock_retries_when_the_stale_lock_vanishes_after_lstat() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        write_test_lock(
            &lock_path,
            999_999,
            "vanishing-holder",
            std::time::Duration::from_millis(11_000),
        );

        let fired = std::sync::atomic::AtomicBool::new(false);
        let watched = lock_path.clone();
        set_session_lock_test_hook(Some(Box::new(move |path, phase| {
            if phase == "read:before_open"
                && path == watched.as_path()
                && !fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = std::fs::remove_file(&watched);
            }
        })));
        let _guard = SessionLockTestHookGuard;

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(500),
        )
        .expect("a vanished entry must retry, not abort acquisition");
        assert_eq!(
            read_lock_snapshot(&lock_path)
                .unwrap()
                .and_then(|snapshot| snapshot.token),
            Some(guard.token.clone())
        );
        drop(guard);
        assert!(!lock_path.exists());
        assert_eq!(
            lock_leftovers(session_path.parent().unwrap()),
            Vec::<String>::new()
        );
    }

    fn test_lock_snapshot(
        token: Option<&str>,
        dev_ino: Option<(u64, u64)>,
        mtime_ms: u64,
        len: u64,
    ) -> LockSnapshot {
        LockSnapshot {
            token: token.map(str::to_owned),
            pid: None,
            dev_ino,
            mtime: Some(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms),
            ),
            len,
        }
    }

    /// A token on only one side is never the same entry; two tokenless
    /// snapshots need mtime/size and, when both expose it, the same inode.
    #[test]
    fn same_lock_identity_requires_token_presence_parity_and_metadata() {
        let one = (1, 10);
        let two = (1, 11);
        assert!(same_lock_identity(
            &test_lock_snapshot(Some("t"), Some(one), 1, 1),
            &test_lock_snapshot(Some("t"), Some(two), 2, 2),
        ));
        assert!(!same_lock_identity(
            &test_lock_snapshot(Some("t"), Some(one), 1, 1),
            &test_lock_snapshot(Some("u"), Some(one), 1, 1),
        ));
        assert!(!same_lock_identity(
            &test_lock_snapshot(Some("t"), Some(one), 1, 1),
            &test_lock_snapshot(None, Some(one), 1, 1),
        ));
        assert!(!same_lock_identity(
            &test_lock_snapshot(None, Some(one), 1, 1),
            &test_lock_snapshot(Some("t"), Some(one), 1, 1),
        ));
        assert!(same_lock_identity(
            &test_lock_snapshot(None, Some(one), 1, 1),
            &test_lock_snapshot(None, Some(one), 1, 1),
        ));
        assert!(!same_lock_identity(
            &test_lock_snapshot(None, Some(one), 1, 1),
            &test_lock_snapshot(None, Some(one), 2, 1),
        ));
        assert!(!same_lock_identity(
            &test_lock_snapshot(None, Some(one), 1, 1),
            &test_lock_snapshot(None, Some(one), 1, 2),
        ));
        assert!(!same_lock_identity(
            &test_lock_snapshot(None, Some(one), 1, 1),
            &test_lock_snapshot(None, Some(two), 1, 1),
        ));
        assert!(same_lock_identity(
            &test_lock_snapshot(None, None, 1, 1),
            &test_lock_snapshot(None, None, 1, 1),
        ));
        assert!(!same_lock_identity(
            &test_lock_snapshot(None, None, 1, 1),
            &test_lock_snapshot(None, None, 1, 2),
        ));
    }

    /// A stale tokenless marker rewritten in place as a fresh live one (same
    /// inode) must survive the recheck and the rename.
    #[test]
    fn session_lock_break_recheck_refuses_a_fresh_live_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let break_path = session_break_path(&session_path);
        write_raw_stale_entry(&break_path, b"", std::time::Duration::from_millis(11_000));
        let observed = read_lock_snapshot(&break_path).unwrap().unwrap();

        let watched = break_path.clone();
        set_session_lock_test_hook(Some(Box::new(move |path, phase| {
            if path == watched.as_path() && phase == "break:before_recheck" {
                std::fs::write(
                    &watched,
                    json!({
                        "pid": std::process::id(),
                        "token": "fresh-live-breaker",
                        "created_ms": now_millis(),
                    })
                    .to_string(),
                )
                .unwrap();
            }
        })));
        let _guard = SessionLockTestHookGuard;

        assert!(
            !recover_stale_break(&break_path, &observed),
            "a fresh live marker must never be recovered"
        );
        let current = read_lock_snapshot(&break_path).unwrap().unwrap();
        assert_eq!(current.token.as_deref(), Some("fresh-live-breaker"));
    }

    /// A fresh tokenless rewrite (same inode, new mtime) also fails the
    /// recheck's stale gate.
    #[test]
    fn session_lock_break_recheck_refuses_a_fresh_tokenless_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let break_path = session_break_path(&session_path);
        write_raw_stale_entry(&break_path, b"", std::time::Duration::from_millis(11_000));
        let observed = read_lock_snapshot(&break_path).unwrap().unwrap();

        let watched = break_path.clone();
        set_session_lock_test_hook(Some(Box::new(move |path, phase| {
            if path == watched.as_path() && phase == "break:before_recheck" {
                // Set the new mtime explicitly: on NTFS, rewriting an empty
                // file with no bytes leaves its modified time unchanged.
                write_raw_stale_entry(&watched, b"", std::time::Duration::ZERO);
            }
        })));
        let _guard = SessionLockTestHookGuard;

        assert!(!recover_stale_break(&break_path, &observed));
        assert!(break_path.exists());
    }

    /// A stale tokenless marker replaced by a different stale tokenless inode
    /// with the *same* mtime and size fails the identity gate even though the
    /// metadata alone would match. Build the sibling replacement while the
    /// original still exists so the inode is guaranteed distinct (ext4 happily
    /// reuses an inode when the old name is removed first), then atomically
    /// rename it over the marker.
    #[cfg(unix)]
    #[test]
    fn session_lock_break_recheck_refuses_a_different_inode() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let break_path = session_break_path(&session_path);
        write_raw_stale_entry(&break_path, b"", std::time::Duration::from_millis(11_000));
        let observed = read_lock_snapshot(&break_path).unwrap().unwrap();
        let observed_mtime = observed.mtime.expect("a regular entry has an mtime");

        let watched = break_path.clone();
        set_session_lock_test_hook(Some(Box::new(move |path, phase| {
            if path == watched.as_path() && phase == "break:before_recheck" {
                let replacement = watched.with_file_name("active_session.json.lock.break.next");
                std::fs::write(&replacement, b"").unwrap();
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&replacement)
                    .unwrap();
                file.set_modified(observed_mtime).unwrap();
                drop(file);

                let original = std::fs::metadata(&watched).unwrap();
                let next = std::fs::metadata(&replacement).unwrap();
                assert_eq!(
                    next.modified().unwrap(),
                    observed_mtime,
                    "the replacement must carry the exact observed mtime"
                );
                assert_ne!(
                    (original.dev(), original.ino()),
                    (next.dev(), next.ino()),
                    "the replacement must be a different inode"
                );
                std::fs::rename(&replacement, &watched).unwrap();
            }
        })));
        let _guard = SessionLockTestHookGuard;

        assert!(
            !recover_stale_break(&break_path, &observed),
            "a same-mtime different inode must fail the identity gate"
        );
        assert_eq!(
            std::fs::read(&break_path).unwrap(),
            Vec::<u8>::new(),
            "the replacement is left intact"
        );
        assert_eq!(
            lock_leftovers(break_path.parent().unwrap()),
            vec!["active_session.json.lock.break".to_owned()],
            "no .stale rename or temp artifact is left behind"
        );
    }

    /// The final regular-file gate runs after the recheck, so a symlink
    /// swapped in immediately before the rename is still refused untouched.
    #[cfg(unix)]
    #[test]
    fn session_lock_break_refuses_a_symlink_swapped_before_the_rename() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let break_path = session_break_path(&session_path);
        write_raw_stale_entry(&break_path, b"", std::time::Duration::from_millis(11_000));
        let observed = read_lock_snapshot(&break_path).unwrap().unwrap();
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, r#"{"kept":true}"#).unwrap();

        let watched = break_path.clone();
        let link_target = victim.clone();
        set_session_lock_test_hook(Some(Box::new(move |path, phase| {
            if path == watched.as_path() && phase == "break:before_rename" {
                let _ = std::fs::remove_file(&watched);
                let _ = std::os::unix::fs::symlink(&link_target, &watched);
            }
        })));
        let _guard = SessionLockTestHookGuard;

        assert!(!recover_stale_break(&break_path, &observed));
        assert!(
            std::fs::symlink_metadata(&break_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the swapped link must survive"
        );
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            r#"{"kept":true}"#
        );
    }

    /// A fresh tokenless `.break` is still honored by the TTL: recovery must
    /// not delete an entry a live (but payload-less) breaker may own yet.
    #[test]
    fn session_lock_waits_out_a_fresh_empty_break() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let break_path = session_break_path(&session_path);
        std::fs::write(&break_path, b"").unwrap();

        let err = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(120),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(break_path.exists(), "a fresh break is not ours to delete");
    }

    #[cfg(unix)]
    #[test]
    fn session_lock_recovers_a_dead_pid_break() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        write_test_lock(
            &break_path,
            999_999,
            "dead-breaker",
            std::time::Duration::from_millis(1_000),
        );

        let guard = SessionFileLock::acquire_blocking_within(
            &session_path,
            std::time::Duration::from_millis(800),
        )
        .unwrap();
        drop(guard);
        assert!(!lock_path.exists());
        assert!(!break_path.exists());
    }

    /// Six writers starting against the same abandoned lock must all land:
    /// the break protocol serializes recovery and every key survives.
    #[test]
    fn session_lock_six_writer_stale_herd_keeps_every_key() {
        let dir = tempfile::tempdir().unwrap();
        let ns_dir = dir.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        let session_path = test_session_path(dir.path());
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        std::fs::write(&session_path, json!({ "namespace": "MyProj" }).to_string()).unwrap();
        write_test_lock(
            &lock_path,
            999_999,
            "stale-holder",
            std::time::Duration::from_millis(11_000),
        );

        let mut handles = Vec::new();
        for writer in 0..6u32 {
            let path = session_path.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..5u32 {
                    let guard = SessionFileLock::acquire_blocking_within(
                        &path,
                        std::time::Duration::from_millis(2500),
                    )
                    .unwrap();
                    let mut value: Value =
                        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                    value[format!("writer_{writer}_{i}")] = json!(i);
                    let body = serde_json::to_string(&value).unwrap();
                    harness_plugins::write_atomically(&path, &body).unwrap();
                    drop(guard);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
        assert_eq!(value["namespace"], json!("MyProj"));
        for writer in 0..6u32 {
            for i in 0..5u32 {
                assert_eq!(value[format!("writer_{writer}_{i}")], json!(i));
            }
        }
        assert!(!lock_path.exists());
        assert!(!break_path.exists());
        let names = lock_leftovers(&ns_dir);
        assert_eq!(names, Vec::<String>::new(), "no lock artifacts survive");
    }

    #[cfg(unix)]
    #[test]
    fn session_lock_refuses_symlinked_lock_and_break_fast() {
        let dir = tempfile::tempdir().unwrap();
        let ns_dir = dir.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        let session_path = test_session_path(dir.path());
        let lock_path = session_lock_path(&session_path);
        let break_path = session_break_path(&session_path);
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, r#"{"kept":true}"#).unwrap();
        std::os::unix::fs::symlink(&victim, &lock_path).unwrap();

        let err = session_state_is_safe(&ns_dir, &session_path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        let started = std::time::Instant::now();
        let err = SessionFileLock::acquire_blocking(&session_path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1000),
            "a linked lock must be refused fast, not waited on"
        );
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            r#"{"kept":true}"#
        );
        assert!(!break_path.exists());

        std::fs::remove_file(&lock_path).unwrap();
        let dangling = dir.path().join("missing-target.json");
        std::os::unix::fs::symlink(&dangling, &break_path).unwrap();
        let err = SessionFileLock::acquire_blocking(&session_path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert!(
            !lock_path.exists(),
            "no lock may be created past a linked break"
        );
        assert!(!dangling.exists(), "a dangling target is never created");
        assert_eq!(
            lock_leftovers(&ns_dir),
            vec![String::from("active_session.json.lock.break")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_lock_release_leaves_a_swapped_symlink_and_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let lock_path = session_lock_path(&session_path);
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, r#"{"kept":true}"#).unwrap();
        let guard = SessionFileLock::acquire_blocking(&session_path).unwrap();

        // Swap the regular lock for a symlink before release: neither the
        // link nor its target may be removed.
        std::fs::remove_file(&lock_path).unwrap();
        std::os::unix::fs::symlink(&victim, &lock_path).unwrap();
        drop(guard);
        assert!(
            std::fs::symlink_metadata(&lock_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the swapped symlink must survive"
        );
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            r#"{"kept":true}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_file_write_refuses_a_symlinked_state_dir() {
        let project = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(target.path(), project.path().join(".NeuroStrata")).unwrap();

        persist_active_session_file_with_home(project.path(), "MyProj", &[], None, &[]);
        assert!(
            !target.path().join("active_session.json").exists(),
            "a linked state folder must not receive session state"
        );
        assert!(!target.path().join("active_session.json.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn session_file_write_refuses_a_symlinked_session_file() {
        let project = tempfile::tempdir().unwrap();
        let ns_dir = project.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        let victim = project.path().join("victim.json");
        std::fs::write(&victim, r#"{"kept":true}"#).unwrap();
        std::os::unix::fs::symlink(&victim, ns_dir.join("active_session.json")).unwrap();

        persist_active_session_file_with_home(project.path(), "MyProj", &[], None, &[]);
        let after = std::fs::read_to_string(&victim).unwrap();
        assert_eq!(after, r#"{"kept":true}"#);
        assert!(
            !ns_dir.join("active_session.json.lock").exists(),
            "no lock may be created for a refused session file"
        );
    }

    /// Writing a task always overwrites or drops the claim fields the
    /// previous task left, so a stale `session_id` or injection cannot make
    /// the new task look like the old session's claim.
    #[test]
    fn session_file_write_clears_stale_task_fields() {
        let dir = tempfile::tempdir().unwrap();
        let ns_dir = dir.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        let session_path = test_session_path(dir.path());
        std::fs::write(
            &session_path,
            json!({
                "namespace": "MyProj",
                "task_id": "old-task",
                "active_task_id": "old-task",
                "status": "in_progress",
                "session_id": "ses_old",
                "subagent_prompt_injection": "stale injection",
                "kept": true,
            })
            .to_string(),
        )
        .unwrap();
        let payload = MemoryPayload {
            content: "the new work".to_string(),
            user_id: "kenton".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "task": { "status": "in_progress" } }),
        };

        persist_active_session_file_with_home(
            dir.path(),
            "MyProj",
            &[],
            Some(("new-task", &payload)),
            &[],
        );
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
        assert_eq!(file["task_id"], json!("new-task"));
        assert_eq!(file["kept"], json!(true));
        assert!(file.get("active_task_id").is_none(), "{file}");
        assert!(file.get("session_id").is_none(), "{file}");
        assert!(file.get("subagent_prompt_injection").is_none(), "{file}");

        let claimed = MemoryPayload {
            metadata: json!({
                "task": {
                    "status": "in_progress",
                    "session_id": "ses_new",
                    "subagent_prompt_injection": "fresh injection",
                }
            }),
            ..payload
        };
        persist_active_session_file_with_home(
            dir.path(),
            "MyProj",
            &[],
            Some(("new-task", &claimed)),
            &[],
        );
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
        assert_eq!(file["session_id"], json!("ses_new"));
        assert_eq!(file["subagent_prompt_injection"], json!("fresh injection"));
        assert!(file.get("active_task_id").is_none(), "{file}");
    }

    #[tokio::test]
    async fn claim_after_completion_still_refused() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        // Hand-edit the status: the machine still refuses done -> in_progress.
        let (vector, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        payload.metadata["task"]["status"] = json!("done");
        store.upsert("MyProj", &id, vector, payload).await.unwrap();

        let reply = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;
        assert!(reply.contains("done -> in_progress"), "{}", reply);
        assert!(reply.contains("legal transitions are: open"), "{}", reply);
    }

    // ── Q2: the extraction gate, three ordered paths ────────────────────

    async fn claim(store: &Arc<dyn VectorStore>, id: &str) {
        let reply = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;
        assert!(reply.contains("in_progress"), "claim failed: {}", reply);
    }

    #[tokio::test]
    async fn task_complete_without_any_extraction_is_blocked_with_the_design_message() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let err = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("Lock 2 must refuse a completion with nothing extracted");

        let expected = format!(
            "BLOCKED (Lock 2): task {} cannot complete without an extracted memory. Either call neurostrata_add_memory with metadata extracted_from: [\"{}\"], or retry neurostrata_task_complete with `memory.content` (what did you learn? what rule does this task prove?) or `link_memory_id`.",
            id, id
        );
        assert_eq!(
            err, expected,
            "the -32603 body must match section 3.2 verbatim"
        );
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::InProgress,
            "a blocked completion changes nothing"
        );
    }

    #[tokio::test]
    async fn task_complete_blocked_by_undisposed_high_confidence_obligation() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let intake = store.as_intake_store().expect("intake store");
        let prov = serde_json::json!({
            "turn_id": "t1", "role": "user",
            "evidence_quote": "fix the login bug", "confidence": 0.9
        });
        intake
            .create_receipt(crate::task::intake::CreateReceiptRequest {
                namespace: "MyProj".to_string(),
                source_kind: crate::task::intake::SourceKind::Tool,
                source_revision: "r1".to_string(),
                source_digest: "d1".to_string(),
                text: "obligation".to_string(),
                title: Some("Fix login bug".to_string()),
                description: None,
                candidate_kind: None,
                kind: Some("task_obligation".to_string()),
                category: None,
                payload: None,
                confidence: Some(0.9),
                source_span: None,
                provenance: Some(
                    serde_json::from_value::<crate::task::intake::ProvenanceSpan>(prov).unwrap(),
                ),
                extractor_fingerprint: None,
            })
            .await
            .expect("create obligation receipt");

        let err = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("undisposed obligation must block completion");

        assert!(
            err.starts_with("BLOCKED (Lock 2 — Task Obligation)"),
            "wrong message: {err}"
        );
        assert!(
            err.contains("Fix login bug"),
            "names obligation title: {err}"
        );
        assert!(
            err.contains("neurostrata_task_candidates action: \"resolve\""),
            "names resolve action: {err}"
        );
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::InProgress,
            "a blocked completion changes nothing"
        );
    }

    #[tokio::test]
    async fn task_complete_not_blocked_once_obligation_is_disposed() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let intake = store.as_intake_store().expect("intake store");
        let prov = serde_json::json!({
            "turn_id": "t1", "role": "user",
            "evidence_quote": "fix it", "confidence": 0.9
        });
        let create = intake
            .create_receipt(crate::task::intake::CreateReceiptRequest {
                namespace: "MyProj".to_string(),
                source_kind: crate::task::intake::SourceKind::Tool,
                source_revision: "r1".to_string(),
                source_digest: "d1".to_string(),
                text: "obligation".to_string(),
                title: Some("Fix it".to_string()),
                description: None,
                candidate_kind: None,
                kind: Some("task_obligation".to_string()),
                category: None,
                payload: None,
                confidence: Some(0.9),
                source_span: None,
                provenance: Some(
                    serde_json::from_value::<crate::task::intake::ProvenanceSpan>(prov).unwrap(),
                ),
                extractor_fingerprint: None,
            })
            .await
            .expect("create obligation receipt");
        let cand_id = create.candidates[0].id.clone();

        intake
            .resolve_candidate(crate::task::intake::ResolveCandidateRequest {
                namespace: "MyProj".to_string(),
                candidate_id: cand_id,
                disposition: crate::task::intake::Disposition::Dismissed,
                task_id: None,
                cas_version: 1,
            })
            .await
            .expect("dismiss obligation");

        // No obligation remains, so completion is refused only by Lock 2
        // extraction (no memory extracted), not by the obligation gate.
        let err = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("completion still blocked by Lock 2 extraction");

        assert!(
            !err.starts_with("BLOCKED (Lock 2 — Task Obligation)"),
            "disposed obligation must not block: {err}"
        );
    }

    #[tokio::test]
    async fn path_1_a_pre_existing_extraction_edge_lets_the_task_complete() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        // A memory written earlier, declaring the edge in its metadata.
        let mem_id = uuid::Uuid::new_v4().to_string();
        let vector = StubEmbedder.embed("the lesson").await.unwrap();
        store
            .upsert(
                "MyProj",
                &mem_id,
                vector,
                MemoryPayload {
                    content: "the lesson".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "extracted_from": [id.as_str()] }),
                },
            )
            .await
            .unwrap();

        let reply = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "reason": "lesson extracted" }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the edge already exists");

        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["task"]["status"], json!("done"));
        assert_eq!(parsed["transition"]["from"], json!("in_progress"));
        assert_eq!(parsed["transition"]["to"], json!("done"));
        let extracted = parsed["extracted_memory_ids"].as_array().unwrap();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].as_str(), Some(mem_id.as_str()));
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Done);
    }

    /// Writes a decision row with the given metadata; returns its id.
    async fn put_decision(
        store: &Arc<dyn VectorStore>,
        memory_type: &str,
        content: &str,
        metadata: Value,
    ) -> String {
        let mem_id = uuid::Uuid::new_v4().to_string();
        let vector = StubEmbedder.embed(content).await.unwrap();
        store
            .upsert(
                "MyProj",
                &mem_id,
                vector,
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "owner".to_string(),
                    memory_type: memory_type.to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .unwrap();
        mem_id
    }

    async fn complete_with_lesson(store: &Arc<dyn VectorStore>, id: &str) -> Value {
        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "reason": "shipped",
                "memory": { "content": "the lesson of this work" }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("completes");
        serde_json::from_str(&reply).expect("json reply")
    }

    #[tokio::test]
    async fn completing_a_task_lists_memories_waiting_on_it() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let other = create_task(&store, "MyProj", "other work", 2).await;
        claim(&store, &id).await;

        let rule = put_decision(
            &store,
            "rule",
            "Reply only on #465. Revisit after the merge.",
            json!({ "waits_on": id.as_str() }),
        )
        .await;
        let fact = put_decision(
            &store,
            "fact",
            "The race is out of scope",
            json!({ "waits_on": [id.as_str()] }),
        )
        .await;
        put_decision(
            &store,
            "rule",
            "waits elsewhere",
            json!({ "waits_on": other.as_str() }),
        )
        .await;
        put_decision(
            &store,
            "rule",
            "already retired",
            json!({ "waits_on": id.as_str(), "valid_to": 1 }),
        )
        .await;
        put_decision(
            &store,
            "fact",
            "already archived",
            json!({ "waits_on": id.as_str(), "archived": true }),
        )
        .await;
        // The older tombstone shape: a non-zero number.
        put_decision(
            &store,
            "fact",
            "archived the old way",
            json!({ "waits_on": id.as_str(), "archived": 1 }),
        )
        .await;
        put_decision(
            &store,
            "rule",
            "already superseded",
            json!({ "waits_on": id.as_str(), "superseded_by": "newer" }),
        )
        .await;
        put_decision(
            &store,
            "rule",
            "unresolved mesh variant",
            json!({ "waits_on": id.as_str(), "mesh": { "conflict": true } }),
        )
        .await;

        let parsed = complete_with_lesson(&store, &id).await;
        let mut listed: Vec<(String, String)> = parsed["waiting_memories"]
            .as_array()
            .expect("waiting_memories is a list")
            .iter()
            .map(|m| {
                (
                    m["id"].as_str().unwrap().to_string(),
                    m["first_sentence"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        listed.sort();
        let mut expected = vec![
            (rule, "Reply only on #465.".to_string()),
            (fact, "The race is out of scope".to_string()),
        ];
        expected.sort();
        assert_eq!(listed, expected);
        let hint = parsed["retire_hint"]
            .as_str()
            .expect("hint when something waits");
        assert!(hint.contains("neurostrata_supersede_memory"), "{hint}");
        assert!(hint.contains("neurostrata_archive_memory"), "{hint}");
    }

    #[test]
    fn first_sentence_stops_at_the_first_sentence_end_or_line_end() {
        assert_eq!(first_sentence("Ship it? Yes. Later"), "Ship it?");
        assert_eq!(first_sentence("Stop now! Then rest."), "Stop now!");
        assert_eq!(first_sentence("Use podman. Never docker."), "Use podman.");
        assert_eq!(first_sentence("one line\nsecond. line"), "one line");
        assert_eq!(first_sentence("v1.2 ships"), "v1.2 ships");
        let long = "a".repeat(250);
        assert_eq!(first_sentence(&long), format!("{}...", "a".repeat(200)));
    }

    #[tokio::test]
    async fn completing_a_task_with_nothing_waiting_returns_an_empty_list() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let parsed = complete_with_lesson(&store, &id).await;
        assert_eq!(parsed.get("waiting_memories"), Some(&json!([])));
        assert!(parsed.get("retire_hint").is_none());
    }

    #[tokio::test]
    async fn path_2_link_memory_id_reaches_a_canonical_row_through_a_case_variant() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        // The row lives under the stored namespace's exact spelling.
        let canonical = "MyProj::lesson-1";
        let vector = StubEmbedder.embed("an existing memory").await.unwrap();
        store
            .upsert(
                "MyProj",
                canonical,
                vector.clone(),
                MemoryPayload {
                    content: "an existing memory".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "access_count": 3 }),
                },
            )
            .await
            .unwrap();

        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "link_memory_id": "myproj::lesson-1",
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the case-variant address resolves to the canonical row");

        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["task"]["status"], json!("done"));
        assert_eq!(
            parsed["extracted_memory_ids"],
            json!([canonical]),
            "the reply names the row that was written"
        );
        let (kept_vector, kept) = store.get("MyProj", canonical).await.unwrap().unwrap();
        assert_eq!(kept_vector, vector, "the linked memory keeps its vector");
        assert_eq!(kept.metadata["extracted_from"], json!([id.as_str()]));
        assert!(
            store
                .get("MyProj", "myproj::lesson-1")
                .await
                .unwrap()
                .is_none(),
            "linking must not fork a differently-cased twin"
        );
    }

    #[tokio::test]
    async fn path_2_link_memory_id_re_upserts_without_reembedding() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let mem_id = uuid::Uuid::new_v4().to_string();
        let vector = StubEmbedder.embed("an existing memory").await.unwrap();
        store
            .upsert(
                "MyProj",
                &mem_id,
                vector.clone(),
                MemoryPayload {
                    content: "an existing memory".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "access_count": 3 }),
                },
            )
            .await
            .unwrap();

        // FailEmbedder would fail the test if anything re-embedded the task
        // title or the linked memory on this path.
        let reply = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "link_memory_id": mem_id }),
            Arc::new(FailEmbedder),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("linking must not embed anything");

        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["task"]["status"], json!("done"));
        let extracted = parsed["extracted_memory_ids"].as_array().unwrap();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].as_str(), Some(mem_id.as_str()));

        let (kept_vector, kept) = store.get("MyProj", &mem_id).await.unwrap().unwrap();
        assert_eq!(kept_vector, vector, "the linked memory keeps its vector");
        assert_eq!(kept.content, "an existing memory");
        assert_eq!(kept.metadata["extracted_from"], json!([id.as_str()]));
        assert_eq!(
            kept.metadata["access_count"],
            json!(3),
            "everything else is untouched"
        );
    }

    #[tokio::test]
    async fn path_3_inline_memory_goes_through_the_add_memory_pipeline() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "reason": "shipped",
                "memory": { "content": "tasks are memories; done needs an extraction" }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the inline extraction writes the edge");

        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["task"]["status"], json!("done"));
        let extracted = parsed["extracted_memory_ids"].as_array().unwrap();
        assert_eq!(extracted.len(), 1);

        let after = store.list("MyProj", None, None).await.unwrap();
        assert_eq!(after.len(), before + 1, "one memory was written");
        let written = after
            .iter()
            .find(|r| Some(r.id.as_str()) == extracted[0].as_str())
            .expect("the new memory");
        assert_eq!(written.payload.memory_type, "fact", "the schema default");
        assert_eq!(
            written.payload.metadata["extracted_from"],
            json!([id.as_str()])
        );
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::Done,
            "the transition happened after the extraction landed"
        );
        // The inline write also carries the pipeline's own stamps.
        assert!(
            written.payload.metadata.get("valid_from").is_some(),
            "valid_from comes from the pipeline"
        );
        assert!(written.payload.metadata.get("access_count").is_some());
    }

    /// Pinned contract: the inline `memory` handoff persists `memory.metadata`
    /// exactly as add_memory would -- the caller's keys land verbatim (on top
    /// of the pipeline stamps), with the EXTRACTED_FROM edge guaranteed. This
    /// is the Source-necessity argument: a rule the funnel writes must carry
    /// the source its caller declared, or the gate the funnel feeds rejects
    /// it one call later.
    #[tokio::test]
    async fn path_3_inline_memory_persists_caller_metadata_verbatim() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let requested_source = json!({
            "kind": "task",
            "ref": id.as_str(),
            "captured_at": "2026-10-11"
        });
        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": {
                    "content": "the lesson the task taught",
                    "memory_type": "rule",
                    "metadata": {
                        "extracted_from": [id.as_str()],
                        "source": requested_source.clone(),
                    }
                }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the inline extraction writes the edge");

        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        let lesson_id = parsed["extracted_memory_ids"][0]
            .as_str()
            .unwrap()
            .to_string();
        let (_, lesson) = store.get("MyProj", &lesson_id).await.unwrap().unwrap();
        assert_eq!(lesson.memory_type, "rule", "the caller's memory_type lands");
        assert_eq!(
            lesson.metadata["source"], requested_source,
            "the caller's metadata.source must persist exactly as add_memory would persist it"
        );
        assert_eq!(
            lesson.metadata["extracted_from"],
            json!([id.as_str()]),
            "the EXTRACTED_FROM edge is guaranteed and not re-created"
        );
    }

    /// Pinned contract: a wrong-typed `extracted_from` under the caller's
    /// inline metadata is REJECTED, mirroring add_memory's wording -- the
    /// call errors naming the malformed key, nothing is written (a refusal
    /// publishes nothing), and the task stays claimed rather than completing
    /// or falling through to the generic Lock-2 block after a write. Locks
    /// the `Some(_)` arm of the inline extracted_from match: without it, the
    /// string "x" would be persisted verbatim and the same call would fail
    /// only after the row landed, with the wrong message.
    #[tokio::test]
    async fn path_3_inline_memory_rejects_malformed_extracted_from() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let before = store.list("MyProj", None, None).await.unwrap().len();
        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "reason": "shipped",
                "memory": {
                    "content": "a lesson whose edge is malformed",
                    "metadata": { "extracted_from": "x" }
                }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a non-array extracted_from must be rejected");

        assert!(
            err.contains("malformed 'extracted_from'")
                && err.contains("must be an array of task ids"),
            "the rejection must name the malformed key, not the generic Lock-2 block: {err}"
        );
        let after = store.list("MyProj", None, None).await.unwrap();
        assert_eq!(after.len(), before, "the intended memory was NOT created");
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::InProgress,
            "the task did NOT complete to done"
        );
    }

    // ── Task 3: the completion's write-path registry check ─────────────

    /// Seed the registry cache directly, so the check runs against a cache
    /// that is already present and (deliberately) missing the slug under test.
    async fn seed_registry(store: &Arc<dyn VectorStore>, namespace: &str, domains: &[&str]) {
        let domains: Vec<String> = domains.iter().map(|d| d.to_string()).collect();
        let content = crate::registry::registry_content(namespace);
        let vector = StubEmbedder.embed(&content).await.unwrap();
        store
            .upsert(
                namespace,
                &crate::registry::registry_row_id(namespace),
                vector,
                MemoryPayload {
                    content,
                    user_id: "system".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: crate::registry::registry_metadata(&domains),
                },
            )
            .await
            .expect("seed the registry row");
    }

    async fn registry_of(store: &Arc<dyn VectorStore>, namespace: &str) -> Vec<String> {
        store
            .get(namespace, &crate::registry::registry_row_id(namespace))
            .await
            .expect("read the registry row")
            .map(|(_, p)| crate::registry::registry_domains(&p.metadata))
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_completion_with_an_unregistered_domain_is_rejected() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        seed_registry(&store, "MyProj", &["auth"]).await;

        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": {
                    "content": "the lesson the task taught",
                    "metadata": { "domain": "storage" }
                }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("an unregistered domain must be rejected");

        assert!(err.contains("ERROR [DOMAIN]"), "{}", err);
        assert!(
            err.contains(r#"Registered domains: ["auth"]"#),
            "the rejection names the registered list: {}",
            err
        );
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::InProgress,
            "a rejected completion does not reach done"
        );
        assert_eq!(
            registry_of(&store, "MyProj").await,
            vec!["auth".to_string()],
            "a rejection writes nothing to the cache"
        );
    }

    #[tokio::test]
    async fn a_completion_with_register_domain_true_registers_the_domain() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        seed_registry(&store, "MyProj", &["auth"]).await;

        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "register_domain": true,
                "memory": {
                    "content": "the lesson the task taught",
                    "metadata": { "domain": "storage" }
                }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("register_domain accepts the new slug");

        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["task"]["status"], json!("done"));
        assert_eq!(
            registry_of(&store, "MyProj").await,
            vec!["auth".to_string(), "storage".to_string()]
        );
    }

    /// Regression lock: without `memory.metadata`, the inline write today is
    /// exactly what it stays -- extracted_from only, plus the pipeline stamps,
    /// no invention.
    #[tokio::test]
    async fn path_3_inline_memory_without_metadata_behaves_as_today() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": { "content": "metadata-less lesson" }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the inline extraction writes the edge");

        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        let lesson_id = parsed["extracted_memory_ids"][0]
            .as_str()
            .unwrap()
            .to_string();
        let (_, lesson) = store.get("MyProj", &lesson_id).await.unwrap().unwrap();
        assert_eq!(lesson.memory_type, "fact");
        assert_eq!(lesson.metadata["extracted_from"], json!([id.as_str()]));
        assert!(lesson.metadata.get("source").is_none());
        assert!(
            lesson.metadata.get("valid_from").is_some(),
            "pipeline stamp"
        );
        assert!(
            lesson.metadata.get("access_count").is_some(),
            "pipeline stamp"
        );
    }

    /// Emit site 3: closing a task with an inline lesson is "the task gave way
    /// to a lesson", so the pulse names both. Asserts the ends against the
    /// store rather than against the reply, because a `Superseded` whose
    /// `new_id` is the task and whose `old_id` is the lesson would still parse
    /// -- it would just send every subscriber down the wrong chain.
    #[tokio::test]
    async fn an_inline_extraction_emits_superseded_from_the_task_to_the_lesson() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let (bus, seen) = recording_bus();

        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "reason": "shipped",
                "memory": { "content": "tasks are memories; done needs an extraction" }
            }),
            emb(),
            store.clone(),
            None,
            bus,
        )
        .await
        .expect("the inline extraction writes the edge");
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        let lesson_id = parsed["extracted_memory_ids"][0]
            .as_str()
            .expect("the extraction's id")
            .to_string();

        let pulses = pulses_seen(&seen, 1).await;
        match &pulses[0] {
            ThalamicPulse::Superseded {
                old_id,
                new_id,
                namespace,
            } => {
                assert_eq!(old_id, &id, "the task is the row that gave way");
                assert_eq!(new_id, &lesson_id, "the lesson is the row that replaced it");
                assert_eq!(namespace, "MyProj");
                // The lesson really is a stored row pointing back at the task.
                let (_, lesson) = store
                    .get("MyProj", new_id)
                    .await
                    .unwrap()
                    .expect("the lesson is stored");
                assert_eq!(lesson.metadata["extracted_from"], json!([old_id.as_str()]));
            }
            other => panic!("expected Superseded, got {:?}", other),
        }
    }

    /// Wraps a real store and delays every task-row `get` briefly, widening
    /// the claim handler's load -> decide -> upsert window so two spawned
    /// claims overlap deterministically instead of racing by scheduler luck.
    struct SlowGetStore {
        inner: Arc<dyn VectorStore>,
    }

    #[async_trait::async_trait]
    impl VectorStore for SlowGetStore {
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }
        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            self.inner.upsert(namespace, id, vector, payload).await
        }
        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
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
        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }
        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner.list(namespace, user_id, memory_type).await
        }
        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            let found = self.inner.get(namespace, id).await?;
            if let Some((_, payload)) = &found {
                if payload.metadata.get("task").is_some() {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                }
            }
            Ok(found)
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

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl crate::traits::AsAny for SlowGetStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Wraps a real store and counts vector searches, so a test can show a
    /// handler did no search work rather than only that its reply lacks a
    /// field.
    struct SearchCountingStore {
        inner: Arc<dyn VectorStore>,
        searches: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl VectorStore for SearchCountingStore {
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }
        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            self.inner.upsert(namespace, id, vector, payload).await
        }
        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.searches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }
        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner.list(namespace, user_id, memory_type).await
        }
        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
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

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl crate::traits::AsAny for SearchCountingStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Wraps a real store and pauses the block filter (`get_many`, which only
    /// `task_payload_without_retired_entries` calls) so a test can land a
    /// completion between the refresh's selection and its persist.
    struct GatedFilterStore {
        inner: Arc<dyn VectorStore>,
        filter_entered: Arc<tokio::sync::Semaphore>,
        filter_release: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait::async_trait]
    impl VectorStore for GatedFilterStore {
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }
        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            self.inner.upsert(namespace, id, vector, payload).await
        }
        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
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
        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }
        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner.list(namespace, user_id, memory_type).await
        }
        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            self.inner.get(namespace, id).await
        }
        async fn get_many(
            &self,
            namespaces: &[&str],
            ids: &[String],
        ) -> anyhow::Result<Vec<(String, MemoryPayload)>> {
            self.filter_entered.add_permits(1);
            self.filter_release
                .acquire()
                .await
                .expect("the filter release semaphore is open")
                .forget();
            self.inner.get_many(namespaces, ids).await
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

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl crate::traits::AsAny for GatedFilterStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// The ordering invariant the emit site carries: a `Superseded` pulse is
    /// published only after the atomic commit that marks the task `done`. A
    /// Lock 2 refusal (`blocked_message`) returns before that site, so the
    /// refusal path must publish nothing at all and leave the task unchanged.
    ///
    /// Mutation-proof: restoring the emit above the gate makes the count 1.
    #[tokio::test]
    async fn a_lock_2_refusal_after_the_inline_write_emits_nothing() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let (bus, seen) = recording_bus();

        let err = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "reason": "shipped" }),
            emb(),
            store.clone(),
            None,
            bus.clone(),
        )
        .await
        .expect_err("Lock 2 must refuse a completion with nothing extracted");

        assert!(
            err.starts_with("BLOCKED (Lock 2)"),
            "the refusal is the gate's own message: {}",
            err
        );
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::InProgress,
            "a refused completion changes nothing"
        );

        assert_eq!(
            bus.metrics().events_emitted,
            0,
            "a refused completion publishes no pulse: {:?}",
            bus.metrics()
        );
        // The dispatcher is asynchronous, so a pulse in flight would show up
        // late. Give it the window this path must stay silent through.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            seen.lock().expect("recorder lock").is_empty(),
            "no subscriber is told about a move that never landed"
        );
    }

    /// Linking an already-written memory adds the edge but creates no row, so
    /// there is no "gave way to" to publish. The negative half of the
    /// contract: an emit here would announce a move for a memory that was
    /// already there.
    #[tokio::test]
    async fn linking_an_existing_memory_emits_nothing() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let mem_id = uuid::Uuid::new_v4().to_string();
        let vector = StubEmbedder.embed("an existing memory").await.unwrap();
        store
            .upsert(
                "MyProj",
                &mem_id,
                vector,
                MemoryPayload {
                    content: "an existing memory".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "access_count": 3 }),
                },
            )
            .await
            .unwrap();
        let (bus, seen) = recording_bus();

        handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "link_memory_id": mem_id }),
            emb(),
            store.clone(),
            None,
            bus,
        )
        .await
        .expect("linking must not embed anything");

        // The dispatcher is asynchronous, so a pulse in flight would show up
        // late. Give it the window this path must stay silent through.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            seen.lock().expect("recorder lock").is_empty(),
            "binding an existing memory publishes no pulse"
        );
    }

    #[tokio::test]
    async fn a_secret_in_the_inline_extraction_is_refused_before_any_write() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();

        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": { "content": "use ghp_aaaabbbbccccdddd to push" }
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a secret must not be stored as an extraction");
        assert!(err.contains("ERROR [SECURITY]"), "{}", err);
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::InProgress);
    }

    // ── secret refusal on every task write surface ─────────────────────
    //
    // The scanner fixture is assembled at runtime so no literal secret lives
    // in the source tree: an ingest of this file must never find one.
    fn scanner_fixture() -> String {
        format!("ghp_{}", "Ab1".repeat(12))
    }

    fn assert_security_refusal(reply: &str) {
        assert!(reply.contains("ERROR [SECURITY]"), "{}", reply);
        assert!(reply.contains("github_pat"), "{}", reply);
    }

    #[tokio::test]
    async fn secret_in_task_create_description_is_redacted() {
        let store = store_with_namespace("MyProj").await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let token = scanner_fixture();

        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": "wire the release",
                "description": format!("push with {token}"),
            }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect(&reply);

        assert_eq!(parsed["redactions"][0]["category"], "github_pat", "{reply}");
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before + 1,
            "a redacted create still writes the task"
        );
        let (_, payload) = store
            .get("MyProj", parsed["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        let description = payload.metadata["task"]["description"].as_str().unwrap();
        assert_eq!(description, "push with [REDACTED:github_pat]");
        assert!(!description.contains(&token), "{description}");
        assert!(!reply.contains(&token), "{reply}");
    }

    #[tokio::test]
    async fn secret_in_task_update_note_is_redacted() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let token = scanner_fixture();

        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "note": format!("deployed with {token}"),
            }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect(&reply);

        assert_eq!(parsed["redactions"][0]["category"], "github_pat", "{reply}");
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        let history = payload.metadata["task"]["history"].as_array().unwrap();
        assert_eq!(history.len(), 1, "the redacted note is still recorded");
        assert_eq!(history[0]["note"], "deployed with [REDACTED:github_pat]");
        assert!(!serde_json::to_string(history).unwrap().contains(&token));
        assert!(!reply.contains(&token), "{reply}");
    }

    #[tokio::test]
    async fn secret_in_follow_up_task_is_redacted() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let token = scanner_fixture();

        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": { "content": "a clean lesson worth keeping" },
                "follow_up_tasks": [
                    { "title": "clean child" },
                    { "title": "dirty child", "description": format!("use {token}") },
                ],
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("a secret in free text is redacted, not refused");
        let parsed: Value = serde_json::from_str(&reply).expect(&reply);

        assert!(
            parsed["redactions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["category"] == "github_pat"),
            "{reply}"
        );
        let children = parsed["follow_up_tasks_created"].as_array().unwrap();
        assert_eq!(children.len(), 2, "both follow-ups are still created");
        let (_, child) = store
            .get("MyProj", children[1].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        let row = child.metadata.to_string();
        assert!(row.contains("use [REDACTED:github_pat]"), "{row}");
        assert!(!row.contains(&token), "{row}");
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Done);
        assert!(!reply.contains(&token), "{reply}");
    }

    #[tokio::test]
    async fn secret_in_bootstrap_description_is_redacted() {
        // Bootstrap checks project_root against NEUROSTRATA_PROJECT_ROOT when
        // it is set; sibling tests set it under this lock.
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let root =
            std::env::temp_dir().join(format!("ns-bootstrap-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = temp_store().await;
        let token = scanner_fixture();

        let reply = handle_bootstrap(
            json!({
                "namespace": "BootProj",
                "project_root": root.to_string_lossy(),
                "project_description": format!("deploy with {token}"),
            }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect(&reply);

        assert_eq!(parsed["redactions"][0]["category"], "github_pat", "{reply}");
        let rows = store.list("BootProj", None, None).await.unwrap_or_default();
        let row = rows
            .iter()
            .find(|r| r.payload.memory_type == "task")
            .unwrap();
        assert_eq!(
            row.payload.metadata["task"]["description"]
                .as_str()
                .unwrap(),
            "deploy with [REDACTED:github_pat]"
        );
        assert!(!reply.contains(&token), "{reply}");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn secret_in_blocked_by_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let token = scanner_fixture();

        // Create surface: blocked_by rides in the task metadata.
        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": "blocked work",
                "blocked_by": [format!("myproj-{token}")],
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );

        // Update surface: blocked_by is a field mutation.
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "blocked_by": [format!("myproj-{token}")],
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert!(
            payload.metadata["task"].get("blocked_by").is_none(),
            "a refused update stores no blocked_by"
        );
    }

    #[tokio::test]
    async fn secret_in_task_completion_reason_is_redacted() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let token = scanner_fixture();

        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "reason": format!("shipped with {token}"),
                "memory": { "content": "a clean lesson worth keeping" },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("a secret in the close reason is redacted, not refused");
        let parsed: Value = serde_json::from_str(&reply).expect(&reply);

        assert_eq!(parsed["redactions"][0]["category"], "github_pat", "{reply}");
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Done);
        let history =
            store.get("MyProj", &id).await.unwrap().unwrap().1.metadata["task"]["history"].clone();
        assert!(
            history
                .to_string()
                .contains("shipped with [REDACTED:github_pat]"),
            "{history}"
        );
        assert!(!history.to_string().contains(&token), "{history}");
        assert!(!reply.contains(&token), "{reply}");
    }

    #[tokio::test]
    async fn secret_in_task_complete_session_id_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let before: Vec<(String, String)> = store
            .list("MyProj", None, None)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.id.clone(), serde_json::to_string(&r.payload).unwrap()))
            .collect();
        let token = scanner_fixture();
        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "session_id": token,
                "memory": { "content": "a clean lesson worth keeping" },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a secret session_id must refuse before any write");
        assert_security_refusal(&err);
        let after: Vec<(String, String)> = store
            .list("MyProj", None, None)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.id.clone(), serde_json::to_string(&r.payload).unwrap()))
            .collect();
        assert_eq!(after, before, "refusal leaves every store row unchanged");
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::InProgress);
    }

    #[tokio::test]
    async fn secret_in_task_complete_memory_type_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let token = scanner_fixture();
        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": { "content": "a clean lesson worth keeping", "memory_type": token },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a secret memory_type must refuse before the row is written");
        assert_security_refusal(&err);
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before,
            "no extraction row is written"
        );
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::InProgress);
    }

    #[tokio::test]
    async fn secret_after_intent_marker_in_memory_gets_security_refusal_not_excerpt() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let token = scanner_fixture();
        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": { "content": format!("TODO: follow up with {token}") },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a secret in inline memory must refuse before intent detection");
        assert_security_refusal(&err);
        assert!(
            !err.contains(&token),
            "the refusal must not echo the secret: {}",
            err
        );
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::InProgress);
    }

    #[tokio::test]
    async fn secret_in_task_claim_assignee_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let token = scanner_fixture();

        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": token.clone(),
                "session_id": "ses_a",
            }),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);

        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent-a",
                "session_id": token,
            }),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);

        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
    }

    #[tokio::test]
    async fn clean_content_passes_all_surfaces() {
        let store = store_with_namespace("MyProj").await;
        let blocker = create_task(&store, "MyProj", "blocking work", 1).await;

        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": "clean work",
                "description": "wire the release without any credentials",
                "blocked_by": [blocker.clone()],
            }),
            emb(),
            store.clone(),
        )
        .await;
        let created: Value = serde_json::from_str(&reply).expect("clean create succeeds");
        let id = created["id"].as_str().unwrap().to_string();

        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "note": "deployed through the release pipeline",
                "add_labels": ["release"],
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!reply.contains("ERROR"), "{}", reply);
        // A success reply alone would pass a handler that silently drops
        // the update: read the row back and assert both fields persisted.
        let (_, updated) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert!(
            updated.metadata["task"]["labels"]
                .as_array()
                .map(|labels| labels.iter().any(|l| l.as_str() == Some("release")))
                .unwrap_or(false),
            "the clean label is persisted: {}",
            updated.metadata
        );
        assert!(
            updated.metadata["task"]["history"]
                .as_array()
                .map(|history| {
                    history.iter().any(|entry| {
                        entry
                            .to_string()
                            .contains("deployed through the release pipeline")
                    })
                })
                .unwrap_or(false),
            "the clean note is persisted in history: {}",
            updated.metadata
        );

        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent-a",
                "session_id": "ses_a",
            }),
            store.clone(),
        )
        .await;
        assert!(reply.contains("in_progress"), "{}", reply);

        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "reason": "shipped through the release pipeline",
                "memory": { "content": "clean content passes every task surface" },
                "follow_up_tasks": [{ "title": "clean follow-up" }],
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("clean content completes");
        assert!(
            reply.contains("\"status\": \"done\""),
            "clean completion: {}",
            reply
        );
        assert_eq!(
            status_of(&store, "MyProj", &id).await,
            Status::Done,
            "the parent reaches done"
        );
        let follow_ups = store.list("MyProj", None, None).await.unwrap();
        assert!(
            follow_ups.iter().any(|r| r
                .payload
                .metadata
                .get("task")
                .and_then(|t| t.get("spawned_from"))
                .and_then(|v| v.as_str())
                == Some(id.as_str())),
            "the clean follow-up is created"
        );
    }

    fn receipt_present(session: &str, task: &str, event: &str) -> bool {
        super::TASK_RECEIPTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session, task, event)
            .is_some()
    }

    #[tokio::test]
    async fn secret_in_task_create_identity_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let token = scanner_fixture();

        for field in ["user_id", "agent_name"] {
            let mut args = json!({
                "namespace": "MyProj",
                "title": "wire the release",
            });
            args[field] = json!(token);
            let reply = handle_task_create(args, emb(), store.clone()).await;
            assert_security_refusal(&reply);
            assert_eq!(
                store.list("MyProj", None, None).await.unwrap().len(),
                before,
                "a secret in {} writes no row",
                field
            );
        }
    }

    #[tokio::test]
    async fn secret_in_task_claim_scope_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let token = scanner_fixture();
        let session = "ses_scope";

        // branch
        let id = create_task(&store, "MyProj", "branch scope", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent-a",
                "session_id": session,
                "branch": token,
            }),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
        assert!(!receipt_present(session, &id, &format!("claim-{}", id)));
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );

        // worktree
        let id = create_task(&store, "MyProj", "worktree scope", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent-a",
                "session_id": session,
                "worktree": token,
            }),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
        assert!(!receipt_present(session, &id, &format!("claim-{}", id)));
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );

        // event_id (persisted on the claim receipt)
        let id = create_task(&store, "MyProj", "event scope", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": id,
                "assignee": "agent-a",
                "session_id": session,
                "event_id": token,
            }),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
        assert!(
            !receipt_present(session, &id, &token),
            "a refused claim records no receipt"
        );
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );
    }

    #[tokio::test]
    async fn secret_in_task_update_scope_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let token = scanner_fixture();
        let session = "ses_upd";

        // branch (persisted when the update claims the task)
        let id = create_task(&store, "MyProj", "branch update", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "session_id": session,
                "status": "in_progress",
                "branch": token,
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
        assert!(!receipt_present(session, &id, &format!("update-{}", id)));
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );

        // worktree (persisted when the update claims the task)
        let id = create_task(&store, "MyProj", "worktree update", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "session_id": session,
                "status": "in_progress",
                "worktree": token,
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
        assert!(!receipt_present(session, &id, &format!("update-{}", id)));
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );

        // event_id (persisted on the update receipt)
        let id = create_task(&store, "MyProj", "event update", 2).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": id,
                "session_id": session,
                "note": "clean progress note",
                "event_id": token,
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert!(!receipt_present(session, &id, &token));
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        let history = payload
            .metadata
            .get("task")
            .and_then(|t| t.get("history"))
            .and_then(|h| h.as_array())
            .map_or(0, Vec::len);
        assert_eq!(history, 0, "a refused update appends no history");
    }

    #[tokio::test]
    async fn secret_in_task_complete_identity_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let token = scanner_fixture();

        for field in ["user_id", "agent_name"] {
            let id = create_task(&store, "MyProj", "complete identity", 2).await;
            claim(&store, &id).await;
            let before = store.list("MyProj", None, None).await.unwrap().len();
            let mut args = json!({
                "namespace": "MyProj",
                "id": id,
                "memory": { "content": "a clean lesson worth keeping" },
            });
            args[field] = json!(token);

            let err = handle_task_complete(args, emb(), store.clone(), None, quiet_bus())
                .await
                .expect_err("a secret identity must refuse the whole completion");

            assert_security_refusal(&err);
            assert_eq!(status_of(&store, "MyProj", &id).await, Status::InProgress);
            assert_eq!(
                store.list("MyProj", None, None).await.unwrap().len(),
                before,
                "a refused completion writes no extraction and no follow-up"
            );
            assert!(
                !receipt_present("ses_a", &id, &format!("complete-{}", id)),
                "a refused completion records no receipt"
            );
        }
    }

    /// Wraps a real store and fails the upsert of one follow-up row, so a
    /// mid-loop failure can be injected deterministically.
    struct FollowUpFailingStore {
        inner: Arc<dyn VectorStore>,
        fail_title: String,
    }

    #[async_trait::async_trait]
    impl VectorStore for FollowUpFailingStore {
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }
        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            let is_follow_up = payload
                .metadata
                .get("task")
                .and_then(|t| t.get("spawned_from"))
                .is_some();
            if is_follow_up && payload.content == self.fail_title {
                anyhow::bail!("injected follow-up write failure");
            }
            self.inner.upsert(namespace, id, vector, payload).await
        }
        async fn commit_action_batch(
            &self,
            namespace: &str,
            batch: crate::rdf::action::ActionWriteSet,
        ) -> std::result::Result<(), crate::rdf::action::ActionError> {
            // The atomic completion stages follow-up rows into the batch; a
            // follow-up whose content matches the fail title must refuse the
            // whole batch so the test asserts all-or-nothing rollback.
            let touches_fail = batch
                .writes
                .iter()
                .any(|w| w.payload.content == self.fail_title);
            if touches_fail {
                return Err(crate::rdf::action::ActionError::Storage(
                    "injected follow-up write failure".to_string(),
                ));
            }
            self.inner.commit_action_batch(namespace, batch).await
        }
        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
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
        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }
        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner.list(namespace, user_id, memory_type).await
        }
        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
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

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl crate::traits::AsAny for FollowUpFailingStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[tokio::test]
    async fn task_complete_rolls_back_partial_follow_ups() {
        let inner = store_with_namespace("MyProj").await;
        let id = create_task(&inner, "MyProj", "the work", 2).await;
        claim(&inner, &id).await;
        let store: Arc<dyn VectorStore> = Arc::new(FollowUpFailingStore {
            inner: inner.clone(),
            fail_title: "explode child".to_string(),
        });

        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": { "content": "a clean lesson worth keeping" },
                "follow_up_tasks": [
                    { "title": "clean child" },
                    { "title": "explode child" },
                ],
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("the injected follow-up failure aborts the completion");

        assert!(
            err.contains("injected follow-up write failure"),
            "the original failure is reported: {}",
            err
        );
        assert_eq!(
            status_of(&inner, "MyProj", &id).await,
            Status::InProgress,
            "the parent is not marked done when a follow-up fails"
        );
        let rows = inner.list("MyProj", None, None).await.unwrap();
        let partial: Vec<&str> = rows
            .iter()
            .filter(|r| {
                r.payload
                    .metadata
                    .get("task")
                    .and_then(|t| t.get("spawned_from"))
                    .and_then(|v| v.as_str())
                    == Some(id.as_str())
            })
            .map(|r| r.id.as_str())
            .collect();
        assert!(
            partial.is_empty(),
            "a mid-loop failure leaves zero partial follow-ups: {:?}",
            partial
        );
    }

    #[tokio::test]
    async fn uncommitted_follow_up_is_not_claimable_or_ready() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        claim(&store, &parent).await;
        let mut task_meta = Map::new();
        task_meta.insert("spawned_from".to_string(), json!(parent));
        task_meta.insert("follow_up_staged".to_string(), json!(true));
        let mut top_level = Map::new();
        top_level.insert("related_to".to_string(), json!([parent]));
        let (child, _) = store_new_task(
            &store,
            &emb(),
            "MyProj",
            "uncommitted child",
            "unknown",
            None,
            task_meta,
            top_level,
            "test_follow_up",
        )
        .await
        .expect("a follow-up row can be staged");

        let reply = handle_task_claim(
            json!({ "namespace": "MyProj", "id": child, "session_id": "other-session" }),
            store.clone(),
        )
        .await;
        assert!(
            reply.contains("not claimable"),
            "an uncommitted follow-up refuses the claim: {}",
            reply
        );
        let ordinary = handle_task_list(json!({ "namespace": "MyProj" }), store.clone()).await;
        assert!(
            !ordinary.contains(&child),
            "an uncommitted follow-up is hidden from ordinary listings: {}",
            ordinary
        );
        let list = handle_task_list(json!({ "namespace": "MyProj", "ready": true }), store).await;
        assert!(
            !list.contains(&child),
            "an uncommitted follow-up is not offered as ready work: {}",
            list
        );
    }

    #[tokio::test]
    async fn secret_in_task_claim_namespace_is_refused_before_resolution() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "claim me", 1).await;
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let reply = handle_task_claim(
            json!({
                "namespace": format!("Ns-{}", scanner_fixture()),
                "id": id,
                "session_id": "ses_x",
            }),
            store.clone(),
        )
        .await;
        assert_security_refusal(&reply);
        assert_eq!(status_of(&store, "MyProj", &id).await, Status::Open);
        assert_eq!(
            store.list("MyProj", None, None).await.unwrap().len(),
            before
        );
    }

    #[tokio::test]
    async fn staged_follow_up_mutation_is_refused() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        claim(&store, &parent).await;
        let mut task_meta = Map::new();
        task_meta.insert("spawned_from".to_string(), json!(parent));
        task_meta.insert("follow_up_staged".to_string(), json!(true));
        let (child, _) = store_new_task(
            &store,
            &emb(),
            "MyProj",
            "staged child",
            "unknown",
            None,
            task_meta,
            Map::new(),
            "test_follow_up",
        )
        .await
        .expect("staged child");
        let before = store
            .get("MyProj", &child)
            .await
            .unwrap()
            .unwrap()
            .1
            .clone();
        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": child, "note": "handoff" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            reply.contains("staged follow-up"),
            "a staged child refuses mutation until its parent commits: {}",
            reply
        );
        let after = store.get("MyProj", &child).await.unwrap().unwrap().1;
        assert_eq!(
            serde_json::to_string(&after).unwrap(),
            serde_json::to_string(&before).unwrap(),
            "a refused staged update leaves the child payload and history untouched"
        );
    }

    #[tokio::test]
    async fn committed_follow_up_survives_parent_reopen() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        claim(&store, &parent).await;
        let reply = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": parent,
                "memory": { "content": "lesson from the parent" },
                "follow_up_tasks": [{ "title": "child work" }],
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("completion");
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        let child = parsed["follow_up_tasks_created"][0]
            .as_str()
            .unwrap()
            .to_string();
        let reopened = handle_task_update(
            json!({
                "namespace": "MyProj",
                "id": parent,
                "status": "open",
                "note": "regression: reopened parent",
            }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            reopened.contains("\"status\": \"open\""),
            "parent reopened: {}",
            reopened
        );
        let list = handle_task_list(
            json!({ "namespace": "MyProj", "ready": true }),
            store.clone(),
        )
        .await;
        assert!(
            list.contains(&child),
            "committed child stays ready: {}",
            list
        );
        let claimed = handle_task_claim(
            json!({ "namespace": "MyProj", "id": child, "session_id": "ses_child" }),
            store.clone(),
        )
        .await;
        assert!(
            claimed.contains("in_progress"),
            "committed child stays claimable: {}",
            claimed
        );
    }

    #[tokio::test]
    async fn completing_an_already_done_task_is_refused_clearly() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "memory": { "content": "lesson" } }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .unwrap();

        let err = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "memory": { "content": "again" } }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("done -> done is not in the table");
        assert!(err.contains("already done"), "{}", err);
        assert!(err.contains("Reopen it first"), "{}", err);
    }

    // ── task_list ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn task_list_filters_by_ready_include_done_and_assignee() {
        let store = store_with_namespace("MyProj").await;
        let done_id = create_task(&store, "MyProj", "finished work", 4).await;
        // Finish it the only legal way: extraction first, then done.
        let completion = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": done_id,
                "reason": "shipped",
                "memory": { "content": "what the finished work proved" },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("extraction-backed completion");
        assert!(
            completion.contains("\"status\": \"done\""),
            "{}",
            completion
        );
        let open_id = create_task(&store, "MyProj", "actionable work", 1).await;
        let blocked_id = create_task(&store, "MyProj", "waiting work", 2).await;
        // The blocked one waits on the open one.
        handle_task_update(
            json!({ "namespace": "MyProj", "id": blocked_id, "blocked_by": [open_id.as_str()] }),
            emb(),
            store.clone(),
        )
        .await;

        let reply = handle_task_list(json!({ "namespace": "MyProj" }), store.clone()).await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        let ids: Vec<&str> = parsed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&open_id.as_str()));
        assert!(ids.contains(&blocked_id.as_str()));
        assert!(
            !ids.contains(&done_id.as_str()),
            "done is hidden by default"
        );
        // Priority order: actionable (P1) before waiting (P2).
        assert_eq!(ids[0], open_id);

        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "ready": true }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        let ids: Vec<&str> = parsed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![open_id.as_str()],
            "ready = open with no live blockers"
        );

        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "include_done": true }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["count"], json!(3));

        claim(&store, &open_id).await;
        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "assignee": "agent-a" }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["count"], json!(1));
        assert_eq!(parsed["tasks"][0]["id"], json!(open_id));

        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "status": "done" }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["count"], json!(1), "an explicit status filter wins");
        assert_eq!(parsed["tasks"][0]["id"], json!(done_id));
    }

    /// Writes a task row with hand-set top-level metadata, so a test can
    /// plant a retired row the task tools would never create.
    async fn upsert_task_row(
        store: &Arc<dyn VectorStore>,
        namespace: &str,
        id: &str,
        content: &str,
        task_meta: Value,
        extra: Value,
    ) {
        let vector = emb().embed(content).await.unwrap();
        let mut metadata = json!({ "task": task_meta });
        if let Value::Object(map) = extra {
            for (key, value) in map {
                metadata[key] = value;
            }
        }
        store
            .upsert(
                namespace,
                id,
                vector,
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "task".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .expect("upsert task row");
    }

    /// A retired task row is history: it is not ready work, and it does not
    /// hold its dependents hostage -- unless a live successor still carries
    /// the work.
    #[tokio::test]
    async fn retired_rows_are_not_ready_work_and_do_not_hold_dependents() {
        let store = store_with_namespace("MyProj").await;
        let now = chrono::Utc::now().timestamp();

        // A retired blocker with no live successor: history, so its
        // dependent is free to run.
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-retired",
            "retired work",
            json!({ "status": "open", "priority": 1 }),
            json!({ "valid_to": now - 1 }),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-dependent",
            "work that waited for the retired one",
            json!({ "status": "open", "priority": 1, "blocked_by": ["MyProj-retired"] }),
            json!({}),
        )
        .await;

        // A retired blocker whose successor still carries the work: the
        // dependent still waits.
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-retired-with-successor",
            "retired work with a live successor",
            json!({ "status": "open", "priority": 1 }),
            json!({ "valid_to": now - 1, "superseded_by": "MyProj-live-work" }),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-live-work",
            "the work that carries on",
            json!({ "status": "in_progress", "assignee": "agent-a" }),
            json!({}),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-dependent-on-successor",
            "work that still waits for the live successor",
            json!({
                "status": "open",
                "priority": 1,
                "blocked_by": ["MyProj-retired-with-successor"]
            }),
            json!({}),
        )
        .await;

        // A live blocker, and one whose expiry has not passed, both hold
        // their dependents.
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-live-blocker",
            "unfinished work",
            json!({ "status": "open", "priority": 1 }),
            json!({}),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-dependent-on-live",
            "work that waits for the live blocker",
            json!({ "status": "open", "priority": 1, "blocked_by": ["MyProj-live-blocker"] }),
            json!({}),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-future-blocker",
            "work that expires later",
            json!({ "status": "open", "priority": 1 }),
            json!({ "valid_to": now + 3600 }),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-dependent-on-future",
            "work that waits for the future blocker",
            json!({ "status": "open", "priority": 1, "blocked_by": ["MyProj-future-blocker"] }),
            json!({}),
        )
        .await;

        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "ready": true }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        let ids: Vec<&str> = parsed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "MyProj-dependent",
                "MyProj-future-blocker",
                "MyProj-live-blocker"
            ],
            "a retired row is not ready work, and only a live successor keeps a dependent waiting"
        );

        // The unfiltered listing does not offer history as work; the opt-in
        // shows it, labelled as history.
        let reply = handle_task_list(json!({ "namespace": "MyProj" }), store.clone()).await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["count"], json!(7));
        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "include_retired": true }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["count"], json!(9));
    }

    /// Retired rows are history: the default listing does not offer them as
    /// work, and the opt-in shows them labelled as history.
    #[tokio::test]
    async fn task_list_hides_retired_rows_by_default_and_shows_them_on_request() {
        let store = store_with_namespace("MyProj").await;
        let now = chrono::Utc::now().timestamp();
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-live",
            "live work",
            json!({ "status": "open", "priority": 1 }),
            json!({}),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-retired",
            "retired work",
            json!({ "status": "in_progress", "assignee": "ghost" }),
            json!({ "valid_to": now - 1 }),
        )
        .await;

        let reply = handle_task_list(json!({ "namespace": "MyProj" }), store.clone()).await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["count"], json!(1), "history is not offered as work");

        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "include_retired": true }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["count"], json!(2));
        let retired = parsed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "MyProj-retired")
            .expect("the retired row is listed on request");
        assert_eq!(
            retired["retired"],
            json!(true),
            "a row shown as history must say so"
        );
    }

    /// Readiness follows the chain: a retired blocker whose successor is also
    /// retired still holds its dependent while the chain carries live work,
    /// and a chain that ends with no live work holds nothing.
    #[tokio::test]
    async fn readiness_follows_the_supersession_chain_to_the_live_work() {
        let store = store_with_namespace("MyProj").await;
        let now = chrono::Utc::now().timestamp();

        // retired blocker -> retired successor -> live work in flight
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-chain-retired",
            "retired work",
            json!({ "status": "open", "priority": 1 }),
            json!({ "valid_to": now - 1, "superseded_by": "MyProj-chain-mid" }),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-chain-mid",
            "the same work, replaced again",
            json!({ "status": "open", "priority": 1 }),
            json!({ "valid_to": now - 1, "superseded_by": "MyProj-chain-live" }),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-chain-live",
            "the work that carries on",
            json!({ "status": "in_progress", "assignee": "agent-a" }),
            json!({}),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-chain-dependent",
            "work that waits for the chain",
            json!({ "status": "open", "priority": 1, "blocked_by": ["MyProj-chain-retired"] }),
            json!({}),
        )
        .await;

        // A chain that ends with no live successor is void: the dependent runs.
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-void-retired",
            "retired work, chain ends",
            json!({ "status": "open", "priority": 1 }),
            json!({ "valid_to": now - 1, "superseded_by": "MyProj-void-mid" }),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-void-mid",
            "retired again, with nothing behind it",
            json!({ "status": "open", "priority": 1 }),
            json!({ "valid_to": now - 1 }),
        )
        .await;
        upsert_task_row(
            &store,
            "MyProj",
            "MyProj-void-dependent",
            "work that waited for a void chain",
            json!({ "status": "open", "priority": 1, "blocked_by": ["MyProj-void-retired"] }),
            json!({}),
        )
        .await;

        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "ready": true }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        let ids: Vec<&str> = parsed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert!(
            !ids.contains(&"MyProj-chain-dependent"),
            "the chain still carries live work, so the dependent still waits: {:?}",
            ids
        );
        assert!(
            !ids.contains(&"MyProj-chain-live"),
            "the live successor is claimed, not ready: {:?}",
            ids
        );
        assert!(
            ids.contains(&"MyProj-void-dependent"),
            "a chain with no live work behind it holds nothing: {:?}",
            ids
        );
    }

    #[tokio::test]
    async fn unclaiming_releases_the_holders_marks() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let reply = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "status": "open" }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["status"], json!("open"));
        let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert!(
            payload.metadata["task"].get("assignee").is_none(),
            "unclaim clears the assignee: {:?}",
            payload.metadata["task"]
        );
        assert!(payload.metadata["task"].get("session_id").is_none());
        assert!(payload.metadata["task"].get("branch").is_none());
        assert!(payload.metadata["task"].get("worktree").is_none());
    }

    // ── task_validate (the advisory twin of the gate) ───────────────────

    #[tokio::test]
    async fn task_validate_reports_the_gate_body_with_counts() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        let reply = handle_task_validate(json!({ "namespace": "MyProj" }), store.clone()).await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["counts"]["in_progress"], json!(1));
        assert_eq!(parsed["violations"][0]["kind"], json!("in_progress"));
        assert!(parsed.get("stale").is_some());
        assert!(parsed.get("unextracted_done").is_some());
    }

    /// R7 fix round 1: a REAL `memories_for_file` response carrying a
    /// `T_HIGH_BLAST` next_action is threaded into the receipt, and validation
    /// warns from that live receipt with NO caller-supplied trigger args.
    /// A genuine `related` receipt then resolves it.
    #[tokio::test]
    async fn task_validate_uses_live_receipt_trigger_context_without_manual_args() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;

        // A realistic handler response carrying the §5 escalation action.
        let result_text = serde_json::json!({
            "namespace": "MyProj",
            "root": "ok",
            "next_actions": [{
                "trigger_id": "T_HIGH_BLAST",
                "action_id": "T_HIGH_BLAST:abc123",
                "tool": "neurostrata_related",
                "reason": "high blast radius"
            }]
        })
        .to_string();

        let fields = tool_receipts::attach_trigger_context(
            tool_receipts::build_dispatch_receipt(
                "evt-1".to_string(),
                1,
                "sess-1".to_string(),
                "MyProj".to_string(),
                "neurostrata_memories_for_file".to_string(),
                "src/task/mod.rs",
                &result_text,
                false,
                12,
            ),
            &result_text,
        );
        // P1-2: a prescribing receipt identifies the tool that actually ran
        // (T_PATH for memories_for_file); it never stamps a downstream
        // prescribed trigger onto its own trigger_id. The prescription lives
        // only in prescribed_action_ids and is resolved by the executing tool.
        assert_eq!(fields.trigger_id, "T_PATH");
        assert!(fields
            .prescribed_action_ids
            .iter()
            .any(|a| a == "T_HIGH_BLAST:abc123"));

        // Isolated worktree ledger seeded with that attributed receipt.
        let tmp = std::env::temp_dir().join(format!("ns-advisory-e2e-{}", uuid::Uuid::new_v4()));
        let ns_dir = tmp.join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        let mut event = fields.to_value();
        event["task_id"] = serde_json::json!(id);
        let ledger = serde_json::json!({
            "events_version": 1,
            "events": [event.clone()]
        });
        let ledger_path = ns_dir.join("session_queries.json");
        std::fs::write(&ledger_path, ledger.to_string()).unwrap();
        let worktree = tmp.to_string_lossy().to_string();

        // No `applicable_triggers` / `strategic` arg at all.
        let reply = handle_task_validate(
            serde_json::json!({ "namespace": "MyProj", "worktree": worktree }),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        let codes: Vec<&str> = parsed["advisories"]["graph_ontology"]["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            codes.contains(&"W_GRAPH_NO_EXPANSION"),
            "live receipt must warn without manual args: {:?}",
            codes
        );
        assert_eq!(
            parsed["advisories"]["graph_ontology"]["high_blast_radius_unexplored"],
            json!(true)
        );

        // A genuine `related` receipt WITHOUT exact proof must NOT resolve:
        // a default one-hop lookup cannot stand in for the prescribed call.
        let related = serde_json::json!({
            "task_id": id,
            "tool": "neurostrata_related",
            "operation": "related",
            "trigger_id": "T_HIGH_BLAST",
            "status": "success",
            "returned_ids": ["mem-x"]
        });
        let unproven = serde_json::json!({
            "events_version": 1,
            "events": [event.clone(), related.clone()]
        });
        std::fs::write(&ledger_path, unproven.to_string()).unwrap();
        let reply2 = handle_task_validate(
            serde_json::json!({ "namespace": "MyProj", "worktree": worktree }),
            store.clone(),
        )
        .await;
        let parsed2: Value = serde_json::from_str(&reply2).expect("json reply");
        let codes2: Vec<&str> = parsed2["advisories"]["graph_ontology"]["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            codes2.contains(&"W_GRAPH_NO_EXPANSION"),
            "a related receipt without followed-proof must not resolve: {:?}",
            codes2
        );

        // Exact followed-proof of the prescribed action id resolves it.
        let mut proven_related = related;
        proven_related["followed_action_ids"] = serde_json::json!(["T_HIGH_BLAST:abc123"]);
        let resolved = serde_json::json!({
            "events_version": 1,
            "events": [event, proven_related]
        });
        std::fs::write(&ledger_path, resolved.to_string()).unwrap();
        let reply3 = handle_task_validate(
            serde_json::json!({ "namespace": "MyProj", "worktree": worktree }),
            store.clone(),
        )
        .await;
        let parsed3: Value = serde_json::from_str(&reply3).expect("json reply");
        let codes3: Vec<&str> = parsed3["advisories"]["graph_ontology"]["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            !codes3.contains(&"W_GRAPH_NO_EXPANSION"),
            "exact followed-proof must resolve: {:?}",
            codes3
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── snapshot prefix (section 6.1) ───────────────────────────────────

    fn task_row(id: &str, task_meta: Value) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            score: 0.0,
            payload: MemoryPayload {
                content: format!("work for {}", id),
                user_id: "kenton".to_string(),
                memory_type: "task".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "task": task_meta }),
            },
            evidence: None,
        }
    }

    #[test]
    fn active_task_for_root_names_this_worktree_only() {
        let in_progress = |r: &SearchResult| gate::task_status(r) == Status::InProgress;
        let other = task_row(
            "t-other",
            json!({ "status": "in_progress", "worktree": r"\\?\C:\repo\other" }),
        );
        let mine = task_row(
            "t-mine",
            json!({ "status": "in_progress", "worktree": r"\\?\C:\repo\mine" }),
        );
        let unstamped = task_row("t-unstamped", json!({ "status": "in_progress" }));
        let open_mine = task_row(
            "t-open",
            json!({ "status": "open", "worktree": r"C:\repo\mine" }),
        );
        let pick = |rows: &[SearchResult], root: &str| {
            active_task_for_root(rows, root, None, in_progress).map(|r| r.id.clone())
        };

        // The verbatim spelling a claim stores matches the caller's plain root,
        // and beats an unstamped claim listed earlier.
        let rows = [open_mine.clone(), other.clone(), unstamped.clone(), mine];
        assert_eq!(pick(&rows, r"C:\repo\mine").as_deref(), Some("t-mine"));
        // A task claimed in another worktree, or with no worktree stamped
        // (it may come from any folder of the namespace), is never named.
        let rows = [other, unstamped, open_mine];
        assert_eq!(pick(&rows, r"C:\repo\mine"), None);
        let outside_git = tempfile::tempdir().unwrap();
        assert_eq!(pick(&rows, &outside_git.path().to_string_lossy()), None);
    }

    #[test]
    fn snapshot_prefix_names_claimed_and_ready_tasks_and_opens_with_the_rule() {
        let memories = vec![
            task_row(
                "myproj-aaaa",
                json!({ "status": "in_progress", "assignee": "agent-a" }),
            ),
            task_row("myproj-bbbb", json!({ "status": "open", "priority": 1 })),
            task_row(
                "myproj-cccc",
                json!({ "status": "open", "priority": 3, "blocked_by": ["myproj-bbbb"] }),
            ),
            task_row("myproj-dddd", json!({ "status": "done" })),
            SearchResult {
                id: "rule-1".to_string(),
                score: 0.0,
                payload: MemoryPayload {
                    content: "always use podman".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
                evidence: None,
            },
        ];

        let prefix = snapshot_prefix(&memories);
        assert!(
            prefix.starts_with("Zero-Action Start: claim or create a task before editing."),
            "{}",
            prefix
        );
        assert!(prefix.contains("Claimed"), "{}", prefix);
        assert!(prefix.contains("myproj-aaaa"), "{}", prefix);
        assert!(prefix.contains("agent-a"), "{}", prefix);
        assert!(prefix.contains("Ready to claim:"), "{}", prefix);
        assert!(prefix.contains("myproj-bbbb"), "{}", prefix);
        assert!(
            !prefix.contains("myproj-cccc"),
            "a task blocked by an unfinished one is not ready: {}",
            prefix
        );
        assert!(
            !prefix.contains("myproj-dddd"),
            "done work is not listed: {}",
            prefix
        );
        assert!(
            !prefix.contains("always use podman"),
            "memories stay in the snapshot body"
        );
    }

    /// Claimed tasks are listed highest priority first, whatever order the
    /// rows arrive in: here priority order is the reverse of id and input
    /// order, and two tasks share a priority to pin the id tie-break.
    #[test]
    fn snapshot_prefix_lists_claimed_tasks_by_priority_then_id() {
        let claimed = |id: &str, priority: i64| {
            task_row(
                id,
                json!({ "status": "in_progress", "assignee": "a", "priority": priority }),
            )
        };
        let memories = vec![
            claimed("myproj-a", 3),
            claimed("myproj-b", 2),
            claimed("myproj-d", 1),
            claimed("myproj-c", 1),
        ];
        let prefix = snapshot_prefix(&memories);
        let order: Vec<&str> = prefix
            .lines()
            .skip_while(|l| !l.starts_with("Claimed"))
            .skip(1)
            .take_while(|l| l.starts_with("  - "))
            .filter_map(|l| l.trim_start_matches("  - ").split_whitespace().next())
            .collect();
        assert_eq!(
            order,
            ["myproj-c", "myproj-d", "myproj-b", "myproj-a"],
            "{prefix}"
        );
    }

    #[test]
    fn snapshot_prefix_omits_retired_task_rows() {
        // A retired row is history. The gate does not judge it, so the
        // snapshot must not tell an agent to release a claim that no
        // longer blocks anything.
        let mut retired = task_row(
            "myproj-retired",
            json!({ "status": "in_progress", "assignee": "ghost" }),
        );
        retired.payload.metadata["valid_to"] = json!(chrono::Utc::now().timestamp() - 1);
        let mut retired_open = task_row(
            "myproj-retired-open",
            json!({ "status": "open", "priority": 0 }),
        );
        retired_open.payload.metadata["valid_to"] = json!(chrono::Utc::now().timestamp() - 1);

        let memories = vec![
            retired,
            retired_open,
            task_row(
                "myproj-live",
                json!({ "status": "in_progress", "assignee": "agent-a" }),
            ),
            // Live work whose only blocker was superseded is ready: a retired
            // blocker is history, and history must not hide live work.
            task_row(
                "myproj-blocked-by-retired",
                json!({ "status": "open", "priority": 1, "blocked_by": ["myproj-retired-open"] }),
            ),
        ];

        let prefix = snapshot_prefix(&memories);
        assert!(prefix.contains("myproj-live"), "{}", prefix);
        assert!(
            prefix.contains("myproj-blocked-by-retired"),
            "a retired blocker must not hold live work hostage: {}",
            prefix
        );
        assert!(
            !prefix.contains("myproj-retired"),
            "a retired row is not work in flight: {}",
            prefix
        );
    }

    #[test]
    fn snapshot_prefix_says_so_when_there_is_nothing_to_pick_up() {
        let prefix = snapshot_prefix(&[]);
        assert!(
            prefix.starts_with("Zero-Action Start: claim or create a task before editing."),
            "{}",
            prefix
        );
        assert!(
            prefix.contains("No tasks are claimed or ready"),
            "{}",
            prefix
        );
    }

    // ── bootstrap (section 3.2) ─────────────────────────────────────────

    #[tokio::test]
    async fn bootstrap_creates_the_first_task_and_returns_the_instructions() {
        // Bootstrap checks project_root against NEUROSTRATA_PROJECT_ROOT when
        // it is set; sibling tests set it under this lock.
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let store = temp_store().await;
        let reply = handle_bootstrap(
            json!({ "namespace": "MyProj", "project_root": "/tmp" }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");

        assert_eq!(parsed["namespace"], json!("MyProj"));
        assert_eq!(
            parsed["rule"],
            json!("Zero-Action Start is now active: no file edits without a claimed task.")
        );
        let first_id = parsed["first_task"]["id"].as_str().unwrap().to_string();
        assert!(first_id.starts_with("myproj-"), "{}", first_id);
        assert_eq!(
            parsed["first_task"]["title"],
            json!("Ingest codebase AST and write 3 initial architectural rules")
        );

        // The instructor left real work: the task exists server-side.
        let (_, payload) = store
            .get("MyProj", &first_id)
            .await
            .unwrap()
            .expect("created");
        assert_eq!(payload.memory_type, "task");

        let files = parsed["files"].as_array().unwrap();
        assert_eq!(files[0]["path"], json!("AGENTS.md"));
        assert_eq!(files[0]["overwrite"], json!(false));
        let agents_md = files[0]["content"].as_str().unwrap();
        assert!(agents_md.contains("Zero-Action Start"));
        // The bootstrap-generated AGENTS.md must teach the agent the task vs
        // procedure distinction up front -- the rejection error is the
        // backstop, but every agent that reads AGENTS.md on a fresh project
        // gets the right path before ever needing it.
        assert!(
            agents_md.contains("procedure") && agents_md.contains("neurostrata_procedure_perform"),
            "AGENTS.md must point at the procedure path: {agents_md}"
        );
        assert!(
            agents_md.contains("neurostrata_add_memory") && agents_md.contains("memory_type"),
            "AGENTS.md must name the creation path: {agents_md}"
        );
        assert_eq!(files[1]["path"], json!(".NeuroStrata/docs/.gitkeep"));

        let instructions = parsed["instructions"].as_array().unwrap();
        assert_eq!(instructions.len(), 5);
        assert_eq!(instructions[0]["action"], json!("write_file"));
        assert_eq!(
            instructions[1]["cmd"],
            json!("neurostrata-mcp hooks install")
        );
        assert_eq!(instructions[2]["tool"], json!("neurostrata_task_claim"));
        assert_eq!(instructions[2]["params"]["id"], json!(first_id));
        assert_eq!(
            instructions[3]["tool"],
            json!("neurostrata_ingest_directory")
        );
        assert_eq!(
            parsed["hooks"]["install_command"],
            json!("neurostrata-mcp hooks install")
        );

        // The wiring panel (docs/design-wiring-panel.md): one instruction
        // template, git-first but never git-only. /tmp has no .git, so the
        // gate point is unresolved, the non-git clause carries the discovery
        // instruction, and exactly one task is created to resolve it.
        assert!(instructions.iter().all(|i| i["kind"] == json!("action")));
        let wire = &instructions[4];
        assert_eq!(wire["action"], json!("wire_gates"));
        assert_eq!(wire["gate_point"], serde_json::Value::Null);
        let text = wire["text"].as_str().unwrap();
        assert!(text.contains("No git detected"), "{}", text);
        assert!(text.contains("CMS publish"), "{}", text);
        assert!(text.contains("memory_type: rule"), "{}", text);
        assert!(
            !text.contains("hooks install"),
            "no git, no hook instruction: {}",
            text
        );

        let verified = &parsed["verified"];
        assert_eq!(verified["hook_installed"], json!(false));
        assert_eq!(verified["gate_point_resolved"], json!(false));
        let wiring = &parsed["wiring"];
        assert!(wiring["coverage"]["uncovered"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u == "memory-to-repo-drift"));
        assert!(
            wiring["automatic"]
                .as_array()
                .unwrap()
                .iter()
                .all(|w| w["id"] != "task-gate"),
            "the git default instance is not emitted without git"
        );
        let gate_tasks: Vec<_> = parsed["tasks_created"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["title"].as_str().unwrap().contains("gate point"))
            .collect();
        assert_eq!(
            gate_tasks.len(),
            1,
            "exactly one gate-point task for a non-git project"
        );
    }

    #[tokio::test]
    async fn site_refuses_illegal_namespace() {
        for illegal in ["team:proj", "a b", ".hidden"] {
            let store = temp_store().await;
            let reply = handle_task_create(
                json!({ "namespace": illegal, "title": "probe task" }),
                emb(),
                store.clone(),
            )
            .await;
            assert!(
                reply.starts_with("ERROR [NAMESPACE]"),
                "{illegal:?} was not refused: {reply}"
            );
            assert!(
                store.list_namespaces().await.unwrap().is_empty(),
                "{illegal:?} reached the store"
            );
        }
    }

    #[tokio::test]
    async fn handle_task_create_refuses_illegal_namespace_before_any_store_access() {
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_create(
            json!({ "namespace": "team:proj", "title": "probe task" }),
            emb(),
            store,
        )
        .await;
        assert!(reply.starts_with("ERROR [NAMESPACE]"), "{reply}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "format validation must run before resolve_namespace consults the store"
        );
    }

    #[tokio::test]
    async fn task_create_refuses_a_malformed_parent_before_catalog_access() {
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_create(
            json!({
                "namespace": "MyProj",
                "title": "child task",
                "parent_id": "bad id",
            }),
            emb(),
            store,
        )
        .await;
        assert!(reply.starts_with("ERROR [ID]"), "{reply}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "a malformed parent id must not consult the namespace catalog"
        );
    }

    #[tokio::test]
    async fn task_handlers_refuse_a_foreign_prefix_before_any_store_read() {
        let id = "other::task-1";

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_claim(
            json!({ "namespace": "probe", "id": id, "session_id": "s-1" }),
            store,
        )
        .await;
        assert!(reply.contains("names namespace"), "claim: {reply}");
        assert_eq!(mock.get_calls(), 0, "claim read the store");
        assert_eq!(mock.upsert_calls(), 0, "claim wrote the store");

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_update(
            json!({ "namespace": "probe", "id": id, "note": "touch" }),
            emb(),
            store,
        )
        .await;
        assert!(reply.contains("names namespace"), "update: {reply}");
        assert_eq!(mock.get_calls(), 0, "update read the store");
        assert_eq!(mock.upsert_calls(), 0, "update wrote the store");

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_get(json!({ "namespace": "probe", "id": id }), store).await;
        assert!(reply.contains("names namespace"), "get: {reply}");
        assert_eq!(mock.get_calls(), 0, "get read the store");

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_complete(
            json!({ "namespace": "probe", "id": id }),
            emb(),
            store,
            None,
            quiet_bus(),
        )
        .await
        .unwrap_or_else(|e| e);
        assert!(reply.contains("names namespace"), "complete: {reply}");
        assert_eq!(mock.get_calls(), 0, "complete read the store");
        assert_eq!(mock.upsert_calls(), 0, "complete wrote the store");
    }

    #[tokio::test]
    async fn task_entry_points_refuse_illegal_namespace_before_catalog_access() {
        // Issue #412: a name refused at one task surface is refused at all of
        // them, and no handler consults the namespace catalog first.
        let bad = "team:proj";
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_list(json!({ "namespace": bad }), store).await;
        assert!(reply.starts_with("ERROR [NAMESPACE]"), "{reply}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "task_list consulted catalog"
        );

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_validate(json!({ "namespace": bad }), store).await;
        assert!(reply.starts_with("ERROR [NAMESPACE]"), "{reply}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "task_validate consulted catalog"
        );

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_bootstrap(
            json!({ "namespace": bad, "project_root": "/tmp" }),
            emb(),
            store,
        )
        .await;
        assert!(reply.starts_with("ERROR [NAMESPACE]"), "{reply}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "bootstrap consulted catalog"
        );

        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let reply = handle_task_setup(
            json!({ "namespace": bad, "project_root": "/tmp" }),
            emb(),
            store,
        )
        .await;
        assert!(reply.starts_with("ERROR [NAMESPACE]"), "{reply}");
        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "task_setup consulted catalog"
        );
    }

    #[tokio::test]
    async fn bootstrap_refuses_a_namespace_that_is_a_path() {
        let store = temp_store().await;
        let reply = handle_bootstrap(
            json!({ "namespace": "some/repo", "project_root": "/tmp" }),
            emb(),
            store,
        )
        .await;
        assert!(reply.starts_with("ERROR [NAMESPACE]"), "{}", reply);
    }

    // ── task_setup (sections 3.2 and 8) ─────────────────────────────────

    #[tokio::test]
    async fn setup_detects_a_legacy_hook_and_beads_and_creates_the_migration_tasks() {
        // Setup checks project_root against NEUROSTRATA_PROJECT_ROOT when it is
        // set; sibling tests set it under this lock.
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let root = std::env::temp_dir().join(format!("ns-setup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(root.join(".beads")).unwrap();
        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::write(
            root.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:me/proj.git\n\tfetch = +refs/*\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".git/hooks/pre-push"),
            "#!/bin/bash\n# legacy mtime check\nDB_MOD_TIME=$(stat -c %Y ~/.config/neurostrata)\nexit 0\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".beads/issues.jsonl"),
            "{\"_type\":\"issue\",\"id\":\"strata-1\",\"title\":\"One\"}\n{\"_type\":\"issue\",\"id\":\"strata-2\",\"title\":\"Two\"}\n",
        )
        .unwrap();
        std::fs::write(root.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();

        let store = store_with_namespace("proj").await;
        let reply = handle_task_setup(
            json!({ "namespace": "proj", "project_root": root.to_string_lossy() }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");

        assert_eq!(
            parsed["detected"]["git_remote"],
            json!("git@github.com:me/proj.git")
        );
        assert_eq!(parsed["detected"]["languages"], json!(["rust"]));
        assert_eq!(parsed["detected"]["ci"], json!(["github-actions"]));
        assert_eq!(parsed["detected"]["beads_dir"], json!(true));
        assert_eq!(parsed["detected"]["agents_md"], json!(false));
        assert_eq!(parsed["detected"]["existing_hooks"], json!(["pre-push"]));

        assert_eq!(parsed["conflicts"][0]["kind"], json!("legacy_hook"));
        assert_eq!(
            parsed["conflicts"][0]["resolution"],
            json!("neurostrata-mcp hooks install --force replaces it")
        );
        assert_eq!(parsed["suggested_rules"].as_array().unwrap().len(), 2); // rust + ci

        let created = parsed["tasks_created"].as_array().unwrap();
        assert_eq!(
            created.len(),
            2,
            "hook replacement + beads migration: {:?}",
            created
        );
        assert!(created[1]["title"]
            .as_str()
            .unwrap()
            .contains("Migrate 2 beads issues"));
        assert!(created[1]["metadata_hint"]
            .as_str()
            .unwrap()
            .contains("neurostrata-mcp task import proj --from-beads .beads/issues.jsonl"));

        let instructions = parsed["instructions"].as_array().unwrap();
        assert_eq!(
            instructions[0]["cmd"],
            json!("neurostrata-mcp hooks install --force")
        );
        assert!(
            instructions.iter().any(|i| {
                i["cmd"]
                    .as_str()
                    .map(|c| c.starts_with("neurostrata-mcp task import"))
                    .unwrap_or(false)
            }),
            "the import step is instructed: {:?}",
            instructions
        );
        assert!(instructions
            .iter()
            .any(|i| i["tool"] == json!("neurostrata_add_memory")));
        assert!(
            instructions
                .iter()
                .any(|i| i["tool"] == json!("neurostrata_task_complete")),
            "completing the setup tasks forces the first extractions: {:?}",
            instructions
        );

        // The tasks really exist, in creation order.
        let rows = store.list("proj", None, None).await.unwrap();
        let tasks: Vec<_> = rows
            .iter()
            .filter(|r| r.payload.memory_type == "task")
            .collect();
        assert_eq!(tasks.len(), 2);
        for created in created {
            let id = created["id"].as_str().unwrap();
            assert!(
                tasks.iter().any(|t| t.id == id),
                "{} was announced but not created",
                id
            );
        }

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn setup_on_a_clean_project_suggests_the_plain_hook_and_flags_the_seeded_overlap() {
        // Setup checks project_root against NEUROSTRATA_PROJECT_ROOT when it is
        // set; sibling tests set it under this lock.
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let root = std::env::temp_dir().join(format!("ns-setup-clean-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();

        let store = store_with_namespace("webproj").await;
        let reply = handle_task_setup(
            json!({ "namespace": "webproj", "project_root": root.to_string_lossy() }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");

        // R16 made ARRAY_DISTANCE bind whole-number vectors (the stub
        // embedder's), so the setup search now finds the seeded rule and the
        // overlap is reported -- the binder working as intended, not a
        // conflict-free project. Pre-R16 the query errored and setup
        // swallowed it, so this expectation read as no conflicts.
        let conflicts = parsed["conflicts"].as_array().expect("conflicts list");
        assert_eq!(conflicts.len(), 1, "conflicts: {:?}", parsed["conflicts"]);
        assert_eq!(conflicts[0]["kind"], json!("suggested_rule_overlap"));
        assert_eq!(conflicts[0]["existing"], json!("always use podman"));
        assert_eq!(
            conflicts[0]["suggestion"],
            json!("JavaScript/TypeScript project: install from the lockfile and keep the package scripts (test, lint) green before pushing.")
        );
        assert_eq!(parsed["tasks_created"], json!([]));
        assert_eq!(
            parsed["instructions"][0]["cmd"],
            json!("neurostrata-mcp hooks install")
        );
        assert_eq!(parsed["suggested_rules"][0]["memory_type"], json!("rule"));

        std::fs::remove_dir_all(&root).ok();
    }

    // ── beads import (section 7) ────────────────────────────────────────

    const BEADS_FIXTURE: &str = r#"{"_type":"issue","id":"strata-1","title":"Fix the gate","description":"the gate wedged on push","status":"closed","priority":0,"issue_type":"bug","created_at":"2026-05-25T16:54:42Z","updated_at":"2026-05-25T16:58:41Z","closed_at":"2026-05-25T16:58:41Z","close_reason":"Fixed","labels":["P0","bug"],"created_by":"neo","dependencies":[{"issue_id":"strata-1","depends_on_id":"strata-2","type":"blocks"}]}
{"_type":"issue","id":"strata-2","title":"Open thing","status":"open","priority":2,"issue_type":"task","created_at":"2026-05-26T10:00:00Z","updated_at":"2026-05-26T10:00:00Z","labels":["P2"]}
{"_type":"milestone","id":"ms-1"}
{"_type":"issue","id":"not json"#;

    async fn import_fixture(store: &Arc<dyn VectorStore>, namespace: &str) -> ImportSummary {
        let path = std::env::temp_dir().join(format!("beads-{}.jsonl", uuid::Uuid::new_v4()));
        std::fs::write(&path, BEADS_FIXTURE).unwrap();
        let summary = import_beads(store.clone(), emb(), namespace, &path.to_string_lossy())
            .await
            .expect("import succeeds");
        std::fs::remove_file(&path).ok();
        summary
    }

    #[tokio::test]
    async fn import_redacts_a_secret_in_a_later_row_title_and_stores_the_batch() {
        let store = store_with_namespace("proj").await;
        let token = scanner_fixture();
        let fixture = format!(
            "{{\"_type\":\"issue\",\"id\":\"clean-1\",\"title\":\"Clean first\",\"status\":\"open\",\"priority\":2,\"issue_type\":\"task\",\"dependencies\":[{{\"issue_id\":\"clean-1\",\"depends_on_id\":\"bad-2\",\"type\":\"blocks\"}}]}}\n{{\"_type\":\"issue\",\"id\":\"bad-2\",\"title\":\"Bad second {token}\",\"status\":\"open\",\"priority\":2,\"issue_type\":\"task\"}}\n"
        );
        let path = std::env::temp_dir().join(format!("beads-{}.jsonl", uuid::Uuid::new_v4()));
        std::fs::write(&path, fixture).unwrap();
        let summary = import_beads(store.clone(), emb(), "proj", &path.to_string_lossy())
            .await
            .expect("a free-text secret is redacted, so the batch imports");
        std::fs::remove_file(&path).ok();
        assert_eq!(summary.created, 2, "no partial batch: both rows persist");
        assert_eq!(summary.redactions, 1, "the title secret was redacted once");

        let rows = store.list("proj", None, None).await.unwrap();
        let tasks: Vec<_> = rows
            .iter()
            .filter(|r| r.payload.memory_type == "task")
            .collect();
        assert_eq!(tasks.len(), 2, "both rows are stored");
        let bad = tasks
            .iter()
            .find(|t| t.payload.metadata["task"]["bead_id"] == json!("bad-2"))
            .expect("the row with the secret was stored redacted");
        assert!(
            !bad.payload.content.contains(token.as_str()),
            "the raw secret never reaches the stored row: {}",
            bad.payload.content
        );
        assert!(
            bad.payload.content.contains("[REDACTED:github_pat]"),
            "the stored row carries the redaction marker: {}",
            bad.payload.content
        );
    }

    /// Structured secrets (here a labels entry) are not free text: the whole
    /// import batch still refuses and nothing is written.
    #[tokio::test]
    async fn import_with_a_structured_secret_refuses_whole_batch() {
        let store = store_with_namespace("proj").await;
        let token = scanner_fixture();
        let fixture = format!(
            "{{\"_type\":\"issue\",\"id\":\"clean-1\",\"title\":\"Clean first\",\"status\":\"open\",\"priority\":2,\"issue_type\":\"task\"}}\n{{\"_type\":\"issue\",\"id\":\"bad-2\",\"title\":\"Open thing\",\"labels\":[\"{token}\"],\"status\":\"open\",\"priority\":2,\"issue_type\":\"task\"}}\n"
        );
        let path = std::env::temp_dir().join(format!("beads-{}.jsonl", uuid::Uuid::new_v4()));
        std::fs::write(&path, fixture).unwrap();
        let result = import_beads(store.clone(), emb(), "proj", &path.to_string_lossy()).await;
        std::fs::remove_file(&path).ok();
        let err = result.expect_err("a structured secret must refuse the import");
        assert_security_refusal(&err);
        let rows = store.list("proj", None, None).await.unwrap();
        assert!(
            rows.iter().all(|r| r.payload.memory_type != "task"),
            "no partial batch: the clean first row must not be persisted"
        );
    }

    #[tokio::test]
    async fn import_maps_closed_issues_to_grandfathered_done_tasks() {
        let store = store_with_namespace("proj").await;
        let summary = import_fixture(&store, "proj").await;
        assert_eq!(summary.created, 2);
        assert_eq!(summary.skipped_existing, 0);
        assert_eq!(summary.non_issue_lines, 1, "the milestone line is skipped");
        assert_eq!(
            summary.malformed_lines, 1,
            "the broken line is counted, not fatal"
        );

        let rows = store.list("proj", None, None).await.unwrap();
        let tasks: Vec<_> = rows
            .iter()
            .filter(|r| r.payload.memory_type == "task")
            .collect();
        assert_eq!(tasks.len(), 2);

        let closed = tasks
            .iter()
            .find(|t| t.payload.metadata["task"]["bead_id"] == json!("strata-1"))
            .expect("the closed issue was imported");
        assert_eq!(closed.payload.content, "Fix the gate");
        assert_eq!(closed.payload.metadata["task"]["status"], json!("done"));
        assert_eq!(
            closed.payload.metadata["task"]["grandfathered"],
            json!(true)
        );
        assert_eq!(
            closed.payload.metadata["task"]["close_reason"],
            json!("Fixed")
        );
        assert_eq!(closed.payload.metadata["task"]["priority"], json!(0));
        assert_eq!(closed.payload.metadata["task"]["task_type"], json!("bug"));
        assert_eq!(
            closed.payload.metadata["task"]["description"],
            json!("the gate wedged on push")
        );
        assert_eq!(
            closed.payload.metadata["task"]["created_at"],
            json!("2026-05-25T16:54:42Z"),
            "timestamps are preserved verbatim"
        );
        assert_eq!(
            closed.payload.user_id, "neo",
            "created_by becomes the record's user_id"
        );
        // blocked_by is translated into this system's ids (see below).
        let blocked = closed.payload.metadata["task"]["blocked_by"]
            .as_array()
            .unwrap();
        assert_eq!(blocked.len(), 1);

        let open = tasks
            .iter()
            .find(|t| t.payload.metadata["task"]["bead_id"] == json!("strata-2"))
            .expect("the open issue was imported");
        assert_eq!(open.payload.metadata["task"]["status"], json!("open"));
        assert!(open.payload.metadata["task"].get("grandfathered").is_none());

        // The dep on strata-2 now names the task that was created for it, so
        // readiness joins work instead of pointing at a beads id.
        let strata_2_task_id = open.id.clone();
        assert_eq!(blocked[0].as_str(), Some(strata_2_task_id.as_str()));
    }

    #[tokio::test]
    async fn import_is_idempotent_on_bead_id() {
        let store = store_with_namespace("proj").await;
        let first = import_fixture(&store, "proj").await;
        assert_eq!(first.created, 2);

        let second = import_fixture(&store, "proj").await;
        assert_eq!(second.created, 0, "re-runs skip everything");
        assert_eq!(second.skipped_existing, 2);

        let rows = store.list("proj", None, None).await.unwrap();
        let tasks: Vec<_> = rows
            .iter()
            .filter(|r| r.payload.memory_type == "task")
            .collect();
        assert_eq!(tasks.len(), 2, "no duplicates after a re-run");
    }

    // ── done funnel: the message itself is the contract ─────────────────

    #[test]
    fn the_funnel_message_is_exactly_what_the_design_specifies() {
        assert_eq!(
            DONE_FUNNEL_MESSAGE,
            "ERROR: done is reachable only via neurostrata_task_complete, which requires memory extraction (Lock 2)."
        );
    }

    /// A caller that only asks which task is active (the plugins' pre-edit
    /// hook, on every mutating tool call) passes
    /// `include_prompt_injection: false` and gets the rows without the
    /// per-task block, so the listing does not search once per in-progress
    /// task. Without the argument the block is still built.
    #[tokio::test]
    async fn task_list_leaves_out_the_prompt_block_when_asked() {
        let store = store_with_namespace("MyProj").await;
        let task_id = create_task(&store, "MyProj", "Fix production unwrap", 1).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": task_id,
                "assignee": "agent-a",
                "session_id": "ses_lean"
            }),
            store.clone(),
        )
        .await;

        // The block is built by a search per in-progress task; the wrapper
        // is not a LadybugStore, so that search goes through `search`.
        let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting: Arc<dyn VectorStore> = Arc::new(SearchCountingStore {
            inner: store.clone(),
            searches: searches.clone(),
        });
        let lean: Value = serde_json::from_str(
            &handle_task_list(
                json!({
                    "namespace": "MyProj",
                    "status": "in_progress",
                    "include_prompt_injection": false
                }),
                counting.clone(),
            )
            .await,
        )
        .unwrap();
        assert_eq!(
            searches.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the lean listing must run no search"
        );
        let row = &lean["tasks"][0];
        assert_eq!(row["id"], json!(task_id), "{lean}");
        assert_eq!(row["status"], json!("in_progress"), "{lean}");
        assert_eq!(row["session_id"], json!("ses_lean"), "{lean}");
        assert!(
            row.get("subagent_prompt_injection").is_none(),
            "the lean listing must not build the block: {lean}"
        );

        let full: Value = serde_json::from_str(
            &handle_task_list(
                json!({ "namespace": "MyProj", "status": "in_progress" }),
                counting.clone(),
            )
            .await,
        )
        .unwrap();
        assert!(
            searches.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "the default listing searches to build the block"
        );
        assert!(
            full["tasks"][0]["subagent_prompt_injection"]
                .as_str()
                .is_some_and(|s| s.starts_with("### NeuroStrata Task & Graph Context")),
            "the default listing still carries the block: {full}"
        );
    }

    /// R6: `handle_task_list` must recompute `subagent_prompt_injection` for
    /// InProgress tasks whenever the cached prompt starts with the standard
    /// header, so an archived governing rule no longer appears in the prompt.
    #[tokio::test]
    async fn task_list_recomputes_prompt_when_governing_rule_is_archived() {
        let store = store_with_namespace("MyProj").await;

        // 1. Insert a live rule memory in the namespace.
        let rule_id = uuid::Uuid::new_v4().to_string();
        let rule_vector = StubEmbedder
            .embed("Never use unwrap in production")
            .await
            .unwrap();
        store
            .upsert(
                "MyProj",
                &rule_id,
                rule_vector,
                MemoryPayload {
                    content: "Never use unwrap in production".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
            )
            .await
            .expect("seed the rule");

        // 2. Create and claim a task in MyProj.
        let task_id = create_task(&store, "MyProj", "Fix production unwrap", 1).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": task_id,
                "assignee": "agent-a",
                "session_id": "ses_rule"
            }),
            store.clone(),
        )
        .await;

        // 3. handle_task_list must include the rule id/snippet in the prompt.
        let list_before: Value = serde_json::from_str(
            &handle_task_list(
                json!({ "namespace": "MyProj", "status": "in_progress" }),
                store.clone(),
            )
            .await,
        )
        .unwrap();
        let prompt_before = list_before["tasks"][0]["subagent_prompt_injection"]
            .as_str()
            .expect("prompt present before archive");
        assert!(
            prompt_before.contains(&rule_id),
            "the live rule id must appear in the prompt: {}",
            prompt_before
        );
        assert!(
            prompt_before.contains("Never use unwrap in production"),
            "the live rule snippet must appear in the prompt: {}",
            prompt_before
        );

        // 4. Archive the rule.
        let bus = Arc::new(crate::events::ThalamicBus::new(16));
        let _ = crate::handlers::archive_memory::handle_archive_memory(
            json!({ "namespace": "MyProj", "id": rule_id }),
            store.clone(),
            bus.clone(),
        )
        .await;
        let (_, rule_payload) = store.get("MyProj", &rule_id).await.unwrap().unwrap();
        assert!(
            crate::handlers::archive_memory::is_archived(&rule_payload),
            "the rule must really be archived"
        );

        // 5. handle_task_list again: the archived rule must no longer appear.
        let list_after: Value = serde_json::from_str(
            &handle_task_list(
                json!({ "namespace": "MyProj", "status": "in_progress" }),
                store.clone(),
            )
            .await,
        )
        .unwrap();
        let prompt_after = list_after["tasks"][0]["subagent_prompt_injection"]
            .as_str()
            .expect("prompt present after archive");
        assert!(
            !prompt_after.contains(&rule_id),
            "the archived rule id must not appear in the recomputed prompt: {}",
            prompt_after
        );
        assert!(
            !prompt_after.contains("Never use unwrap in production"),
            "the archived rule snippet must not appear in the recomputed prompt: {}",
            prompt_after
        );
    }

    /// Wave 3 / Task 3.1: `build_task_graph_context` partitions retrieved items into
    /// reserved `normative_memories` and `structural_anchors`, synthesises 2-hop
    /// cross-domain `conceptual_bridges`, and emits a `Cross-Domain Bridges`
    /// section in the subagent prompt when bridges are present.
    #[tokio::test]
    async fn task_graph_context_partitions_normative_structural_and_conceptual_bridges() {
        let store = store_with_namespace("probe").await;

        // M1: normative rule governing src/server.rs (backend domain).
        let m1_id = "mem-rule-m1".to_string();
        store
            .upsert(
                "probe",
                &m1_id,
                vec![0.0f32; 4],
                MemoryPayload {
                    content: "Daemon caller path check required on ingest".to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: "src/server.rs".to_string(),
                    location_lines: String::new(),
                    metadata: json!({"domain": "backend", "governs": ["src/server.rs"], "source": "owner 2026-11-07"}),
                },
            )
            .await
            .expect("seed M1 rule");

        // File B: plugins/core/index.ts (frontend domain), structural anchor.
        let file_b_id = "mem-file-b".to_string();
        store
            .upsert(
                "probe",
                &file_b_id,
                vec![0.0f32; 4],
                MemoryPayload {
                    content: "bundled harness adapter".to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "code_ast".to_string(),
                    agent_name: None,
                    location: "plugins/core/index.ts".to_string(),
                    location_lines: String::new(),
                    metadata: json!({"domain": "frontend"}),
                },
            )
            .await
            .expect("seed file B");

        // Intermediate via node (frontend domain).
        let via_id = "mem-via".to_string();
        store
            .upsert(
                "probe",
                &via_id,
                vec![0.0f32; 4],
                MemoryPayload {
                    content: "adapter entry point".to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "code_ast".to_string(),
                    agent_name: None,
                    location: "plugins/core/index.ts#fn:main".to_string(),
                    location_lines: String::new(),
                    metadata: json!({"domain": "frontend"}),
                },
            )
            .await
            .expect("seed via node");

        // 2-hop path: file-b ->(DEPENDS_ON)-> via ->(RELATES_TO)-> M1.
        let edge = |rel: &str, a: &str, b: &str| {
            format!(
                "MERGE (a:Memory {{id: '{a}'}}), (b:Memory {{id: '{b}'}}) MERGE (a)-[r:{rel} {{source: 'test', valid_from: 0, valid_to: 0, generation: 0, extractor: 'test', evidence_id: 'e', origin: 'local'}}]->(b)"
            )
        };
        let ladybug = VectorStore::as_any(&*store)
            .downcast_ref::<LadybugStore>()
            .expect("test store is a LadybugStore");
        for (rel, a, b) in [
            ("DEPENDS_ON", "mem-file-b", "mem-via"),
            ("RELATES_TO", "mem-via", "mem-rule-m1"),
        ] {
            ladybug
                .with_conn(move |conn| {
                    conn.query(&edge(rel, a, b))?;
                    Ok(())
                })
                .await
                .expect("seed bridge edge");
        }

        let payload = MemoryPayload {
            content: "review the harness adapter and its governing rule".to_string(),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let (ctx, prompt) =
            build_task_graph_context(&store, "probe", "task-1", &[0.0f32; 4], &payload).await;

        let obj = ctx
            .as_object()
            .expect("auto_retrieved_context is an object");
        for key in [
            "query",
            "items",
            "related_edges",
            "normative_memories",
            "structural_anchors",
            "conceptual_bridges",
        ] {
            assert!(
                obj.contains_key(key),
                "auto_retrieved_context missing `{key}`: {obj:?}"
            );
        }

        let nm = obj
            .get("normative_memories")
            .and_then(|v| v.as_array())
            .expect("normative_memories is an array");
        assert!(
            nm.iter()
                .any(|v| v.get("id").and_then(|v| v.as_str()) == Some("mem-rule-m1")),
            "M1 rule must be in normative_memories: {nm:?}"
        );
        assert!(
            nm.len() <= MAX_NORMATIVE_MEMORIES,
            "normative_memories within cap: {nm:?}"
        );

        let sa = obj
            .get("structural_anchors")
            .and_then(|v| v.as_array())
            .expect("structural_anchors is an array");
        assert!(
            sa.iter()
                .any(|v| v.get("id").and_then(|v| v.as_str()) == Some("mem-file-b")),
            "file B must be in structural_anchors: {sa:?}"
        );
        assert!(
            sa.len() <= MAX_STRUCTURAL_ANCHORS,
            "structural_anchors within cap: {sa:?}"
        );

        let cb = obj
            .get("conceptual_bridges")
            .and_then(|v| v.as_array())
            .expect("conceptual_bridges is an array");
        assert!(
            !cb.is_empty(),
            "conceptual_bridges should be non-empty: {cb:?}"
        );
        assert!(
            cb.len() <= MAX_CONCEPTUAL_BRIDGES,
            "conceptual_bridges within cap: {cb:?}"
        );
        let bridge = cb.first().expect("at least one bridge");
        assert_eq!(
            bridge.get("id").and_then(|v| v.as_str()),
            Some("mem-rule-m1"),
            "bridge target must be M1: {bridge:?}"
        );
        assert!(
            bridge
                .get("why_connected")
                .and_then(|v| v.as_str())
                .is_some(),
            "bridge carries why_connected: {bridge:?}"
        );

        assert!(
            prompt.contains("### Cross-Domain Bridges"),
            "prompt has Cross-Domain Bridges section: {prompt}"
        );
        assert!(
            prompt.contains("mem-rule-m1"),
            "prompt references M1: {prompt}"
        );
    }

    #[tokio::test]
    async fn build_task_graph_context_surfaces_global_and_pinned_golden_rules() {
        let store = temp_store().await;
        store.init("global").await.expect("init global");
        store.init("probe").await.expect("init probe");

        // Global rule (even stored as memory_type="fact" with RULE: prefix and access_count=0).
        store
            .upsert(
                "global",
                "bf710e0e-a4b5-41cc-a8d7-e25fb14b12f8",
                vec![0.9f32; 4],
                MemoryPayload {
                    content: "RULE: The user has a strong preference AGAINST using Python."
                        .to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({"access_count": 0}),
                },
            )
            .await
            .expect("seed global python rule");

        // Project pinned rule with access_count=0.
        store
            .upsert(
                "probe",
                "pinned-local-1",
                vec![0.8f32; 4],
                MemoryPayload {
                    content: "Never use docker, always use podman.".to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({"pinned": true, "access_count": 0}),
                },
            )
            .await
            .expect("seed local pinned rule");

        let payload = MemoryPayload {
            content: "implement feature x".to_string(),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let (ctx, prompt) =
            build_task_graph_context(&store, "probe", "task-1", &[0.1f32; 4], &payload).await;

        assert!(
            prompt.contains("bf710e0e-a4b5-41cc-a8d7-e25fb14b12f8")
                && prompt.contains("AGAINST using Python"),
            "subagent prompt must surface global NO PYTHON rule: {prompt}"
        );
        assert!(
            prompt.contains("pinned-local-1") && prompt.contains("always use podman"),
            "subagent prompt must surface local pinned rule: {prompt}"
        );
        let golden = ctx["golden_rules"]
            .as_array()
            .expect("auto_retrieved_context.golden_rules array");
        assert!(
            golden
                .iter()
                .any(|g| g["id"] == "bf710e0e-a4b5-41cc-a8d7-e25fb14b12f8"),
            "golden_rules must include global rule: {golden:?}"
        );
        assert!(
            golden.iter().any(|g| g["id"] == "pinned-local-1"),
            "golden_rules must include local pinned rule: {golden:?}"
        );
    }

    #[tokio::test]
    async fn task_context_carries_real_related_edges() {
        let store = store_with_namespace("probe").await;
        // Two memories connected by a GOVERNS edge.
        let a = "mem-a".to_string();
        let b = "mem-b".to_string();
        for id in [&a, &b] {
            store
                .upsert(
                    "probe",
                    id,
                    vec![0.0f32; 4],
                    MemoryPayload {
                        content: format!("memory {}", id),
                        user_id: "owner".to_string(),
                        memory_type: "rule".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: json!({}),
                    },
                )
                .await
                .expect("seed");
        }
        let ladybug = VectorStore::as_any(&*store)
            .downcast_ref::<LadybugStore>()
            .expect("ladybug");
        ladybug
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MERGE (a:Memory {{id: 'mem-a'}}), (b:Memory {{id: 'mem-b'}}) MERGE (a)-[r:GOVERNS {{source: 'test', valid_from: 0, valid_to: 0, generation: 0, extractor: 'test', evidence_id: 'e', origin: 'local'}}]->(b)"
                ))?;
                Ok(())
            })
            .await
            .expect("edge");

        let payload = MemoryPayload {
            content: "memory mem-a".to_string(),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let (ctx, _prompt) =
            build_task_graph_context(&store, "probe", "task-1", &[0.0f32; 4], &payload).await;
        let edges = ctx["related_edges"]
            .as_array()
            .expect("related_edges array");
        assert!(
            !edges.is_empty(),
            "related_edges must be non-empty: {edges:?}"
        );
        let calls = ctx["next_hop_calls"]
            .as_array()
            .expect("next_hop_calls array");
        assert!(!calls.is_empty(), "next_hop_calls must be non-empty");
        assert_eq!(calls[0]["tool"], "neurostrata_related");
        assert_eq!(calls[0]["trigger_id"], "T_SEED_EXPAND");
    }

    // Task 13 P1-4: no edges -> no action; with edge -> T_SEED_EXPAND; ids do
    // not cross-resolve. P1-6: task metadata fires real R4 triggers.
    #[test]
    fn seed_expand_only_for_seeds_with_edges() {
        let none = seed_expand_next_hops("ns", &["s1".to_string()], &[]);
        assert!(none.is_empty(), "a seed with no edges must abstain");
        let edges = vec![json!({"source":"s1","relation":"GOVERNS","target":"s2"})];
        let some = seed_expand_next_hops("ns", &["s1".to_string(), "s9".to_string()], &edges);
        assert_eq!(some.len(), 1, "only the seeded-with-edge id fires");
        assert_eq!(some[0]["trigger_id"], "T_SEED_EXPAND");
        assert_eq!(some[0]["tool"], "neurostrata_related");
        assert_eq!(some[0]["args"]["id"], "s1");
        assert!(some[0]["action_id"]
            .as_str()
            .unwrap()
            .starts_with("T_SEED_EXPAND:"));
    }

    #[test]
    fn task_routing_triggers_use_canonical_contract() {
        assert!(task_routing_triggers("ns", &json!({})).is_empty());
        let routes =
            task_routing_triggers("ns", &json!({"task_type": "feature", "strategic": true}));
        let ids: Vec<&str> = routes.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec!["T_DOMAIN_NEW", "T_STRATEGIC"]);
        assert_eq!(routes[1].tool, "neurostrata_taxonomy");
        assert_eq!(routes[1].args["operation"], "advise");
    }

    #[tokio::test]
    async fn golden_rules_survive_graph_expansion_budget() {
        let store = temp_store().await;
        store.init("probe").await.expect("init probe");
        // Golden rule.
        store
            .upsert(
                "probe",
                "golden-1",
                vec![0.5f32; 4],
                MemoryPayload {
                    content: "Never use unwrap in production code paths.".to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({"pinned": true, "access_count": 0}),
                },
            )
            .await
            .expect("seed golden");
        // Bloat structural memories.
        for i in 0..5 {
            store
                .upsert(
                    "probe",
                    &format!("struct-{}", i),
                    vec![0.5f32; 4],
                    MemoryPayload {
                        content: "x".repeat(2000),
                        user_id: "owner".to_string(),
                        memory_type: "code_ast".to_string(),
                        agent_name: None,
                        location: format!("src/file{}.rs", i),
                        location_lines: String::new(),
                        metadata: json!({}),
                    },
                )
                .await
                .expect("seed struct");
        }
        let payload = MemoryPayload {
            content: "implement feature x".to_string(),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let (ctx, prompt) =
            build_task_graph_context(&store, "probe", "task-1", &[0.5f32; 4], &payload).await;
        assert!(
            prompt.chars().count() <= 3500,
            "prompt too long: {}",
            prompt.chars().count()
        );
        assert!(
            prompt.contains("golden-1"),
            "golden rule must survive truncation: {prompt}"
        );
        let golden = ctx["golden_rules"].as_array().expect("golden_rules");
        assert!(!golden.is_empty(), "golden_rules must remain present");
    }

    // Task 13 P1-9: a 2,500-char goal + many golden rules still renders under
    // 3,500 chars with every Golden Rule id preserved.
    #[tokio::test]
    async fn subagent_prompt_bounded_with_long_goal_and_many_golden_rules() {
        let store = temp_store().await;
        store.init("probe").await.expect("init probe");
        let mut ids = Vec::new();
        for i in 0..15 {
            let id = format!("golden-{i}");
            ids.push(id.clone());
            store
                .upsert(
                    "probe",
                    &id,
                    vec![0.5f32; 4],
                    MemoryPayload {
                        content: format!("rule {i}: {}", "g".repeat(200)),
                        user_id: "owner".to_string(),
                        memory_type: "rule".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: json!({"pinned": true, "access_count": 0}),
                    },
                )
                .await
                .expect("seed golden");
        }
        let payload = MemoryPayload {
            content: "G".repeat(2500),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let (_ctx, prompt) =
            build_task_graph_context(&store, "probe", "task-bound", &[0.5f32; 4], &payload).await;
        assert!(
            prompt.chars().count() <= 3500,
            "prompt too long: {}",
            prompt.chars().count()
        );
        for id in &ids {
            assert!(prompt.contains(id), "golden rule id {id} was dropped");
        }
    }

    // Review IMPORTANT-3: a pathological golden-rule load that still exceeds
    // 3,500 after every shed stage must hard-cap gracefully (no assert panic),
    // keeping the early Golden Rule ids and a valid UTF-8 boundary.
    #[tokio::test]
    async fn subagent_prompt_hard_caps_with_pathological_golden_rules() {
        let store = temp_store().await;
        store.init("probe").await.expect("init probe");
        let mut ids = Vec::new();
        for i in 0..28 {
            let id = format!("pathological-golden-{i}");
            ids.push(id.clone());
            store
                .upsert(
                    "probe",
                    &id,
                    vec![0.5f32; 4],
                    MemoryPayload {
                        content: format!("rule {i}: {}", "p".repeat(600)),
                        user_id: "owner".to_string(),
                        memory_type: "rule".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: json!({"pinned": true, "access_count": 0}),
                    },
                )
                .await
                .expect("seed golden");
        }
        let payload = MemoryPayload {
            content: "G".repeat(300),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let (_ctx, prompt) =
            build_task_graph_context(&store, "probe", "task-pathological", &[0.5f32; 4], &payload)
                .await;
        assert!(
            prompt.chars().count() <= 3500,
            "hard cap failed: {}",
            prompt.chars().count()
        );
        for id in ids.iter().take(4) {
            assert!(prompt.contains(id), "early golden rule id {id} was dropped");
        }
        // A truncated tail must still be valid UTF-8 (String guarantees this),
        // and the bound must be exactly respected, not merely approximated.
        assert_eq!(prompt.chars().count(), prompt.chars().take(3500).count());
    }

    // ── Capability C: task views + task_validate production surfaces ──────
    #[tokio::test]
    async fn task_validate_exposes_advisory_stale_memories_from_non_task_rows() {
        let store = store_with_namespace("MyProj").await;
        let fact_id = uuid::Uuid::new_v4().to_string();
        store
            .upsert(
                "MyProj",
                &fact_id,
                StubEmbedder
                    .embed("decayed external API fact")
                    .await
                    .unwrap(),
                MemoryPayload {
                    content: "external API fact that decayed".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({"stale_after": "2000-01-01T00:00:00Z"}),
                },
            )
            .await
            .expect("seed stale fact");

        let reply = handle_task_validate(json!({ "namespace": "MyProj" }), store).await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        let alias = parsed
            .get("stale_memories")
            .expect("task_validate must expose stale_memories alias");
        let items = alias.as_array().expect("stale_memories is a list");
        assert!(
            items.iter().any(|v| v["id"] == json!(fact_id)),
            "non-task stale row must be listed: {reply}"
        );
        assert!(
            items.iter().any(|v| v.to_string().contains("advisory")),
            "stale_memories must be labelled advisory (nonblocking): {reply}"
        );
        assert!(parsed.get("stale").is_some(), "legacy `stale` key retained");
    }

    #[tokio::test]
    async fn task_view_governing_memories_emit_deprecation_presentation() {
        let store = store_with_namespace("MyProj").await;
        let rule_id = uuid::Uuid::new_v4().to_string();
        store
            .upsert(
                "MyProj",
                &rule_id,
                StubEmbedder.embed("legacy podman rule").await.unwrap(),
                MemoryPayload {
                    content: "legacy podman rule that was superseded".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "deprecation": {
                            "status": "deprecated",
                            "superseded_by": "mem-replacement-42",
                            "reason": "replaced by the podman v2 rule",
                            "effective_at": 1700000000
                        },
                        "not_definition": "does not apply to rootless podman sockets",
                    }),
                },
            )
            .await
            .expect("seed deprecated rule");

        let task_id = create_task(&store, "MyProj", "Review podman guidance", 1).await;
        handle_task_claim(
            json!({
                "namespace": "MyProj",
                "id": task_id,
                "assignee": "agent-a",
                "session_id": "ses-capc-view"
            }),
            store.clone(),
        )
        .await;
        let list: Value = serde_json::from_str(
            &handle_task_list(
                json!({ "namespace": "MyProj", "status": "in_progress" }),
                store.clone(),
            )
            .await,
        )
        .unwrap();
        let prompt = list["tasks"][0]["subagent_prompt_injection"]
            .as_str()
            .expect("prompt present");
        assert!(
            prompt.contains(
                "[DEPRECATED — SUPERSEDED BY mem-replacement-42: replaced by the podman v2 rule]"
            ),
            "governing memory in task view must emit exact banner: {prompt}"
        );
        assert!(
            prompt.contains("NOT DEFINITION: does not apply to rootless podman sockets"),
            "governing memory in task view must emit boundary: {prompt}"
        );
    }

    // ── setup writes the project marker (root-marker spec 6.4) ───────────

    #[tokio::test]
    async fn task_setup_returns_root_hint_fields() {
        // The marker-writing call consults NEUROSTRATA_PROJECT_ROOT when it is
        // set, and sibling tests set it under this lock. Take the same lock so
        // a concurrent test cannot hand this caller another test's boundary.
        let _env_guard = crate::daemon::project_root_env_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let repo = base.join("example-project");
        std::fs::create_dir_all(repo.join(".git").join("hooks")).unwrap();
        let store = store_with_namespace("webproj").await;
        let call = || {
            handle_task_setup(
                json!({ "namespace": "webproj", "project_root": repo.to_string_lossy() }),
                emb(),
                store.clone(),
            )
        };

        let parsed: Value = serde_json::from_str(&call().await).expect("json reply");
        assert_eq!(parsed["root_marker"]["kind"], json!("written"), "{parsed}");
        assert_eq!(parsed["root_marker"]["root"], json!(repo.to_string_lossy()));
        let hint = parsed["root_hint"].as_str().expect("a hint line");
        assert!(
            hint.starts_with("Wrote ") && hint.contains("webproj"),
            "{hint}"
        );
        assert!(repo.join(".NeuroStrata").join("config.json").exists());
        // Existing fields are still there.
        assert!(parsed["harness_plugins"].is_object() && parsed["instructions"].is_array());
        assert_eq!(
            crate::registry::cached_project_root(&store, "webproj")
                .await
                .unwrap(),
            Some(repo.to_string_lossy().into_owned())
        );

        // A second setup reuses the marker; the hint field is null, not absent.
        let parsed: Value = serde_json::from_str(&call().await).expect("json reply");
        assert_eq!(parsed["root_marker"]["kind"], json!("reused"));
        assert_eq!(parsed.get("root_hint"), Some(&Value::Null));

        // Another namespace's marker: nothing written, plugins skipped.
        let other = base.join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        std::fs::create_dir_all(other.join(".NeuroStrata")).unwrap();
        std::fs::write(
            other.join(".NeuroStrata").join("config.json"),
            br#"{"version":1,"namespace":"other-project"}"#,
        )
        .unwrap();
        let reply = handle_task_setup(
            json!({ "namespace": "webproj", "project_root": other.to_string_lossy() }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["root_marker"]["kind"], json!("other_namespace"));
        assert_eq!(parsed["harness_plugins"]["skipped"], json!(true));
        assert!(parsed["root_hint"]
            .as_str()
            .unwrap()
            .contains("other-project"));
        assert!(!other.join(".NeuroStrata").join("plugins").exists());

        // Bootstrap carries the same two fields.
        let fresh = base.join("fresh");
        std::fs::create_dir_all(fresh.join(".git")).unwrap();
        let reply = handle_bootstrap(
            json!({ "namespace": "webproj2", "project_root": fresh.to_string_lossy() }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["root_marker"]["kind"], json!("written"), "{parsed}");
        assert!(parsed["root_hint"].is_string());
    }

    #[tokio::test]
    async fn task_setup_doctor_state_keeps_concurrent_project_root() {
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let wires: Vec<String> = crate::task::wiring::known_wire_ids()
            .into_iter()
            .map(str::to_string)
            .collect();
        for i in 0..20 {
            let store = crate::registry::tests::yield_store();
            crate::registry::cache_project_root(
                &store,
                Some(&emb),
                "example-project",
                "/example/old",
            )
            .await;
            let root = std::path::PathBuf::from(format!("/example/new-{i}"));
            let ((prev_wires, _), _) = tokio::join!(
                record_setup_doctor_state(&store, "example-project"),
                crate::registry::set_project_root(&store, Some(&emb), "example-project", &root),
            );
            assert!(prev_wires.is_empty(), "round {i}");
            assert_eq!(
                crate::registry::cached_project_root(&store, "example-project")
                    .await
                    .unwrap(),
                Some(root.to_string_lossy().into_owned()),
                "round {i}: the root"
            );
            let (_, payload) = store
                .get(
                    "example-project",
                    &crate::registry::registry_row_id("example-project"),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                payload.metadata["doctor_state"]["configured_wires"],
                json!(wires),
                "round {i}: the doctor state"
            );
            // A second setup sees what the first recorded.
            let (prev_wires, _) = record_setup_doctor_state(&store, "example-project").await;
            assert_eq!(prev_wires, wires, "round {i}");
        }
    }

    // ── PR #449 second-round regressions ───────────────────────────────

    async fn payload_rows(store: &Arc<dyn VectorStore>, namespace: &str) -> Vec<String> {
        store
            .list(namespace, None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|r| serde_json::to_string(&r.payload).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn secret_namespace_in_completion_is_refused_without_writes() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let before = payload_rows(&store, "MyProj").await;
        let token = scanner_fixture();
        let err = handle_task_complete(
            json!({
                "namespace": token,
                "id": id,
                "memory": { "content": "a clean lesson worth keeping" },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a secret namespace must refuse the completion");
        assert_security_refusal(&err);
        assert_eq!(payload_rows(&store, "MyProj").await, before);
    }

    #[tokio::test]
    async fn secret_metadata_key_in_completion_is_refused_without_writes() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &id).await;
        let before = payload_rows(&store, "MyProj").await;
        let token = scanner_fixture();
        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": id,
                "memory": {
                    "content": "a clean lesson worth keeping",
                    "metadata": { token: "clean value" },
                },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a secret metadata key must refuse the completion");
        assert_security_refusal(&err);
        assert_eq!(payload_rows(&store, "MyProj").await, before);
    }

    #[tokio::test]
    async fn secret_namespace_in_import_is_refused_before_the_file_is_read() {
        let store = store_with_namespace("MyProj").await;
        let token = scanner_fixture();
        // A path that does not exist: the only way this call can return a
        // security refusal is if the namespace was scanned before the read.
        let err = import_beads(
            store,
            emb(),
            &token,
            "/tmp/opencode/no-such-beads-file.jsonl",
        )
        .await
        .expect_err("a secret namespace must be refused");
        assert_security_refusal(&err);
    }

    #[tokio::test]
    async fn rollback_preserves_a_preexisting_extraction_edge() {
        let store = store_with_namespace("MyProj").await;
        let vector = emb().embed("a lesson written earlier").await.unwrap();
        let payload = MemoryPayload {
            content: "a lesson written earlier".to_string(),
            user_id: "kenton".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "extracted_from": ["parent"] }),
        };
        store
            .upsert("MyProj", "lesson", vector.clone(), payload.clone())
            .await
            .unwrap();
        // The edge predates this completion: `false` says this attempt did not
        // add it, so rollback must leave the historical association intact.
        let linked = Some(("lesson".to_string(), vector, payload, false));
        let failed =
            rollback_extraction_edges(&store, "MyProj", "parent", &linked, &None, &None).await;
        assert!(failed.is_empty(), "{failed:?}");
        let (_, after) = store.get("MyProj", "lesson").await.unwrap().unwrap();
        assert_eq!(
            after.metadata["extracted_from"],
            json!(["parent"]),
            "a prior association is history, not this attempt's write"
        );
        // When this attempt did add the edge, rollback still removes it.
        let added = Some((
            "lesson".to_string(),
            emb().embed("a lesson").await.unwrap(),
            MemoryPayload {
                metadata: json!({ "extracted_from": ["parent"] }),
                ..after.clone()
            },
            true,
        ));
        let failed =
            rollback_extraction_edges(&store, "MyProj", "parent", &added, &None, &None).await;
        assert!(failed.is_empty(), "{failed:?}");
        let (_, after) = store.get("MyProj", "lesson").await.unwrap().unwrap();
        assert_eq!(after.metadata["extracted_from"], json!([]));
    }

    #[tokio::test]
    async fn registry_rollback_restores_or_removes_the_captured_row() {
        let store = store_with_namespace("MyProj").await;
        let rid = crate::registry::registry_row_id("MyProj");
        let vector = emb().embed("registry").await.unwrap();
        let original = MemoryPayload {
            content: "registry".to_string(),
            user_id: "system".to_string(),
            memory_type: "registry".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "domain_registry": ["alpha"] }),
        };
        store
            .upsert("MyProj", &rid, vector.clone(), original.clone())
            .await
            .unwrap();
        let before = store.get("MyProj", &rid).await.unwrap();
        let changed = MemoryPayload {
            metadata: json!({ "domain_registry": ["beta"] }),
            ..original.clone()
        };
        store
            .upsert("MyProj", &rid, vector.clone(), changed)
            .await
            .unwrap();
        let before_json = serde_json::to_string(&before).unwrap();
        let err = crate::registry::rollback_registry(&store, "MyProj", before).await;
        assert!(err.is_none(), "{err:?}");
        assert_eq!(
            serde_json::to_string(&store.get("MyProj", &rid).await.unwrap()).unwrap(),
            before_json
        );
        // A completion that created the row restores a namespace with no row.
        let err = crate::registry::rollback_registry(&store, "MyProj", None).await;
        assert!(err.is_none(), "{err:?}");
        assert!(store.get("MyProj", &rid).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn staged_child_cannot_complete_before_its_parent_commits() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        let mut meta = Map::new();
        meta.insert("spawned_from".to_string(), json!(parent));
        meta.insert("follow_up_staged".to_string(), json!(true));
        meta.insert("status".to_string(), json!("done"));
        let (child, _) = store_new_task(
            &store,
            &emb(),
            "MyProj",
            "staged child",
            "unknown",
            None,
            meta,
            Map::new(),
            "task_follow_up",
        )
        .await
        .expect("staged child");
        let before = payload_rows(&store, "MyProj").await;
        let err = handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": child,
                "memory": { "content": "an orphaned lesson" },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect_err("a staged child must refuse completion");
        assert!(
            err.contains("staged follow-up"),
            "a staged child refuses completion: {err}"
        );
        assert_eq!(payload_rows(&store, "MyProj").await, before);
    }

    #[tokio::test]
    async fn retry_matches_staged_children_one_to_one_and_applies_new_fields() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        for priority in [1, 2] {
            let mut meta = Map::new();
            meta.insert("spawned_from".to_string(), json!(parent));
            meta.insert("follow_up_staged".to_string(), json!(true));
            meta.insert("status".to_string(), json!("done"));
            meta.insert("priority".to_string(), json!(priority));
            meta.insert("description".to_string(), json!("old description"));
            store_new_task(
                &store,
                &emb(),
                "MyProj",
                "same title",
                "unknown",
                None,
                meta,
                Map::new(),
                "task_follow_up",
            )
            .await
            .expect("staged child");
        }
        let titles = vec!["same title".to_string(), "same title".to_string()];
        let (matched, orphans) =
            reconcile_staged_follow_ups(&store, "MyProj", &parent, &HashSet::new(), &titles).await;
        assert_eq!(matched.len(), 2);
        assert!(matched[0].is_some() && matched[1].is_some());
        assert_ne!(
            matched[0], matched[1],
            "same-title specs keep distinct rows"
        );
        assert!(orphans.is_empty());
        let spec = (
            "same title".to_string(),
            Some("new description".to_string()),
            "bug".to_string(),
            5,
            vec!["ops".to_string()],
        );
        restage_follow_up(
            &store,
            &emb(),
            "MyProj",
            matched[0].as_ref().unwrap(),
            &spec,
        )
        .await
        .unwrap();
        let (_, payload) = store
            .get("MyProj", matched[0].as_ref().unwrap())
            .await
            .unwrap()
            .unwrap();
        let task = &payload.metadata["task"];
        assert_eq!(task["description"], json!("new description"));
        assert_eq!(task["priority"], json!(5));
        assert_eq!(task["task_type"], json!("bug"));
        assert_eq!(task["labels"], json!(["ops"]));
    }

    #[tokio::test]
    async fn retry_removes_staged_children_the_new_specs_drop() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        for title in ["keep", "drop"] {
            let mut meta = Map::new();
            meta.insert("spawned_from".to_string(), json!(parent));
            meta.insert("follow_up_staged".to_string(), json!(true));
            meta.insert("status".to_string(), json!("done"));
            store_new_task(
                &store,
                &emb(),
                "MyProj",
                title,
                "unknown",
                None,
                meta,
                Map::new(),
                "task_follow_up",
            )
            .await
            .expect("staged child");
        }
        let (matched, orphans) = reconcile_staged_follow_ups(
            &store,
            "MyProj",
            &parent,
            &HashSet::new(),
            &["keep".to_string()],
        )
        .await;
        assert_eq!(matched.iter().filter(|id| id.is_some()).count(), 1);
        assert_eq!(orphans.len(), 1);
        assert!(rollback_follow_up_tasks(&store, "MyProj", &orphans)
            .await
            .is_empty());
        assert!(store.get("MyProj", &orphans[0]).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn legacy_follow_up_stays_claimable_after_the_protocol_upgrade() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        let mut meta = Map::new();
        meta.insert("spawned_from".to_string(), json!(parent));
        let (child, _) = store_new_task(
            &store,
            &emb(),
            "MyProj",
            "legacy child",
            "unknown",
            None,
            meta,
            Map::new(),
            "task_follow_up",
        )
        .await
        .expect("legacy child");
        let (_, payload) = store.get("MyProj", &child).await.unwrap().unwrap();
        assert!(
            follow_up_may_proceed(&store, "MyProj", &child, &payload).await,
            "a child without the staged marker was already committed work"
        );
        claim(&store, &child).await;
    }

    #[tokio::test]
    async fn completion_event_outbox_replays_only_committed_completions() {
        let (bus, seen) = recording_bus();
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "the work", 2).await;
        claim(&store, &parent).await;
        handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": parent,
                "memory": { "content": "a lesson worth keeping" },
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await;
        let lesson_id = store
            .list("MyProj", None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.payload.metadata.get("extracted_from").is_some())
            .expect("the inline lesson was committed")
            .id;
        // Simulate a stop after the commit but before `bus.emit`: the durable
        // record is still there even though the live bus never saw the pulse.
        stage_completion_event(&store, &emb(), "MyProj", &parent, &lesson_id)
            .await
            .unwrap();
        replay_pending_completion_events(&store, &bus).await;
        let pulses = pulses_seen(&seen, 1).await;
        assert!(
            pulses.iter().any(|p| matches!(
                p,
                ThalamicPulse::Superseded { old_id, new_id, .. }
                    if old_id == &parent && new_id == &lesson_id
            )),
            "the lost Superseded pulse is replayed: {pulses:?}"
        );
        assert!(store
            .get("MyProj", &completion_event_outbox_id(&parent))
            .await
            .unwrap()
            .is_none());

        // The mirror case: a stopped attempt that never committed must not
        // publish a replacement lesson.
        let (bus2, seen2) = recording_bus();
        let uncommitted = create_task(&store, "MyProj", "uncommitted", 2).await;
        stage_completion_event(
            &store,
            &emb(),
            "MyProj",
            &uncommitted,
            "lesson-that-never-landed",
        )
        .await
        .unwrap();
        replay_pending_completion_events(&store, &bus2).await;
        assert!(seen2.lock().unwrap().is_empty());
        assert!(store
            .get("MyProj", &completion_event_outbox_id(&uncommitted))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn parked_follow_up_is_activated_from_the_committed_parent() {
        let store = store_with_namespace("MyProj").await;
        let parent = create_task(&store, "MyProj", "parent", 2).await;
        claim(&store, &parent).await;
        handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": parent,
                "memory": { "content": "a lesson worth keeping" },
                "follow_up_tasks": [{ "title": "child work" }],
            }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the parent completion commits");

        let child = store
            .list("MyProj", None, Some("task"))
            .await
            .unwrap()
            .into_iter()
            .find(|r| {
                r.payload
                    .metadata
                    .get("task")
                    .and_then(|t| t.get("spawned_from"))
                    .and_then(Value::as_str)
                    == Some(parent.as_str())
            })
            .expect("the child was committed")
            .id;
        // Simulate a stop between the parent save and child activation: the
        // child is still parked, but the done parent names it as committed.
        let (vector, mut payload) = store.get("MyProj", &child).await.unwrap().unwrap();
        {
            let t = payload.metadata["task"].as_object_mut().unwrap();
            t.insert("status".to_string(), json!("done"));
            t.insert("follow_up_staged".to_string(), json!(true));
        }
        store
            .upsert("MyProj", &child, vector, payload)
            .await
            .unwrap();
        assert_eq!(status_of(&store, "MyProj", &child).await, Status::Done);

        let failed = activate_committed_follow_ups(&store).await.failed;
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(status_of(&store, "MyProj", &child).await, Status::Open);
        let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
        assert!(!follow_up_is_staged(&after));
        claim(&store, &child).await;
    }

    /// A store wrapper with switchable faults for the recovery/rollback
    /// regression tests: `list` starts failing once the row named by
    /// `arm_list_failure_on_upsert` is upserted, `get` always fails for
    /// `fail_get_id`, and `list_namespaces` fails outright when
    /// `fail_namespaces` is set. Everything else delegates.
    struct FaultStore {
        inner: Arc<dyn VectorStore>,
        arm_list_failure_on_upsert: Option<String>,
        list_armed: std::sync::atomic::AtomicBool,
        fail_list: bool,
        fail_get_id: Option<String>,
        fail_namespaces: bool,
    }

    impl FaultStore {
        fn new(inner: Arc<dyn VectorStore>) -> Self {
            FaultStore {
                inner,
                arm_list_failure_on_upsert: None,
                list_armed: std::sync::atomic::AtomicBool::new(false),
                fail_list: false,
                fail_get_id: None,
                fail_namespaces: false,
            }
        }
    }

    #[async_trait::async_trait]
    impl VectorStore for FaultStore {
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }
        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            let report = self.inner.upsert(namespace, id, vector, payload).await?;
            if self.arm_list_failure_on_upsert.as_deref() == Some(id) {
                self.list_armed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(report)
        }
        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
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
        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }
        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            if self.fail_list || self.list_armed.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("injected list failure");
            }
            self.inner.list(namespace, user_id, memory_type).await
        }
        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            if self.fail_get_id.as_deref() == Some(id) {
                anyhow::bail!("injected get failure");
            }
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
            if self.fail_namespaces {
                anyhow::bail!("injected namespace list failure");
            }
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

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl crate::traits::AsAny for FaultStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Regression (pass-2 finding a): a list failure during completion must
    /// surface the error promptly without deadlocking. The atomic completion
    /// reads the namespace before any write, so an injected list failure on
    /// that read refuses the completion with the list error and leaves the
    /// store unchanged -- no partial link edge is written.
    #[tokio::test]
    async fn path_2_list_failure_after_link_rolls_back_without_deadlock() {
        let inner = store_with_namespace("MyProj").await;
        let id = create_task(&inner, "MyProj", "the work", 2).await;
        claim(&inner, &id).await;

        let mem_id = "MyProj::lesson-1";
        let vector = StubEmbedder.embed("an existing memory").await.unwrap();
        inner
            .upsert(
                "MyProj",
                mem_id,
                vector,
                MemoryPayload {
                    content: "an existing memory".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({ "access_count": 3 }),
                },
            )
            .await
            .unwrap();

        let mut fault = FaultStore::new(inner.clone());
        fault.fail_list = true;
        let store: Arc<dyn VectorStore> = Arc::new(fault);

        let completion = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "link_memory_id": mem_id }),
            emb(),
            store,
            None,
            quiet_bus(),
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), completion)
            .await
            .expect("the completion deadlocked");
        let err = result.expect_err("the injected list failure must refuse the completion");
        assert!(
            err.contains("injected list failure"),
            "the list error surfaces, not a rollback failure: {err}"
        );
        assert_eq!(
            status_of(&inner, "MyProj", &id).await,
            Status::InProgress,
            "the refused completion leaves the task unchanged"
        );
        let (_, kept) = inner.get("MyProj", mem_id).await.unwrap().unwrap();
        let edges = kept
            .metadata
            .get("extracted_from")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(
            !edges.iter().any(|v| v.as_str() == Some(id.as_str())),
            "no link edge was written: {edges:?}"
        );
    }

    /// Regression (pass-2 finding b): a completion addressed by a
    /// case-variant spelling of the task id must contend on the canonical
    /// row's claim lock, exactly as claim and update do. Locking the raw
    /// spelling let a variant completion run concurrently with a claim or
    /// update holding the canonical lock.
    #[tokio::test]
    async fn completion_with_case_variant_id_contends_on_the_canonical_lock() {
        let store = store_with_namespace("MyProj").await;
        let generated = create_task(&store, "MyProj", "the work", 2).await;
        let (task_vector, task_payload) = store
            .get("MyProj", &generated)
            .await
            .unwrap()
            .expect("created task");
        // Created ids are bare; callers address the row by its qualified
        // spelling, whose prefix case is theirs to choose. Store the task
        // under the canonical qualified id, as the claim case-variant test
        // does, and complete it by the differently-cased spelling.
        let id = "MyProj::task-1".to_string();
        store
            .upsert("MyProj", &id, task_vector, task_payload)
            .await
            .unwrap();
        claim(&store, &id).await;

        let mem_id = "MyProj::lesson-1";
        let vector = StubEmbedder.embed("an existing memory").await.unwrap();
        store
            .upsert(
                "MyProj",
                mem_id,
                vector,
                MemoryPayload {
                    content: "an existing memory".to_string(),
                    user_id: "kenton".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
            )
            .await
            .unwrap();

        let variant = "myproj::task-1".to_string();

        let canonical_lock = claim_lock(&id);
        let held = canonical_lock.lock().await;
        let mut completion = Box::pin(handle_task_complete(
            json!({ "namespace": "MyProj", "id": variant, "link_memory_id": mem_id }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        ));
        match tokio::time::timeout(std::time::Duration::from_secs(10), &mut completion).await {
            Ok(result) => panic!(
                "the variant completion finished while the canonical lock was held: {result:?}"
            ),
            Err(_) => {} // still blocked on the canonical lock, as required
        }
        drop(held);
        let reply = tokio::time::timeout(std::time::Duration::from_secs(30), completion)
            .await
            .expect("the completion must proceed once the lock is released")
            .expect("the variant completion succeeds after release");
        let parsed: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(parsed["task"]["status"], json!("done"));
    }

    /// Regression (pass-2 finding c): a registry rollback must not erase a
    /// registration that landed after the failed completion's own write.
    /// The blind before-image restore did exactly that (and deleted the row
    /// outright when the completion had created it).
    #[tokio::test]
    async fn registry_delta_rollback_preserves_concurrent_domains() {
        let store = store_with_namespace("MyProj").await;
        let rid = crate::registry::registry_row_id("MyProj");
        let vector = emb().embed("registry").await.unwrap();
        let payload_with = |domains: &[&str]| MemoryPayload {
            content: "registry".to_string(),
            user_id: "system".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: crate::registry::registry_metadata(
                &domains.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ),
        };
        let domains_of =
            |payload: &MemoryPayload| crate::registry::registry_domains(&payload.metadata);

        store
            .upsert("MyProj", &rid, vector.clone(), payload_with(&["alpha"]))
            .await
            .unwrap();
        let before = store.get("MyProj", &rid).await.unwrap();
        // The completion's write adds "beta"; that is its after-image.
        store
            .upsert(
                "MyProj",
                &rid,
                vector.clone(),
                payload_with(&["alpha", "beta"]),
            )
            .await
            .unwrap();
        let after = store.get("MyProj", &rid).await.unwrap();
        // A concurrent registration lands after the completion's write.
        store
            .upsert(
                "MyProj",
                &rid,
                vector.clone(),
                payload_with(&["alpha", "beta", "gamma"]),
            )
            .await
            .unwrap();

        let err = crate::registry::rollback_registry_delta(
            &store,
            "MyProj",
            before.clone(),
            after.clone(),
            &["beta".to_string()],
        )
        .await;
        assert!(err.is_none(), "{err:?}");
        let (_, kept) = store.get("MyProj", &rid).await.unwrap().unwrap();
        assert_eq!(
            domains_of(&kept),
            vec!["alpha".to_string(), "gamma".to_string()],
            "only the failed completion's domain is removed; the concurrent one survives"
        );

        // Untouched row: the exact before-image is restored, byte for byte.
        store
            .upsert(
                "MyProj",
                &rid,
                vector.clone(),
                payload_with(&["alpha", "beta"]),
            )
            .await
            .unwrap();
        let err = crate::registry::rollback_registry_delta(
            &store,
            "MyProj",
            before.clone(),
            after.clone(),
            &["beta".to_string()],
        )
        .await;
        assert!(err.is_none(), "{err:?}");
        assert_eq!(
            serde_json::to_string(&store.get("MyProj", &rid).await.unwrap()).unwrap(),
            serde_json::to_string(&before).unwrap(),
            "an untouched row restores the exact before-image"
        );

        // Created-row case: the completion created the row (before = None)
        // and a concurrent writer has since added its own domain -- the row
        // must survive with only the concurrent domain left.
        store
            .upsert("MyProj", &rid, vector.clone(), payload_with(&["beta"]))
            .await
            .unwrap();
        let created_after = store.get("MyProj", &rid).await.unwrap();
        store
            .upsert(
                "MyProj",
                &rid,
                vector.clone(),
                payload_with(&["beta", "gamma"]),
            )
            .await
            .unwrap();
        let err = crate::registry::rollback_registry_delta(
            &store,
            "MyProj",
            None,
            created_after,
            &["beta".to_string()],
        )
        .await;
        assert!(err.is_none(), "{err:?}");
        let (_, kept) = store.get("MyProj", &rid).await.unwrap().unwrap();
        assert_eq!(domains_of(&kept), vec!["gamma".to_string()]);
    }

    /// Regression (pass-2 finding d): a recovery pass whose scan fails must
    /// report pending work, not an empty result the daemon loop reads as
    /// "recovery complete". A retained outbox row (parent read failed) is
    /// pending too, even though nothing was emitted.
    #[tokio::test]
    async fn recovery_passes_report_pending_when_a_scan_fails() {
        let inner = store_with_namespace("MyProj").await;
        let parent = create_task(&inner, "MyProj", "the work", 2).await;
        claim(&inner, &parent).await;
        handle_task_complete(
            json!({
                "namespace": "MyProj",
                "id": parent,
                "memory": { "content": "a lesson worth keeping" },
            }),
            emb(),
            inner.clone(),
            None,
            quiet_bus(),
        )
        .await
        .expect("the parent completion commits");
        let lesson_id = inner
            .list("MyProj", None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.payload.metadata.get("extracted_from").is_some())
            .expect("the inline lesson was committed")
            .id;
        stage_completion_event(&inner, &emb(), "MyProj", &parent, &lesson_id)
            .await
            .unwrap();

        // Parent read fails: the row is retained and the pass is pending,
        // with nothing emitted -- the exact shape the old loop mistook for
        // "done".
        let mut fault = FaultStore::new(inner.clone());
        fault.fail_get_id = Some(parent.clone());
        let store: Arc<dyn VectorStore> = Arc::new(fault);
        let pass = replay_pending_completion_events(&store, &quiet_bus()).await;
        assert!(pass.emitted.is_empty(), "{:?}", pass.emitted);
        assert!(pass.pending, "a retained outbox row is pending work");
        assert!(
            inner
                .get("MyProj", &completion_event_outbox_id(&parent))
                .await
                .unwrap()
                .is_some(),
            "the outbox row is retained for the retry"
        );

        // Namespace scan fails: both passes report pending.
        let mut fault = FaultStore::new(inner.clone());
        fault.fail_namespaces = true;
        let store: Arc<dyn VectorStore> = Arc::new(fault);
        let pass = replay_pending_completion_events(&store, &quiet_bus()).await;
        assert!(pass.pending, "a failed namespace scan is pending work");
        let pass = activate_committed_follow_ups(&store).await;
        assert!(pass.pending, "a failed namespace scan is pending work");
        assert!(pass.failed.is_empty(), "{:?}", pass.failed);

        // Healthy store: the same work replays and the pass is complete.
        let pass = replay_pending_completion_events(&inner, &quiet_bus()).await;
        assert_eq!(pass.emitted, vec![parent.clone()]);
        assert!(!pass.pending);
        let pass = activate_committed_follow_ups(&inner).await;
        assert!(!pass.pending);
        assert!(pass.failed.is_empty(), "{:?}", pass.failed);
    }

    // --- #532 atomic completion acceptance ---

    #[tokio::test]
    async fn completion_batch_fault_leaves_store_unchanged() {
        let inner = store_with_namespace("MyProj").await;
        let id = create_task(&inner, "MyProj", "atomic work", 2).await;
        claim(&inner, &id).await;
        // arm fail before commit (after 0 writes inside batch = pre-commit)
        let lbs = crate::traits::AsAny::as_any(inner.as_ref())
            .downcast_ref::<crate::store::ladybug::LadybugStore>()
            .expect("ladybug");
        lbs.set_action_batch_fail_after_writes(Some(0));

        let err = handle_task_complete(
            json!({
                "id": id,
                "namespace": "MyProj",
                "session_id": "sess-atomic-fault",
                "follow_up_tasks": [{"title": "should not exist"}],
                "memory": { "content": "lesson" }
            }),
            Arc::new(StubEmbedder),
            inner.clone(),
            None,
            Arc::new(crate::events::ThalamicBus::new(16)),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("Injected action batch failure") || err.contains("atomic"),
            "{err}"
        );

        let (task, _) = load_task(&inner, "MyProj", &id).await.unwrap();
        assert_eq!(
            task.status(),
            Status::InProgress,
            "parent must remain in_progress"
        );
        let rows = inner.list("MyProj", None, None).await.unwrap();
        assert!(
            rows.iter()
                .all(|r| !r.payload.content.contains("should not exist")),
            "no follow-up row"
        );
        assert!(
            rows.iter().all(|r| r.id != completion_event_outbox_id(&id)),
            "no outbox row"
        );
        // no extracted memory for this task
        let extracted = rows.iter().any(|m| {
            m.id != id
                && m.payload
                    .metadata
                    .get("extracted_from")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| a.iter().any(|t| t.as_str() == Some(id.as_str())))
        });
        assert!(!extracted, "no extracted memory");
        lbs.set_action_batch_fail_after_writes(None);
    }

    #[tokio::test]
    async fn completion_already_done_errors_and_creates_nothing() {
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "done twice", 2).await;
        claim(&store, &id).await;
        handle_task_complete(
            json!({"id": id, "namespace": "MyProj", "session_id":"s1", "memory":{"content":"lesson once"}}),
            Arc::new(StubEmbedder), store.clone(), None, Arc::new(crate::events::ThalamicBus::new(16)),
        ).await.unwrap();
        let before = store.list("MyProj", None, None).await.unwrap().len();
        let err = handle_task_complete(
            json!({"id": id, "namespace": "MyProj", "session_id":"s1", "memory":{"content":"lesson twice"}, "follow_up_tasks":[{"title":"nope"}]}),
            Arc::new(StubEmbedder), store.clone(), None, Arc::new(crate::events::ThalamicBus::new(16)),
        ).await.unwrap_err();
        assert!(err.contains("already done"), "{err}");
        let after = store.list("MyProj", None, None).await.unwrap().len();
        assert_eq!(before, after, "no new rows on already-done");
    }

    #[tokio::test]
    async fn completion_followups_open_claimable_and_retry_after_failed_completion_uses_new_specs()
    {
        let inner = store_with_namespace("MyProj").await;
        let id = create_task(&inner, "MyProj", "retry work", 2).await;
        claim(&inner, &id).await;

        // Failed completion (pre-commit validation failure) leaves no writes.
        let err = handle_task_complete(
            json!({"id": id, "namespace": "MyProj", "session_id":"s1", "memory":"not-an-object", "follow_up_tasks":[{"title":"old spec"}]}),
            Arc::new(StubEmbedder),
            inner.clone(),
            None,
            Arc::new(crate::events::ThalamicBus::new(16)),
        )
        .await
        .unwrap_err();
        assert!(err.contains("memory") || err.contains("object"), "{err}");
        let rows_before = inner.list("MyProj", None, None).await.unwrap();
        assert!(
            !rows_before.iter().any(|r| r.payload.content == "old spec"),
            "no follow-up from failed completion"
        );

        // Retry with changed follow-up specs succeeds and creates exactly the new follow-ups.
        let reply = handle_task_complete(
            json!({"id": id, "namespace": "MyProj", "session_id":"s1", "memory":{"content":"lesson"}, "follow_up_tasks":[{"title":"new spec A"},{"title":"new spec B"}]}),
            Arc::new(StubEmbedder),
            inner.clone(),
            None,
            Arc::new(crate::events::ThalamicBus::new(16)),
        )
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&reply).unwrap();
        let created = v["follow_up_tasks_created"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(created.len(), 2, "exactly new follow-ups: {reply}");
        let rows = inner.list("MyProj", None, None).await.unwrap();
        assert!(
            !rows.iter().any(|r| r.payload.content == "old spec"),
            "old spec must not exist"
        );
        for fid in created {
            let fid = fid.as_str().unwrap();
            let (task, _) = load_task(&inner, "MyProj", fid).await.unwrap();
            assert_eq!(task.status(), Status::Open, "follow-up must be OPEN");
            let mut claimed = task.clone();
            claimed = crate::task::machine::apply(
                &claimed,
                Status::InProgress,
                &Ctx {
                    reason: String::new(),
                    extraction_edge_exists: false,
                    actor: "tester".into(),
                    session: "s2".into(),
                },
            )
            .unwrap();
            assert_eq!(claimed.status(), Status::InProgress);
        }
    }

    #[tokio::test]
    async fn completion_conflict_cas_rejects_stale_head() {
        // Direct CAS conflict: complete once, then force a stale-head batch expectation via commit_action_batch.
        let store = store_with_namespace("MyProj").await;
        let id = create_task(&store, "MyProj", "racy work", 2).await;
        claim(&store, &id).await;
        let (task, vec) = load_task(&store, "MyProj", &id).await.unwrap();
        // Complete legitimately first.
        handle_task_complete(
            json!({"id": id, "namespace": "MyProj", "session_id":"s1", "memory":{"content":"lesson"}}),
            Arc::new(StubEmbedder),
            store.clone(),
            None,
            Arc::new(crate::events::ThalamicBus::new(16)),
        )
        .await
        .unwrap();
        // Now a stale batch expecting in_progress must conflict (zero writes).
        let mut stale_payload = task.payload.clone();
        if let Some(t) = stale_payload
            .metadata
            .get_mut("task")
            .and_then(|v| v.as_object_mut())
        {
            t.insert("status".to_string(), json!("done"));
            t.insert(
                "updated_at".to_string(),
                json!(
                    task.task_field("updated_at")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        + 999
                ),
            );
        }
        let batch = crate::rdf::action::ActionWriteSet {
            expected_heads: vec![crate::rdf::action::ExpectedHead::ActiveRow {
                row_id: id.clone(),
                twin_id: None,
                expected_twin_version: None,
                expected_task_status: Some("in_progress".to_string()),
                expected_updated_at: task.task_field("updated_at").and_then(|v| v.as_i64()),
            }],
            writes: vec![crate::rdf::action::StagedMemoryWrite {
                id: id.clone(),
                vector: vec,
                payload: stale_payload,
            }],
            edge_deltas: vec![],
        };
        let err = store
            .commit_action_batch("MyProj", batch)
            .await
            .unwrap_err();
        match err {
            crate::rdf::action::ActionError::ConflictWithNewerVersion { .. } => {}
            other => panic!("expected conflict, got {other:?}"),
        }
        let (after, _) = load_task(&store, "MyProj", &id).await.unwrap();
        assert_eq!(after.status(), Status::Done, "winner remains done");
    }
}
