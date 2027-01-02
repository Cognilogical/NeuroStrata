use anyhow::Result;
use std::sync::Arc;

/// The request that is using the store: a label such as
/// "mcp:neurostrata_search_memory", "http:/validate" or
/// "subscriber:guard_event_log", and the namespace it works in, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreCaller {
    pub(super) label: String,
    pub(super) namespace: Option<String>,
}

impl StoreCaller {
    /// The full tag, for the daemon log only.
    pub(crate) fn full(&self) -> String {
        match &self.namespace {
            None => one_line(self.label.clone()),
            Some(ns) => one_line_compose(&self.label, " ns=", ns),
        }
    }

    /// The tag as told to `viewer`, the caller that is waiting. A busy error
    /// goes back to that caller, so another namespace's name is left out:
    /// it names someone else's project, not anything the waiter asked about.
    fn as_seen_by(&self, viewer: Option<&StoreCaller>) -> String {
        let viewer_ns = viewer.and_then(|v| v.namespace.as_deref());
        match &self.namespace {
            None => one_line(self.label.clone()),
            Some(ns)
                if viewer_ns.is_some_and(|v| crate::context::source::same_namespace(v, ns)) =>
            {
                one_line_compose(&self.label, " ns=", ns)
            }
            Some(_) => one_line_compose(&self.label, ", another namespace", ""),
        }
    }
}

/// The longest tag shown, in characters.
pub(super) const MAX_TAG_CHARS: usize = 200;

/// Escapes control characters, Unicode line separators, direction/format marks,
/// invisible zero-width characters, non-ASCII whitespace, the backslash that
/// marks an escape, and field-structure characters (ASCII space, `(`, `)`, `=`),
/// and cuts an overlong tag. The namespace is the request's raw argument,
/// tagged before any handler validates it, so a crafted value could otherwise
/// forge a log line or spoof field structure. Structural characters render as
/// `\u{..}` so the output stays unambiguous and printable ASCII is never left
/// to look like field punctuation.
fn one_line(tag: String) -> String {
    one_line_compose(&tag, "", "")
}

/// Escapes user-controlled components (`left`, `right`) while keeping `frame`
/// literal, cutting the whole composed tag at `MAX_TAG_CHARS` input chars.
fn one_line_compose(left: &str, frame: &str, right: &str) -> String {
    let escaped = |c: char| {
        c.is_control()
            || matches!(c, '\\')
            || (c.is_whitespace() && c != ' ')
            || matches!(
                c,
                '\u{00ad}'
                    | '\u{034f}'
                    | '\u{061c}'
                    | '\u{115f}'
                    | '\u{1160}'
                    | '\u{17b4}'
                    | '\u{17b5}'
                    | '\u{3164}'
                    | '\u{feff}'
                    | '\u{ffa0}'
            )
            || matches!(
                c,
                '\u{180b}'..='\u{180f}'
                    | '\u{2000}'..='\u{200f}'
                    | '\u{2028}'..='\u{202f}'
                    | '\u{205f}'..='\u{206f}'
                    | '\u{fe00}'..='\u{fe0f}'
                    | '\u{fff0}'..='\u{fff8}'
                    | '\u{1bca0}'..='\u{1bca3}'
                    | '\u{1d173}'..='\u{1d17a}'
                    | '\u{e0000}'..='\u{e0fff}'
            )
    };
    let structural = |c: char| matches!(c, ' ' | '(' | ')' | '=');
    let needs_escape = |c: char| escaped(c) || structural(c);
    let total = left.chars().count() + frame.chars().count() + right.chars().count();
    let has_any = left.chars().any(needs_escape) || right.chars().any(needs_escape);
    if !has_any && total <= MAX_TAG_CHARS {
        let mut s = String::with_capacity(left.len() + frame.len() + right.len());
        s.push_str(left);
        s.push_str(frame);
        s.push_str(right);
        return s;
    }
    let mut line = String::new();
    let mut i = 0usize;
    let push = |c: char, line: &mut String, i: &mut usize, esc: bool| -> bool {
        if *i == MAX_TAG_CHARS {
            line.push_str("...");
            return true;
        }
        if esc && escaped(c) {
            line.extend(c.escape_default());
        } else if esc && structural(c) {
            match c {
                ' ' => line.push_str("\\u{20}"),
                '(' => line.push_str("\\u{28}"),
                ')' => line.push_str("\\u{29}"),
                '=' => line.push_str("\\u{3d}"),
                _ => line.push(c),
            }
        } else {
            line.push(c);
        }
        *i += 1;
        false
    };
    for c in left.chars() {
        if push(c, &mut line, &mut i, true) {
            return line;
        }
    }
    for c in frame.chars() {
        if push(c, &mut line, &mut i, false) {
            return line;
        }
    }
    for c in right.chars() {
        if push(c, &mut line, &mut i, true) {
            return line;
        }
    }
    line
}

tokio::task_local! {
    /// The request using the store in this task. Unscoped work reads None.
    static STORE_CALLER: StoreCaller;
}

/// Runs `fut` with `label` and `namespace` as the store caller that a held
/// turn and a busy error name. A blank namespace counts as none.
pub(crate) async fn with_store_caller<F: std::future::Future>(
    label: String,
    namespace: Option<String>,
    fut: F,
) -> F::Output {
    let namespace = namespace.filter(|ns| !ns.trim().is_empty());
    STORE_CALLER
        .scope(StoreCaller { label, namespace }, fut)
        .await
}

pub(crate) fn current_store_caller() -> Option<StoreCaller> {
    STORE_CALLER.try_with(StoreCaller::clone).ok()
}

