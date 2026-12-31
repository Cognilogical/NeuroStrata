//! What the daemon has already delivered to each session, per context epoch.
//!
//! In memory only: losing it on restart only means sending again.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// How a session (re)started. `Resume` keeps the agent's context, so it keeps
/// the epoch and the delivered set; the others empty the context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochStart {
    Startup,
    Clear,
    Compact,
    Resume,
}

impl EpochStart {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "startup" => Some(Self::Startup),
            "clear" => Some(Self::Clear),
            "compact" => Some(Self::Compact),
            "resume" => Some(Self::Resume),
            _ => None,
        }
    }
}

/// Outcome of [`DeliveredLedger::record`] and
/// [`DeliveredLedger::record_with_generation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum RecordOutcome {
    /// Keys were recorded for the scope/request.
    Recorded,
    /// The planned epoch no longer matches the scope's current epoch.
    StaleEpoch,
    /// A wildcard recovery landed after the reply began planning.
    StaleGeneration,
    /// The request was already given up by its caller.
    GivenUp,
}

impl RecordOutcome {
    pub fn is_recorded(self) -> bool {
        matches!(self, Self::Recorded)
    }
}

/// One delivery scope. A subagent (`agent_id` set) has its own context, so it
/// is its own scope. A session id is trusted only within one identity: the
/// same id sent by another principal is another scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionScope {
    /// Private, so only [`SessionScope::new`] sets it, from the request.
    principal: Option<String>,
    pub namespace: String,
    pub session_id: String,
    pub agent_id: Option<String>,
}

impl SessionScope {
    /// Case variants of a namespace share one scope, so a lifecycle report
    /// resets what a file touch recorded however each resolved the name.
    /// The principal is the one the current request runs as, `None` outside
    /// a request, so every caller gets it without passing it.
    pub fn new(namespace: &str, session_id: &str, agent_id: Option<&str>) -> Self {
        Self {
            principal: crate::server::request_principal(),
            namespace: namespace.to_lowercase(),
            session_id: session_id.to_string(),
            agent_id: agent_id.map(String::from),
        }
    }
}

/// `"{id}#{first 32 hex chars of sha256(content)}"`: the content revision.
pub fn delivery_key(id: &str, content: &str) -> String {
    let digest = hex::encode(Sha256::digest(content.as_bytes()));
    format!("{id}#{}", &digest[..32])
}

/// One item the planner may show once per context epoch.
#[derive(Clone)]
pub struct DeliveryItem {
    pub id: String,
    pub content: String,
}

/// Random access to ranked rows a reply may deliver, without materializing
/// them all: a caller can map a store row to its displayed id and decorated
/// content only when the planner examines it.
pub trait DeliveryItems {
    fn len(&self) -> usize;
    fn item(&self, index: usize) -> DeliveryItem;
}

impl DeliveryItems for [DeliveryItem] {
    fn len(&self) -> usize {
        <[DeliveryItem]>::len(self)
    }

    fn item(&self, index: usize) -> DeliveryItem {
        self[index].clone()
    }
}

impl DeliveryItems for Vec<DeliveryItem> {
    fn len(&self) -> usize {
        <[DeliveryItem]>::len(self)
    }

    fn item(&self, index: usize) -> DeliveryItem {
        self[index].clone()
    }
}

/// The result of planning once-only delivery.
pub struct OnceOnlyPlan<'a> {
    pub show: Vec<&'a DeliveryItem>,
    pub omitted: Vec<&'a DeliveryItem>,
    pub keys: Vec<String>,
}

/// Index-based result for callers that need stable positions into an
/// original row list (e.g. snapshot rows where two rows may share an id).
pub struct OnceOnlyPlanIndexed {
    pub show: Vec<usize>,
    pub omitted: Vec<usize>,
    pub keys: Vec<String>,
}

/// The planned reply scope and give-back bookkeeping for a context reply.
#[derive(Debug)]
pub struct ReplyContext {
    pub scope: SessionScope,
    pub epoch: u64,
    /// The scope's wildcard-recovery generation when this reply was opened:
    /// [`DeliveredLedger::record_with_generation`] refuses the record if a
    /// `forget_request: "*"` landed while the reply was being planned.
    pub generation: u64,
    pub request: Option<String>,
    pub pending: bool,
    /// The session had ended when this reply was opened: leave nothing out
    /// and record nothing, even if a resume lands before the reply is done.
    /// Only [`DeliveredLedger::open_reporting`] opens such a reply.
    pub ended: bool,
}

/// Plans which items to show once per context epoch.
///
/// Pure: no ledger writes. Preserves input order, dedupes by id, and
/// backfills delivered rows from later unseen rows up to `limit`.
/// `scope: None` is stateless (no ledger reads, no omitted/keys).
pub fn plan_once<'a>(
    ledger: &DeliveredLedger,
    scope: Option<&SessionScope>,
    items: &'a [DeliveryItem],
    limit: usize,
) -> OnceOnlyPlan<'a> {
    let mut show: Vec<&'a DeliveryItem> = Vec::new();
    let mut omitted: Vec<&'a DeliveryItem> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for item in items {
        if show.len() >= limit {
            break;
        }
        if !seen_ids.insert(item.id.clone()) {
            continue;
        }
        if let Some(scope) = scope {
            let key = delivery_key(&item.id, &item.content);
            if ledger.is_delivered(scope, &key) {
                omitted.push(item);
                continue;
            }
            keys.push(key);
            show.push(item);
        } else {
            show.push(item);
        }
    }

    OnceOnlyPlan {
        show,
        omitted,
        keys,
    }
}

/// Index-based planning for callers that render by position.
///
/// A scoped plan reads every row, not just the first `limit`: a delivered row
/// ranked past the fill point is still named in `omitted` so the caller can
/// keep it out of the domain strap and name it in `Already delivered`.
pub fn plan_once_indexed<S: DeliveryItems + ?Sized>(
    ledger: &DeliveredLedger,
    scope: Option<&SessionScope>,
    items: &S,
    limit: usize,
) -> OnceOnlyPlanIndexed {
    let mut show: Vec<usize> = Vec::new();
    let mut omitted: Vec<usize> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut shown_ids: HashSet<String> = HashSet::new();
    let mut omitted_ids: HashSet<String> = HashSet::new();

    for index in 0..items.len() {
        let item = items.item(index);
        let Some(scope) = scope else {
            // Stateless: the first `limit` unique ids, in rank order.
            if shown_ids.contains(&item.id) {
                continue;
            }
            if show.len() >= limit {
                break;
            }
            shown_ids.insert(item.id.clone());
            show.push(index);
            continue;
        };
        let key = delivery_key(&item.id, &item.content);
        let already = ledger.suppresses_delivery(scope, &key);
        if !already && show.len() < limit && !shown_ids.contains(&item.id) {
            shown_ids.insert(item.id.clone());
            keys.push(key);
            show.push(index);
        } else if (already || shown_ids.contains(&item.id)) && omitted_ids.insert(item.id.clone()) {
            omitted.push(index);
        }
        // Past the limit and not delivered: skip (never shown, never omitted).
    }

    OnceOnlyPlanIndexed {
        show,
        omitted,
        keys,
    }
}

/// How long an unsettled pending request keeps its record before expiring:
/// a call the guard may still deny never becomes delivered by waiting. Once
/// this passes without [`DeliveredLedger::settle`] or a give-back, the
/// request is dropped and its keys are released to be sent again, so a
/// crashed caller cannot lose them.
pub const SETTLE_AFTER: Duration = Duration::from_secs(60);

/// How long a caller can still give a request back; a give-back that waited
/// for the daemon to return is retried within it.
pub const REQUEST_RETENTION: Duration = Duration::from_secs(60 * 60);

/// At most this many requests per scope are kept for a give-back, oldest
/// dropped first. This cap is part of the give-back guarantee, not just a
/// memory bound: a scope that issues more than this many requests inside
/// [`REQUEST_RETENTION`] can evict one that is still within it. Far more than
/// a session makes within the retention.
const MAX_REQUESTS: usize = 4096;

/// A request a caller named: what it recorded, or that the caller gave up
/// on it before it finished.
enum Request {
    /// Its keys, and whether it is still pending (its caller may yet give
    /// it back because the guard denied the call).
    Recorded(Vec<String>, bool),
    GivenUp,
}

/// One kept request: what it recorded, when it was last written, and the
/// insertion order that breaks an eviction tie between equal `at` stamps.
struct RequestRecord {
    what: Request,
    at: Instant,
    serial: u64,
}

#[derive(Default)]
struct ScopeState {
    epoch: u64,
    /// Bumped by wildcard recovery (`forget_all`), which keeps the epoch but
    /// invalidates every reply that was already being planned: its record
    /// must not re-add keys the recovery just released.
    forget_generation: u64,
    /// Each delivered key with the requests that recorded it; `None` is a
    /// record with no request, settled at once.
    delivered: HashMap<String, HashSet<Option<String>>>,
    requests: HashMap<String, RequestRecord>,
    /// Monotonic insertion order for `requests`, so eviction never depends
    /// on HashMap order when two requests share a timestamp.
    request_serial: u64,
    last_used: Option<Instant>,
    /// A lifecycle report named this session, so the daemon hears when its
    /// context is emptied. Kept across epochs, dropped with the scope and
    /// when the session ends.
    reported: bool,
    /// An end stopped suppression until the next lifecycle report. The
    /// delivered set stays, so a resume takes the session up where it was.
    ended: bool,
    /// An end was reported while the ledger did not hold this session, as
    /// after a daemon restart. Apart from `ended`, because file touch still
    /// tracks such a session: only [`DeliveredLedger::open_reporting`] reads it.
    ended_unknown: bool,
    /// The event ids of the last ends that [`DeliveredLedger::end_session_once`]
    /// applied, newest first. Kept across epochs, so a resume keeps them.
    past_ends: Vec<String>,
}

impl ScopeState {
    fn remember(&mut self, request: &str, what: Request, max_requests: usize) {
        self.request_serial += 1;
        self.requests.insert(
            request.to_string(),
            RequestRecord {
                what,
                at: Instant::now(),
                serial: self.request_serial,
            },
        );
        // Oldest first by insertion order, never the request just written:
        // an equal timestamp must not let the new record evict itself.
        while self.requests.len() > max_requests {
            let Some(oldest) = self
                .requests
                .iter()
                .filter(|(name, _)| name.as_str() != request)
                .min_by_key(|(_, record)| record.serial)
                .map(|(r, _)| r.clone())
            else {
                break;
            };
            self.drop_request(&oldest);
        }
    }

    /// Drops a request past retention, expiry, or eviction: a settled
    /// request's record stays delivered, while a still-pending one is taken
    /// back rather than turned into a settled `None` holder it can never
    /// give back (#702): the key is sent again, as every other bound in this
    /// design fails. An unsettled pending request never counts as delivered
    /// (#666 V9), so a crashed caller leaves its keys available to resend.
    fn drop_request(&mut self, request: &str) {
        let Some(record) = self.requests.remove(request) else {
            return;
        };
        let Request::Recorded(keys, pending) = record.what else {
            return;
        };
        let held = Some(request.to_string());
        // Removal is deferred through `emptied`: the key cannot be removed
        // while `self.delivered` is borrowed for its holders.
        let mut emptied = Vec::new();
        for k in keys {
            let Some(holders) = self.delivered.get_mut(&k) else {
                continue;
            };
            if !holders.remove(&held) {
                continue;
            }
            if pending {
                if holders.is_empty() {
                    emptied.push(k);
                }
            } else {
                holders.insert(None);
            }
        }
        for k in emptied {
            self.delivered.remove(&k);
        }
    }

    /// Takes back what `request` recorded; another request's record of the
    /// same key stays.
    fn give_back(&mut self, request: &str, keys: &[String]) {
        let held = Some(request.to_string());
        for k in keys {
            if let Some(holders) = self.delivered.get_mut(k) {
                holders.remove(&held);
                if holders.is_empty() {
                    self.delivered.remove(k);
                }
            }
        }
    }

