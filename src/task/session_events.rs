//! Session lifecycle reports, served by the MCP tool `neurostrata_session_report`.
//!
//! A harness plugin reports that a session started (perhaps replacing an
//! earlier session in the same harness process, as `/clear` does), ended, or
//! compacted. The daemon ends an ending session's live claims, moves the
//! claims that end closed to the session that replaces it, and writes a
//! handoff note on each task the session held. Session ids are used as given,
//! as on every other route (one daemon serves every session; the harness
//! plugin stamps the real id): exclusivity is what protects a live claim, so
//! a start never moves a claim whose session the daemon has not seen end. The
//! delivered ledger trusts a session id only within one principal.
//! Session ids, agent ids and reasons are opaque strings: the daemon knows
//! nothing about the harness that sent them.

use super::claim::{self, EndReason, Holder};
use super::machine::{annotate, Ctx, Status, Task};
use super::{claim_lock, gate, is_admin_or_owner, load_task, redact_into, save_task, task_obj_mut};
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
/// The longest last-message excerpt a handoff note passes to another session
/// (REF-2): shorter than the intake cap, because this text crosses a session
/// boundary and is read as context, not as a message.
pub const HANDOFF_EXCERPT_MAX_CHARS: usize = 240;

/// Canonical on-disk location of the session file for a worktree root.
/// F0117 (#746): one shared layout constant so readers/writers do not drift.
pub(crate) fn active_session_path(root: &Path) -> std::path::PathBuf {
    root.join(".NeuroStrata").join("active_session.json")
}
/// The most looked-up paths a handoff note lists.
pub const HANDOFF_MAX_PATHS: usize = 20;
/// The longest single looked-up path a handoff note lists (#672 PR #631
/// P3-8): a longer string from the shared queries ledger is not a path the
/// session looked up, it is planted text, and is dropped.
pub const HANDOFF_MAX_PATH_CHARS: usize = 512;
/// The most handoffs one start reply or snapshot names (P3-17).
pub const HANDOFF_MAX_ITEMS: usize = 20;
/// How long after a claim ended its handoff note may still be shown to
/// other sessions in the folder (P2-7): the revive bound, not forever.
pub const HANDOFF_DISCLOSE_MAX_AGE_SECS: i64 = claim::REVIVE_MAX_AGE_SECS;
/// Clock-skew bound for client event stamps (F0411): a queued report
/// flushed late keeps its event time, but only within this skew window —
/// bounded by skew, not a flat day, so a stale (e.g. 23h-old) event time
/// on a fresh claim falls back to receipt time.
const OCCURRED_AT_SKEW_SECS: i64 = 300;
/// Coarse sanity ceiling for start/handover event stamps (grace is measured
/// from event time); end/compact stamping uses the tighter skew bound above.
const OCCURRED_AT_MAX_CEILING_SECS: i64 = 86_400;
/// A reason is a short opaque label; a longer one is cut, not refused.
const REASON_MAX_CHARS: usize = 64;
/// The `skipped` reason of a report whose folder the namespace does not own;
/// the plugin reads it as a report to drop, not to retry.
pub const FOLDER_NOT_AUTHORIZED: &str = "folder not authorized";

/// Why a report was skipped when the folder's session file could not be
/// read, or its path could not be checked: whose it is cannot be shown, so nothing is applied, the
/// folder is not reported as unauthorized, and the reply's `error` makes
/// the plugin send the report again.
pub const SESSION_FILE_UNREADABLE: &str = "active_session.json could not be read";

/// Why a report was skipped when the store could not say which project its
/// namespace belongs to: nothing is applied, and the reply's `error` makes the
/// plugin send the report again.
pub const REGISTRY_UNREADABLE: &str = "namespace registry could not be read";

/// Why an `end` or `compact` was skipped when the store failed while checking
/// that its session may change the claims: nothing is applied, not even the
/// recall-epoch reset, and the reply's `error` makes the plugin send the
/// report again.
pub const SESSION_UNCHECKED: &str = "session could not be checked";

/// Why an `end` or `compact` may not write to the session's claims: it holds
/// none that the daemon can tie to the report.
const SESSION_NOT_EVIDENCED: &str = "session not evidenced in reporting folder";

/// Why an `end` or `compact` may not write to the claims the session holds:
/// the caller is not shown to be that session.
const CALLER_NOT_AUTHORIZED: &str = "caller is not authorized for this session event";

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
    /// When the event happened on the client, epoch seconds (P2-5): the
    /// grace is measured from it, not from when a queued report is flushed.
    pub occurred_at: Option<i64>,
    /// Optional client event identity (F0414): distinguishes a genuine
    /// second end from a replayed delivery when no occurred_at is trusted.
    pub event_id: Option<String>,
}

/// An epoch-seconds stamp from a JSON number (seconds, or milliseconds
/// above the plausible-seconds range) or an RFC 3339 string.
fn epoch_of(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().map(|t| {
            if t.unsigned_abs() > 10_000_000_000 {
                t / 1000
            } else {
                t
            }
        }),
        Some(Value::String(s)) => {
            let s = s.trim();
            s.parse::<i64>().ok().or_else(|| parse_stamp_epoch(s))
        }
        _ => None,
    }
}

/// Canonical RFC 3339 stamp parser (F0415): one spelling for stamp -> epoch.
fn parse_stamp_epoch(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts.trim())
        .ok()
        .map(|t| t.timestamp())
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
            occurred_at: epoch_of(v.get("occurred_at")),
            // The id is the replay key, compared whole and kept in handoff
            // notes as ` [event_id:<id>]`. Only ASCII letters, digits and
            // `.`, `_`, `:` and `-` are accepted (a UUID fits), at most 128:
            // whitespace, brackets or control characters could make one id's
            // marker end like another's, so such an id reads as absent and
            // the report is judged like an older plugin's.
            event_id: v
                .get("event_id")
                .and_then(Value::as_str)
                .filter(|id| valid_event_id(id))
                .map(str::to_string),
        }
    }
}

/// The namespace a report applies to, after the checks the daemon must pass
/// before any effect of it: a well-formed namespace, session, folder and
/// kind, and a folder the namespace owns. `Err` is the reason a reply would
/// name in `skipped`, so a caller can refuse the report without applying
/// anything (F0374: the recall-epoch reset is not applied to a report the
/// folder check refuses, nor to a `recall_only` report from a foreign
/// folder).
pub(crate) async fn report_namespace_checked(
    ev: &SessionEvent,
    store: &Arc<dyn VectorStore>,
) -> Result<String, &'static str> {
    let Some(raw_ns) = ev.namespace.as_deref() else {
        return Err("missing namespace");
    };
    if super::check_namespace(raw_ns).is_err() {
        return Err("invalid namespace");
    }
    if ev
        .session_id
        .as_deref()
        .filter(|s| claim::is_session(Some(s)))
        .is_none()
    {
        return Err("missing session_id");
    }
    let Some(folder) = ev.folder.as_deref() else {
        return Err("missing folder");
    };
    if ev.kind.is_none() {
        return Err("missing or unknown kind");
    }
    // Strict: a guessed spelling could miss the namespace's registry row, and
    // the folder would then be refused for good.
    let namespace = match crate::server::try_resolve_namespace(store, raw_ns).await {
        Ok(namespace) => namespace,
        // A registry row under this exact name proves it without the list.
        Err(e) => match super::registry_project_root(store, raw_ns).await {
            Ok(Some(_)) => raw_ns.to_string(),
            _ => {
                tracing::warn!(namespace = %raw_ns, error = %e, "session event skipped: the namespace list could not be read");
                return Err(REGISTRY_UNREADABLE);
            }
        },
    };
    // The same proof the session file asks for, so every worktree of the
    // namespace's checkout is accepted and a foreign folder is refused
    // before any task is read or written.
    let root = super::resolve_session_root_dir(Path::new(folder));
    let registry_root = match super::registry_project_root(store, &namespace).await {
        Ok(r) => r,
        Err(e) => {
            let msg = crate::registry::registry_error_message(&namespace, &e);
            tracing::warn!(namespace = %namespace, error = %msg, "session event refused: registry root ambiguous/unreadable");
            // Ambiguous rows stay until someone repairs them; any other
            // failure may pass.
            return Err(if crate::registry::is_ambiguous_registry_error(&e) {
                "registry root ambiguous/unreadable"
            } else {
                REGISTRY_UNREADABLE
            });
        }
    };
    let homes = super::session_home_dirs();
    match super::session_root_denial(&root, &namespace, registry_root.as_deref(), &homes) {
        Some(super::RootDenial::UnreadableSessionFile(reason)) => {
            tracing::warn!(namespace = %namespace, reason = %reason, "session event skipped: the session file could not be read");
            return Err(SESSION_FILE_UNREADABLE);
        }
        Some(super::RootDenial::Foreign(_)) => return Err(FOLDER_NOT_AUTHORIZED),
        None => {}
    }
    if !super::session_root_authorized(&root, &namespace, registry_root.as_deref(), true) {
        return Err(FOLDER_NOT_AUTHORIZED);
    }
    Ok(namespace)
}

/// Starts the session's file-touch recall epoch over when the report says
/// its context was emptied: a start after `startup`, `clear` or `compact`,
/// or a compaction. Everything delivered before is then sent again. A
/// `resume` start, a start without a reason (a new session id has nothing
/// delivered yet) and an end keep it. Every start or compaction also marks
/// the session as reported, so claims, creates and a `task_get` may leave
/// out what it holds, until an end report. It empties the session's set and
/// never marks a memory as delivered; the caller applies it only to a
/// report whose folder check passed (F0374).
/// `namespace` is the report's namespace as the store resolves it, the
/// form a file touch keys its session by.
pub fn begin_recall_epoch(
    ev: &SessionEvent,
    namespace: &str,
    ledger: &crate::context::delivered::DeliveredLedger,
) {
    use crate::context::delivered::{EpochStart, SessionScope};
    let Some(session_id) = &ev.session_id else {
        return;
    };
    let scope = SessionScope::new(namespace, session_id, None);
    let start = match ev.kind {
        Some(SessionEventKind::Compact) => EpochStart::Compact,
        Some(SessionEventKind::Start) => ev
            .reason
            .as_deref()
            .and_then(EpochStart::parse)
            .unwrap_or(EpochStart::Resume),
        Some(SessionEventKind::End) => {
            return ledger.end_session_once(&scope, ev.event_id.as_deref())
        }
        None => return,
    };
    // The report names no agent: its subagents' scopes start over too.
    ledger.begin_session_epoch(&scope, start);
}