/// Runs `fut` as the request that calls this, for work handed to a spawned
/// task: a task starts without its parent's caller.
pub(crate) fn as_current_caller<F: std::future::Future>(
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    let caller = current_store_caller();
    async move {
        match caller {
            Some(caller) => STORE_CALLER.scope(caller, fut).await,
            None => fut.await,
        }
    }
}

/// Runs `fut` as the daemon's own background job `job`.
pub(crate) async fn in_background<F: std::future::Future>(job: &str, fut: F) -> F::Output {
    with_store_caller(format!("background:{job}"), None, fut).await
}

/// A turn held longer than this is logged at warn, while it is held (see
/// [`LadybugStore::watch_held_turn`]) and when it is released.
pub(super) const LONG_TURN_WARN: std::time::Duration = std::time::Duration::from_secs(2);

/// The current owner of a store turn.
#[derive(Debug, Clone)]
pub(super) struct TurnHolder {
    token: u64,
    what: &'static str,
    site: &'static std::panic::Location<'static>,
    caller: Option<StoreCaller>,
    pub(super) since: std::time::Instant,
    /// Set on a copy that a waiting caller keeps: when it was taken.
    pub(super) seen: Option<std::time::Instant>,
}

impl TurnHolder {
    fn held(&self) -> std::time::Duration {
        self.seen
            .unwrap_or_else(std::time::Instant::now)
            .saturating_duration_since(self.since)
    }

    fn describe_with(&self, tag: &str) -> String {
        format!(
            "{} at {}:{} ({}) for {:.1}s",
            self.what,
            self.site.file(),
            self.site.line(),
            tag,
            self.held().as_secs_f64()
        )
    }

    /// For the daemon log: the holder's namespace in full.
    pub(super) fn describe_full(&self) -> String {
        self.describe_with(
            &self
                .caller
                .as_ref()
                .map_or_else(|| "untagged".to_string(), StoreCaller::full),
        )
    }

    /// For the waiting caller's error text (see [`StoreCaller::as_seen_by`]).
    fn describe_for(&self, viewer: Option<&StoreCaller>) -> String {
        self.describe_with(
            &self
                .caller
                .as_ref()
                .map_or_else(|| "untagged".to_string(), |c| c.as_seen_by(viewer)),
        )
    }
}

/// How often a store logs that a caller gave up waiting for its turn.
pub(super) const BUSY_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Who holds one store's turn, and when a busy wait on it was last logged.
#[derive(Default)]
pub(super) struct TurnSlot {
    pub(super) holder: std::sync::Mutex<Option<TurnHolder>>,
    pub(super) last_busy_warn: std::sync::Mutex<Option<std::time::Instant>>,
    /// Test-only: each released holder's operation and measured hold time.
    /// Lets migration tests measure the actual writer-turn hold instead of
    /// inferring it from the surrounding call's wall clock.
    #[cfg(test)]
    pub(super) released_holds: std::sync::Mutex<Vec<(String, std::time::Duration)>>,
}

pub(super) type HolderSlot = Arc<TurnSlot>;

pub(super) fn read_holder(slot: &HolderSlot) -> Option<TurnHolder> {
    slot.holder
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Records the holder in the slot while it lives and clears it on drop, but
/// only if the slot still names this mark's token.
pub(super) struct HolderMark {
    slot: HolderSlot,
    token: u64,
}

impl HolderMark {
    pub(super) fn claim(
        slot: &HolderSlot,
        what: &'static str,
        site: &'static std::panic::Location<'static>,
        caller: Option<StoreCaller>,
    ) -> Self {
        static NEXT_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let token = NEXT_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *slot.holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(TurnHolder {
            token,
            what,
            site,
            caller,
            since: std::time::Instant::now(),
            seen: None,
        });
        Self {
            slot: Arc::clone(slot),
            token,
        }
    }
}

impl HolderMark {
    /// Clears the slot if it still names this mark and returns what it held.
    /// Later calls (and the drop) do nothing: tokens start at 1, so 0 means
    /// already released.
    fn release(&mut self) -> Option<TurnHolder> {
        let token = std::mem::take(&mut self.token);
        if token == 0 {
            return None;
        }
        let mut slot = self.slot.holder.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|h| h.token == token) {
            let holder = slot.take();
            #[cfg(test)]
            if let Some(released) = &holder {
                self.slot
                    .released_holds
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((released.what.to_string(), released.since.elapsed()));
            }
            holder
        } else {
            None
        }
    }
}

fn warn_if_long_turn(released: Option<TurnHolder>) {
    if let Some(holder) = released
        && holder.since.elapsed() > LONG_TURN_WARN
    {
        tracing::warn!("long store turn: {}", holder.describe_full());
    }
}

impl Drop for HolderMark {
    fn drop(&mut self) {
        warn_if_long_turn(self.release());
    }
}