    fn prune_requests(&mut self, retention: Duration, settle: Duration) {
        let expired: Vec<String> = self
            .requests
            .iter()
            .filter(|(_, record)| {
                record.at.elapsed() > retention
                    || matches!(record.what, Request::Recorded(_, true))
                        && record.at.elapsed() >= settle
            })
            .map(|(r, _)| r.clone())
            .collect();
        for r in expired {
            self.drop_request(&r);
        }
    }

    fn is_delivered(&self, key: &str) -> bool {
        self.delivered.get(key).is_some_and(|holders| {
            holders.iter().any(|h| match h {
                None => true,
                Some(r) => match self.requests.get(r) {
                    Some(RequestRecord {
                        what: Request::Recorded(_, pending),
                        ..
                    }) => !pending,
                    _ => true,
                },
            })
        })
    }

    /// Empties the context: a late give-back from the old epoch must not
    /// take back what a new-epoch request delivered. Give-ups are also
    /// cleared: they belong to the old epoch and must not poison a reused
    /// request id in the new one (F0376/V14).
    fn reset(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.delivered.clear();
        self.requests.clear();
    }
}

struct Inner {
    max_sessions: usize,
    max_requests: usize,
    idle: Duration,
    settle: Duration,
    retention: Duration,
    /// The last epoch any scope opened: epochs are never reused, so a reply
    /// planned in an evicted scope's epoch records nothing in a new one.
    last_epoch: u64,
    scopes: HashMap<SessionScope, ScopeState>,
    /// Least recently used first.
    order: VecDeque<SessionScope>,
}

impl Inner {
    /// See [`DeliveredLedger::settle`].
    fn settle(&mut self, scope: &SessionScope, request: &str) {
        if let Some(state) = self.scopes.get_mut(scope) {
            if let Some(record) = state.requests.get_mut(request) {
                if let Request::Recorded(_, pending) = &mut record.what {
                    *pending = false;
                }
            }
        }
    }

    /// See [`DeliveredLedger::forget_all`].
    fn forget_all(&mut self, scope: &SessionScope) {
        if let Some(state) = self.scopes.get_mut(scope) {
            state.delivered.clear();
            // A given-up request has delivered nothing; its mark stays, so
            // that request still records nothing if it arrives late.
            state
                .requests
                .retain(|_, record| matches!(record.what, Request::GivenUp));
            state.forget_generation = state.forget_generation.wrapping_add(1);
        }
    }

    /// See [`DeliveredLedger::forget_request`].
    fn forget_request(&mut self, scope: &SessionScope, request: &str) {
        let max_requests = self.max_requests;
        let state = self.touch(scope);
        let held = state
            .requests
            .get(request)
            .and_then(|record| match &record.what {
                Request::Recorded(keys, _) => Some(keys.clone()),
                Request::GivenUp => None,
            });
        match held {
            Some(keys) => {
                state.give_back(request, &keys);
                state.remember(request, Request::GivenUp, max_requests);
            }
            None if state.requests.contains_key(request) => {}
            None => state.remember(request, Request::GivenUp, max_requests),
        }
    }

    /// Marks `scope` most recently used, evicting the oldest scopes past the
    /// cap when it is new, and returns its state.
    fn touch(&mut self, scope: &SessionScope) -> &mut ScopeState {
        if self.scopes.contains_key(scope) {
            if let Some(pos) = self.order.iter().position(|s| s == scope) {
                self.order.remove(pos);
            }
        } else {
            while self.scopes.len() >= self.max_sessions.max(1) {
                match self.order.pop_front() {
                    Some(old) => {
                        self.scopes.remove(&old);
                    }
                    None => break,
                }
            }
        }
        self.order.push_back(scope.clone());
        let (retention, settle) = (self.retention, self.settle);
        let state = self.scopes.entry(scope.clone()).or_default();
        state.last_used = Some(Instant::now());
        state.prune_requests(retention, settle);
        state
    }

    /// Drops the scopes not used for `idle`.
    fn prune(&mut self) {
        let idle = self.idle;
        let expired = |s: &ScopeState| s.last_used.is_some_and(|t| t.elapsed() > idle);
        self.scopes.retain(|_, s| !expired(s));
        let scopes = &self.scopes;
        self.order.retain(|s| scopes.contains_key(s));
    }

    fn next_epoch(&mut self) -> u64 {
        self.last_epoch += 1;
        self.last_epoch
    }

    /// See [`DeliveredLedger::begin_epoch`].
    fn begin(&mut self, scope: &SessionScope, start: EpochStart) -> u64 {
        let opened = self.touch(scope).epoch;
        if start != EpochStart::Resume || opened == 0 {
            let epoch = self.next_epoch();
            self.touch(scope).reset(epoch);
        }
        self.touch(scope).epoch
    }

    /// See [`DeliveredLedger::open_touch`].
    fn open_touch(
        &mut self,
        scope: &SessionScope,
        given_back: &[&str],
        settled: &[&str],
        open: bool,
    ) -> Option<(u64, u64)> {
        for request in settled {
            self.settle(scope, request);
        }
        let epoch = open.then(|| self.begin(scope, EpochStart::Resume));
        for request in given_back {
            if *request == "*" {
                self.forget_all(scope);
            } else {
                self.forget_request(scope, request);
            }
        }
        epoch.map(|epoch| {
            let generation = self.scopes.get(scope).map_or(0, |s| s.forget_generation);
            (epoch, generation)
        })
    }

    /// Whether an end closed this context: its own, or for a subagent its
    /// parent session's, since a subagent first seen after the end has no
    /// scope that the end could reach.
    fn has_ended(&self, scope: &SessionScope) -> bool {
        let ended = |s: &SessionScope| {
            self.scopes
                .get(s)
                .is_some_and(|state| state.ended || state.ended_unknown)
        };
        ended(scope)
            || scope.agent_id.is_some()
                && ended(&SessionScope {
                    agent_id: None,
                    ..scope.clone()
                })
    }

    /// Closes the current epoch without emptying the context. The advanced
    /// epoch makes a reply leased before End stale; the delivered set and
    /// request bookkeeping remain available to a later Resume.
    fn end(&mut self, scope: &SessionScope) {
        // Still only a mark from an earlier end: a repeated end is one too.
        let unknown = self
            .scopes
            .get(scope)
            .is_none_or(|s| s.ended_unknown && s.epoch == 0 && s.requests.is_empty());
        if unknown {
            self.touch(scope).ended_unknown = true;
            return;
        }
        let epoch = self.next_epoch();
        if let Some(state) = self.scopes.get_mut(scope) {
            state.epoch = epoch;
            state.reported = false;
            state.ended = true;
        }
    }

    /// The other scopes a lifecycle report for `scope` reaches. A report
    /// names no agent, so it reaches its principal's subagents. A client may
    /// name its principal on only one route, so an emptied or ended context
    /// also reaches across, among this namespace and session id's existing
    /// scopes: a named report reaches the base principal's, and a base report
    /// (a header naming the base counts as base) every named principal's,
    /// subagents included; two named principals do not.
    fn session_scopes(&self, scope: &SessionScope, emptied: bool) -> Vec<SessionScope> {
        let base = Some(crate::rebac::current_authenticated_principal());
        self.scopes
            .keys()
            .filter(|s| {
                s.namespace == scope.namespace
                    && s.session_id == scope.session_id
                    && if s.principal == scope.principal {
                        s.agent_id.is_some()
                    } else {
                        emptied && (s.principal == base || scope.principal == base)
                    }
            })
            .cloned()
            .collect()
    }
}

/// The checked arguments of a call that names a session.
struct ReplyCall {
    session: String,
    agent: Option<String>,
    request: Option<String>,
    pending: bool,
}

impl ReplyCall {
    /// `None` with `stateless: true` or without a session id.
    fn parse(args: &serde_json::Value) -> Result<Option<Self>, String> {
        use crate::task::{arg_str, caller_session_id};
        let pending = args.get("pending").and_then(serde_json::Value::as_bool) == Some(true);
        let request = arg_str(args, "request_id")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if pending && request.is_none() {
            return Err(
                "pending requires request_id: a pending touch holds its memories back, and only a request id lets them be settled or given back"
                    .to_string(),
            );
        }
        if let Some(agent) = args.get("agent_id") {
            if !agent.is_null() && !agent.is_string() {
                return Err(
                    "agent_id must be a string: a subagent's id names its own context".to_string(),
                );
            }
        }
        if args.get("stateless").and_then(serde_json::Value::as_bool) == Some(true) {
            return Ok(None);
        }
        Ok(
            caller_session_id(arg_str(args, "session_id")).map(|session| Self {
                session,
                agent: caller_session_id(arg_str(args, "agent_id")),
                request,
                pending,
            }),
        )
    }
}

/// The request ids in `settled` or `forget_request`: a bare string or an
/// array. A string settled silently doing nothing would leave a pending
/// request held until it expires.
fn control_ids(args: &serde_json::Value, key: &str) -> Vec<String> {
    let ids: Vec<&str> = match args.get(key) {
        Some(serde_json::Value::String(r)) => vec![r],
        Some(serde_json::Value::Array(rs)) => {
            rs.iter().filter_map(serde_json::Value::as_str).collect()
        }
        _ => Vec::new(),
    };
    ids.into_iter()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
        .collect()
}

/// How many session scopes the daemon's ledger keeps; the least recently
/// used is evicted past it.
pub const MAX_SESSIONS: usize = 512;

/// A session scope not used for this long is dropped when the ledger is
/// next used, so its memories are sent again.
pub const SESSION_IDLE_EXPIRY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone)]
pub struct DeliveredLedger {
    inner: Arc<Mutex<Inner>>,
    reply_turn: Arc<Mutex<()>>,
}

impl Default for DeliveredLedger {
    /// The daemon's ledger: at most [`MAX_SESSIONS`] scopes.
    fn default() -> Self {
        Self::new(MAX_SESSIONS)
    }
}

impl DeliveredLedger {
    pub fn new(max_sessions: usize) -> Self {
        Self::with_timing(
            max_sessions,
            SESSION_IDLE_EXPIRY,
            SETTLE_AFTER,
            REQUEST_RETENTION,
        )
    }

    fn with_timing(
        max_sessions: usize,
        idle: Duration,
        settle: Duration,
        retention: Duration,
    ) -> Self {
        Self::configured(max_sessions, MAX_REQUESTS, idle, settle, retention)
    }