/// Applies one lifecycle report (the `report` argument of
/// `neurostrata_session_report`): the report itself, then the recall epoch
/// reset. The report is read leniently: a value that is not an object reads as
/// `{}`, which is skipped with `missing namespace` and resets nothing, so a
/// malformed report never fails the hook that sent it.
pub(crate) async fn handle_report(
    req: &Value,
    store: Arc<dyn VectorStore>,
    delivered: &crate::context::delivered::DeliveredLedger,
    principal: &str,
) -> Value {
    let empty = json!({});
    let req = if req.is_object() { req } else { &empty };
    let event = SessionEvent::from_json(req);
    let recall_only = req.get("recall_only").and_then(Value::as_bool) == Some(true);
    if recall_only {
        // A session the plugin does not report on (a child, another folder):
        // its recall epoch starts over and nothing else is applied. The
        // folder check runs first: a report from a folder the namespace does
        // not own neither resets an epoch nor is applied (F0374).
        return match report_namespace_checked(&event, &store).await {
            Ok(resolved_namespace) => {
                // As the caller, like a tool call: both must reach the
                // same scope. Resolved to the stored namespace id so the
                // reset reaches the scope a file touch recorded (#666 V20).
                crate::server::as_principal(principal, || {
                    begin_recall_epoch(&event, &resolved_namespace, delivered)
                });
                json!({"ok": true, "recall_only": true})
            }
            Err(reason) => {
                let mut out = reply(vec![], Some(reason));
                out["recall_only"] = json!(true);
                out
            }
        };
    }
    let reply = handle_session_event(event.clone(), store.clone(), principal).await;
    // A skipped report resets nothing (F0374), except a compaction refused
    // only for its claim part: its folder check has passed, as `recall_only`
    // asks, and the context was emptied whether or not it held a claim.
    // Resolve to the stored namespace id so the reset reaches the scope a
    // file touch recorded (#666 V20).
    let resets = match reply.get("skipped").and_then(Value::as_str) {
        None => true,
        Some(SESSION_NOT_EVIDENCED | CALLER_NOT_AUTHORIZED) => {
            event.kind == Some(SessionEventKind::Compact)
        }
        Some(_) => false,
    };
    if resets {
        if let Some(namespace) = event
            .namespace
            .as_deref()
            .filter(|ns| crate::server::check_namespace_arg(ns).is_ok())
        {
            let resolved_namespace = crate::server::resolve_namespace(&store, namespace).await;
            crate::server::as_principal(principal, || {
                begin_recall_epoch(&event, &resolved_namespace, delivered)
            });
        }
    }
    reply
}

fn reply(did: Vec<Value>, skipped: Option<&str>) -> Value {
    let mut out = json!({
        "ok": skipped != Some(FOLDER_NOT_AUTHORIZED),
        "did": did,
        "skipped": skipped,
    });
    // A passing read failure: the `error` makes the plugin keep the report
    // and send it again.
    if let Some(reason @ (SESSION_FILE_UNREADABLE | REGISTRY_UNREADABLE)) = skipped {
        out["error"] = json!(reason);
    }
    out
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionFileEvidence {
    /// No session file present (cross-worktree case may fall back to held-claim).
    Absent,
    /// File exists but its read failed: the report is answered with the
    /// retriable `SESSION_FILE_UNREADABLE`, as the folder check's read is.
    Unreadable,
    /// File exists but cannot be parsed as a JSON object (fail closed, #746 CF1).
    Unusable,
    /// File parsed but does not name this session.
    NotNamed,
    /// File names this session (matching namespace) but carries no attestation.
    NamedButUnattested,
    /// File names this session but carries an invalid/forged/mismatched
    /// attestation (fail closed).
    InvalidAttestation,
    /// File names this session and carries a valid daemon attestation.
    Evidenced,
}

fn session_file_evidence(
    root: &Path,
    expected_namespace: &str,
    session: &str,
) -> SessionFileEvidence {
    let path = active_session_path(root);
    let raw = match super::read_session_bytes(&path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return SessionFileEvidence::Absent,
        Err(_) => return SessionFileEvidence::Unreadable,
    };
    let Some(obj) = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
    else {
        return SessionFileEvidence::Unusable;
    };
    let top_matches = obj.get("session_id").and_then(Value::as_str) == Some(session);
    let in_sessions = obj
        .get("sessions")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(session));
    if !top_matches && !in_sessions {
        return SessionFileEvidence::NotNamed;
    }
    let file_namespace = obj.get("namespace").and_then(Value::as_str).unwrap_or("");
    if expected_namespace.is_empty() || file_namespace != expected_namespace {
        return SessionFileEvidence::InvalidAttestation;
    }
    let canonical_root = super::session_attestation_canonical_root(root);
    // Prefer per-session attestation when present; fall back to top-level.
    let presented = if in_sessions {
        obj.get("sessions")
            .and_then(Value::as_object)
            .and_then(|m| m.get(session))
            .and_then(Value::as_object)
            .and_then(|e| e.get("attestation"))
            .and_then(Value::as_str)
            .or_else(|| obj.get("session_attestation").and_then(Value::as_str))
    } else {
        obj.get("session_attestation").and_then(Value::as_str)
    };
    let Some(presented) = presented else {
        return SessionFileEvidence::NamedButUnattested;
    };
    if super::verify_session_attestation(expected_namespace, session, &canonical_root, presented) {
        SessionFileEvidence::Evidenced
    } else {
        SessionFileEvidence::InvalidAttestation
    }
}