/// The store turn plus its holder mark. The pair travels together into the
/// blocking task, so a caller that stops waiting cannot clear the slot while
/// its statement still runs.
pub(super) struct StoreTurn {
    mark: HolderMark,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl StoreTurn {
    pub(super) fn new(mark: HolderMark, guard: tokio::sync::OwnedMutexGuard<()>) -> Self {
        Self {
            mark,
            guard: Some(guard),
        }
    }
}

impl Drop for StoreTurn {
    /// The slot is cleared before the turn is released, so the next holder's
    /// mark is never overwritten; the long-turn warning is written after the
    /// release, so a slow log sink does not hold the turn.
    fn drop(&mut self) {
        let released = self.mark.release();
        drop(self.guard.take());
        warn_if_long_turn(released);
    }
}

/// Logs a turn that is held longer than [`LONG_TURN_WARN`] and not released
/// yet. One turn is logged again each time its held time has doubled;
/// `logged` keeps its token and the held time of its next line.
pub(super) fn warn_if_still_held(
    slot: &HolderSlot,
    logged: &mut Option<(u64, std::time::Duration)>,
) {
    let Some(holder) = read_holder(slot) else {
        return;
    };
    let held = holder.held();
    let due = match logged {
        Some((token, next)) if *token == holder.token => *next,
        _ => LONG_TURN_WARN,
    };
    if held > due {
        *logged = Some((holder.token, held * 2));
        tracing::warn!("store turn still held: {}", holder.describe_full());
    }
}

/// Waits up to `budget` for the store turn. A caller that gives up hears who
/// held the turn when its wait began, and who holds it now if that changed.
pub(super) async fn wait_for_turn(
    lock: Arc<tokio::sync::Mutex<()>>,
    slot: &HolderSlot,
    what: &'static str,
    budget: std::time::Duration,
    viewer: Option<&StoreCaller>,
) -> Result<tokio::sync::OwnedMutexGuard<()>> {
    // Fails while anyone holds the turn or waits for it, so this is no way
    // around the queue. It spares a free turn the copy of its holder.
    if let Ok(guard) = Arc::clone(&lock).try_lock_owned() {
        return Ok(guard);
    }
    let waited_on = read_holder(slot).map(|mut holder| {
        holder.seen = Some(std::time::Instant::now());
        holder
    });
    let mut outcome = bounded(
        what,
        budget,
        false,
        async move { Ok(lock.lock_owned().await) },
    )
    .await;
    if let Err(err) = outcome.as_mut() {
        annotate_store_busy(err, slot, waited_on.as_ref(), viewer);
    }
    outcome
}

/// Names the holder a caller waited on: `waited_on`, the one when its wait
/// began, and `now`, the one when it gave up, if that is another. A turn that
/// was just changing hands when the wait began has no `waited_on`; `now` is
/// then named as the holder at the end only.
fn name_holders(
    waited_on: Option<&TurnHolder>,
    now: Option<&TurnHolder>,
    describe: impl Fn(&TurnHolder) -> String,
) -> Option<String> {
    match (waited_on, now) {
        (Some(first), Some(now)) if first.token != now.token => Some(format!(
            "{} when the wait began, now by {}",
            describe(first),
            describe(now)
        )),
        (Some(first), None) => Some(format!(
            "{} when the wait began, released since",
            describe(first)
        )),
        (None, Some(now)) => Some(format!("{} when the wait ended", describe(now))),
        (_, now) => now.map(describe),
    }
}

/// Puts the holder (see [`name_holders`]) into a [`StoreBusy`] that `viewer`
/// gave up with and logs it at warn, at most once per [`BUSY_WARN_INTERVAL`]
/// for each store. The error text hides another namespace's name; the log
/// line keeps it.
pub(super) fn annotate_store_busy(
    err: &mut anyhow::Error,
    slot: &HolderSlot,
    waited_on: Option<&TurnHolder>,
    viewer: Option<&StoreCaller>,
) {
    let Some(busy) = err.downcast_mut::<StoreBusy>() else {
        return;
    };
    let now = read_holder(slot);
    busy.held_by = name_holders(waited_on, now.as_ref(), |h| h.describe_for(viewer));
    let mut last = slot
        .last_busy_warn
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if last.is_none_or(|at| at.elapsed() >= BUSY_WARN_INTERVAL) {
        *last = Some(std::time::Instant::now());
        drop(last);
        tracing::warn!(
            "store busy for {} ({}): turn held by {}",
            busy.operation,
            viewer.map_or_else(|| "untagged".to_string(), StoreCaller::full),
            name_holders(waited_on, now.as_ref(), TurnHolder::describe_full)
                .unwrap_or_else(|| "nobody (released before the report)".to_string())
        );
    }
}

/// How long a read may wait for the store's one turn before it is told the
/// database is busy. Reads are milliseconds once they hold the turn, so a
/// quarter second of queueing means a statement is genuinely stuck; waiting
/// longer turns a recoverable condition into a hang.
pub(super) const READ_TURN_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

/// The typed "could not get the store turn in time" condition.
///
/// A caller can tell this apart from a real query failure with
/// [`is_store_busy`], so a busy store is retried while a broken one is not.
/// The `Display` text deliberately keeps the pre-`#407` wording: existing
/// operators and logs already recognise it, and it still admits that a
/// statement dispatched before the deadline may land later.
#[derive(Debug, Clone)]
pub struct StoreBusy {
    pub(super) operation: String,
    pub(super) budget: std::time::Duration,
    /// Whether the deadline fired after a statement was dispatched. A caller
    /// that only failed to acquire the turn must not be told a statement may
    /// still be running: nothing was sent to the engine.
    pub(super) dispatched: bool,
    /// Who held the turn when this caller gave up, as this caller may see it.
    pub(super) held_by: Option<String>,
}

impl std::fmt::Display for StoreBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let budget = if self.budget.subsec_millis() == 0 {
            format!("{}s", self.budget.as_secs())
        } else {
            format!("{}ms", self.budget.as_millis())
        };
        let recovery = if self.dispatched {
            "The statement may still be running, so read the record back before retrying."
        } else {
            "No statement was dispatched, so retrying is safe."
        };
        write!(
            f,
            "the database is busy: {} did not finish within {}. {}",
            self.operation, budget, recovery
        )?;
        if let Some(held_by) = &self.held_by {
            write!(f, " Turn held by {held_by}.")?;
        }
        Ok(())
    }
}