    /// The full knobs, so a test can cross the request cap with a handful of
    /// records instead of `MAX_REQUESTS`.
    fn configured(
        max_sessions: usize,
        max_requests: usize,
        idle: Duration,
        settle: Duration,
        retention: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                max_sessions,
                max_requests,
                idle,
                settle,
                retention,
                last_epoch: 0,
                scopes: HashMap::new(),
                order: VecDeque::new(),
            })),
            reply_turn: Arc::default(),
        }
    }

    #[cfg(test)]
    fn with_idle(max_sessions: usize, idle: Duration) -> Self {
        Self::with_timing(max_sessions, idle, SETTLE_AFTER, REQUEST_RETENTION)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.prune();
        inner
    }

    /// Held by a reply from looking up what its scope holds until it has
    /// recorded what it sends, so two calls at once do not both send it.
    pub(crate) fn reply_turn(&self) -> std::sync::MutexGuard<'_, ()> {
        self.reply_turn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Startup, Clear and Compact open a new epoch and empty the set;
    /// Resume keeps both, except that a scope's first call opens one.
    /// Epochs are unique across the ledger. Returns the epoch.
    #[cfg(test)]
    pub fn begin_epoch(&self, scope: &SessionScope, start: EpochStart) -> u64 {
        self.lock().begin(scope, start)
    }

    /// A file touch's controls and its open, under one lock: the
    /// settlements first, before opening prunes a pending record past its
    /// settle window (a scope with no epoch has nothing to settle); then,
    /// when `open`, the epoch (kept, or the session's first opened); then
    /// the give-backs (`"*"` forgets everything), after the reset that
    /// opens a first epoch so it cannot wipe them; then the scope's
    /// wildcard generation. Another call's `forget_request: "*"` can then
    /// land only before all of it or after the generation is read, where it
    /// refuses the touch's record; the touch's own `"*"` is already counted.
    pub fn open_touch(
        &self,
        scope: &SessionScope,
        given_back: &[&str],
        settled: &[&str],
        open: bool,
    ) -> Option<(u64, u64)> {
        self.lock().open_touch(scope, given_back, settled, open)
    }

    /// [`Self::begin_epoch`] for `scope` and every other scope of its
    /// session (its subagents): a lifecycle report names no agent, and a
    /// subagent context reset in step costs only a second copy. Only a
    /// lifecycle report calls it: it marks the session as reported, which
    /// [`Self::open_reply`] asks for.
    ///
    /// A client may name its principal on only one of its two routes; the
    /// other then runs as the base principal. So an emptied context also
    /// resets the same session id across those two. A named report resets the
    /// base's scopes. A base report resets every named principal's existing
    /// scopes, because it does not say which name its client uses on the
    /// other route. That can only send memories again. Two named principals
    /// never reset each other, and no other principal's session becomes
    /// reported.
    pub fn begin_session_epoch(&self, scope: &SessionScope, start: EpochStart) -> u64 {
        let emptied = start != EpochStart::Resume;
        let mut inner = self.lock();
        // Resume keeps delivered sets and revives only the reporting
        // principal's subagents. The mixed-header client's other route stays
        // ended until it reports Resume itself.
        for s in inner.session_scopes(scope, emptied) {
            if let Some(state) = inner.scopes.get_mut(&s) {
                state.ended = false;
                state.ended_unknown = false;
            }
        }
        for s in inner.session_scopes(scope, emptied) {
            inner.begin(&s, start);
        }
        let epoch = inner.begin(scope, start);
        let state = inner.touch(scope);
        state.ended = false;
        state.ended_unknown = false;
        state.reported = true;
        epoch
    }

    /// The session ended: until its next start, compaction or resume report,
    /// [`Self::open_reply`] leaves nothing out for it. A later session that
    /// passes this id by mistake (a handoff note named it) then still gets
    /// everything. End advances each reached epoch without clearing its set or
    /// request bookkeeping, so a resumed session keeps what it held and a
    /// reply leased before End records nothing. It reaches the same scopes
    /// as an emptied context: a named end reaches the base principal's
    /// existing scopes, and a base end every named principal's, subagents
    /// included. A session the ledger does not hold gets only a mark, which
    /// [`Self::open_reporting`] reads and no other caller sees.
    ///
    /// `event_id` names the report. One that was already applied here does
    /// nothing: a copy that arrives after a resume must not end the resumed
    /// session.
    pub fn end_session_once(&self, scope: &SessionScope, event_id: Option<&str>) {
        let mut inner = self.lock();
        let past = inner.scopes.get(scope).map(|s| s.past_ends.as_slice());
        if event_id.is_some_and(|id| past.unwrap_or_default().iter().any(|past| past == id)) {
            return;
        }
        for s in inner.session_scopes(scope, true) {
            inner.end(&s);
        }
        inner.end(scope);
        if let (Some(id), Some(state)) = (event_id, inner.scopes.get_mut(scope)) {
            state.past_ends.insert(0, id.to_owned());
            state
                .past_ends
                .truncate(crate::task::claim::END_EVENT_IDS_MAX);
        }
    }

    #[cfg(test)]
    pub fn end_session(&self, scope: &SessionScope) {
        self.end_session_once(scope, None);
    }

    /// The scope a tool reply is planned in, and its epoch, from the call's
    /// `session_id`. `None` without a session id, with `stateless: true`,
    /// for a subagent (`agent_id`), or when no lifecycle report has named
    /// the session or it has ended: the reply then leaves nothing out and records nothing.
    /// Lifecycle reports name no agent, so a subagent's own compaction can
    /// go unheard.
    /// Call it when the request begins and pass the epoch and generation to
    /// [`Self::record_with_generation`]:
    /// a clear or compact in between then records nothing.
    pub fn open_reply(
        &self,
        args: &serde_json::Value,
        namespace: &str,
    ) -> Result<Option<ReplyContext>, String> {
        self.open(args, namespace, false)
    }

    /// [`Self::open_reply`] where `forget_request: "*"` is file touch's
    /// wildcard recovery ([`Self::forget_all`]), not a literal request id.
    /// The `golden_rules` trigger opens its replies this way.
    pub fn open_reply_wildcard(
        &self,
        args: &serde_json::Value,
        namespace: &str,
    ) -> Result<Option<ReplyContext>, String> {
        self.open(args, namespace, true)
    }

    /// [`Self::open_reply_wildcard`] for a caller that promises to report its
    /// context's clears and compactions, so no lifecycle report has to come
    /// first: a subagent gets its own scope, and a session unknown after a
    /// daemon restart its first epoch. `None` only with `stateless: true` or
    /// without a session id. An ended session is opened too, for its give-backs
    /// and settlements, with [`ReplyContext::ended`] set under the same lock.
    pub fn open_reporting(
        &self,
        args: &serde_json::Value,
        namespace: &str,
    ) -> Result<Option<ReplyContext>, String> {
        let Some(call) = ReplyCall::parse(args)? else {
            return Ok(None);
        };
        let scope = SessionScope::new(namespace, &call.session, call.agent.as_deref());
        let given_back = control_ids(args, "forget_request");
        let settled = control_ids(args, "settled");
        let given_back: Vec<&str> = given_back.iter().map(String::as_str).collect();
        let settled: Vec<&str> = settled.iter().map(String::as_str).collect();
        let mut inner = self.lock();
        // Read first: opening a new scope can evict the parent's.
        let ended = inner.has_ended(&scope);
        Ok(inner
            .open_touch(&scope, &given_back, &settled, true)
            .map(|(epoch, generation)| ReplyContext {
                scope,
                epoch,
                generation,
                request: call.request,
                pending: call.pending,
                ended,
            }))
    }

    fn open(
        &self,
        args: &serde_json::Value,
        namespace: &str,
        wildcard: bool,
    ) -> Result<Option<ReplyContext>, String> {
        let Some(call) = ReplyCall::parse(args)? else {
            return Ok(None);
        };
        if call.agent.is_some() {
            return Ok(None);
        }
        let scope = SessionScope::new(namespace, &call.session, None);
        // One lock for the check, the epoch, the give-backs, the
        // settlements and the generation: a clear between the check and the
        // epoch would hand this reply the new context's epoch (#758), and a
        // compaction or another call's wildcard between the epoch and the
        // give-backs or the generation would let them reach the new context
        // or let this reply adopt that wildcard.
        let (epoch, generation) = {
            let mut inner = self.lock();
            if !inner.scopes.get(&scope).is_some_and(|s| s.reported) {
                return Ok(None);
            }
            let epoch = inner.begin(&scope, EpochStart::Resume);
            for r in control_ids(args, "forget_request") {
                if wildcard && r == "*" {
                    inner.forget_all(&scope);
                } else {
                    inner.forget_request(&scope, &r);
                }
            }
            for r in control_ids(args, "settled") {
                inner.settle(&scope, &r);
            }
            let generation = inner.scopes.get(&scope).map_or(0, |s| s.forget_generation);
            (epoch, generation)
        };
        Ok(Some(ReplyContext {
            scope,
            epoch,
            generation,
            request: call.request,
            pending: call.pending,
            // An end clears `reported`, which this path asks for.
            ended: false,
        }))
    }

    pub fn epoch(&self, scope: &SessionScope) -> u64 {
        self.lock().scopes.get(scope).map_or(0, |s| s.epoch)
    }

    /// The scope's wildcard-recovery generation: a reply captures it before
    /// planning and passes it to [`Self::record_with_generation`], so a
    /// `forget_all` that lands while it is in flight refuses its record.
    #[cfg(test)]
    pub fn forget_generation(&self, scope: &SessionScope) -> u64 {
        self.lock()
            .scopes
            .get(scope)
            .map_or(0, |s| s.forget_generation)
    }

    /// Whether `key` went out to this scope's context and counts now: a
    /// settled request's keys, or a pending one past its settle window (the
    /// ledger drops it on the next use). A pending request inside the window
    /// does not count, though its caller can still give it back for
    /// [`REQUEST_RETENTION`]: the give-back window is separate.
    pub fn is_delivered(&self, scope: &SessionScope, key: &str) -> bool {
        self.lock()
            .scopes
            .get(scope)
            .is_some_and(|s| s.is_delivered(key))
    }

    /// Whether `key` is on record in any state, a pending request included.
    pub fn is_recorded(&self, scope: &SessionScope, key: &str) -> bool {
        let inner = self.lock();
        let state = inner.scopes.get(scope);
        state.is_some_and(|s| s.delivered.contains_key(key))
    }

    /// Whether an active session already holds `key`, so a file touch should
    /// leave it out. An ended session keeps its set for a resume but
    /// suppresses nothing until a lifecycle report revives it.
    pub fn suppresses_delivery(&self, scope: &SessionScope, key: &str) -> bool {
        self.lock()
            .scopes
            .get(scope)
            .is_some_and(|s| !s.ended && s.is_delivered(key))
    }

    /// Forgets superseded deliveries: for each id in `current`, removes every
    /// delivered key of that id that is not one of its current text and
    /// metadata keys, so a rule changed back to an earlier version is sent
    /// again. That also removes keys other tools made from the current
    /// version in another form, such as a text shown without its banner; a
    /// removed key can only cause a second copy. Requests keep their own key
    /// lists: a late give-back, settlement or expiry skips a removed key.
    /// Does nothing once the scope left `epoch`, the one `current` was read
    /// in: the new context may hold a newer text.
    pub fn drop_older_versions<K: AsRef<[String]>>(
        &self,
        scope: &SessionScope,
        epoch: u64,
        current: &HashMap<String, K>,
    ) {
        let mut inner = self.lock();
        let state = inner.scopes.get_mut(scope);
        if let Some(state) = state.filter(|s| s.epoch == epoch) {
            // An id may itself hold a '#'; the hash after the last one never does.
            state.delivered.retain(|key, _| {
                key.rsplit_once('#')
                    .and_then(|(id, _)| current.get(id))
                    .is_none_or(|keep| keep.as_ref().contains(key))
            });
        }
    }

    #[cfg(test)]
    pub fn mark_delivered(&self, scope: &SessionScope, keys: &[String]) {
        let _ = self.record(scope, None, None, false, keys);
    }

    /// The guard allowed a pending request: its keys now count.
    #[cfg(test)]
    pub fn settle(&self, scope: &SessionScope, request: &str) {
        self.lock().settle(scope, request);
    }

    /// Records `keys` as sent.
    ///
    /// Returns [`RecordOutcome::Recorded`] when the keys are recorded.
    /// Returns [`RecordOutcome::StaleEpoch`] when `epoch` does not match the
    /// scope's current epoch (a clear/compact/end happened after planning): the
    /// new context never got these keys, so the caller must restore what it
    /// left out. Returns [`RecordOutcome::GivenUp`] when the request was
    /// already given up: the request is forgotten and nothing is recorded.
    /// Returns [`RecordOutcome::StaleGeneration`] when a wildcard recovery
    /// landed after planning began.
    ///
    /// A `pending` request (the guard may still deny the call) never counts as
    /// delivered until [`Self::settle`]; if settlement does not arrive within
    /// [`SETTLE_AFTER`], the request expires and its keys are resent.
    #[cfg(test)]
    pub fn record(
        &self,
        scope: &SessionScope,
        epoch: Option<u64>,
        request: Option<&str>,
        pending: bool,
        keys: &[String],
    ) -> RecordOutcome {
        self.record_with_generation(scope, epoch, None, request, pending, keys)
    }

    /// Like `record` for a reply that began planning at `generation`: a
    /// wildcard recovery (`forget_request: "*"`) that landed in between
    /// refuses the record ([`RecordOutcome::StaleGeneration`]), so the late
    /// reply cannot suppress keys the recovery released.
    pub fn record_with_generation(
        &self,
        scope: &SessionScope,
        epoch: Option<u64>,
        generation: Option<u64>,
        request: Option<&str>,
        pending: bool,
        keys: &[String],
    ) -> RecordOutcome {
        let mut inner = self.lock();
        let max_requests = inner.max_requests;
        let state = inner.touch(scope);
        if epoch.is_some_and(|e| e != state.epoch) {
            return RecordOutcome::StaleEpoch;
        }
        if generation.is_some_and(|g| g != state.forget_generation) {
            return RecordOutcome::StaleGeneration;
        }
        if let Some(request) = request {
            match state.requests.get(request).map(|record| &record.what) {
                Some(Request::GivenUp) => {
                    state.requests.remove(request);
                    return RecordOutcome::GivenUp;
                }
                // A replayed request id: its earlier record is taken back
                // first, so one give-back covers it.
                Some(Request::Recorded(old, _)) => {
                    let old = old.clone();
                    state.give_back(request, &old);
                }
                None => {}
            }
            state.remember(
                request,
                Request::Recorded(keys.to_vec(), pending),
                max_requests,
            );
        }
        let holder = request.map(String::from);
        for k in keys {
            state
                .delivered
                .entry(k.clone())
                .or_default()
                .insert(holder.clone());
        }
        RecordOutcome::Recorded
    }

    /// Forget everything recorded for this scope in its current epoch (the
    /// `forget_request: "*"` recovery path when a caller lost a request id):
    /// the next touch sends its memories again. Keeps the epoch and lifecycle
    /// state.
    #[cfg(test)]
    pub fn forget_all(&self, scope: &SessionScope) {
        self.lock().forget_all(scope);
    }

    /// The caller gave up waiting for `request`, or the agent never got its
    /// reply (the guard denied the call): forget what it recorded, or, when
    /// it has not finished yet, make it record nothing.
    #[cfg(test)]
    pub fn forget_request(&self, scope: &SessionScope, request: &str) {
        self.lock().forget_request(scope, request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(session: &str, agent: Option<&str>) -> SessionScope {
        SessionScope::new("ns", session, agent)
    }

    fn keys(k: &str) -> Vec<String> {
        vec![k.to_string()]
    }

    #[test]
    fn startup_clear_compact_start_a_new_epoch_and_resume_keeps_it() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        assert_eq!(l.begin_epoch(&s, EpochStart::Startup), 1);
        l.mark_delivered(&s, &keys("m1#a"));
        assert_eq!(l.begin_epoch(&s, EpochStart::Resume), 1);
        assert!(l.is_delivered(&s, "m1#a"));
        assert_eq!(l.begin_epoch(&s, EpochStart::Clear), 2);
        assert!(!l.is_delivered(&s, "m1#a"));
        assert_eq!(l.begin_epoch(&s, EpochStart::Compact), 3);
        assert_eq!(l.epoch(&s), 3);
        assert_eq!(EpochStart::parse("compact"), Some(EpochStart::Compact));
        assert_eq!(EpochStart::parse("resume"), Some(EpochStart::Resume));
        assert_eq!(EpochStart::parse("nope"), None);
    }

    /// F0375: parse is case/whitespace tolerant.
    #[test]
    fn epoch_start_parse_is_case_and_whitespace_tolerant() {
        assert_eq!(EpochStart::parse("Clear"), Some(EpochStart::Clear));
        assert_eq!(EpochStart::parse(" compact "), Some(EpochStart::Compact));
        assert_eq!(EpochStart::parse("RESUME"), Some(EpochStart::Resume));
        assert_eq!(EpochStart::parse("startup"), Some(EpochStart::Startup));
    }

    #[test]
    fn a_reply_planned_before_a_clear_records_nothing_in_the_new_epoch() {
        let (l, s) = (settled_at_once(), scope("s1", None));
        // A scope's first call opens epoch 1 even as a resume.
        let planned = l.begin_epoch(&s, EpochStart::Resume);
        assert_eq!(planned, 1);
        let _ = l.record(&s, Some(1), Some("r1"), false, &keys("m1#a"));
        assert_eq!(l.begin_epoch(&s, EpochStart::Clear), 2);
        let _ = l.record(&s, Some(planned), None, false, &keys("m1#a"));
        assert!(!l.is_delivered(&s, "m1#a"));
        let _ = l.record(&s, Some(2), None, false, &keys("m1#a"));
        assert!(l.is_delivered(&s, "m1#a"));
        l.forget_request(&s, "r1");
        assert!(l.is_delivered(&s, "m1#a"), "an old-epoch give-back");
    }

    #[test]
    fn marked_key_is_delivered_until_the_next_epoch() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        l.begin_epoch(&s, EpochStart::Startup);
        assert!(!l.is_delivered(&s, "m1#a"));
        l.mark_delivered(&s, &keys("m1#a"));
        assert!(l.is_delivered(&s, "m1#a"));
        l.begin_epoch(&s, EpochStart::Clear);
        assert!(!l.is_delivered(&s, "m1#a"));
    }

    #[test]
    fn changed_content_is_a_new_revision() {
        assert_ne!(delivery_key("m1", "a"), delivery_key("m1", "b"));
        assert_eq!(delivery_key("m1", "a"), delivery_key("m1", "a"));
        let k = delivery_key("m1", "a");
        assert!(k.starts_with("m1#"));
        // F0389: 32 hex chars (128 bits) to avoid truncation collisions.
        assert_eq!(k.len(), "m1#".len() + 32);
        let suffix = k.strip_prefix("m1#").unwrap();
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn subagent_scope_is_separate() {
        let l = DeliveredLedger::new(8);
        l.mark_delivered(&scope("s1", None), &keys("m1#a"));
        assert!(!l.is_delivered(&scope("s1", Some("a1")), "m1#a"));
    }

    #[test]
    fn two_sessions_do_not_share_a_set() {
        let l = DeliveredLedger::new(8);
        l.mark_delivered(&scope("s1", None), &keys("m1#a"));
        assert!(!l.is_delivered(&scope("s2", None), "m1#a"));
    }

    /// Two principals that send one session id hold separate sets, and one's
    /// clear leaves the other's session and subagents alone.
    #[test]
    fn one_session_id_under_two_principals_is_two_scopes() {
        use crate::server::as_principal;
        let _base = crate::test_support::base_principal("admin");
        let l = DeliveredLedger::new(8);
        let of = |who: &str, agent: Option<&str>| as_principal(who, || scope("s1", agent));
        let opens = |who: &str| {
            let args = serde_json::json!({"session_id": "s1"});
            as_principal(who, || l.open_reply(&args, "ns"))
        };
        l.begin_session_epoch(&of("alice", None), EpochStart::Startup);
        assert!(
            opens("bob").unwrap().is_none(),
            "only alice's start was reported"
        );
        let opened = opens("alice").unwrap().expect("alice's start was reported");
        assert_eq!(opened.scope, of("alice", None));

        l.begin_session_epoch(&of("bob", None), EpochStart::Startup);
        l.mark_delivered(&of("bob", None), &keys("m1#a"));
        assert!(!l.is_delivered(&of("alice", None), "m1#a"));

        for agent in [None, Some("a1")] {
            l.mark_delivered(&of("alice", agent), &keys("m1#a"));
        }
        l.begin_session_epoch(&of("bob", None), EpochStart::Clear);
        l.end_session(&of("bob", None));
        for agent in [None, Some("a1")] {
            assert!(l.is_delivered(&of("alice", agent), "m1#a"), "{agent:?}");
        }
        assert!(opens("alice").unwrap().is_some());
    }

    /// One client can reach the ledger as the base principal on one route
    /// and as a named one on the other: an emptied context resets both, a
    /// resume neither, and only the reporting principal becomes reported.
    #[test]
    fn an_emptied_context_resets_the_session_across_the_base_principal() {
        use crate::server::as_principal;
        let _base = crate::test_support::base_principal("admin");
        let of = |who: &str, agent: Option<&str>| as_principal(who, || scope("s1", agent));
        for (reports, calls) in [("admin", "alice"), ("alice", "admin")] {
            let l = DeliveredLedger::new(8);
            let other = as_principal(calls, || scope("s2", None));
            let epoch = l.begin_epoch(&of(calls, None), EpochStart::Resume);
            for s in [of(calls, None), of(calls, Some("a1")), other.clone()] {
                l.mark_delivered(&s, &keys("m1#a"));
            }
            l.forget_request(&of(calls, None), "r1");
            l.begin_session_epoch(&of(reports, None), EpochStart::Resume);
            assert!(l.is_delivered(&of(calls, None), "m1#a"), "a resume");

            l.begin_session_epoch(&of(reports, None), EpochStart::Clear);
            for agent in [None, Some("a1")] {
                assert!(!l.is_delivered(&of(calls, agent), "m1#a"), "{agent:?}");
            }
            assert!(l.is_delivered(&other, "m1#a"), "another session");
            let args = serde_json::json!({"session_id": "s1"});
            let opened = as_principal(calls, || l.open_reply(&args, "ns").unwrap());
            assert!(opened.is_none(), "{calls} was never reported");

            // A reply planned before the clear still records nothing. The
            // give-up belonged to the old epoch and is gone with it, so a
            // reused request id records normally in the new one (F0376/V14).
            let _ = l.record(&of(calls, None), Some(epoch), None, false, &keys("m1#a"));
            assert!(
                !l.is_delivered(&of(calls, None), "m1#a"),
                "a reply planned before the clear records nothing"
            );
            let _ = l.record(&of(calls, None), None, Some("r1"), false, &keys("m1#a"));
            assert!(
                l.is_delivered(&of(calls, None), "m1#a"),
                "the old epoch's give-up does not poison the reused id"
            );
        }
    }

    /// Start, Clear and Compact still reach the mixed-header pair; only
    /// Resume is principal-local after this remediation.
    #[test]
    fn start_clear_and_compact_keep_their_cross_route_reach() {
        use crate::server::as_principal;
        let _base = crate::test_support::base_principal("admin");
        let of = |who: &str, agent: Option<&str>| as_principal(who, || scope("s1", agent));
        for start in [EpochStart::Startup, EpochStart::Clear, EpochStart::Compact] {
            for reports in ["admin", "alice"] {
                let l = DeliveredLedger::new(8);
                for who in ["admin", "alice", "bob"] {
                    l.begin_session_epoch(&of(who, None), EpochStart::Startup);
                    for agent in [None, Some("a1")] {
                        l.begin_epoch(&of(who, agent), EpochStart::Resume);
                        l.mark_delivered(&of(who, agent), &keys("m1#a"));
                    }
                }
                l.begin_session_epoch(&of(reports, None), start);
                for who in ["admin", "alice"] {
                    for agent in [None, Some("a1")] {
                        assert!(
                            !l.is_delivered(&of(who, agent), "m1#a"),
                            "{start:?} from {reports} resets {who} {agent:?}"
                        );
                    }
                }
                for agent in [None, Some("a1")] {
                    assert_eq!(
                        l.is_delivered(&of("bob", agent), "m1#a"),
                        reports != "admin",
                        "{start:?} from {reports}: a base report reaches every name"
                    );
                }
            }
        }
    }

    /// A base report does not say which name its client uses on the other
    /// route, so its clear resets the id for every named principal. Within
    /// one principal a resume keeps the session and its subagents, and a
    /// clear resets both.
    #[test]
    fn a_base_clear_resets_every_named_principal() {
        use crate::server::as_principal;
        let _base = crate::test_support::base_principal("admin");
        let l = DeliveredLedger::new(8);
        let of = |who: &str, agent: Option<&str>| as_principal(who, || scope("s1", agent));
        let all = ["admin", "alice", "bob"].map(|who| [of(who, None), of(who, Some("a1"))]);
        for s in all.iter().flatten() {
            l.begin_epoch(s, EpochStart::Resume);
            l.mark_delivered(s, &keys("m1#a"));
        }
        l.begin_session_epoch(&of("admin", None), EpochStart::Resume);
        for s in all.iter().flatten() {
            assert!(l.is_delivered(s, "m1#a"), "a resume keeps {s:?}");
        }
        l.begin_session_epoch(&of("admin", None), EpochStart::Clear);
        for s in all.iter().flatten() {
            assert!(!l.is_delivered(s, "m1#a"), "a clear resets {s:?}");
        }
    }

    /// An end report stops suppression across the same mixed-header pair as
    /// a clear, including same-principal subagents, but one named principal
    /// never ends another named principal.
    #[test]
    fn an_end_reaches_the_other_route_without_crossing_named_principals() {
        use crate::server::as_principal;
        let _base = crate::test_support::base_principal("admin");
        let l = DeliveredLedger::new(8);
        let of = |who: &str, agent: Option<&str>| as_principal(who, || scope("s1", agent));
        let opens = |who: &str| {
            let args = serde_json::json!({"session_id": "s1"});
            as_principal(who, || l.open_reply(&args, "ns").unwrap())
        };
        for who in ["admin", "alice", "bob"] {
            l.begin_session_epoch(&of(who, None), EpochStart::Startup);
        }
        for who in ["admin", "alice", "bob"] {
            for agent in [None, Some("a1")] {
                l.begin_epoch(&of(who, agent), EpochStart::Resume);
                l.mark_delivered(&of(who, agent), &keys("m1#a"));
            }
        }
        l.end_session(&of("alice", None));
        assert!(opens("alice").is_none(), "the reporting session ended");
        assert!(opens("admin").is_none(), "the headerless route ended");
        assert!(opens("bob").is_some(), "another named principal stays live");
        for who in ["alice", "admin"] {
            for agent in [None, Some("a1")] {
                assert!(
                    l.is_delivered(&of(who, agent), "m1#a"),
                    "end keeps {who} {agent:?}"
                );
                assert!(
                    !l.suppresses_delivery(&of(who, agent), "m1#a"),
                    "{who} {agent:?} ended"
                );
            }
        }
        for agent in [None, Some("a1")] {
            assert!(
                l.suppresses_delivery(&of("bob", agent), "m1#a"),
                "bob {agent:?} stays live"
            );
        }

        l.begin_session_epoch(&of("alice", None), EpochStart::Resume);
        for agent in [None, Some("a1")] {
            assert!(
                l.suppresses_delivery(&of("alice", agent), "m1#a"),
                "resume revives the reporting principal {agent:?}"
            );
            assert!(
                !l.suppresses_delivery(&of("admin", agent), "m1#a"),
                "the headerless route stays ended {agent:?}"
            );
        }
        assert!(opens("alice").is_some(), "alice resumed");
        assert!(opens("admin").is_none(), "admin stayed ended");

        l.begin_session_epoch(&of("admin", None), EpochStart::Resume);
        for agent in [None, Some("a1")] {
            assert!(
                l.suppresses_delivery(&of("admin", agent), "m1#a"),
                "the headerless route resumes separately {agent:?}"
            );
        }

        for who in ["admin", "alice", "bob"] {
            l.begin_session_epoch(&of(who, None), EpochStart::Startup);
        }
        for who in ["admin", "alice", "bob"] {
            for agent in [None, Some("a1")] {
                l.begin_epoch(&of(who, agent), EpochStart::Resume);
                l.mark_delivered(&of(who, agent), &keys("m1#a"));
            }
        }
        l.end_session(&of("admin", None));
        for who in ["admin", "alice", "bob"] {
            assert!(opens(who).is_none(), "a base end reaches {who}");
            for agent in [None, Some("a1")] {
                assert!(
                    l.is_delivered(&of(who, agent), "m1#a"),
                    "base end keeps {who} {agent:?}"
                );
                assert!(
                    !l.suppresses_delivery(&of(who, agent), "m1#a"),
                    "base end stops {who} {agent:?}"
                );
            }
        }
    }

    /// End closes the current delivery epoch on every scope it reaches, but
    /// keeps the delivered sets for the resumed context. A reply leased before
    /// that transition must not record into the resumed epoch.
    #[test]
    fn an_end_advances_reached_epochs_without_clearing_delivered_sets() {
        use crate::server::as_principal;
        let _base = crate::test_support::base_principal("admin");
        let l = DeliveredLedger::new(8);
        let of = |who: &str, agent: Option<&str>| as_principal(who, || scope("s1", agent));
        let reached = [
            of("admin", None),
            of("admin", Some("a1")),
            of("alice", None),
            of("alice", Some("a1")),
        ]
        .map(|s| {
            let epoch = l.begin_epoch(&s, EpochStart::Startup);
            l.mark_delivered(&s, &keys("m1#a"));
            (s, epoch)
        });
        let other = [of("bob", None), of("bob", Some("a1"))].map(|s| {
            let epoch = l.begin_epoch(&s, EpochStart::Startup);
            l.mark_delivered(&s, &keys("m1#a"));
            (s, epoch)
        });

        l.end_session(&of("alice", None));

        for (s, before) in reached {
            assert!(l.epoch(&s) > before, "end advances {s:?}");
            assert!(l.is_delivered(&s, "m1#a"), "end keeps {s:?}");
            assert!(!l.suppresses_delivery(&s, "m1#a"), "{s:?} ended");
        }
        for (s, before) in other {
            assert_eq!(l.epoch(&s), before, "another principal stays {s:?}");
            assert!(l.suppresses_delivery(&s, "m1#a"), "{s:?} stays live");
        }
    }

    /// F0376/V14: a give-up (GivenUp) must not survive an epoch reset and
    /// poison a reused request id in the new context.
    #[test]
    fn give_up_does_not_poison_a_reused_request_id_after_reset() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e1 = l.begin_session_epoch(&s, EpochStart::Startup);
        l.forget_request(&s, "req-1");
        // Clear starts a new epoch; the old give-up belongs to the old context.
        let e2 = l.begin_session_epoch(&s, EpochStart::Clear);
        assert!(e2 > e1);
        // Same request id in the new epoch must be recordable (old GivenUp cleared).
        let recorded = l.record(&s, None, Some("req-1"), false, &keys("m1#a"));
        assert_eq!(
            recorded,
            RecordOutcome::Recorded,
            "reused request id must record in the new epoch"
        );
        assert!(l.is_delivered(&s, "m1#a"));
        // Suppression follows normal delivery rules (reported session).
        let _ = e2;
    }

    #[test]
    fn record_reports_stale_epoch_and_given_up_separately() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e1 = l.begin_session_epoch(&s, EpochStart::Startup);
        // stale epoch refusal
        l.begin_session_epoch(&s, EpochStart::Clear);
        let stale = l.record(&s, Some(e1), Some("r1"), false, &keys("m1#a"));
        assert_eq!(stale, RecordOutcome::StaleEpoch);
        assert!(!l.is_delivered(&s, "m1#a"));

        // given-up request refusal (in current epoch)
        l.forget_request(&s, "r2");
        let given_up = l.record(&s, None, Some("r2"), false, &keys("m2#b"));
        assert_eq!(given_up, RecordOutcome::GivenUp);
        assert!(!l.is_delivered(&s, "m2#b"));

        // normal record
        let ok = l.record(&s, None, Some("r3"), false, &keys("m3#c"));
        assert_eq!(ok, RecordOutcome::Recorded);
        assert!(l.is_delivered(&s, "m3#c"));
    }

    #[test]
    fn a_reply_leased_before_end_records_nothing_after_resume() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        l.begin_session_epoch(&s, EpochStart::Startup);
        l.mark_delivered(&s, &keys("m1#a"));
        let lease = l
            .open_reply(&serde_json::json!({"session_id":"s1"}), "ns")
            .unwrap()
            .expect("lease");

        l.end_session(&s);
        assert!(!l.suppresses_delivery(&s, "m1#a"), "end stops suppression");
        l.begin_session_epoch(&s, EpochStart::Resume);
        assert!(l.suppresses_delivery(&s, "m1#a"), "resume keeps the set");

        let _ = l.record(&s, Some(lease.epoch), Some("stale"), false, &keys("m2#b"));
        assert!(!l.is_delivered(&s, "m2#b"), "pre-end reply is stale");
        assert!(
            !l.suppresses_delivery(&s, "m2#b"),
            "stale reply records nothing"
        );
    }

    #[test]
    fn open_reply_needs_a_reported_main_session() {
        let l = DeliveredLedger::new(2);
        let open = |args: serde_json::Value| l.open_reply(&args, "ns").unwrap();
        // A file touch or a snapshot opens a scope but reports nothing.
        l.begin_epoch(&scope("s1", None), EpochStart::Resume);
        assert!(open(serde_json::json!({"session_id": "s1"})).is_none());
        l.begin_session_epoch(&scope("s1", None), EpochStart::Resume);
        for args in [
            serde_json::json!({}),
            serde_json::json!({"session_id": "  "}),
            serde_json::json!({"session_id": "s1", "stateless": true}),
            serde_json::json!({"session_id": "s1", "agent_id": "a1"}),
        ] {
            assert!(open(args).is_none());
        }
        let lease = open(serde_json::json!({"session_id": " s1 "})).unwrap();
        assert_eq!(&lease.scope, &scope("s1", None));
        assert_eq!(lease.epoch, 1);
        // A clear keeps the report; an evicted scope loses it.
        l.begin_epoch(&lease.scope, EpochStart::Clear);
        assert!(open(serde_json::json!({"session_id": "s1"})).is_some());
        l.begin_epoch(&scope("s2", None), EpochStart::Resume);
        l.begin_epoch(&scope("s3", None), EpochStart::Resume);
        assert!(open(serde_json::json!({"session_id": "s1"})).is_none());
    }

    #[test]
    fn open_reply_pending_without_request_id_is_refused() {
        let l = DeliveredLedger::new(2);
        let s = scope("s1", None);
        l.begin_session_epoch(&s, EpochStart::Resume);
        let err = l
            .open_reply(&serde_json::json!({"session_id":"s1","pending":true}), "ns")
            .unwrap_err();
        assert!(err.contains("pending requires request_id"));
    }

    #[test]
    fn open_reply_applies_forget_and_settle_before_planning() {
        let l = DeliveredLedger::new(8);
        let sc = scope("s1", None);
        l.begin_session_epoch(&sc, EpochStart::Resume);
        let _ = l.record(&sc, Some(l.epoch(&sc)), Some("r1"), true, &keys("m1#a"));
        assert!(!l.is_delivered(&sc, "m1#a")); // pending
        let lease = l
            .open_reply(
                &serde_json::json!({"session_id":"s1","settled":["r1"]}),
                "ns",
            )
            .unwrap()
            .expect("lease");
        assert!(l.is_delivered(&sc, "m1#a"));
        let _ = l.record(&sc, Some(lease.epoch), Some("r2"), false, &keys("m2#b"));
        let lease2 = l
            .open_reply(
                &serde_json::json!({"session_id":"s1","forget_request":"r2"}),
                "ns",
            )
            .unwrap()
            .expect("lease");
        assert!(!l.is_delivered(&sc, "m2#b"));
        let _ = lease2;
    }

    #[test]
    fn ledger_is_empty_after_restart_and_sends_again() {
        let s = scope("s1", None);
        DeliveredLedger::new(8).mark_delivered(&s, &keys("m1#a"));
        assert!(!DeliveredLedger::new(8).is_delivered(&s, "m1#a"));
    }

    #[test]
    fn a_request_given_up_before_it_finished_records_nothing() {
        let (l, s) = (settled_at_once(), scope("s1", None));
        l.forget_request(&s, "req-1");
        let _ = l.record(&s, None, Some("req-1"), false, &keys("m1#a"));
        assert!(!l.is_delivered(&s, "m1#a"));
        // Another request still records.
        let _ = l.record(&s, None, Some("req-2"), false, &keys("m1#a"));
        assert!(l.is_delivered(&s, "m1#a"));
    }

    /// A ledger whose settled requests count at once and whose pending ones
    /// expire immediately.
    fn settled_at_once() -> DeliveredLedger {
        DeliveredLedger::with_timing(8, SESSION_IDLE_EXPIRY, Duration::ZERO, REQUEST_RETENTION)
    }

    #[test]
    fn a_request_given_up_after_it_finished_sends_its_keys_again() {
        let (l, s) = (settled_at_once(), scope("s1", None));
        let _ = l.record(&s, None, Some("req-1"), false, &keys("m1#a"));
        let _ = l.record(&s, None, Some("req-2"), false, &keys("m2#b"));
        l.forget_request(&s, "req-1");
        assert!(!l.is_delivered(&s, "m1#a"));
        assert!(l.is_delivered(&s, "m2#b"));
    }

    #[test]
    fn oldest_session_is_evicted_past_the_cap() {
        let l = DeliveredLedger::new(2);
        let (a, b, c) = (scope("a", None), scope("b", None), scope("c", None));
        l.mark_delivered(&a, &keys("k"));
        l.mark_delivered(&b, &keys("k"));
        l.mark_delivered(&c, &keys("k"));
        assert!(!l.is_delivered(&a, "k"));
        assert!(l.is_delivered(&b, "k"));
        assert!(l.is_delivered(&c, "k"));
    }

    #[test]
    fn a_scope_idle_past_the_expiry_reads_as_nothing_delivered() {
        let ledger = DeliveredLedger::with_idle(8, Duration::from_millis(1));
        let s = scope("s1", None);
        ledger.mark_delivered(&s, &keys("k1"));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!ledger.is_delivered(&s, "k1"));
        assert_eq!(ledger.epoch(&s), 0);
    }

    /// A pending request (the guard may deny it) does not keep another
    /// request from sending the same rule; one give-back then leaves the
    /// other request's record in place.
    #[test]
    fn a_pending_request_does_not_suppress_another() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("edit"), true, &keys("r#a"));
        assert!(!l.is_delivered(&s, "r#a"), "an edit the guard may deny");
        let _ = l.record(&s, Some(e), Some("read"), false, &keys("r#a"));
        assert!(l.is_delivered(&s, "r#a"), "a read counts at once");
        l.forget_request(&s, "edit");
        assert!(l.is_delivered(&s, "r#a"), "the read still holds it");
        let settled =
            DeliveredLedger::with_timing(8, SESSION_IDLE_EXPIRY, SETTLE_AFTER, REQUEST_RETENTION);
        let e = settled.begin_epoch(&s, EpochStart::Startup);
        let _ = settled.record(&s, Some(e), Some("edit"), true, &keys("r#a"));
        let _ = settled.record(&s, Some(e), Some("read"), true, &keys("r#a"));
        settled.forget_request(&s, "edit");
        assert!(
            !settled.is_delivered(&s, "r#a"),
            "the read is still pending"
        );
        settled.settle(&s, "read");
        assert!(settled.is_delivered(&s, "r#a"), "the read still holds it");
        settled.forget_request(&s, "read");
        assert!(!settled.is_delivered(&s, "r#a"));
    }

    /// Many later requests do not push a request out of reach of its
    /// give-back.
    #[test]
    fn a_give_back_finds_its_request_after_many_others() {
        let (l, s) = (settled_at_once(), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("lost"), false, &keys("r#a"));
        for n in 0..100 {
            let _ = l.record(&s, Some(e), Some(&format!("r{n}")), false, &keys("x#b"));
        }
        l.forget_request(&s, "lost");
        assert!(!l.is_delivered(&s, "r#a"));
    }

    /// A request past retention is dropped, and what it recorded stays.
    #[test]
    fn a_request_past_retention_keeps_its_record() {
        let l = DeliveredLedger::with_timing(
            8,
            SESSION_IDLE_EXPIRY,
            Duration::ZERO,
            Duration::from_millis(1),
        );
        let s = scope("s1", None);
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("old"), false, &keys("r#a"));
        std::thread::sleep(Duration::from_millis(20));
        let _ = l.record(&s, Some(e), Some("new"), false, &keys("x#b"));
        assert!(l.is_delivered(&s, "r#a"));
    }

    /// A ledger with a small request cap, so a test crosses it cheaply.
    fn small_requests(max_requests: usize) -> DeliveredLedger {
        DeliveredLedger::configured(
            8,
            max_requests,
            SESSION_IDLE_EXPIRY,
            SETTLE_AFTER,
            REQUEST_RETENTION,
        )
    }

    /// Ages one kept request by `by` instead of sleeping: the ledger reads
    /// `at.elapsed()`, so a backdated stamp is the injected clock.
    fn age_request(l: &DeliveredLedger, s: &SessionScope, request: &str, by: Duration) {
        let mut inner = l.inner.lock().unwrap();
        let record = inner
            .scopes
            .get_mut(s)
            .and_then(|state| state.requests.get_mut(request))
            .expect("the request is kept");
        record.at = Instant::now().checked_sub(by).unwrap_or(record.at);
    }

    /// Eviction past the request cap keeps a settled request's keys, but a
    /// still-pending evicted request's keys are sent again instead of
    /// silently reading as settled (#702 A-N1). The cap is small so the test
    /// crosses it in a few records, and settling the evicted request after
    /// the fact discriminates eviction from "pending never counted anyway".
    #[test]
    fn evicting_a_request_keeps_settled_keys_and_reopens_pending_ones() {
        let (l, s) = (small_requests(4), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("settled"), false, &keys("s#done"));
        let _ = l.record(&s, Some(e), Some("pending"), true, &keys("p#held"));
        for n in 0..4 {
            let _ = l.record(
                &s,
                Some(e),
                Some(&format!("r{n}")),
                false,
                &keys(&format!("x#{n}")),
            );
        }
        assert!(
            l.is_delivered(&s, "s#done"),
            "a settled record stays delivered"
        );
        assert!(
            !l.inner
                .lock()
                .unwrap()
                .scopes
                .get(&s)
                .unwrap()
                .requests
                .contains_key("pending"),
            "the pending request was evicted"
        );
        // Settling an evicted request is a no-op; had it survived, its key
        // would now read delivered.
        l.settle(&s, "pending");
        assert!(
            !l.is_delivered(&s, "p#held"),
            "an evicted pending request must not read as settled"
        );
    }

    /// The request cap is part of the give-back guarantee, not just a memory
    /// bound: a request inside retention is evicted once a scope issues more
    /// requests than the cap.
    #[test]
    fn a_request_inside_retention_is_evicted_past_the_request_cap() {
        let (l, s) = (small_requests(2), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        for (request, key) in [("first", "a#1"), ("second", "b#2"), ("third", "c#3")] {
            let _ = l.record(&s, Some(e), Some(request), false, &keys(key));
        }
        assert!(
            !l.inner
                .lock()
                .unwrap()
                .scopes
                .get(&s)
                .unwrap()
                .requests
                .contains_key("first"),
            "the oldest request is evicted though it is within retention"
        );
        assert!(
            l.is_delivered(&s, "a#1"),
            "a settled evicted request keeps its key"
        );
    }

    /// Eviction is by insertion order, not HashMap order, when timestamps
    /// tie, and never picks the request just written.
    #[test]
    fn eviction_breaks_ties_by_insertion_order_and_spares_the_new_request() {
        let mut state = ScopeState::default();
        let at = Instant::now();
        for (serial, name) in [(1u64, "b"), (2, "a"), (3, "new")] {
            state.requests.insert(
                name.to_string(),
                RequestRecord {
                    what: Request::GivenUp,
                    at,
                    serial,
                },
            );
        }
        state.remember("newest", Request::GivenUp, 3);
        assert!(
            !state.requests.contains_key("b"),
            "the oldest insertion is the victim"
        );
        for kept in ["a", "new", "newest"] {
            assert!(state.requests.contains_key(kept), "{kept} stays");
        }
        // Even at a cap of one, the incoming request is never its own victim.
        let mut state = ScopeState::default();
        state.requests.insert(
            "old".to_string(),
            RequestRecord {
                what: Request::GivenUp,
                at,
                serial: 1,
            },
        );
        state.remember("incoming", Request::GivenUp, 1);
        assert!(state.requests.contains_key("incoming"));
        assert!(!state.requests.contains_key("old"));
    }

    /// The expiry is a non-zero duration: an unsettled pending request is
    /// held back inside it and never counts as delivered; once it passes the
    /// request is dropped and its keys are released to be sent again. Pins
    /// SETTLE_AFTER itself so a mutation of the constant is caught too.
    #[test]
    fn an_unsettled_pending_request_expires_and_is_released_for_resend() {
        assert_eq!(SETTLE_AFTER, Duration::from_secs(60));
        let window = Duration::from_millis(20);
        let l = DeliveredLedger::with_timing(8, SESSION_IDLE_EXPIRY, window, REQUEST_RETENTION);
        let s = scope("s1", None);
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("edit"), true, &keys("r#a"));
        assert!(!l.is_delivered(&s, "r#a"), "held back inside the window");
        // F0478: age the request stamp instead of sleeping so the settle window
        // is deterministic and not sensitive to scheduler slack.
        age_request(&l, &s, "edit", window + Duration::from_millis(20));
        assert!(
            !l.is_delivered(&s, "r#a"),
            "an unsettled request never counts as delivered"
        );
        let _ = l.record(&s, Some(e), Some("next"), false, &keys("x#b"));
        assert!(
            !l.is_delivered(&s, "r#a"),
            "expired pending request releases its key for resend"
        );
        assert!(
            !l.inner
                .lock()
                .unwrap()
                .scopes
                .get(&s)
                .unwrap()
                .requests
                .contains_key("edit"),
            "expired pending request is dropped"
        );
    }

    /// A pending request dropped inside its window or after expiry releases
    /// its keys: the guard may still deny it, and a crashed caller never
    /// settled it (#666 V9, #716, #702). A settled request past retention
    /// keeps its keys. Requests are aged by backdating their stamp, so no leg
    /// depends on a sleep landing inside a window.
    #[test]
    fn a_dropped_pending_request_releases_its_keys_even_after_the_settle_window() {
        let s = scope("s1", None);

        // Past retention but inside the settle window: dropped by retention.
        let l = DeliveredLedger::with_timing(
            8,
            SESSION_IDLE_EXPIRY,
            Duration::from_secs(60),
            Duration::from_millis(1),
        );
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("edit"), true, &keys("p#held"));
        assert!(!l.is_delivered(&s, "p#held"), "held back inside the window");
        age_request(&l, &s, "edit", Duration::from_millis(5));
        let _ = l.record(&s, Some(e), Some("next"), false, &keys("x#b"));
        assert!(
            !l.is_delivered(&s, "p#held"),
            "an unexpired pending request is reopened, not read as settled"
        );

        // Past the settle window but inside retention: expired.
        let l = DeliveredLedger::with_timing(
            8,
            SESSION_IDLE_EXPIRY,
            Duration::from_millis(1),
            REQUEST_RETENTION,
        );
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("edit2"), true, &keys("p#expired"));
        age_request(&l, &s, "edit2", Duration::from_millis(5));
        let _ = l.record(&s, Some(e), Some("next2"), false, &keys("y#c"));
        assert!(
            !l.is_delivered(&s, "p#expired"),
            "an expired pending request is dropped and its key sent again"
        );

        // A settled request past retention still keeps its key.
        let l = DeliveredLedger::with_timing(
            8,
            SESSION_IDLE_EXPIRY,
            Duration::from_secs(60),
            Duration::from_millis(1),
        );
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("done"), false, &keys("d#done"));
        age_request(&l, &s, "done", Duration::from_millis(5));
        let _ = l.record(&s, Some(e), Some("next3"), false, &keys("z#d"));
        assert!(
            l.is_delivered(&s, "d#done"),
            "a dropped settled request keeps its key"
        );
    }

    /// Dropping a request leaves a co-held record standing: a `None` holder
    /// keeps the key delivered, and only a key held solely by the dropped
    /// pending request is released.
    #[test]
    fn a_dropped_request_leaves_a_co_held_record() {
        let s = scope("s1", None);
        let l = DeliveredLedger::with_timing(
            8,
            SESSION_IDLE_EXPIRY,
            Duration::from_secs(60),
            Duration::from_millis(1),
        );
        let e = l.begin_epoch(&s, EpochStart::Startup);

        // A settled named request plus a None record.
        let _ = l.record(&s, Some(e), Some("settled"), false, &keys("k#none"));
        l.mark_delivered(&s, &keys("k#none"));
        // A pending named request plus a None record.
        let _ = l.record(&s, Some(e), Some("pending"), true, &keys("p#none"));
        l.mark_delivered(&s, &keys("p#none"));
        // A pending request alone.
        let _ = l.record(&s, Some(e), Some("only"), true, &keys("q#only"));
        for request in ["settled", "pending", "only"] {
            age_request(&l, &s, request, Duration::from_millis(5));
        }
        let _ = l.record(&s, Some(e), Some("next"), false, &keys("z#d"));

        assert!(l.is_delivered(&s, "k#none"), "the None holder keeps it");
        assert!(l.is_delivered(&s, "p#none"), "the None holder keeps it");
        assert!(!l.is_delivered(&s, "q#only"), "nothing else held it");
    }

    /// `settled` accepts a bare string, the same shape as `forget_request`:
    /// a string that silently did nothing would leave the request pending.
    #[test]
    fn settled_accepts_a_string_like_forget_request() {
        let l = DeliveredLedger::new(8);
        let s = scope("s1", None);
        l.begin_session_epoch(&s, EpochStart::Resume);
        let e = l.epoch(&s);
        let _ = l.record(&s, Some(e), Some("r1"), true, &keys("m1#a"));
        assert!(!l.is_delivered(&s, "m1#a"));
        let lease = l
            .open_reply(&serde_json::json!({"session_id":"s1","settled":"r1"}), "ns")
            .unwrap()
            .expect("lease");
        let _ = lease;
        assert!(
            l.is_delivered(&s, "m1#a"),
            "a string settled settles instead of silently doing nothing"
        );
    }

    /// A crashed plugin leaves its pending request behind; after the expiry
    /// the next call sees the key again instead of suppressing it.
    #[test]
    fn a_crashed_pending_request_is_resent_on_the_next_call() {
        let window = Duration::from_millis(20);
        let l = DeliveredLedger::with_timing(8, SESSION_IDLE_EXPIRY, window, REQUEST_RETENTION);
        let s = scope("s1", None);
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let items = vec![DeliveryItem {
            id: "r".into(),
            content: "a".into(),
        }];
        let key = delivery_key("r", "a");
        let _ = l.record(&s, Some(e), Some("edit"), true, std::slice::from_ref(&key));
        // F0478: deterministic settle-window expiry (no sleep slack).
        age_request(&l, &s, "edit", window + Duration::from_millis(20));
        l.begin_epoch(&s, EpochStart::Resume);
        let plan = plan_once(&l, Some(&s), &items, 10);
        assert_eq!(plan.show.len(), 1, "the unsettled key is resent");
        assert_eq!(plan.show[0].id, "r");
        assert!(plan.omitted.is_empty());
        assert_eq!(plan.keys, vec![key]);
    }

    /// A scope evicted and opened again gets an epoch never used before, so
    /// a reply planned in the old scope's epoch records nothing.
    #[test]
    fn a_recreated_scope_never_reuses_an_epoch() {
        let (l, s) = (settled_at_once(), scope("s1", None));
        let old = l.begin_epoch(&s, EpochStart::Startup);
        let mut ledger = l.inner.lock().unwrap();
        ledger.scopes.clear();
        ledger.order.clear();
        drop(ledger);
        let new = l.begin_epoch(&s, EpochStart::Clear);
        assert_ne!(old, new);
        let _ = l.record(&s, Some(old), Some("stale"), false, &keys("r#a"));
        assert!(!l.is_delivered(&s, "r#a"));
    }

    /// A session's reset reaches its subagents' scopes too.
    #[test]
    fn a_session_epoch_resets_its_subagents() {
        let l = DeliveredLedger::new(8);
        let (main, sub, other) = (
            scope("s1", None),
            scope("s1", Some("a1")),
            scope("s2", Some("a1")),
        );
        for s in [&main, &sub, &other] {
            l.mark_delivered(s, &keys("r#a"));
        }
        l.begin_session_epoch(&main, EpochStart::Compact);
        assert!(!l.is_delivered(&main, "r#a"));
        assert!(!l.is_delivered(&sub, "r#a"));
        assert!(l.is_delivered(&other, "r#a"));
    }

    /// A read counts at once; a pending edit counts only once its caller
    /// settles it.
    #[test]
    fn a_read_counts_at_once_and_a_pending_edit_once_settled() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("read"), false, &keys("r#a"));
        assert!(l.is_delivered(&s, "r#a"));
        let _ = l.record(&s, Some(e), Some("edit"), true, &keys("r#b"));
        assert!(!l.is_delivered(&s, "r#b"));
        l.settle(&s, "edit");
        assert!(l.is_delivered(&s, "r#b"));
    }

    #[test]
    fn plan_once_keeps_input_order_backfills_and_names_only_omitted() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let items = vec![
            DeliveryItem {
                id: "a".into(),
                content: "ca".into(),
            },
            DeliveryItem {
                id: "b".into(),
                content: "cb".into(),
            },
            DeliveryItem {
                id: "c".into(),
                content: "cc".into(),
            },
            DeliveryItem {
                id: "d".into(),
                content: "cd".into(),
            },
        ];
        l.mark_delivered(&s, &[delivery_key("a", "ca"), delivery_key("b", "cb")]);
        let plan = plan_once(&l, Some(&s), &items, 3);
        let show_ids: Vec<&str> = plan.show.iter().map(|i| i.id.as_str()).collect();
        let omitted_ids: Vec<&str> = plan.omitted.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(show_ids, ["c", "d"]);
        assert_eq!(omitted_ids, ["a", "b"]);
        let expected_keys: Vec<String> = plan
            .show
            .iter()
            .map(|i| delivery_key(&i.id, &i.content))
            .collect();
        assert_eq!(plan.keys, expected_keys);
        // fourth item beyond limit is neither shown nor omitted
        let plan2 = plan_once(&l, Some(&s), &items, 1);
        let show2: Vec<&str> = plan2.show.iter().map(|i| i.id.as_str()).collect();
        let omitted2: Vec<&str> = plan2.omitted.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(show2, ["c"]);
        assert_eq!(omitted2, ["a", "b"]);
        assert!(!show2.contains(&"d"));
        assert!(!omitted2.contains(&"d"));
    }

    #[test]
    fn plan_once_shows_a_duplicate_id_once() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let items = vec![
            DeliveryItem {
                id: "a".into(),
                content: "ca".into(),
            },
            DeliveryItem {
                id: "a".into(),
                content: "ca".into(),
            },
        ];
        let plan = plan_once(&l, Some(&s), &items, 5);
        let show_ids: Vec<&str> = plan.show.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(show_ids, ["a"]);
    }

    /// P2-1: a non-string agent_id must be refused before the stateless
    /// branch, so a malformed request does not silently widen delivery.
    #[test]
    fn open_reply_refuses_a_non_string_agent_id() {
        let ledger = DeliveredLedger::default();
        let err = ledger
            .open_reply(
                &serde_json::json!({"session_id": "s1", "agent_id": 7, "stateless": true}),
                "ns",
            )
            .unwrap_err();
        assert!(
            err.contains("agent_id must be a string"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn plan_once_is_stateless_without_a_scope() {
        let l = DeliveredLedger::new(8);
        let items = vec![
            DeliveryItem {
                id: "a".into(),
                content: "ca".into(),
            },
            DeliveryItem {
                id: "b".into(),
                content: "cb".into(),
            },
            DeliveryItem {
                id: "c".into(),
                content: "cc".into(),
            },
        ];
        let plan = plan_once(&l, None, &items, 2);
        let show_ids: Vec<&str> = plan.show.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(show_ids, ["a", "b"]);
        assert!(plan.omitted.is_empty());
        assert!(plan.keys.is_empty());
        assert!(!l.is_delivered(&scope("s1", None), &delivery_key("a", "ca")));
        assert!(!l.is_delivered(&scope("s1", None), &delivery_key("b", "cb")));
    }

    #[test]
    fn plan_once_scopes_by_session_agent_and_namespace() {
        let l = DeliveredLedger::new(8);
        let s = scope("s1", None);
        let items = vec![DeliveryItem {
            id: "a".into(),
            content: "ca".into(),
        }];
        l.mark_delivered(&s, &[delivery_key("a", "ca")]);
        let plan_same = plan_once(&l, Some(&s), &items, 5);
        assert!(plan_same.show.is_empty());
        assert_eq!(plan_same.omitted.len(), 1);

        let plan_sibling_session = plan_once(&l, Some(&scope("s2", None)), &items, 5);
        let show_sibling: Vec<&str> = plan_sibling_session
            .show
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(show_sibling, ["a"]);

        let plan_sibling_agent = plan_once(&l, Some(&scope("s1", Some("agent2"))), &items, 5);
        let show_agent: Vec<&str> = plan_sibling_agent
            .show
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(show_agent, ["a"]);

        let other_ns = SessionScope::new("other", "s1", None);
        let plan_other_ns = plan_once(&l, Some(&other_ns), &items, 5);
        let show_ns: Vec<&str> = plan_other_ns.show.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(show_ns, ["a"]);
    }

    /// A `None` holder (a request-less record) keeps a key delivered when the
    /// named request sharing it is dropped, settled or pending; a key held only
    /// by a dropped pending request is released for resend.
    #[test]
    fn dropping_a_request_leaves_a_co_held_none_record_delivered() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);

        let _ = l.record(&s, Some(e), Some("settled"), false, &keys("k#1"));
        l.mark_delivered(&s, &keys("k#1"));
        l.forget_request(&s, "settled");
        assert!(
            l.is_delivered(&s, "k#1"),
            "the None holder keeps it delivered"
        );

        let _ = l.record(&s, Some(e), Some("pending"), true, &keys("p#1"));
        l.mark_delivered(&s, &keys("p#1"));
        l.inner
            .lock()
            .unwrap()
            .scopes
            .get_mut(&s)
            .unwrap()
            .drop_request("pending");
        assert!(
            l.is_delivered(&s, "p#1"),
            "a dropped pending request does not take back a key a None holder keeps"
        );

        let _ = l.record(&s, Some(e), Some("alone"), true, &keys("q#1"));
        l.inner
            .lock()
            .unwrap()
            .scopes
            .get_mut(&s)
            .unwrap()
            .drop_request("alone");
        assert!(
            !l.is_delivered(&s, "q#1"),
            "a key held only by a dropped pending request is released"
        );
    }

    /// `forget_all` (the plugin's wildcard recovery give-back) clears the
    /// delivered set and request bookkeeping but keeps the epoch.
    #[test]
    fn forget_all_clears_delivered_and_requests_but_keeps_epoch() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("r1"), false, &keys("m#a"));
        let _ = l.record(&s, Some(e), Some("p1"), true, &keys("p#b"));
        assert!(l.suppresses_delivery(&s, "m#a"));
        l.forget_all(&s);
        assert_eq!(l.epoch(&s), e);
        assert!(!l.suppresses_delivery(&s, "m#a"));
        l.settle(&s, "p1");
        assert!(
            !l.is_delivered(&s, "p#b"),
            "a forgotten pending request records nothing when settled"
        );
    }

    /// A file touch's controls and open share one lock: its own `"*"` and
    /// settlements are applied and counted in the generation it returns, so
    /// its record lands; another call's `"*"` after the open refuses it.
    #[test]
    fn open_touch_counts_its_own_wildcard_and_refuses_a_later_one() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("r1"), false, &keys("m#a"));
        let _ = l.record(&s, Some(e), Some("p1"), true, &keys("p#b"));
        assert_eq!(l.open_touch(&s, &[], &[], false), None, "nothing opened");
        let (epoch, generation) = l.open_touch(&s, &["*"], &["p1"], true).expect("opened");
        assert_eq!(epoch, e, "the epoch is kept");
        assert!(!l.is_delivered(&s, "m#a"), "its own wildcard applied");
        assert!(
            !l.is_delivered(&s, "p#b"),
            "the wildcard clears p1 after it settled"
        );
        assert_eq!(
            l.record_with_generation(
                &s,
                Some(epoch),
                Some(generation),
                Some("t1"),
                false,
                &keys("m#c")
            ),
            RecordOutcome::Recorded,
            "its own wildcard is already counted"
        );
        let (epoch, generation) = l.open_touch(&s, &[], &[], true).expect("opened");
        l.forget_all(&s);
        assert_eq!(
            l.record_with_generation(
                &s,
                Some(epoch),
                Some(generation),
                Some("t2"),
                false,
                &keys("m#d")
            ),
            RecordOutcome::StaleGeneration
        );
    }

    /// A settlement that comes after its record's settle window, on the
    /// session's next touch, still counts: it is applied before opening the
    /// epoch prunes pending records.
    #[test]
    fn open_touch_settles_a_late_record_before_pruning() {
        let l = DeliveredLedger::with_timing(
            8,
            SESSION_IDLE_EXPIRY,
            Duration::from_millis(20),
            REQUEST_RETENTION,
        );
        let s = scope("s1", None);
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let _ = l.record(&s, Some(e), Some("p1"), true, &keys("m#a"));
        age_request(&l, &s, "p1", Duration::from_millis(40));
        let _ = l.open_touch(&s, &[], &["p1"], true).expect("opened");
        assert!(l.is_delivered(&s, "m#a"), "the late settlement counted");
        let _ = l.open_touch(&s, &["p1"], &[], true).expect("opened");
        assert!(
            !l.is_delivered(&s, "m#a"),
            "a give-back still takes it back"
        );
    }

    /// A session's first call may be a give-back alone (its reply never
    /// arrived): opening the epoch must not wipe that mark, or the delayed
    /// request would still record and suppress what it never delivered.
    #[test]
    fn open_touch_keeps_a_first_give_back() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let (epoch, generation) = l.open_touch(&s, &["r1"], &[], true).expect("opened");
        let (late, late_generation) = l.open_touch(&s, &[], &[], true).expect("opened");
        assert_eq!(late, epoch, "the first epoch is kept");
        assert_eq!(
            l.record_with_generation(
                &s,
                Some(late),
                Some(late_generation),
                Some("r1"),
                false,
                &keys("m#a")
            ),
            RecordOutcome::GivenUp
        );
        assert!(!l.is_delivered(&s, "m#a"));
        assert_eq!(generation, late_generation);
    }

    /// A wildcard keeps a named give-back, in one list in either order or in
    /// separate calls: the named request stays given up, so its late record
    /// is refused, on file touch's open and on the golden_rules trigger's.
    #[test]
    fn a_wildcard_keeps_a_named_give_back_in_either_order() {
        for order in [["r1", "*"], ["*", "r1"]] {
            let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
            l.open_touch(&s, &["r1"], &[], true).expect("opened");
            l.open_touch(&s, &["*"], &[], true).expect("opened");
            let (epoch, generation) = l.open_touch(&s, &[], &[], true).expect("opened");
            assert_eq!(
                l.record_with_generation(
                    &s,
                    Some(epoch),
                    Some(generation),
                    Some("r1"),
                    false,
                    &keys("m#a")
                ),
                RecordOutcome::GivenUp,
                "separate calls"
            );

            let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
            let (epoch, generation) = l.open_touch(&s, &order, &[], true).expect("opened");
            assert_eq!(
                l.record_with_generation(
                    &s,
                    Some(epoch),
                    Some(generation),
                    Some("r1"),
                    false,
                    &keys("m#a")
                ),
                RecordOutcome::GivenUp,
                "file touch, {order:?}"
            );
            assert!(!l.is_delivered(&s, "m#a"));

            let l = DeliveredLedger::new(8);
            l.begin_session_epoch(&s, EpochStart::Startup);
            let args = serde_json::json!({"session_id": "s1", "forget_request": order});
            let rc = l
                .open_reply_wildcard(&args, "ns")
                .expect("valid")
                .expect("tracked");
            assert_eq!(
                l.record_with_generation(
                    &s,
                    Some(rc.epoch),
                    Some(rc.generation),
                    Some("r1"),
                    false,
                    &keys("m#a")
                ),
                RecordOutcome::GivenUp,
                "golden_rules, {order:?}"
            );
            assert!(!l.is_delivered(&s, "m#a"));
        }
    }

    /// The same on [`DeliveredLedger::open_reporting`], for a session and for
    /// a subagent.
    #[test]
    fn a_reporting_wildcard_keeps_a_named_give_back_in_either_order() {
        for agent in [None, Some("a1")] {
            for lists in [
                vec![vec!["r1", "*"]],
                vec![vec!["*", "r1"]],
                vec![vec!["r1"], vec!["*"]],
            ] {
                let (l, s) = (DeliveredLedger::new(8), scope("s1", agent));
                let mut opened = None;
                for list in &lists {
                    let args = serde_json::json!({
                        "session_id": "s1",
                        "agent_id": agent,
                        "forget_request": list,
                    });
                    opened = l.open_reporting(&args, "ns").expect("valid");
                }
                let rc = opened.expect("tracked");
                assert_eq!(
                    l.record_with_generation(
                        &s,
                        Some(rc.epoch),
                        Some(rc.generation),
                        Some("r1"),
                        false,
                        &keys("m#a")
                    ),
                    RecordOutcome::GivenUp,
                    "{agent:?}, {lists:?}"
                );
                assert!(!l.is_delivered(&s, "m#a"));
            }
        }
    }

    /// A wildcard recovery that lands while a request is still being planned
    /// invalidates that request: its late `record` must not re-add keys the
    /// recovery just released.
    #[test]
    fn forget_all_invalidates_a_request_that_began_before_it() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let e = l.begin_epoch(&s, EpochStart::Startup);
        let before = l.forget_generation(&s);
        l.forget_all(&s);
        assert_eq!(
            l.record_with_generation(&s, Some(e), Some(before), Some("r1"), false, &keys("m#a")),
            RecordOutcome::StaleGeneration
        );
        assert!(
            !l.is_delivered(&s, "m#a"),
            "a late record after wildcard recovery records nothing"
        );
        let after = l.forget_generation(&s);
        assert_ne!(before, after, "the wildcard bumped the generation");
        assert_eq!(
            l.record_with_generation(&s, Some(e), Some(after), Some("r2"), false, &keys("m#b")),
            RecordOutcome::Recorded
        );
        assert!(
            l.suppresses_delivery(&s, "m#b"),
            "a request begun after the wildcard records normally"
        );
    }

    /// Not only a copy of the last end is known: one of an earlier end that
    /// arrives after two resumes leaves the session open too.
    #[test]
    fn a_copy_of_an_earlier_end_leaves_a_resumed_session_open() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        l.begin_session_epoch(&s, EpochStart::Startup);
        let ended = |l: &DeliveredLedger| l.lock().has_ended(&s);
        for end in ["end-1", "end-2"] {
            l.end_session_once(&s, Some(end));
            assert!(ended(&l), "{end}");
            l.begin_session_epoch(&s, EpochStart::Resume);
        }
        for copy in ["end-1", "end-2"] {
            l.end_session_once(&s, Some(copy));
            assert!(!ended(&l), "{copy}");
        }
        l.end_session_once(&s, None);
        assert!(ended(&l), "an end without an id");
    }

    #[test]
    fn drop_older_versions_drops_only_that_ids_keys() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", Some("a1")));
        let k = |id: &str, text: &str| delivery_key(id, text);
        // "m1" is a prefix of "m10", and of an id that itself holds a '#'.
        let nested = k("m1", "x");
        let others = [k("m10", "old"), k(&nested, "old"), k("m2", "old")];
        let old = [k("m1", "old"), k("m1", "old metadata")];
        let new = [k("m1", "new"), k("m1", "new metadata")];
        for held in [&others[..], &old[..], &new[..]] {
            l.mark_delivered(&s, held);
        }
        let current = HashMap::from([("m1".to_string(), new.clone())]);
        // A reader from before a reset must not touch the new context's keys.
        let epoch = l.epoch(&s);
        l.drop_older_versions(&s, epoch + 1, &current);
        assert!(old.iter().all(|k| l.is_delivered(&s, k)));
        l.drop_older_versions(&s, epoch, &current);
        assert!(old.iter().all(|k| !l.is_delivered(&s, k)));
        assert!(new.iter().chain(&others).all(|k| l.is_delivered(&s, k)));
        // A scope the ledger does not hold is not created.
        let unknown = scope("s2", None);
        l.drop_older_versions(&unknown, 0, &current);
        assert_eq!(l.epoch(&unknown), 0);
    }

    #[test]
    fn late_controls_for_a_dropped_version_are_harmless() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
        let (a, b) = (delivery_key("m1", "A"), delivery_key("m1", "B"));
        for late_give_back in [true, false] {
            let epoch = l.begin_epoch(&s, EpochStart::Clear);
            let record = |request: &str, pending: bool, key: &String| {
                assert!(l
                    .record(
                        &s,
                        Some(epoch),
                        Some(request),
                        pending,
                        std::slice::from_ref(key)
                    )
                    .is_recorded());
            };
            record("r1", true, &a);
            record("r2", false, &b);
            let current =
                HashMap::from([("m1".to_string(), [b.clone(), delivery_key("m1", "B meta")])]);
            l.drop_older_versions(&s, epoch, &current);
            if late_give_back {
                l.forget_request(&s, "r1");
            } else {
                l.settle(&s, "r1");
            }
            assert!(!l.is_delivered(&s, &a), "a late control revives nothing");
            assert!(l.is_delivered(&s, &b), "nor takes back the newer version");
        }
    }

    #[test]
    fn open_reporting_opens_an_unreported_agent_scope() {
        let l = DeliveredLedger::new(8);
        let open = |args: serde_json::Value| l.open_reporting(&args, "ns");
        let rc = open(serde_json::json!({"session_id": "s1", "agent_id": "a1"}))
            .unwrap()
            .expect("tracked");
        assert_eq!(rc.scope, scope("s1", Some("a1")));
        assert_eq!(rc.epoch, l.epoch(&rc.scope));
        assert_ne!(rc.epoch, 0);
        for args in [
            serde_json::json!({"session_id": "s1", "stateless": true}),
            serde_json::json!({"session_id": " "}),
            serde_json::json!({"agent_id": "a1"}),
        ] {
            assert!(open(args).unwrap().is_none());
        }
        assert!(open(serde_json::json!({"session_id": "s1", "pending": true})).is_err());
        assert!(open(serde_json::json!({"session_id": "s1", "agent_id": 7})).is_err());
        // Opening it is no lifecycle report: other tools' replies stay untracked.
        assert!(open(serde_json::json!({"session_id": "s1"}))
            .unwrap()
            .is_some());
        assert!(l
            .open_reply(&serde_json::json!({"session_id": "s1"}), "ns")
            .unwrap()
            .is_none());
    }

    /// Settlements come before the open that expires pending requests, so
    /// one that arrives past the settle window still counts.
    #[test]
    fn reports_resets_settles_a_late_record() {
        let (l, s) = (DeliveredLedger::new(8), scope("s1", Some("a1")));
        let open = |extra: serde_json::Value| {
            let mut args = serde_json::json!({"session_id": "s1", "agent_id": "a1"});
            args["settled"] = extra;
            l.open_reporting(&args, "ns").unwrap().expect("a scope")
        };
        let rc = open(serde_json::json!([]));
        assert!(l
            .record(&s, Some(rc.epoch), Some("r1"), true, &keys("m1#a"))
            .is_recorded());
        age_request(&l, &s, "r1", SETTLE_AFTER + Duration::from_secs(1));
        open(serde_json::json!(["r1"]));
        assert!(l.is_delivered(&s, "m1#a"));
    }

    /// File touch opens a session the ledger did not know when it ended, and
    /// the other tools leave it untracked, whether or not an end was reported.
    #[test]
    fn an_end_for_an_unknown_session_changes_no_other_caller() {
        for ends in 0..3 {
            let (l, s) = (DeliveredLedger::new(8), scope("s1", None));
            for _ in 0..ends {
                l.end_session(&s);
            }
            assert_eq!(l.epoch(&s), 0, "{ends} ends");
            let (epoch, generation) = l.open_touch(&s, &[], &[], true).expect("open");
            assert_eq!((epoch, generation), (1, 0), "{ends} ends");
            assert!(l
                .record(&s, Some(epoch), Some("r1"), false, &keys("m1#a"))
                .is_recorded());
            assert!(l.suppresses_delivery(&s, "m1#a"), "{ends} ends");
            assert!(l
                .open_reply(&serde_json::json!({"session_id": "s1"}), "ns")
                .unwrap()
                .is_none());
        }
    }
}