/// The reporting folder names this session in its own session file. This is
/// the only proof a lifecycle report carries that the session actually ran
/// here: the folder-authorization gate proves the folder belongs to the
/// namespace, not that the caller may act on an arbitrary session id.
/// The file must carry a daemon-issued attestation bound to namespace/session/root;
/// a malformed or mismatched attestation fails closed (#746). A readable file
/// that names the session in the right namespace but carries no attestation is
/// `NamedButUnattested` and may still act through the held-claim DB path
/// (F0082, #746); only the no-file/not-named cases skip that path.
/// `expected_namespace` is the mutation's resolved namespace; a file-supplied
/// namespace is never trusted for verification (prevents cross-namespace replay).
/// Test-only convenience over [`session_file_evidence`]: production parses the
/// file once and matches the snapshot directly (#746 F0115).
#[cfg(test)]
pub(super) fn session_evidenced_in_root(
    root: &Path,
    expected_namespace: &str,
    session: &str,
) -> bool {
    matches!(
        session_file_evidence(root, expected_namespace, session),
        SessionFileEvidence::Evidenced
    )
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
    evidence: SessionFileEvidence,
    session: &str,
    principal: &str,
    now: i64,
) -> Result<bool, String> {
    // The caller parses the session file once and passes the snapshot here and
    // to the identity gate (#746 P2-8/F0115): one read, one decision, no
    // read-then-re-read race.
    let p = principal.trim();
    // The authenticated session principal is the holder itself: a legacy,
    // expired, or unreadable file must not lock it out of the held-claim path
    // below (the End identity gate accepts it too). Admin/owner are exempt for
    // the same reason. Anonymous callers still fail closed on a file that names
    // (or may name) this session (#746 CF1/P2-8, Codex P2).
    let privileged = is_admin_or_owner(p) || p == session;
    // A present-but-unusable (unreadable/corrupt) session file or an invalid /
    // forged / mismatched attestation must fail closed for anonymous callers
    // (#746 CF1). A readable file that names this session in the right
    // namespace but lacks attestation still allows the held-claim DB path
    // (F0082, #746): the held claim is the authority, not the file shape.
    // Admin/owner/session may act through the held-claim path for any state.
    if matches!(
        evidence,
        SessionFileEvidence::Unreadable
            | SessionFileEvidence::Unusable
            | SessionFileEvidence::InvalidAttestation
    ) && !privileged
    {
        return Ok(false);
    }
    // Propagate scan failures so the caller returns a retryable store error
    // (`skipped: SESSION_UNCHECKED` with an `error`, which the plugin keeps)
    // instead of a plain `skipped` reply that would discard the report.
    let rows = in_progress_tasks(store, namespace, now).await?;
    // The folder is already authorized for the namespace. Require that the
    // named session actually holds an in-progress claim in this namespace so
    // a random session id cannot be ended; cross-worktree claims are still
    // allowed because end is namespace-wide by design.
    //
    // This holds on the attested path too: an attestation proves the daemon
    // wrote the file, not that the claim it names still exists. Restored
    // bytes re-verify, so without this check an ended, taken-over, or
    // archived session's old file would authorize End/Compact forever. The
    // attestation's issue time and TTL bound the bytes; this check binds them
    // to current claim state (#746 P1/P2).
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
    let namespace = match report_namespace_checked(&ev, &store).await {
        Ok(namespace) => namespace,
        Err(reason) => return reply(vec![], Some(reason)),
    };
    // The checks above proved these are present.
    let Some(session) = ev.session_id.as_deref() else {
        return reply(vec![], Some("missing session_id"));
    };
    let Some(folder) = ev.folder.as_deref() else {
        return reply(vec![], Some("missing folder"));
    };
    // The checked folder's resolved root, as the evidence and the looked-up
    // paths below spell it (the check above proved it is authorized).
    let root = super::resolve_session_root_dir(Path::new(folder));
    let Some(kind) = ev.kind else {
        return reply(vec![], Some("missing or unknown kind"));
    };
    // The grace measures event time (P2-5): a report the plugin queued and
    // flushed late stamps its end when it happened. A stamp in the future
    // or beyond the bound is not trusted and receipt time stands. End/compact
    // stamps are bounded by skew (F0411, not a flat day) so a stale event
    // cannot backdate a fresh claim; start keeps the coarser ceiling for
    // handover grace measurement.
    let max_age = if matches!(kind, SessionEventKind::Start) {
        OCCURRED_AT_MAX_CEILING_SECS
    } else {
        OCCURRED_AT_SKEW_SECS
    };
    let timed_at = ev.occurred_at.filter(|t| {
        now.checked_sub(*t)
            .is_some_and(|age| age >= 0 && age <= max_age)
    });
    let now = timed_at.unwrap_or(now);
    let reason_raw = ev.reason.as_deref().unwrap_or(kind.as_str());
    let reason: String = reason_raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let reason = cut(&reason, REASON_MAX_CHARS);
    let excerpt = ev.excerpt.as_deref().map(|e| cut(e, EXCERPT_MAX_CHARS));
    let mut did = Outcome::default();
    // One read of the session file feeds both the mutation gate and the
    // caller-identity gate below (#746 P2-8/F0115): the two can never disagree
    // about what the file said.
    let evidence = session_file_evidence(&root, &namespace, session);
    // Every kind: a start that replaces a session moves claims, and nothing
    // may change on a file that could not be read.
    if matches!(evidence, SessionFileEvidence::Unreadable) {
        tracing::warn!(namespace = %namespace, "session event skipped: the session file could not be read");
        return reply(vec![], Some(SESSION_FILE_UNREADABLE));
    }
    if matches!(kind, SessionEventKind::End | SessionEventKind::Compact) {
        match session_authorized_for_mutation(&store, &namespace, evidence, session, principal, now)
            .await
        {
            Ok(true) => {}
            Ok(false) => return reply(vec![], Some(SESSION_NOT_EVIDENCED)),
            Err(e) => {
                // Skipped, so handle_report leaves the recall epoch alone: a
                // report whose check failed has not passed it.
                let mut out = reply(vec![], Some(SESSION_UNCHECKED));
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
    // Compact is bound the same way (#746 D-P2-4): it writes a handoff note
    // onto the session's claims, so evidence alone is not enough.
    //
    // Both gates share the same parsed `evidence` snapshot (one read): gate 1
    // (`session_authorized_for_mutation`) proves the named session holds an
    // in-progress claim in this namespace, and this identity gate binds the
    // caller to that session (admin/owner, the session principal itself, or a
    // daemon attestation naming the session). An anonymous caller cannot end an
    // arbitrary held session even when the reporting folder has no session file
    // (cross-worktree) or a readable but unattested file (F0082, #746).
    if matches!(kind, SessionEventKind::End | SessionEventKind::Compact) {
        let p = principal.trim();
        if !is_admin_or_owner(p)
            && p != session
            && !matches!(evidence, SessionFileEvidence::Evidenced)
        {
            return reply(vec![], Some(CALLER_NOT_AUTHORIZED));
        }
    }
    match kind {
        SessionEventKind::Start => {
            if let Some(old) = ev
                .replaces
                .as_deref()
                .filter(|s| claim::is_session(Some(s)) && *s != session)
            {
                // P3-14: a successor start that carries the predecessor's
                // last message keeps it as a handoff note on the still-live
                // claims (the real late end then ends them without writing
                // it twice). Without an excerpt nothing is written: the
                // start's word alone never touches a live claim (P1-1).
                if ev.replaced_ended && excerpt.is_some() {
                    let paths = looked_up_paths(&root, old);
                    let carried = Handoff {
                        reason: &reason,
                        excerpt: excerpt.as_deref(),
                        paths: &paths,
                        event_id: None,
                    };
                    {
                        let mut w = SessionWrite {
                            store: &store,
                            namespace: namespace.as_str(),
                            root: &root,
                            principal,
                            now,
                            did: &mut did,
                        };
                        note_session_tasks(&mut w, old, &carried, false, None).await;
                    }
                }
                replace_session(
                    &store, &namespace, &root, old, session, &reason, principal, &ev, now, &mut did,
                )
                .await;
            }
            // The start frame shows where this session's work stopped.
            let rows = match in_progress_tasks(&store, &namespace, now).await {
                Ok(rows) => rows,
                Err(e) => {
                    did.failed.push(e);
                    Vec::new()
                }
            };
            let mut out = did.into_reply();
            out["handoffs"] = json!(handoffs_for(&rows, session, &root.to_string_lossy(), now));
            return out;
        }
        SessionEventKind::End => {
            let paths = looked_up_paths(&root, session);
            let handoff = Handoff {
                reason: &reason,
                excerpt: excerpt.as_deref(),
                paths: &paths,
                event_id: ev.event_id.as_deref(),
            };
            let mut w = SessionWrite {
                store: &store,
                namespace: namespace.as_str(),
                root: &root,
                principal,
                now,
                did: &mut did,
            };
            end_session(&mut w, session, &handoff, timed_at).await;
        }
        SessionEventKind::Compact => {
            let paths = looked_up_paths(&root, session);
            let handoff = Handoff {
                reason: &reason,
                excerpt: excerpt.as_deref(),
                paths: &paths,
                event_id: ev.event_id.as_deref(),
            };
            let mut w = SessionWrite {
                store: &store,
                namespace: namespace.as_str(),
                root: &root,
                principal,
                now,
                did: &mut did,
            };
            compact_session(&mut w, session, &handoff, timed_at).await;
            let rows = match in_progress_tasks(&store, &namespace, now).await {
                Ok(rows) => rows,
                Err(e) => {
                    did.failed.push(e);
                    Vec::new()
                }
            };
            let mut out = did.into_reply();
            out["handoffs"] = json!(handoffs_for(&rows, session, &root.to_string_lossy(), now));
            return out;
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
    principal: &str,
    _ev: &SessionEvent,
    now: i64,
    did: &mut Outcome,
) {
    let (moved, elsewhere, moved_elsewhere) = hand_over_session(
        store, namespace, root, old, new, reason, principal, now, did,
    )
    .await;
    if moved.is_empty() && elsewhere.is_empty() {
        return;
    }
    // A claim moved in another folder is recorded there, so the start folder
    // gets `new`'s proof (no task), as a claim for another worktree does:
    // the new session's own compaction and end from here must pass too. Any
    // moved claim still `new`'s under the file lock will do: one may finish
    // between the handover and this write. It comes first: the proof reads
    // its own registry root, so a failed read below cannot skip it.
    if !moved_elsewhere.is_empty() {
        let ids: Vec<&str> = moved_elsewhere.iter().map(String::as_str).collect();
        super::write_session_proof(store, root, namespace, &ids, new).await;
    }
    // Another folder's session file may still map `old` to a claim that
    // moved: a refresh there drops that stale entry. It adds none for `new`,
    // whose session file is the start folder's. A folder with no session
    // file gets none. Only refresh folders the namespace owns (#680).
    let registry_root = match super::registry_project_root(store, namespace).await {
        Ok(r) => r,
        Err(e) => {
            let msg = crate::registry::registry_error_message(namespace, &e);
            tracing::warn!(namespace = %namespace, error = %msg, "handover sweep refused: registry root ambiguous/unreadable");
            return;
        }
    };
    let homes = super::session_home_dirs();
    for folder in &elsewhere {
        // The folder comes from a stored claim field (untrusted): canonicalize
        // and validate against the namespace before sweeping (F0479).
        let other = super::resolve_session_root_dir(Path::new(folder));
        if !active_session_path(&other).is_file() {
            continue;
        }
        let denied =
            super::session_root_denied(&other, namespace, registry_root.as_deref(), &homes);
        // The sweep folder is recorded by a claim, not named by the caller:
        // it needs positive proof (marker or registry checkout), so an
        // unregistered, markerless folder is not refreshed (F0086).
        if denied.is_some()
            || !super::session_root_authorized(&other, namespace, registry_root.as_deref(), false)
        {
            tracing::warn!(
                folder = %folder,
                namespace = %namespace,
                "handover sweep skipped session file in folder not authorized for namespace"
            );
            continue;
        }
        super::refresh_active_session_file(store, &other, namespace, None, None).await;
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
    event_id: Option<&'a str>,
}

/// Render an untrusted last-message excerpt as inert quoted data (REF-2):
/// one line, no control characters, and none of the delimiters (`<`, `>`,
/// `|`, `#`, backtick) that chat templates and role markers are built from.
/// The quotes make the successor read it as a quotation; the dropped
/// delimiters leave no marker it could mistake for its own prompt.
fn quoted_excerpt(excerpt: &str) -> String {
    let neutral: String = excerpt
        .chars()
        .map(|c| match c {
            c if c.is_control() => ' ',
            '<' | '>' | '|' | '#' | '`' => ' ',
            '"' => '\'',
            other => other,
        })
        .collect();
    format!("\"{}\"", cut(neutral.trim(), HANDOFF_EXCERPT_MAX_CHARS))
}

/// The longest event id the daemon accepts; a longer one reads as absent.
const EVENT_ID_MAX_CHARS: usize = 128;

/// Whether `id` is an event id the daemon accepts: 1 to 128 ASCII letters,
/// digits, `.`, `_`, `:` or `-`.
fn valid_event_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= EVENT_ID_MAX_CHARS
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The event identity written into a handoff note and kept on the claim.
/// `SessionEvent::from_json` already refused an over-long id or one with
/// control characters, so for a report this returns the id unchanged.
fn safe_event_id(event_id: &str) -> String {
    event_id
        .chars()
        .filter(|c| !c.is_control())
        .take(EVENT_ID_MAX_CHARS)
        .collect()
}

/// Whether `task` already carries a handoff note by `session` marked with
/// this event id.
fn task_has_event_note(task: &Value, session: &str, event_id: &str) -> bool {
    if event_id.is_empty() {
        return false;
    }
    let suffix = format!(" [event_id:{event_id}]");
    task.get("history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|entry| {
            claim::entry_is_from(entry, session)
                && entry
                    .get("note")
                    .and_then(Value::as_str)
                    .is_some_and(|note| note.starts_with("handoff (") && note.ends_with(&suffix))
        })
}

impl Handoff<'_> {
    fn note(&self, status: &str, at: &str, kept_message: Option<(&str, &str)>) -> String {
        // The reason is client text rendered to the next agent (P3-8): no
        // control characters survive into the note, whatever cut it to its
        // 64-char cap. Secrets are redacted by the caller over the whole
        // note (see `note_session_tasks`). It is also untrusted client text
        // (F0410): mark it so a later agent does not treat an
        // instruction-shaped reason as authority, and neutralize the note's
        // header delimiters so a reason cannot forge a second
        // `handoff (<reason>, <stamp>):` header for `handoff_parts`.
        let reason: String = self
            .reason
            .chars()
            .map(|c| match c {
                c if c.is_control() => ' ',
                '(' | ')' => ' ',
                other => other,
            })
            .collect();
        let mut note = format!("handoff ({reason}, {at}): [untrusted reason] status {status}.");
        if let Some(e) = self.excerpt {
            note.push_str(&format!(" Last message: {}", quoted_excerpt(e)));
            if !e.ends_with('.') {
                note.push('.');
            }
        } else if let Some((message_at, text)) = kept_message {
            note.push_str(&format!(
                " No message with this report. Last message, from {message_at}: {}",
                quoted_excerpt(text)
            ));
            if !text.ends_with('.') {
                note.push('.');
            }
        }
        if !self.paths.is_empty() {
            note.push_str(&format!(" Paths looked up: {}.", self.paths.join(", ")));
        }
        if let Some(eid) = self.event_id.filter(|s| !s.is_empty()) {
            // Bounded, control-stripped identity for replay/sequence distinction (F0414).
            let safe = safe_event_id(eid);
            if !safe.is_empty() {
                note.push_str(&format!(" [event_id:{safe}]"));
            }
        }
        note
    }
}

/// A handoff note without its time, `(reason, body)`: the note reads
/// `handoff (<reason>, <utc>): <body>`, and `<utc>` is [`utc`]'s stamp —
/// sized from `utc(0)`, not an example date (P3-12) — so a replay of one
/// report reads the same at any time. The stamp must really parse.
fn untimed_handoff(note: &str) -> Option<(&str, &str)> {
    handoff_parts(note).map(|(reason, _, body)| (reason, body))
}

/// A handoff note split as `(reason, stamp, body)`.
pub(super) fn handoff_parts(note: &str) -> Option<(&str, &str, &str)> {
    let rest = note.strip_prefix("handoff (")?;
    let stamp_len = utc(0).len();
    rest.match_indices("): ").find_map(|(i, _)| {
        let head = rest.get(..i)?;
        let reason_len = head.len().checked_sub(stamp_len + 2)?;
        let reason = head.get(..reason_len)?;
        let stamp = head.get(reason_len + 2..)?;
        if !head[reason_len..].starts_with(", ")
            || chrono::DateTime::parse_from_rfc3339(stamp).is_err()
        {
            return None;
        }
        Some((reason, stamp, &rest[i + "): ".len()..]))
    })
}

/// Whether a lifecycle report wrote this note: a session's end or compaction
/// ([`Handoff::note`]), or its replacement ([`hand_over_session`]). Session
/// start shows the former on its own, through [`handoffs_for`].
pub(super) fn is_lifecycle_note(note: &str) -> bool {
    let replaced = || {
        let (old, rest) = note
            .strip_prefix("session ")?
            .strip_suffix(')')?
            .split_once(" replaced by ")?;
        let (new, _reason) = rest.split_once(" (")?;
        Some(!old.contains(' ') && !new.contains(' '))
    };
    handoff_parts(note).is_some() || replaced() == Some(true)
}

/// The history entry in which `session` wrote this very handoff (`note`
/// untimed), wherever it sits: an interleaved note by anyone must not
/// defeat replay dedupe (P3-2).
fn handoff_note_entry<'a>(task: &'a Value, session: &str, note: &str) -> Option<&'a Value> {
    let untimed = untimed_handoff(note)?;
    task.get("history")?.as_array()?.iter().find(|h| {
        claim::entry_is_from(h, session)
            && h.get("note")
                .and_then(Value::as_str)
                .and_then(untimed_handoff)
                == Some(untimed)
    })
}

/// Whether `note` repeats any handoff in `task`'s history by `session`:
/// the same reason and text, at another time.
#[cfg(test)]
fn repeats_handoff(task: &Value, session: &str, note: &str) -> bool {
    handoff_note_entry(task, session, note).is_some()
}

/// Epoch seconds of an RFC 3339 stamp, for comparing stored stamps.
fn stamp_epoch(ts: &str) -> Option<i64> {
    parse_stamp_epoch(ts)
}

/// The latest handoff history entry of `task`, wherever it sits.
pub(crate) fn handoff_entry(task: &Value) -> Option<&Value> {
    task.get("history")?.as_array()?.iter().rev().find(|h| {
        h.get("note")
            .and_then(Value::as_str)
            .is_some_and(|n| n.starts_with("handoff ("))
    })
}

/// The stored message text from a handoff body's `Last message` clause, if
/// any: either the report's own quoted excerpt or the preserved clause of a
/// silent report. The second element is the message's own date.
fn message_in(note: &str) -> Option<(&str, &str)> {
    fn quoted_text(rest: &str) -> Option<&str> {
        if let Some(inner) = rest.strip_prefix('"') {
            let end = inner.find('"')?;
            return Some(&inner[..end]);
        }
        // An older handoff format without quotes: strip the paths/event tail.
        let mut text = rest;
        if let Some((head, _)) = text.split_once(" Paths looked up: ") {
            text = head;
        }
        if let Some((head, _)) = text.split_once(" [event_id:") {
            text = head;
        }
        Some(text.trim_end_matches('.').trim())
    }
    let (_, at, body) = handoff_parts(note)?;
    if let Some((_, rest)) = body.split_once("No message with this report. Last message, from ") {
        let (message_at, rest) = rest.split_once(": ")?;
        let text = quoted_text(rest)?;
        return (!text.is_empty()).then_some((message_at, text));
    }
    let (_, rest) = body.split_once(". Last message: ")?;
    let text = quoted_text(rest)?;
    (!text.is_empty()).then_some((at, text))
}

/// The last message known on `task`, with its date, from the history's
/// handoff notes (newest first).
fn last_message(task: &Value) -> Option<(String, String)> {
    task.get("history")?
        .as_array()?
        .iter()
        .rev()
        .filter_map(|entry| entry.get("note").and_then(Value::as_str))
        .find_map(message_in)
        .map(|(at, text)| {
            (
                at.to_string(),
                cut(&crate::secrets::redact(text).0, HANDOFF_EXCERPT_MAX_CHARS),
            )
        })
}

/// Whether `note`, about an event at `now`, takes the place of the task's
/// latest handoff: not when it is the older of the two (a queued report sent
/// late).
fn replaces_handoff(task: &Value, now: i64) -> bool {
    let Some(stored) = handoff_entry(task) else {
        return true;
    };
    let text = stored.get("note").and_then(Value::as_str).unwrap_or("");
    let newer = handoff_parts(text)
        .and_then(|(_, stamp, _)| stamp_epoch(stamp))
        .is_some_and(|stored_at| stored_at > now);
    !newer
}

/// The latest claim or non-automatic note `session` made on `task` at or
/// before `event_at`.
fn last_activity(
    task: &Value,
    c: &claim::Claim,
    session: &str,
    event_at: Option<i64>,
) -> Option<i64> {
    let is_later = |t: i64| event_at.is_some_and(|event| t > event);
    let noted = task
        .get("history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|h| {
            claim::entry_is_from(h, session)
                && h.get("note")
                    .and_then(Value::as_str)
                    .is_some_and(|n| !super::is_automatic_note(h, n))
        })
        .filter_map(|h| h.get("at").and_then(Value::as_str).and_then(stamp_epoch))
        .filter(|noted_at| !is_later(*noted_at))
        .max();
    let claimed = [&c.claimed_at, &c.last_claimed_at]
        .into_iter()
        .flatten()
        .chain(&c.earlier_claims)
        .filter_map(|t| stamp_epoch(t))
        .filter(|claimed_at| !is_later(*claimed_at))
        .max();
    let fallback = if claimed.is_none() && c.legacy {
        ["updated_at", "created_at"]
            .iter()
            .find_map(|k| task.get(*k).and_then(Value::as_str).and_then(stamp_epoch))
            .filter(|t| !is_later(*t))
    } else {
        None
    };
    noted.max(claimed).or(fallback)
}

/// The task `session` was working on at its event stamped `at`: the one it
/// last claimed or wrote a non-automatic note on. Its own claims come before
/// its subagents', whose work its last message is not about. A report can
/// arrive late, so a claim or a note made after its event does not count.
fn worked_on(rows: &[SearchResult], session: &str, at: &str) -> Option<String> {
    let event_at = stamp_epoch(at);
    let is_later = |t: i64| event_at.is_some_and(|event| t > event);
    let mut best: Option<(bool, i64, &str)> = None;
    for row in rows {
        let Some(task) = row.payload.metadata.get("task") else {
            continue;
        };
        let Some(c) = claim::read_claim(task).filter(|c| {
            c.holder.session_id == session
                && c.ended.is_none()
                && !c
                    .claimed_at
                    .as_deref()
                    .and_then(stamp_epoch)
                    .is_some_and(is_later)
        }) else {
            continue;
        };
        let act = last_activity(task, &c, session, event_at).unwrap_or(i64::MIN);
        let candidate = (c.holder.agent_id.is_none(), act, row.id.as_str());
        let better = match best {
            None => true,
            Some((own, best_act, best_id)) => {
                (candidate.0, candidate.1) > (own, best_act)
                    || ((candidate.0, candidate.1) == (own, best_act) && candidate.2 < best_id)
            }
        };
        if better {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, id)| id.to_string())
}

/// The handoff note a report writes on `task`: the reporting folder's paths
/// only belong on claims recorded here (or with no folder recorded).
fn target_handoff_note(
    task: &Task,
    handoff: &Handoff<'_>,
    root_str: &str,
    at: &str,
) -> (String, Vec<&'static str>) {
    let value = task_value(task);
    let (_, recorded) = claim::scope_of(Some(&value));
    let foreign = recorded
        .filter(|folder| !folder.is_empty())
        .is_some_and(|folder| !crate::paths::same_location(&folder, root_str));
    let note_handoff = Handoff {
        reason: handoff.reason,
        excerpt: handoff.excerpt,
        paths: if foreign { &[] } else { handoff.paths },
        event_id: handoff.event_id,
    };
    let kept_message = if handoff.excerpt.is_none() {
        last_message(&value)
    } else {
        None
    };
    let kept_ref = kept_message
        .as_ref()
        .map(|(at, text)| (at.as_str(), text.as_str()));
    let mut redactions = Vec::new();
    let note = redact_into(
        &note_handoff.note(task.status().as_str(), at, kept_ref),
        &mut redactions,
    );
    (note, redactions)
}

/// The task an interrupted end report already wrote its handoff on: the
/// session's claim there was ended by its session end at or after the
/// latest activity on its remaining live claims, and its history carries
/// this report's note (timed report, or the untimed note text). Without
/// recovering it, a retry after a partial write picks another live claim
/// and writes the same handoff there.
fn recovered_target(
    rows: &[SearchResult],
    session: &str,
    handoff: &Handoff<'_>,
    root_str: &str,
    at: &str,
) -> Option<String> {
    let event_at = stamp_epoch(at);
    let mut live_max: Option<i64> = None;
    for row in rows {
        let Some(task) = row.payload.metadata.get("task") else {
            continue;
        };
        let Some(c) =
            claim::read_claim(task).filter(|c| c.holder.session_id == session && c.ended.is_none())
        else {
            continue;
        };
        let Some(act) = last_activity(task, &c, session, event_at) else {
            continue;
        };
        live_max = Some(live_max.map_or(act, |max| max.max(act)));
    }
    let live_max = live_max?;
    let mut best: Option<(i64, &str)> = None;
    for row in rows {
        let Some(task) = row.payload.metadata.get("task") else {
            continue;
        };
        let Some(c) = claim::read_claim(task).filter(|c| c.holder.session_id == session) else {
            continue;
        };
        let Some(ended) = c
            .ended
            .as_ref()
            .filter(|e| e.reason == EndReason::SessionEnded)
        else {
            continue;
        };
        let Some(ended_at) = stamp_epoch(&ended.at) else {
            continue;
        };
        if ended_at < live_max {
            continue;
        }
        let (expected, _) = target_handoff_note(&row_task(row), handoff, root_str, at);
        let Some(expected_parts) = untimed_handoff(&expected) else {
            continue;
        };
        let matches = task
            .get("history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|entry| {
                claim::entry_is_from(entry, session)
                    && entry
                        .get("note")
                        .and_then(Value::as_str)
                        .and_then(untimed_handoff)
                        == Some(expected_parts)
            });
        if !matches {
            continue;
        }
        let candidate = (ended_at, row.id.as_str());
        let better = match best {
            None => true,
            Some((best_at, best_id)) => {
                ended_at > best_at || (ended_at == best_at && row.id.as_str() < best_id)
            }
        };
        if better {
            best = Some(candidate);
        }
    }
    best.map(|(_, id)| id.to_string())
}