impl std::error::Error for StoreBusy {}

#[cfg(test)]
impl StoreBusy {
    /// Tests only: the busy error a read turn returns, for test stores that
    /// stand in for the database.
    pub(crate) fn for_tests(operation: &str, dispatched: bool) -> anyhow::Error {
        anyhow::Error::new(StoreBusy {
            operation: operation.to_string(),
            budget: READ_TURN_BUDGET,
            dispatched,
            held_by: None,
        })
    }
}

/// Whether this error is the recoverable "store turn was busy" condition.
pub fn is_store_busy(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<StoreBusy>().is_some())
}

/// Whether this busy error means no statement was dispatched, so retrying the
/// same write is safe. Post-dispatch busy is ambiguous (the statement may have
/// landed) and must not be retried blindly.
pub fn is_store_busy_pre_dispatch(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<StoreBusy>()
            .is_some_and(|busy| !busy.dispatched)
    })
}

/// Build a typed busy error for tests that need to distinguish pre- and
/// post-dispatch retry behavior.
#[cfg(test)]
pub(crate) fn store_busy_error_for_test(
    operation: &str,
    budget: std::time::Duration,
    dispatched: bool,
) -> anyhow::Error {
    StoreBusy {
        operation: operation.to_string(),
        budget,
        dispatched,
        held_by: None,
    }
    .into()
}

/// The busy message when this error carries [`StoreBusy`].
pub fn store_busy_message(err: &anyhow::Error) -> Option<String> {
    if !is_store_busy(err) {
        return None;
    }
    err.chain()
        .find_map(|cause| cause.downcast_ref::<StoreBusy>().map(ToString::to_string))
}

/// Tries in total for one read retried by [`BusyRetry::read`].
pub const BUSY_READ_ATTEMPTS: u32 = 3;

/// How long after a [`BusyRetry`] starts a retry may still start.
pub const BUSY_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// Retries the reads of one call while the store turn is busy, inside one
/// window that all of them share.
///
/// The read turn waits 250 ms. One busy read is often only another caller
/// holding the turn for a few hundred milliseconds. Callers that must fail
/// closed on a store error (the guard) use this so a short wait does not
/// become a refusal.
///
/// Each read is retried on its own, so a busy read never repeats the reads
/// that finished before it. A read that covers several listings in one store
/// turn (the guard's) is repeated whole. The window runs from [`BusyRetry::start`], and
/// the time reads spend running counts against it. After it, each read still
/// gets its first try, and a busy one fails. So `n` reads wait at most the
/// window plus `n - 1` read waits: the last retry belongs to the second read
/// or a later one, because the first read's tries end inside the window. The
/// time reads run after the window comes on top.
#[derive(Debug, Clone, Copy)]
pub struct BusyRetry {
    started: std::time::Instant,
    window: std::time::Duration,
}

impl BusyRetry {
    /// Opens the window now. A call makes one and hands it to all its reads.
    pub fn start() -> Self {
        Self::with_window(BUSY_RETRY_WINDOW)
    }

    pub(crate) fn with_window(window: std::time::Duration) -> Self {
        Self {
            started: std::time::Instant::now(),
            window,
        }
    }

