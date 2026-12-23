use anyhow::Result;
use std::sync::Arc;

/// The request that is using the store: a label such as
/// "mcp:neurostrata_search_memory", "http:/validate" or
/// "subscriber:guard_event_log", and the namespace it works in, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoreCaller {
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
    if let Some(holder) = released {
        if holder.since.elapsed() > LONG_TURN_WARN {
            tracing::warn!("long store turn: {}", holder.describe_full());
        }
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
/// that finished before it. The window runs from [`BusyRetry::start`], and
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