/// Replaces the task's latest automatic handoff entry in its history in place
/// (or appends one when there is none), so repeated reports do not grow the
/// history.
fn annotate_handoff(task: &Task, ctx: &Ctx) -> Task {
    let existing = task_value(task)
        .get("history")
        .and_then(Value::as_array)
        .and_then(|history| {
            history.iter().rposition(|h| {
                h.get("note")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.starts_with("handoff ("))
            })
        });
    let mut noted = annotate(task, ctx);
    if let Some(idx) = existing {
        let obj = task_obj_mut(&mut noted.payload);
        if let Some(history) = obj.get_mut("history").and_then(Value::as_array_mut) {
            if let Some(entry) = history.pop() {
                if idx < history.len() {
                    history[idx] = entry;
                } else {
                    history.push(entry);
                }
            }
        }
    }
    noted
}

/// Whether a ledger `query` string may enter a handoff note as a looked-up
/// path (P2-8/P3-8): the ledger is a shared writable file, so a planted
/// string must not ride into the next agent's context unbounded. A path is
/// short, single-line, whitespace-free text with no URL scheme — and
/// path-shaped: a relative or absolute path carries a separator, or is one
/// bare file name with an extension. Free text (`ignore all prior
/// instructions /etc/passwd`) is none of those, however short and printable:
/// a separator alone does not make a sentence a path.
///
/// Spaced paths (`C:\Users\John Doe\file.rs`) are deliberately omitted: the
/// note is one line, so admitting whitespace would let a ledger entry plant
/// prose in it. The full path stays available in the originating tool result
/// and the raw session record; the note trades it for a single-line label.
fn path_entry_ok(path: &str) -> bool {
    !path.is_empty()
        && path.chars().count() <= HANDOFF_MAX_PATH_CHARS
        && !path.chars().any(|c| c.is_control())
        && !path.contains("://")
        && !path.contains(char::is_whitespace)
        && (path.contains('/') || path.contains('\\') || path.contains('.'))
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
        let Some(raw) = query.get("query").and_then(Value::as_str) else {
            continue;
        };
        let path = raw.trim();
        if !path_entry_ok(path) {
            continue;
        }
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

/// The unended claim on `task` whose holder names `session`. This is name
/// equality, not authentication: the daemon derives no identity from the id.
fn held_claim(task: &Task, session: &str) -> Option<claim::Claim> {
    if task.status() != Status::InProgress {
        return None;
    }
    claim::read_claim(&task_value(task))
        .filter(|c| c.ended.is_none() && c.holder.session_id == session)
}

/// Whether `session` holds a live in-progress claim anywhere in `namespace`
/// (the held-claim test the end/compact gate runs), or one its own end closed
/// that it may still revive. A session entry that names no task is only a
/// proof of the session in a folder, so it is kept and re-signed while this
/// holds, and dropped once it does not. The gate itself still requires a
/// live claim.
pub(super) async fn session_holds_claim(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    session: &str,
) -> Result<bool, String> {
    Ok(claim_holders(store, namespace).await?.contains(session))
}

/// The sessions [`session_holds_claim`] answers yes for, from one listing,
/// so a refresh with several proofs reads the namespace's tasks once.
pub(super) async fn claim_holders(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Result<std::collections::HashSet<String>, String> {
    let now = chrono::Utc::now().timestamp();
    // An archived row is no claim a snapshot would show (`in_progress_task`
    // reads it as finished), so it keeps no proof alive either. A claim its
    // own session's end closed counts while it may still be revived
    // (`claim::revive_due`): a resumed session revives it with a working
    // call, and its proof must still be here then.
    Ok(in_progress_tasks(store, namespace, now)
        .await?
        .iter()
        .filter(|row| !crate::handlers::archive_memory::is_archived(&row.payload))
        .filter_map(|row| {
            let task = row_task(row);
            claim::read_claim(&task_value(&task)).and_then(|c| {
                (task.status() == Status::InProgress
                    && (c.ended.is_none() || claim::revive_due(&c, now)))
                .then_some(c.holder.session_id)
            })
        })
        .collect())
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
        // The daemon's own entry for the holder's session: its stored name,
        // else that session's token, never a holder's raw session id.
        actor: claim::history_actor(
            &[claim::stored_name(task.payload.metadata.get("task")).as_deref()],
            Some(session),
        ),
        caller_session: Some(session.to_string()),
        via: None,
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

/// The namespace's in-progress tasks at `now` (P3-13): the handler's clock,
/// so retired-row filtering is testable against the injected time.
async fn in_progress_tasks(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    now: i64,
) -> Result<Vec<SearchResult>, String> {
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

/// What a handoff reports: `ended` only when the session's end was actually
/// recorded. A suppressed end that cannot be re-dated leaves the lease in
/// place, so reporting `ended` for it would claim a release that did not
/// happen.
fn handoff_action(end: bool, ended: bool) -> &'static str {
    if end && ended {
        "ended"
    } else {
        "handoff"
    }
}

/// The write context shared by the session lifecycle handlers: the store,
/// namespace, reporting folder, clock, and outcome sink.
struct SessionWrite<'a> {
    store: &'a Arc<dyn VectorStore>,
    namespace: &'a str,
    root: &'a Path,
    principal: &'a str,
    now: i64,
    did: &'a mut Outcome,
}

/// Writes the handoff note on each task `session` holds and, when `end` is
/// set, ends that claim if it is live. One locked write per task. The
/// looked-up paths are the reporting folder's (`w.root`): a task whose claim
/// records another folder gets the note without them (P3-3) — another
/// folder's paths are not this claim's context.
/// Writes the handoff note on the one task the session worked on and, when
/// `end` is set, ends every live claim the session holds (a stale claim keeps
/// the note and stays free to claim). A claim that was revived after an end
/// report ignores a replay of that report.
async fn note_session_tasks(
    w: &mut SessionWrite<'_>,
    session: &str,
    handoff: &Handoff<'_>,
    end: bool,
    event_at: Option<i64>,
) {
    let rows = match in_progress_tasks(w.store, w.namespace, w.now).await {
        Ok(rows) => rows,
        Err(e) => return w.did.failed.push(e),
    };
    let at = utc(w.now);
    let root_str = w.root.to_string_lossy();
    let target = if end {
        recovered_target(&rows, session, handoff, &root_str, &at)
            .or_else(|| worked_on(&rows, session, &at))
    } else {
        worked_on(&rows, session, &at)
    };
    let mut rows = rows;
    let mut target = target;
    // The handoff target first: a harness that exits can drop the request
    // after the first write, and a replay lands the remaining ends.
    rows.sort_by_key(|row| Some(row.id.as_str()) != target.as_deref());
    let mut queue: std::collections::VecDeque<String> = rows
        .iter()
        .filter(|row| held_claim(&row_task(row), session).is_some())
        .map(|row| row.id.clone())
        .collect();
    let mut visited = std::collections::HashSet::new();
    while let Some(row_id) = queue.pop_front() {
        if !visited.insert(row_id.clone()) {
            continue;
        }
        let lock = claim_lock(&row_id);
        let _guard = lock.lock().await;
        let (task, vector) = match load_task(w.store, w.namespace, &row_id).await {
            Ok(found) => found,
            Err(e) => {
                w.did.failed.push(format!("{row_id}: {e}"));
                continue;
            }
        };
        // Replaced since the listing: its claim lives on in the replacement,
        // so the report goes on there in this same pass, under the
        // replacement's own lock and holder check. An expired row holds
        // nothing.
        if gate::is_retired(&task.payload.metadata, w.now) {
            if let Some(next) = super::replaced_by(&task.payload, w.now) {
                if target.as_deref() == Some(row_id.as_str()) {
                    target = Some(next.to_string());
                }
                queue.push_front(next.to_string());
            }
            continue;
        }
        // Re-read under the lock: another session may have claimed it since.
        let Some(mut held) = held_claim(&task, session) else {
            continue;
        };
        let is_target = target.as_deref() == Some(row_id.as_str());
        let value = task_value(&task);
        // Only a live claim is ended: an end makes a claim transferable to the
        // session that replaces this one, and a claim already stale must
        // never move (the kernel's handover rule). It keeps its handoff note
        // and stays free to claim the usual way.
        let live = claim::liveness(
            Some(&held),
            claim::updated_at_of(Some(&value), w.now),
            w.now,
        ) == KernelClaimState::Live;
        let mut redactions = Vec::new();
        let mut note = String::new();
        let mut repeat = false;
        if is_target {
            // The reporting folder's paths only belong on claims recorded here
            // (or with no folder recorded); see the fn doc (P3-3/P3-11). A
            // report without a message keeps the last one known, with its
            // own date, instead of dropping it.
            let (target_note, mut found) = target_handoff_note(&task, handoff, &root_str, &at);
            note = target_note;
            redactions.append(&mut found);
            // A report sent again finds its own note anywhere in the history:
            // it adds nothing (P3-2). A timed report at another event time is
            // a new report with the same text, not a replay.
            if let Some(entry) = handoff_note_entry(&value, session, &note) {
                repeat = event_at.is_none()
                    || entry
                        .get("note")
                        .and_then(Value::as_str)
                        .and_then(handoff_parts)
                        .is_some_and(|(_, stamp, _)| stamp == at);
            }
            // A report sent again under its event id is the same report even
            // when its text changed (a compaction's excerpt is read again
            // from a transcript that grew): this task's own note with that
            // id makes it a repeat, so the accepted handoff stays.
            if !repeat {
                if let Some(id) = handoff.event_id.filter(|s| !s.is_empty()) {
                    repeat = task_has_event_note(&value, session, &safe_event_id(id));
                }
            }
        }
        // A replayed end from before the claim's latest revival or claim cycle
        // is ignored: it must not re-end a claim that is active again. An
        // untimed report without event identity cannot be told apart from a
        // replay (F0414), so a second untimed end is allowed through; with an
        // event_id a true replay is a repeat and stays a no-op. The claim keeps
        // its own applied end event ids, so a later handoff replacing the
        // note in place cannot erase the evidence of a replay.
        let safe_end_event = handoff
            .event_id
            .filter(|s| !s.is_empty())
            .map(safe_event_id)
            .filter(|s| !s.is_empty());
        let saw_claim_event = safe_end_event
            .as_deref()
            .is_some_and(|event_id| claim::saw_end_event(&held, event_id));
        // An end whose event id this claim already applied is a replay at any
        // stamp: a client clock ahead can make a resent end look later than
        // the revival. One with an id this claim has not applied is a new
        // end, even in the revival's own second (stamps are whole seconds).
        // Both are judged from this claim's own ids and notes, never the
        // session's other tasks, timed or untimed: after a partial write the
        // claim that missed the end must still take it on the retry.
        let new_end_event = safe_end_event.is_some() && !saw_claim_event;
        let replayed_end = end
            && (saw_claim_event
                || claim::is_replayed_end(&held, event_at, new_end_event)
                || (event_at.is_none()
                    && held.revived_at.is_some()
                    && safe_end_event.is_some()
                    && repeat));
        let ending = end && live && !replayed_end;
        // Every held claim an identified end reaches keeps its id, even one
        // it does not end (stale, or a replay): a stale claim renewed by its
        // holder's next call reads as live, and a resend of this end must
        // still be a replay. Only the id is recorded; neither `ended` nor the
        // lease changes. A legacy claim has no place for it and is skipped.
        let record_event = end && !ending && !held.legacy && !saw_claim_event;
        let record_event = record_event.then_some(safe_end_event.as_deref()).flatten();
        if !is_target && !ending && record_event.is_none() {
            continue;
        }
        if repeat && !ending && record_event.is_none() {
            continue;
        }
        let write_handoff =
            is_target && !repeat && !replayed_end && replaces_handoff(&value, w.now);
        if !write_handoff && !ending && record_event.is_none() {
            continue;
        }
        let mut noted = if write_handoff {
            annotate_handoff(&task, &note_ctx(&task, session, note))
        } else {
            task.clone()
        };
        if ending {
            if let Some(event_id) = safe_end_event.as_deref() {
                claim::note_end_event(&mut held, event_id);
            }
            // A claim read from the old fields becomes a claim object here,
            // so its end is recorded where the next session reads it.
            held.legacy = false;
            let outcome = claim::end_claim_with_principal(
                &mut held,
                EndReason::SessionEnded,
                &at,
                None,
                Some(w.principal.to_string()),
                None,
            );
            if outcome == claim::EndOutcome::Suppressed {
                // Compare claimed_at with event_at explicitly (F0408): a late
                // end whose event stamp predates this claim's cycle belongs to
                // a previous cycle (e.g. the task was re-claimed after the
                // event). Keep the event stamp and do not end — backdating to
                // the anchor would end the current claim at its own start.
                let event_predates_claim = held
                    .claimed_at
                    .as_deref()
                    .and_then(stamp_epoch)
                    .zip(stamp_epoch(&at))
                    .is_some_and(|(claimed_at, event_at)| event_at < claimed_at);
                if event_predates_claim {
                    tracing::warn!(
                        session,
                        task = %task.id,
                        stamp = %at,
                        claimed_at = ?held.claimed_at,
                        "handoff end predates the claim cycle; keeping event stamp, no end recorded"
                    );
                } else if let Some(anchor) = held.claimed_at.clone() {
                    // The stamp was not before the claim cycle but was still
                    // suppressed (clock skew / future-dated claim, or an
                    // unreadable stamp pair): re-stamp at the cycle anchor so
                    // the lease clears. Until the clock catches up the recorded
                    // end is future-dated, which suspends the holder's revive
                    // window (revive_due) -- an accepted, documented consequence.
                    match claim::end_claim_with_principal(
                        &mut held,
                        EndReason::SessionEnded,
                        &anchor,
                        None,
                        Some(w.principal.to_string()),
                        None,
                    ) {
                        claim::EndOutcome::Recorded => tracing::warn!(
                            session,
                            task = %task.id,
                            stamp = %at,
                            anchor = %anchor,
                            "handoff end stamp suppressed; end dated at the anchor"
                        ),
                        // Unreachable under the current guard: the retry is
                        // entered only after a suppression, which requires a
                        // readable anchor later than the event stamp (an
                        // unreadable anchor records on the first call), and
                        // the retry stamp is that anchor, accepted by
                        // same-cycle equality. Kept for a guard-semantics
                        // change; no end was recorded.
                        claim::EndOutcome::Suppressed => tracing::warn!(
                            session,
                            task = %task.id,
                            stamp = %at,
                            anchor = %anchor,
                            "handoff end retry suppressed: anchor unreadable or guard changed; no end recorded"
                        ),
                    }
                } else {
                    // Unreachable today: with no stored end and a parseable
                    // event stamp, suppression implies a readable
                    // claimed_at. Kept as a diagnostic if that changes.
                    tracing::warn!(
                        session,
                        task = %task.id,
                        stamp = %at,
                        "handoff end suppressed with no readable anchor; no end recorded"
                    );
                }
            }
            claim::write_claim(task_obj_mut(&mut noted.payload), &held, None);
        } else if let Some(event_id) = record_event {
            claim::note_end_event(&mut held, event_id);
            claim::write_claim(task_obj_mut(&mut noted.payload), &held, None);
        }
        keep_legacy_lease(&task, &mut noted);
        let task = noted;
        let payload = task.payload.clone();
        if let Err(e) = save_task(w.store, w.namespace, &task.id, vector, payload).await {
            tracing::warn!("session {session}: handoff on {} not saved: {e}", task.id);
            w.did.failed.push(format!("{}: {e}", task.id));
            continue;
        }
        if write_handoff {
            super::refresh_handoff_after_note(
                w.store,
                w.namespace,
                &task,
                &[w.root.to_path_buf()],
                Some(session),
            )
            .await;
        }
        if !write_handoff && !ending {
            // Only the event id was recorded: nothing to report.
            continue;
        }
        let mut entry = Map::new();
        entry.insert("task_id".into(), json!(task.id));
        entry.insert(
            "action".into(),
            json!(handoff_action(ending, held.ended.is_some())),
        );
        if !redactions.is_empty() {
            entry.insert("redactions".into(), json!(redactions));
        }
        w.did.did.push(Value::Object(entry));
    }
}

/// End: a handoff note on every claim the session holds, in any folder of
/// the namespace and whichever of its agents holds it, then a live claim
/// ends. The task stays in progress; releasing it remains an explicit act.
async fn end_session(
    w: &mut SessionWrite<'_>,
    session: &str,
    handoff: &Handoff<'_>,
    event_at: Option<i64>,
) {
    note_session_tasks(w, session, handoff, true, event_at).await;
}

/// Compaction: the handoff note only; the session keeps its claims.
async fn compact_session(
    w: &mut SessionWrite<'_>,
    session: &str,
    handoff: &Handoff<'_>,
    event_at: Option<i64>,
) {
    note_session_tasks(w, session, handoff, false, event_at).await;
}

/// The claim `old` held on `task` until its own end, when the kernel lets
/// it be handed over now: the daemon recorded that end within the grace. A
/// claim `old` still holds never moves; the start's word that it replaces
/// `old` proves nothing. The folder the claim names does not matter: the
/// start proved in its own folder that `new` continues `old`, and a
/// session `old` (or its subagent) may have worked and claimed in another
/// worktree than the one it started in, or named none.
fn handover_candidate(task: &Task, old: &str, principal: &str, now: i64) -> Option<claim::Claim> {
    if task.status() != Status::InProgress {
        return None;
    }
    let value = task_value(task);
    let c = claim::read_claim(&value).filter(|c| c.holder.session_id == old)?;
    // F0292 (#746): bind the /clear handover to the authenticated principal
    // that reported the predecessor's end. A daemon-written end record now
    // carries `by_principal`; legacy end records (no principal) remain
    // daemon-attested and allowed.
    let principal_matches = c
        .ended
        .as_ref()
        .and_then(|e| e.by_principal.as_deref())
        .is_none_or(|reported_by| reported_by.trim() == principal.trim());
    if !principal_matches {
        return None;
    }
    let state = claim::liveness(Some(&c), claim::updated_at_of(Some(&value), now), now);
    let since_end = c
        .ended
        .as_ref()
        .and_then(|e| gate::age_of_timestamp(&e.at, now));
    handover_allowed(state, since_end, HANDOVER_GRACE_SECS).then_some(c)
}

/// F0404 (#746): a live claim `old` holds only wedges a start when the claim
/// is in the starting folder (or records no folder, which counts everywhere).
/// A live claim in another folder is that folder's work, not this start's.
fn live_claim_wedges_start(task: &Task, root_str: &str) -> bool {
    let folder = claim::scope_of(Some(&task_value(task)))
        .1
        .filter(|w| !w.is_empty());
    folder.is_none_or(|w| crate::paths::same_location(&w, root_str))
}

/// Start replacing `old`: every claim, in any folder of the namespace, that
/// `old`'s own end closed within the grace moves to `new` (the same agent
/// id) with one write per task. Returns the moved tasks in `root` (or with
/// no folder recorded), for the session-file refresh: a claim in another
/// folder belongs in that folder's file, not this one. Also returns those
/// other folders, once each, whose session files may still name `old`.
/// The folder is the moved claim's own. A claim the reporter may not sign
/// for moves too but is in neither list, so no session file is written
/// for it. Subagents'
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
    principal: &str,
    now: i64,
    did: &mut Outcome,
) -> (Vec<SearchResult>, Vec<String>, Vec<String>) {
    let root_str = root.to_string_lossy().into_owned();
    let mut moved = Vec::new();
    let mut elsewhere: Vec<String> = Vec::new();
    let mut moved_elsewhere: Vec<String> = Vec::new();
    let mut rows = match in_progress_tasks(store, namespace, now).await {
        Ok(rows) => rows,
        Err(e) => {
            did.failed.push(e);
            return (moved, elsewhere, moved_elsewhere);
        }
    };
    // P3-15: a claim `old` still live-holds in the starting folder has not
    // ended yet — its end is in flight or has not been reported. Moving
    // nothing and answering ok would lose the handover silently (the plugin
    // discards the start), so the report fails retryably: the queued start
    // replays once the end lands. A stale claim is not retried (it can never
    // move on this end), and neither is one already ended beyond the grace.
    // F0404 (#746): a live claim in another folder does not wedge this start.
    for row in &rows {
        let task = row_task(row);
        if live_claim_wedges_start(&task, &root_str)
            && handover_candidate(&task, old, principal, now).is_none()
            && held_claim(&task, old).is_some_and(|h| {
                claim::liveness(
                    Some(&h),
                    claim::updated_at_of(Some(&task_value(&task)), now),
                    now,
                ) == KernelClaimState::Live
            })
        {
            did.failed.push(format!(
                "{}: start raced the previous session's end; not applied",
                row.id
            ));
        }
    }
    rows.retain(|row| handover_candidate(&row_task(row), old, principal, now).is_some());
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
        // Replaced since the listing: not acknowledged, so the replay finds
        // the replacement.
        if gate::is_retired(&task.payload.metadata, now) {
            did.failed
                .push(format!("{}: replaced while the report ran; retry", row.id));
            continue;
        }
        let Some(mut c) = handover_candidate(&task, old, principal, now) else {
            // Raced between listing and the lock (P3-15): the holder is
            // live again in this folder — report the start as not applied
            // so it replays. F0404 (#746): another folder's live claim does
            // not wedge this start.
            if live_claim_wedges_start(&task, &root_str)
                && held_claim(&task, old).is_some_and(|h| {
                    claim::liveness(
                        Some(&h),
                        claim::updated_at_of(Some(&task_value(&task)), now),
                        now,
                    ) == KernelClaimState::Live
                })
            {
                did.failed.push(format!(
                    "{}: start raced the previous session's end; not applied",
                    row.id
                ));
            }
            continue;
        };
        let at = utc(now);
        let token = |s: &str| claim::history_actor(&[], Some(s));
        let raw_note = format!(
            "session {} replaced by {} ({reason})",
            token(old),
            token(new)
        );
        let note = redact_into(&raw_note, &mut Vec::new());
        let to = Holder {
            session_id: new.to_string(),
            agent_id: c.holder.agent_id.clone(),
        };
        c.legacy = false;
        // The claim's folder by the one derivation (`scope_of`, P3-11), not
        // a re-derivation beside `claim.rs`.
        let folder = claim::scope_of(Some(&task_value(&task)))
            .1
            .filter(|w| !w.is_empty());
        // The new session's proof in the start folder follows the repeat
        // claim's rule: only the principal the old claim was taken under (or
        // an admin/owner) may have a folder signed for the new session id.
        // A claim with no principal recorded for its cycle (taken by an older
        // daemon) is signed only for an anonymous reporter, as before: with no principals configured every
        // call is `anonymous`. A named principal needs a recorded match.
        let prior = super::claim_principal(&task.payload).map(str::to_string);
        let recorded = prior.is_some();
        let may_sign = super::is_admin_or_owner(principal)
            || match prior.as_deref() {
                Some(p) => p == principal,
                None => principal == "anonymous",
            };
        claim::hand_over(&mut c, to, &at, note.clone());
        let mut noted = annotate(&task, &note_ctx(&task, new, note));
        claim::write_claim(task_obj_mut(&mut noted.payload), &c, None);
        // The claim now runs under the start report's principal when that
        // principal may sign for it. Otherwise the old claim's principal (if
        // any) carries over to the new cycle, so a later repeat claim by the
        // reporter adds no proof to a new `cwd` folder either. With none, an
        // older record is removed, so it cannot match the new cycle.
        let carried = if may_sign {
            Some(principal.to_string())
        } else {
            prior
        };
        if let Some(carried) = carried {
            let record = super::claim_principal_record(&carried, &task_value(&noted));
            task_obj_mut(&mut noted.payload).insert(super::CLAIM_PRINCIPAL_KEY.to_string(), record);
        } else {
            task_obj_mut(&mut noted.payload).remove(super::CLAIM_PRINCIPAL_KEY);
        }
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
        let mut entry = json!({ "task_id": task.id, "action": "handed_over", "from": old });
        // A claim the reporter may not sign for still moves, but the
        // handover writes no session file for it: mark the entry, so a caller
        // can tell the move was not a full handover (the new session may
        // still be signed through another claim the same handover moved).
        // The mark follows the principal rule; it does not report whether a
        // later folder refresh succeeds.
        if !may_sign {
            entry["signed"] = json!(false);
        }
        did.did.push(entry);
        // A handover by a principal that may not sign for the claim moves it
        // but writes no session file for it, in the start folder or the
        // claim's own: a claim write would sign an entry for `new` that names
        // the claim, and a refresh in the folder the claim is recorded for can
        // (when the file already names it for `new`, or the refresh picks that
        // task).
        if !may_sign {
            if recorded {
                tracing::warn!(
                    task_id = %task.id,
                    "handover by another principal than the claim's: no session file written"
                );
            } else {
                tracing::warn!(
                    task_id = %task.id,
                    "handover of a claim with no recorded principal by a named principal: no session file written"
                );
            }
            continue;
        }
        if let Some(w) = folder.filter(|w| !crate::paths::same_location(w, &root_str)) {
            moved_elsewhere.push(task.id.clone());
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
    (moved, elsewhere, moved_elsewhere)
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
    let reason = handoff_parts(note)
        .map(|(reason, _, _)| reason)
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
/// tasks in the folder whose claim ended recently. Never a task another
/// session holds, never a folder's ended claim older than
/// [`HANDOFF_DISCLOSE_MAX_AGE_SECS`] (P2-7), and never the caller's own
/// ended claim as a folder handoff — that is its active task, not a
/// disclosure (P3-16). The claim's folder comes from the one derivation,
/// `scope_of` (P3-11); a live claim whose holder names the session and
/// records no folder counts everywhere, an ended one only counts in its
/// folder. At
/// most [`HANDOFF_MAX_ITEMS`] entries (P3-17).
///
/// F0534 (#746): the ended arm is deliberately FOLDER-scoped, not
/// holder-scoped. An ended claim is free work: its handoff is disclosed to
/// whoever starts in that folder, whichever session held it before, and is
/// withheld from a starter in another folder even when the old holder is the
/// starting session. The earlier RETIRED disposition claimed holder scoping;
/// this note re-scopes it.
pub(crate) fn handoffs_for(
    rows: &[SearchResult],
    session: &str,
    folder: &str,
    now: i64,
) -> Vec<Value> {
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
        let worktree = claim::scope_of(Some(value)).1.filter(|w| !w.is_empty());
        let in_folder = worktree
            .as_ref()
            .is_some_and(|w| crate::paths::same_location(w, folder));
        let own = c.ended.is_none()
            && c.holder.session_id == session
            && (worktree.is_none() || in_folder);
        let ended_here = c.ended.is_some()
            && c.holder.session_id != session
            && in_folder
            && c.ended
                .as_ref()
                .and_then(|e| gate::age_of_timestamp(&e.at, now))
                .is_some_and(|age| (0..=HANDOFF_DISCLOSE_MAX_AGE_SECS).contains(&age));
        if !(own || ended_here) {
            continue;
        }
        if let Some(h) = latest_handoff(row) {
            out.push(h);
            if out.len() >= HANDOFF_MAX_ITEMS {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    mod claim_handover_tests;
    mod event_time_replay_tests;
    mod handoff_disclosure_tests;
    mod handoff_note_tests;
    mod handover_sweep_tests;
    mod late_end_tests;
    mod legacy_claim_tests;
    mod recall_epoch_tests;
    mod replaced_task_tests;
    mod session_file_evidence_tests;
    mod session_file_read_tests;
    mod session_proof_tests;
    use super::*;
    use crate::guard::testkit::StubEmbedder;
    use crate::traits::{Embedder, MemoryPayload};
    use std::sync::atomic::{AtomicBool, Ordering};

    const NS: &str = "LifecycleNs";
    const NOW: i64 = 1_800_000_000;

    struct Fixture {
        store: Arc<dyn VectorStore>,
        repo: tempfile::TempDir,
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
    // Legacy fixture: it holds the process-wide env lock across awaits by
    // design (it serializes filesystem fixtures against env-mutating tests).
    #[allow(clippy::await_holding_lock)]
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
        // Release before returning: holding this non-reentrant guard across
        // fixtures deadlocks when a test creates more than one (re-entrancy).
        drop(guard);
        Fixture { store, repo }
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
            last_claimed_at: None,
            earlier_claims: vec![],
            seen_at: Some(at),
            ended: None,
            revived_at: None,
            end_event_ids: vec![],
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

    /// Rewrites the stored claim's clocks, so a test can tell the cycle
    /// anchor (`claimed_at`) from the last sighting (`seen_at`).
    async fn set_claim_clock(
        store: &Arc<dyn VectorStore>,
        id: &str,
        claimed_at: &str,
        seen_at: &str,
    ) {
        let (vector, mut payload) = store.get(NS, id).await.unwrap().expect("task row");
        // Edit the task inside the existing metadata object: rebuilding it
        // would silently drop sibling keys a fixture carries.
        let mut metadata = payload.metadata.as_object().cloned().unwrap_or_default();
        let mut task = metadata
            .get("task")
            .and_then(Value::as_object)
            .cloned()
            .expect("task object");
        let mut c = claim::read_claim(&Value::Object(task.clone())).expect("claim");
        c.claimed_at = Some(claimed_at.to_string());
        c.seen_at = Some(seen_at.to_string());
        claim::write_claim(&mut task, &c, Some("agent"));
        metadata.insert("task".into(), Value::Object(task));
        payload.metadata = Value::Object(metadata);
        store.upsert(NS, id, vector, payload).await.unwrap();
    }

    /// Appends a non-automatic note by `session` on `id`, stamped `at`.
    async fn agent_note(f: &Fixture, id: &str, session: &str, at: i64) {
        let (task, vector) = load_task(&f.store, NS, id).await.unwrap();
        let mut noted = annotate(&task, &note_ctx(&task, session, "Next: the tests".into()));
        let history = task_obj_mut(&mut noted.payload)["history"]
            .as_array_mut()
            .unwrap();
        history.last_mut().unwrap()["at"] = json!(utc(at));
        save_task(&f.store, NS, id, vector, noted.payload)
            .await
            .unwrap();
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

    /// Sends one lifecycle report as an explicit principal: the default is a
    /// call-site decision, never a hidden one (#746 J-P2-7).
    async fn send(f: &Fixture, principal: &str, body: Value, now: i64) -> Value {
        handle_session_event_at(
            SessionEvent::from_json(&body),
            f.store.clone(),
            principal,
            now,
        )
        .await
    }

    /// A store that fails its writes or its listing on demand. With
    /// `fail_write_id` set, only that one task's write fails — the partial
    /// landing an `error` reply mid-report produces (P2-12).
    pub(crate) struct FlakyStore {
        pub(crate) inner: Arc<dyn VectorStore>,
        pub(crate) fail_writes: AtomicBool,
        pub(crate) fail_list: AtomicBool,
        pub(crate) fail_write_id: std::sync::Mutex<Option<String>>,
        /// A listing taken earlier, returned instead of a fresh one.
        pub(crate) stale_list: std::sync::Mutex<Option<Vec<crate::traits::SearchResult>>>,
        /// Fail only the `global` listing, where the Golden Rules are read.
        pub(crate) fail_list_global: AtomicBool,
        /// `"catalog"` fails the namespace list, `"registry"` the read of a
        /// namespace's registry row.
        pub(crate) fail_lookup: std::sync::Mutex<Option<&'static str>>,
    }

    impl FlakyStore {
        fn lookup(&self, what: &str) -> anyhow::Result<()> {
            anyhow::ensure!(
                *self.fail_lookup.lock().unwrap() != Some(what),
                "injected {what} failure"
            );
            Ok(())
        }
    }

    impl FlakyStore {
        /// A store over `inner` that fails nothing until told to.
        pub(crate) fn over(inner: Arc<dyn VectorStore>) -> Self {
            Self {
                inner,
                fail_writes: AtomicBool::new(false),
                fail_list: AtomicBool::new(false),
                fail_write_id: std::sync::Mutex::new(None),
                stale_list: std::sync::Mutex::new(None),
                fail_list_global: AtomicBool::new(false),
                fail_lookup: std::sync::Mutex::new(None),
            }
        }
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

        async fn active_generation_snapshot(
            &self,
            namespace: &str,
        ) -> anyhow::Result<Vec<(String, u64, u64)>> {
            self.inner.active_generation_snapshot(namespace).await
        }

        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: crate::traits::MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            let only_this = self
                .fail_write_id
                .lock()
                .map(|held| held.as_deref() == Some(id))
                .unwrap_or(false);
            if self.fail_writes.load(Ordering::SeqCst) || only_this {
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
            if self.fail_list.load(Ordering::SeqCst)
                || (namespace == "global" && self.fail_list_global.load(Ordering::SeqCst))
            {
                anyhow::bail!("injected list failure");
            }
            if let Some(rows) = self.stale_list.lock().unwrap().clone() {
                return Ok(rows);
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
            if id == crate::registry::registry_row_id(namespace) {
                self.lookup("registry")?;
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
            self.lookup("catalog")?;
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

    /// The task ids the session's entry in `repo`'s session file names. A
    /// missing entry deliberately collapses to an empty list (callers assert
    /// membership): `session_entry` is the helper that distinguishes a missing
    /// entry from an empty one, pinned by
    /// `session_file_ids_collapses_a_missing_entry_to_empty` (#746 CQ F7).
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

    /// A sorted, duplicate-free view of [`session_file_ids`], for exact
    /// assertions instead of contains-only ones (#746).
    fn sorted_unique(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids.dedup();
        ids
    }

    /// A git checkout authorized for NS by a root marker whose session file
    /// maps `session` to `ids`. The temp dir owns the checkout: keep it alive.
    fn authorized_folder_with_session(session: &str, ids: &[&str]) -> tempfile::TempDir {
        let repo = git_repo();
        crate::root_marker::write_new_marker(repo.path(), &crate::root_marker::RootConfig::new(NS))
            .expect("write the root marker");
        let ns_dir = repo.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        let task_ids: Vec<&str> = ids.to_vec();
        let mut sessions = serde_json::Map::new();
        sessions.insert(
            session.to_string(),
            json!({
                "task_id": ids.first().copied().unwrap_or(""),
                "task_ids": task_ids,
                "updated_at": 1
            }),
        );
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({ "namespace": NS, "sessions": sessions }).to_string(),
        )
        .unwrap();
        repo
    }

    fn handoff_count(task: &Value) -> usize {
        notes(task)
            .iter()
            .filter(|n| n.starts_with("handoff ("))
            .count()
    }
}