    /// Runs `read` again when the store turn was busy and nothing was
    /// dispatched. After [`BUSY_READ_ATTEMPTS`] tries, or when a retry would
    /// start after the window, the last error is returned unchanged, so the
    /// caller still fails closed. Any other error, and a busy error after
    /// dispatch, is returned at once.
    pub async fn read<T, F, Fut>(&self, what: &str, mut read: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut attempt = 1;
        loop {
            match read().await {
                Err(err) if attempt < BUSY_READ_ATTEMPTS && is_store_busy_pre_dispatch(&err) => {
                    // Jitter keeps callers queued behind the same holder from
                    // coming back at the same instant.
                    let pause = std::time::Duration::from_millis(rand::random_range(100..=300u64));
                    if self.started.elapsed() + pause > self.window {
                        return Err(err);
                    }
                    tracing::debug!(
                        "{what}: store busy on try {attempt} of {BUSY_READ_ATTEMPTS}, retrying in {} ms",
                        pause.as_millis()
                    );
                    tokio::time::sleep(pause).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
}

/// Fails a future that outstays its deadline, with a typed error that says
/// what was waiting and admits the work may still be running.
pub(super) async fn bounded<T>(
    what: &str,
    limit: std::time::Duration,
    dispatched: bool,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(limit, fut).await {
        Ok(result) => result,
        Err(_) => Err(StoreBusy {
            operation: what.to_string(),
            budget: limit,
            dispatched,
            held_by: None,
        }
        .into()),
    }
}

use super::CheckpointLatch;
use super::Dirty;
use super::ENGINE_CALLS_FINISHED;
use super::ENGINE_CALLS_STARTED;
use super::LadybugStore;
use super::MarkDirtyOnDrop;
use super::READ_TURNS_BUSY;
#[cfg(test)]
use super::TURN_WAIT;
use super::WRITE_COLLISION_RETRIES;
use super::WRITE_COLLISIONS;
use super::WRITES_ABANDONED;
use super::acquire_cap_lock_exclusive;
use super::cap_lock_path_for;
use super::compute_cap_lock_deadline;
use super::engine_stats;
use super::explain_engine_error;
use super::is_write_collision;
use super::measure_store_bytes_at;
use super::migration_write_budget;
use super::stop_checkpoints_after_failure;
#[cfg(test)]
use super::store_fault_key;
use super::store_full_error;
use super::stored_registry_row_in_conn;
use super::would_exceed_cap;
use super::write_queue_wait_budget;
use super::write_turn_budget;
#[cfg(test)]
use crate::store::ladybug::fault_injection;
use crate::traits::MemoryPayload;
use lbug::Connection;
use lbug::Database;

impl LadybugStore {
    /// Compatibility entry point for the store-busy contract from main: same
    /// bounded turn and dirty-on-dispatch semantics, with no byte-cap estimate.
    /// New growing writes must use [`Self::write_with_deadline_within_cap`].
    #[track_caller]
    pub(super) fn write_with_deadline<T, F>(
        &self,
        what: &'static str,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        self.write_with_deadline_unmetered(what, f)
    }

    /// Runs a write with a deadline, so a caller is told the database is busy
    /// rather than left holding a connection that never answers. Engine-level
    /// lock waits of two and a half minutes were measured while a burst of
    /// writes was in flight (bead neurostrata-3fi.6).
    ///
    /// The deadline releases the CALLER, not the query: spawn_blocking cannot be
    /// cancelled, so the statement may still land afterwards. The message says
    /// so, because retrying blind could otherwise duplicate work.
    ///
    /// Which is why the writer's turn belongs to the blocking task and not to
    /// the caller. It used to be a guard inside the timed future, so a caller
    /// that gave up released the turn while its statement was still running,
    /// and the next writer promptly opened a second one against an engine that
    /// already had one. That is how a single stalled write became five in a row
    ///: each waited its 30s, gave up, and handed the
    /// turn to the next. Held by the task, the turn is released when the work
    /// actually finishes, so a caller giving up costs a wait instead.
    ///
    /// This variant is EXPLICITLY unmetered: it is only for deletion,
    /// maintenance and open-time writes that must work on an over-cap store.
    /// Every growing write uses [`Self::write_with_deadline_within_cap`] with
    /// a conservative incoming estimate (#453 follow-up).
    #[track_caller]
    pub(super) fn write_with_deadline_unmetered<T, F>(
        &self,
        what: &'static str,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(what, None, false, write_turn_budget(), site, f)
    }

    /// Strict cap admission. A write that would push an under-cap store past
    /// `max_db_bytes` is refused before it reaches the engine.
    #[track_caller]
    pub(super) fn write_with_deadline_within_cap<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: Option<u64>,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(what, incoming_bytes, false, write_turn_budget(), site, f)
    }

    /// Cap admission for writes that must remain possible on an already
    /// over-cap store (single-id deletion, schema init, hygiene repair).
    /// Their WAL growth is still accounted for while the store is under the
    /// cap; once it is over, refusing them would prevent recovery (#453 review).
    #[track_caller]
    pub(super) fn write_with_deadline_recovery<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: u64,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(
            what,
            Some(incoming_bytes),
            true,
            write_turn_budget(),
            site,
            f,
        )
    }

    /// A full-store migration runs under [`migration_write_budget`], not the
    /// per-write budget: it rewrites every row in one turn and is bounded by the
    /// store's size, not by a single statement. Unmetered (the migration must
    /// run on an over-cap store to recover it).
    #[track_caller]
    pub(super) fn write_with_deadline_migration<T, F>(
        &self,
        what: &'static str,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        // Counted at call time: the fn returns the future unpolled so
        // #[track_caller] can see the migration's call site.
        #[cfg(test)]
        self.migration_write_deadline_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.write_with_deadline_admitted(what, None, false, migration_write_budget(), site, f)
    }

    /// Cap-admitted migration: schema init and the first-open migration leg.
    /// Same [`migration_write_budget`] as [`Self::write_with_deadline_migration`],
    /// but with the `max_db_bytes` admission check taken inside the writer turn.
    #[track_caller]
    pub(super) fn write_with_deadline_migration_recovery<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: u64,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.write_with_deadline_admitted(
            what,
            Some(incoming_bytes),
            true,
            migration_write_budget(),
            site,
            f,
        )
    }

    /// [`Self::write_with_deadline_unmetered`] with the `max_db_bytes` admission check
    /// taken inside the *same* exclusive writer turn as the write itself.
    ///
    /// Checking before the turn (as a plain pre-flight does) lets two
    /// concurrent writers each observe the same headroom and both proceed,
    /// overshooting the cap (#414 Fix 2B). Here the second writer cannot read
    /// the store's size until the first writer's turn is released, so the
    /// serialized check sees the bytes the first write left behind.
    pub(super) async fn write_with_deadline_admitted<T, F>(
        &self,
        what: &'static str,
        incoming_bytes: Option<u64>,
        recovery: bool,
        budget: std::time::Duration,
        site: &'static std::panic::Location<'static>,
        f: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> Result<T> + Clone + Send + 'static,
    {
        let write_lock = Arc::clone(&self.write_lock);
        let caller = current_store_caller();
        let write_generation = Arc::clone(&self.write_generation);
        let db = self.db.clone();
        let latch = self.checkpoints.clone();
        let local_path = self.local_path.clone();
        let max_db_bytes = self.max_db_bytes;
        let cap_refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let refused_flag = Arc::clone(&cap_refused);
        // A zero cap is "no bound": admission, its measurement, and the
        // cross-process cap sidecar must not gate (or fail) an uncapped
        // write, e.g. in a directory where the sidecar cannot be created.
        let incoming_bytes = if max_db_bytes == 0 {
            None
        } else {
            incoming_bytes
        };
        let cap_lock_path = incoming_bytes.map(|_| cap_lock_path_for(&local_path));
        let dirty = Arc::clone(&self.dirty);

        // Split queue wait from execution. The queue wait uses a short,
        // independent bound for EVERY admitted write (owner decision F0568):
        // a writer queued behind a stuck holder reports store-busy promptly
        // instead of consuming its full execution budget (30s default, 600s
        // migration). The execution phase gets a FRESH deadline after turn
        // acquisition so queue wait does not consume execution budget.
        // The turn guard stays alive across both phases; no statement is
        // started before the turn is acquired.
        let queue_wait_budget = write_queue_wait_budget();
        let guard = wait_for_turn(
            write_lock,
            &self.turn_holder,
            what,
            queue_wait_budget,
            caller.as_ref(),
        )
        .await?;
        let mut turn = StoreTurn::new(
            HolderMark::claim(&self.turn_holder, what, site, caller.clone()),
            guard,
        );
        // #579: exactly one bump per admitted write turn, after acquisition.
        // A queued write that times out performs no mutation, so it must not
        // move the generation witness the row-identity audit samples; bumping
        // before the wait left an unpaired increment on timeout.
        write_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // MEDIUM 4822961524: pass the *remaining* time from the execution
        // deadline into the spawn_blocking cap-lock acquisition instead of
        // starting a fresh budget, so the worker can't outlive the outer
        // deadline. This deadline starts AFTER queue wait so queue time does
        // not shrink the execution budget.
        let exec_deadline = compute_cap_lock_deadline(budget);

        let outcome = bounded(
            what,
            exec_deadline.saturating_duration_since(std::time::Instant::now()),
            true,
            async move {

            // Serialize the measurement against every handle and process that
            // honours this cap. The in-process turn alone cannot order a second
            // `LadybugStore` opened on the same path (#453 review). An Arc clone
            // travels into the blocking task, so a caller that gives up at the
            // deadline cannot release the OS lock while the detached engine
            // write is still running.
            //
            // Acquisition is deadline-aware: a blocking lock_exclusive() inside
            // spawn_blocking cannot be cancelled by bounded(), so a contended
            // cap-lock would leak a stuck blocking thread past the write budget.
            // Try-lock + short sleeps keeps the guard lifetime semantics while
            // guaranteeing the blocking task exits by the deadline (#515).
            // MEDIUM 4822961524: use remaining time from execution deadline for
            // cap-lock acquisition so the worker can't outlive the write budget.
            let cap_guard = if let Some(lock_path) = cap_lock_path {
                // Execution deadline starts after queue wait; queue time must
                // not shrink cap-lock/statement budget.
                let cap_deadline = exec_deadline;
                // Capture the display path before the closure moves lock_path.
                let lock_path_display = lock_path.display().to_string();
                match tokio::task::spawn_blocking(move || {
                    acquire_cap_lock_exclusive(&lock_path, cap_deadline)
                })
                .await
                {
                    Ok(Ok(file)) => Some(std::sync::Arc::new(file)),
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
                        // MEDIUM 4822961546: lock timeout is a busy/timeout condition,
                        // not store full. Use a distinct error so callers can distinguish.
                        return Err(anyhow::anyhow!(
                            "ERROR [CAP_LOCK_BUSY]: cannot hold cross-process cap lock for {} ({e})",
                            lock_path_display
                        ));
                    }
                    Ok(Err(e)) => {
                        // A permission error, a vanished directory or a full
                        // disk is not contention: mislabelling it busy would
                        // make the caller retry what can never succeed.
                        return Err(anyhow::anyhow!(
                            "ERROR [CAP_LOCK_IO]: cannot open cross-process cap lock for {} ({e})",
                            lock_path_display
                        ));
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!(
                            "ERROR [CAP_LOCK_TASK_FAILED]: cap-lock spawn_blocking failed ({e})"
                        ))
                    }
                }
            } else {
                None
            };

            // The authoritative cap check: both the turn and the file lock are
            // exclusive, so the current bytes cannot change between the check
            // and the write below.
            if let Some(incoming) = incoming_bytes {
                // Fail closed: an unreadable database or WAL must never be
                // treated as empty at the admission point (#453 review).
                let current = measure_store_bytes_at(&local_path).map_err(|e| {
                    anyhow::anyhow!(
                        "ERROR [STORE_FULL]: cannot measure the store before a capped \
                         write ({e}); refusing rather than assuming it is empty"
                    )
                })?;
                // Recovery writes still pay for WAL growth while the store is
                // under the cap. A store already at (or over) the cap must
                // accept schema init and repair writes or it can never be
                // opened or repaired again (#453 re-review).
                let at_or_over_cap = max_db_bytes != 0 && current >= max_db_bytes;
                if (!recovery || !at_or_over_cap)
                    && would_exceed_cap(current, incoming, max_db_bytes)
                {
                    refused_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Err(store_full_error(current, incoming, max_db_bytes));
                }
            }

            // The turn orders our own writers and the file lock orders every
            // other handle that honours the cap. A background checkpoint can
            // still collide at the engine, so wait and retry rather than
            // handing the caller a failure it can do nothing about.
            let mut attempt = 0;
            loop {
                let (returned, result) = Self::write_owning_turn(
                    db.clone(),
                    latch.clone(),
                    Some(Arc::clone(&dirty)),
                    turn,
                    cap_guard.clone(),
                    f.clone(),
                )
                .await?;
                turn = returned;

                match result {
                    Err(e) if is_write_collision(&e) && attempt < WRITE_COLLISION_RETRIES => {
                        WRITE_COLLISIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        attempt += 1;
                        // The turn is held across this pause on purpose: it is
                        // ours until we stop retrying, and nothing is running
                        // inside the engine while we wait.
                        tokio::time::sleep(std::time::Duration::from_millis(25 * attempt as u64))
                            .await;
                    }
                    result => return result,
                }
            }
        })
        .await;
        // Not annotated: this caller held the turn, and its own mark is still
        // in the blocking task, so a holder named here would be itself (or
        // whoever took the turn next). Only the queue wait above names one.

        let refused = cap_refused.load(std::sync::atomic::Ordering::Relaxed);
        if outcome.is_err() && !refused {
            WRITES_ABANDONED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(message) = outcome.as_ref().err().and_then(store_busy_message) {
                tracing::debug!("write turn ended busy: {message}");
            }
            crate::util::stderr_line(format_args!(
                "DIAGNOSTIC: gave up waiting on {} -- engine: {}",
                what,
                engine_stats()
            ));
        }

        // Dirty marking moved into the blocking task: a caller that gave up
        // while queued started no statement, so it marks nothing; a cap
        // refusal likewise never reaches the engine.
        outcome
    }

    /// Runs one attempt on a blocking thread, and gives that thread the
    /// writer's turn for as long as it lasts.
    ///
    /// The turn travels back out with the result so a retry can keep it. A
    /// caller that has stopped waiting never reads that result, so the turn is
    /// dropped when the task completes -- which is exactly when the next writer
    /// should be allowed to start.
    pub(super) async fn write_owning_turn<T, F>(
        db: Arc<Database>,
        latch: CheckpointLatch,
        dirty: Option<Arc<Dirty>>,
        turn: StoreTurn,
        cap_guard: Option<Arc<std::fs::File>>,
        f: F,
    ) -> Result<(StoreTurn, Result<T>)>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        ENGINE_CALLS_STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            // The cap guard is owned by THIS task, not by the awaited future.
            // A timed-out caller drops its Arc, but the writer keeps the OS
            // lock until the engine call returns (#453 re-review).
            let _cap_guard = cap_guard;

            // Bind this engine turn to the store's test-only fault plan, if one
            // is armed. Compiled out of production builds.
            #[cfg(test)]
            let _fault_scope = fault_injection::bind(store_fault_key(&db));
            // The engine runs here, on a blocking-pool thread, and a fault
            // in it is the crash this daemon is known for. The crash handler
            // needs an alternate signal stack bigger than the one the
            // standard library gives a thread, so this thread is given one
            // before it touches the engine. The call is idempotent, so the
            // pool reusing this thread does not leak another stack.
            if let Err(e) = crate::crash::install_alt_stack() {
                tracing::warn!("install_alt_stack failed: {e}");
            }
            let outcome = (|| -> Result<T> {
                let conn = Connection::new(&db)?;
                // Owned by the statement from here on: normal return, error,
                // panic, and a caller that gave up after dispatch all mark
                // dirty; a caller that gave up while queued never got here.
                let _dirty = dirty.map(|dirty| MarkDirtyOnDrop { dirty });
                let result = f(&conn);
                if let Err(e) = &result {
                    stop_checkpoints_after_failure(&conn, &latch, e, false);
                }
                result
            })()
            .map_err(explain_engine_error);
            ENGINE_CALLS_FINISHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (turn, outcome)
        })
        .await
        .map_err(|e| anyhow::anyhow!("the database thread did not finish: {}", e))
    }

    /// Waits for the one store turn with a bounded budget.
    ///
    /// A caller that cannot get the turn hears that the store is busy with a
    /// typed [`StoreBusy`] instead of waiting behind a stalled statement
    /// forever. Nothing is dispatched here, so giving up leaks nothing.
    pub(super) async fn acquire_write_turn_within(
        &self,
        what: &'static str,
        budget: std::time::Duration,
        site: &'static std::panic::Location<'static>,
    ) -> Result<StoreTurn> {
        let caller = current_store_caller();
        let guard = wait_for_turn(
            Arc::clone(&self.write_lock),
            &self.turn_holder,
            what,
            budget,
            caller.as_ref(),
        )
        .await?;
        Ok(StoreTurn::new(
            HolderMark::claim(&self.turn_holder, what, site, caller),
            guard,
        ))
    }

    /// Logs a turn while it is still held too long, so a stuck one shows up
    /// even when no other call waits for it. Runs until it is dropped.
    pub(crate) fn watch_held_turn(
        &self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static + use<> {
        let slot = Arc::clone(&self.turn_holder);
        async move {
            let mut logged = None;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                warn_if_still_held(&slot, &mut logged);
            }
        }
    }

    /// Runs one read with a bounded wait for the turn.
    ///
    /// Only the wait is bounded. Once the turn is acquired the engine call
    /// runs with the same rules as [`Self::with_conn`], which is this method
    /// with [`READ_TURN_BUDGET`]: a slow query is allowed to finish, but a
    /// reader is never left waiting indefinitely behind a held turn.
    #[track_caller]
    pub(super) fn read_with_turn_within<T, F>(
        &self,
        what: &'static str,
        budget: std::time::Duration,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let site = std::panic::Location::caller();
        self.read_with_turn_within_at(what, budget, site, f)
    }

    pub(super) async fn read_with_turn_within_at<T, F>(
        &self,
        what: &'static str,
        budget: std::time::Duration,
        site: &'static std::panic::Location<'static>,
        f: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let db = self.db.clone();
        let latch = self.checkpoints.clone();
        // Held across the engine call on purpose: lbug's C++
        // DictionaryColumn::scan / BufferManager::optimisticRead segfaults
        // when a read Connection races a concurrent write Connection on the
        // same Database, so a reader must not enter the engine while a
        // writer holds the turn. As in `write_owning_turn`, the guard lives
        // inside the blocking task, so a dropped await cannot release it
        // while a statement is still running.
        #[cfg(test)]
        self.read_attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let turn = match self.acquire_write_turn_within(what, budget, site).await {
            Ok(turn) => turn,
            Err(err) => {
                if is_store_busy(&err) {
                    READ_TURNS_BUSY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                return Err(err);
            }
        };
        ENGINE_CALLS_STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            // Bind this engine turn to the store's test-only fault plan, if one
            // is armed. Compiled out of production builds.
            #[cfg(test)]
            let _fault_scope = fault_injection::bind(store_fault_key(&db));
            // As in `with_locked_conn`: the engine runs on this thread, so
            // the crash handler's alternate signal stack is installed here.
            if let Err(e) = crate::crash::install_alt_stack() {
                tracing::warn!("install_alt_stack failed: {e}");
            }
            let outcome = (|| -> Result<T> {
                let conn = Connection::new(&db)?;
                let result = f(&conn);
                if let Err(e) = &result {
                    stop_checkpoints_after_failure(&conn, &latch, e, false);
                }
                result
            })()
            .map_err(explain_engine_error);
            // Counted here rather than after the await: the await is what a
            // deadline drops, and the whole question is whether the work
            // outlives the caller that stopped waiting for it.
            ENGINE_CALLS_FINISHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            outcome
        })
        .await
        .map_err(|e| anyhow::anyhow!("the database thread did not finish: {}", e))?
    }

    /// Runs one piece of database work on a blocking thread.
    ///
    /// Every lbug call is synchronous FFI. Called straight from an async handler
    /// it occupies a tokio worker for as long as the engine takes, and a handful
    /// of concurrent queries can therefore starve the runtime outright: during a
    /// write burst even /health -- an async closure returning a constant -- had
    /// no thread to run on, which is what made the daemon look dead while it was
    /// still listening (bead neurostrata-3fi.6).
    ///
    /// The connection is opened inside the closure on purpose. It borrows the
    /// Database and is not Send, so it must never be created here and moved, nor
    /// held across an await.
    #[track_caller]
    pub(crate) fn with_conn<T, F>(&self, f: F) -> impl std::future::Future<Output = Result<T>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        #[cfg(not(test))]
        let budget = READ_TURN_BUDGET;
        #[cfg(test)]
        let budget = TURN_WAIT.try_with(|wait| *wait).unwrap_or(READ_TURN_BUDGET);
        self.read_with_turn_within("reading the database", budget, f)
    }

    /// The namespace's stored registry row for plain readers and in-place
    /// writers: the canonical derived id counts regardless of shape/activity,
    /// and a single metadata-marked relocated row is found even when inactive.
    /// Ambiguity/read errors propagate.
    pub(super) async fn stored_registry_row(
        &self,
        namespace: &str,
    ) -> Result<Option<(String, MemoryPayload)>> {
        let namespace = namespace.to_string();
        self.with_conn(move |conn| stored_registry_row_in_conn(conn, &namespace))
            .await
    }

    /// Tests only: take the store turn, as a long read elsewhere would.
    #[cfg(test)]
    pub(crate) async fn hold_turn_for_tests(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.write_lock).lock_owned().await
    }

    /// Tests only: how many read turns this store has been asked for, busy
    /// or not, so a test can pin how many times a call waits for the store.
    #[cfg(test)]
    pub(crate) fn read_attempts_for_tests(&self) -> usize {
        self.read_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Commit a write transaction, rolling back on either an inner error or a
/// failed COMMIT. The rollback is best-effort: the original error is the one
/// the caller must see.
pub(super) fn finish_write_tx<T>(conn: &Connection<'_>, result: Result<T>) -> Result<T> {
    match result {
        Ok(value) => match conn.query("COMMIT") {
            Ok(_) => Ok(value),
            Err(error) => {
                let error = anyhow::anyhow!("transaction commit failed: {error}");
                Err(rollback_or_report(conn, error))
            }
        },
        Err(error) => Err(rollback_or_report(conn, error)),
    }
}

/// Roll back after a failed write and never swallow the rollback's own
/// failure: a transaction left open (or half-rolled-back) is exactly the
/// state an operator needs to hear about, so it is attached as context to
/// the primary error instead of being dropped.
pub(super) fn rollback_or_report(conn: &Connection<'_>, error: anyhow::Error) -> anyhow::Error {
    match conn.query("ROLLBACK") {
        Ok(_) => error,
        Err(rollback_error) => {
            let message = format!("{error}; transaction rollback also failed: {rollback_error}");
            error.context(message)
        }
    }
}

/// Roll back a failed action write without swallowing the rollback's own
/// failure. `ActionError` is a closed vocabulary, so the primary variant is
/// preserved: a `Storage` message carries the appended rollback failure, and
/// any other variant is reported through the log instead of being rewritten.
pub(super) fn rollback_or_report_action(
    conn: &Connection<'_>,
    error: crate::rdf::action::ActionError,
) -> crate::rdf::action::ActionError {
    use crate::rdf::action::ActionError;
    match conn.query("ROLLBACK") {
        Ok(_) => error,
        Err(rollback_error) => match error {
            ActionError::Storage(message) => ActionError::Storage(format!(
                "{message}; transaction rollback also failed: {rollback_error}"
            )),
            other => {
                tracing::error!(
                    "action transaction rollback also failed after '{other}': {rollback_error}"
                );
                other
            }
        },
    }
}

pub(super) fn strip_iri_token(value: &str) -> &str {
    value
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(value)
}
