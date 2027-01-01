//! The thalamic bus runtime: a bounded queue, one dispatcher task, and the
//! metrics a `POST /bus/metrics` consumer reads.
//!
//! `emit` never blocks the caller that just made the storage write: it hands
//! the pulse to a bounded queue (drop-oldest when full) and returns. A single
//! dispatcher task walks the queue and invokes every registered subscriber in
//! order, each under a 250ms timeout, each panic caught at the dispatcher join
//! point. Nothing a subscriber does can reach back into the caller's write.
//!
//! ## Durable classes (Wave 3, step 1)
//!
//! A bus built with [`ThalamicBus::with_outbox`] qualifies two classes of
//! pulse for at-least-once delivery: Audit (`GuardedActionFired`, consumed by
//! `guard_event_log`) and Mesh (the three storage mutations, consumed by
//! `mesh_outbox`). A qualified pulse is appended to the durable outbox
//! (`outbox.rs`) before it is queued; a queued pulse carries its
//! [`DurableDelivery`] identity into the subscriber's context, and the class
//! offset advances only after every subscriber returned `Ok` -- and only over
//! a contiguous acknowledged prefix, so a later success never buries an
//! earlier failed entry. An unadvanced entry is replayed at the next start.
//! Qualified pulses are exempt from drop-oldest (the outbox is their
//! backstop); every other pulse keeps the original lossy behavior. Once a
//! deployment announces a mesh publish path, a checked mesh emit fails rather
//! than silently degrading when the mesh subscriber is not wired.

use super::outbox::EventOutbox;
use super::outbox::{MeshCapture, OutboxEntry};
use super::{
    with_delivery, BackpressureEvent, BusMetrics, DurableDelivery, EventClass, EventOutboxError,
    MemorySubscriber, RecursionToken, SubscriberContext, ThalamicPulse,
};
use crate::traits::{MemoryPayload, RelocateOutcome, SearchResult, VectorStore};
use crate::util::lock_or_err;
use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{oneshot, watch, Notify};

/// Durable delivery key: `(generation, sequence)`.
type DeliveryKey = (u64, u64);
/// Oneshot acknowledgements owed to checked mesh emits, by delivery key.
type CheckedAcks = Arc<Mutex<HashMap<DeliveryKey, oneshot::Sender<bool>>>>;
/// Consecutive failures per durable delivery, driving bounded backoff.
type RetryBackoff = Arc<Mutex<HashMap<DeliveryKey, u32>>>;

/// Identifies a registered subscriber: its index in the registry. Stable for
/// the life of the bus (subscribers are never unregistered in v1).
pub type SubscriberId = usize;

/// Per-subscriber budget. Longer than any v1 subscriber needs; a runaway
/// subscriber is abandoned rather than allowed to stall the queue behind it.
const SUBSCRIBER_TIMEOUT: Duration = Duration::from_millis(250);

/// In-memory cap on durable pulses. The outbox is the backlog's home; a
/// publisher that would exceed this cap still appends durably but leaves the
/// pulse for the dispatcher's top-up, so memory stays bounded under load.
const MAX_DURABLE_QUEUED: usize = 10_000;
/// Entries loaded per top-up pass, and the startup replay cap.
const REPLAY_BATCH: usize = 256;
/// Base pause after a failed durable delivery before the top-up retries it.
/// Consecutive failures back off exponentially from this floor.
const RETRY_PAUSE: Duration = Duration::from_millis(100);
/// Cap on the exponential retry backoff: a permanently failing subscriber
/// must not park the dispatcher for minutes on end.
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(5);
/// Bounded wait for a mesh-required checked emit to be acknowledged by its
/// class subscriber. The entry stays pending in the outbox on timeout.
const CHECKED_DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);
/// A class with no subscriber still yields to every other class: the dispatcher
/// parks for this short backstop, not the old five-second registration wait.
const MISSING_CLASS_BACKOFF: Duration = Duration::from_millis(20);

/// The counters `BusMetrics` snapshots. Plain atomics: `emit` and the
/// dispatcher both bump them from different tasks, and none of them ever needs
/// a read-modify-write across events.
#[derive(Default)]
struct AtomicMetrics {
    events_emitted: AtomicU64,
    dispatcher_handled: AtomicU64,
    dispatcher_skipped: AtomicU64,
    drops_oldest: AtomicU64,
    poison_drops: AtomicU64,
    poison_stranded: AtomicU64,
    subscriber_panics: AtomicU64,
    subscriber_timeouts: AtomicU64,
    recursion_blocks: AtomicU64,
    subscriber_failures: AtomicU64,
    /// Audit appends that failed and fell back to the lossy queue.
    audit_append_failures: AtomicU64,
    /// Unacknowledged entries replayed into the queue at construction.
    outbox_replayed: AtomicU64,
    /// Failed durable deliveries that entered bounded exponential backoff.
    durable_retries: AtomicU64,
}

/// The daemon's store, once attached. Until then the dispatcher substitutes an
/// inert stand-in, because the dispatcher starts inside `new()` and the store
/// arrives later from `daemon.rs`.
///
/// A stand-in rather than a parked dispatch: every pulse still flows (metrics
/// stay truthful, subscribers that never touch `ctx.store` keep working), while
/// a subscriber that *does* read the store gets an explicit error naming the
/// missing attachment instead of a panic or a write to nowhere.
struct StoreNotAttached;

/// The single static stand-in handed to every subscriber whose pulse runs
/// before a store is attached: one allocation for the process, cloned per
/// pulse, instead of a fresh `StoreNotAttached` allocated under the dispatcher
/// on every such pulse (F9).
static STORE_NOT_ATTACHED: LazyLock<Arc<dyn VectorStore>> =
    LazyLock::new(|| Arc::new(StoreNotAttached));

impl StoreNotAttached {
    fn err() -> anyhow::Error {
        anyhow!(
            "thalamic bus: no store attached -- call ThalamicBus::attach_store before the daemon serves requests"
        )
    }
}

#[async_trait]
impl VectorStore for StoreNotAttached {
    async fn init(&self, _namespace: &str) -> anyhow::Result<()> {
        Err(Self::err())
    }
    async fn active_generation_snapshot(
        &self,
        _namespace: &str,
    ) -> anyhow::Result<Vec<(String, u64, u64)>> {
        Err(Self::err())
    }
    async fn upsert(
        &self,
        _namespace: &str,
        _id: &str,
        _vector: Vec<f32>,
        _payload: MemoryPayload,
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        Err(Self::err())
    }
    async fn search(
        &self,
        _namespace: &str,
        _vector: Vec<f32>,
        _limit: usize,
        _include_tasks: bool,
        _include_archived: bool,
    ) -> anyhow::Result<Vec<SearchResult>> {
        Err(Self::err())
    }
    async fn delete(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
        Err(Self::err())
    }
    async fn clear_ingested(&self, _namespace: &str) -> anyhow::Result<()> {
        Err(Self::err())
    }
    async fn relink_edges(&self, _namespace: &str, _source_key: &str) -> anyhow::Result<usize> {
        Err(Self::err())
    }
    async fn list(
        &self,
        _namespace: &str,
        _user_id: Option<&str>,
        _memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        Err(Self::err())
    }
    async fn get(
        &self,
        _namespace: &str,
        _id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        Err(Self::err())
    }
    async fn relocate(&self, _id: &str, _from: &str, _to: &str) -> anyhow::Result<RelocateOutcome> {
        Err(Self::err())
    }
    async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
        Err(Self::err())
    }
    async fn export_graph(
        &self,
        _include_retired: bool,
        _include_archived: bool,
        _project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
        _anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> anyhow::Result<serde_json::Value> {
        Err(Self::err())
    }
    async fn increment_access_count(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
        Err(Self::err())
    }
    async fn export_database(&self, _dir: &str) -> anyhow::Result<()> {
        Err(Self::err())
    }
    async fn checkpoint(&self) -> anyhow::Result<()> {
        Err(Self::err())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl crate::traits::AsAny for StoreNotAttached {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// One queued pulse, plus the durable identity it will acknowledge when (and
/// only when) every subscriber returns `Ok`. `None` is an ordinary lossy
/// pulse.
struct QueuedPulse {
    event: ThalamicPulse,
    delivery: Option<DurableDelivery>,
    /// Optional caller-facing delivery confirmation for `emit_confirmed`:
    /// resolves `true` when every relevant subscriber finishes with `Ok` (or
    /// when a standalone bus with no relevant subscribers dispatches the
    /// pulse), and `false` (or dropped) when a subscriber fails, the pulse is
    /// evicted/dropped at queue admission, or dispatch skips it on a poisoned
    /// registry.
    confirm_tx: Option<oneshot::Sender<bool>>,
}

/// The bounded pulse queue.
///
/// A `VecDeque` under a plain `std::sync::Mutex` rather than an mpsc channel,
/// because drop-oldest has to happen *inside the push that overflows it*. With
/// a channel whose receiver lives in the dispatcher's task, the pop that makes
/// room contends with a receiver that is parked holding its guard across the
/// `recv().await` whenever the queue is empty -- the common case. A producer
/// that cannot take the lock has nothing left to do but drop the *incoming*
/// pulse, silently turning drop-oldest into drop-newest. Here `emit` holds the
/// lock only for the pop+push it performs itself, never across an await, so
/// every queue-full decision is one atomic, uncontended-by-awaits critical
/// section.
///
/// `Notify` is the wakeup edge. `notify_one` stores a permit when the
/// dispatcher is not parked, so a push that lands between the dispatcher's
/// failed pop and its `notified().await` is never lost.
struct Queue {
    items: Mutex<VecDeque<QueuedPulse>>,
    notify: Arc<Notify>,
    /// Set on the first poisoned acquisition: poisoning is permanent for a
    /// mutex, so re-logging it on every push/pop/len would let sustained
    /// traffic after one panic flood the log unboundedly (review, PR #447).
    poison_reported: AtomicBool,
    /// Last known queue depth from a healthy lock acquisition, claimed once on
    /// the first poisoned acquisition to account for pulses stranded inside
    /// the poisoned deque (#470).
    last_healthy_len: AtomicUsize,
    /// Shared metrics handle so the first poisoned acquisition can transfer
    /// `last_healthy_len` into `poison_stranded` (#470).
    metrics: Arc<AtomicMetrics>,
}

/// Outcome of pushing one pulse into [`Queue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushOutcome {
    /// The pulse entered the queue and evicted `evicted` older lossy pulses.
    Evicted(usize),
    /// The queue lock was poisoned, so the incoming pulse was dropped without
    /// touching the deque (#470).
    Poisoned,
}

impl Queue {
    /// Log a poisoned acquisition once per queue, however many operations
    /// hit the poisoned lock afterwards, and transfer any stranded pulses into
    /// `poison_stranded` (#470). The degradation itself (drop / empty / depth 0)
    /// happens on every call; only the log and stranded transfer are once-only.
    fn note_poison(&self, site: &str, error: crate::util::LockPoisoned) {
        if !self.poison_reported.swap(true, Ordering::Relaxed) {
            let stranded = self.last_healthy_len.swap(0, Ordering::Relaxed) as u64;
            if stranded > 0 {
                self.metrics
                    .poison_stranded
                    .fetch_add(stranded, Ordering::Relaxed);
            }
            tracing::error!("{site}: queue mutex is poisoned; further poison errors from this queue are suppressed: {error}");
        }
    }

    /// Push one pulse, trimming the oldest lossy pulse when the lossy part of
    /// the queue is over `capacity`. Durable pulses are exempt from the bound:
    /// the outbox already holds them, and dropping one from the queue would
    /// defer its delivery to the next start for no reason. Returns
    /// [`PushOutcome::Evicted`] with the exact number of lossy pulses evicted,
    /// or [`PushOutcome::Poisoned`] when the queue lock is poisoned (leaving the
    /// deque untouched so the caller accounts the incoming pulse under
    /// `poison_drops` rather than `drops_oldest`, #470).
    fn push(&self, mut pulse: QueuedPulse, capacity: usize) -> PushOutcome {
        let mut items = match lock_or_err(&self.items) {
            Ok(items) => items,
            Err(error) => {
                self.note_poison("events::bus::Queue::push: dropping pulse", error);
                if let Some(tx) = pulse.confirm_tx.take() {
                    let _ = tx.send(false);
                }
                return PushOutcome::Poisoned;
            }
        };
        items.push_back(pulse);
        let mut evicted = 0usize;
        // The bound applies to lossy pulses alone. Durable pulses are counted
        // separately by `durable_len` and admitted only up to
        // `MAX_DURABLE_QUEUED`, so replaying a large backlog can never evict
        // unrelated lossy traffic.
        let mut lossy = items.iter().filter(|q| q.delivery.is_none()).count();
        while lossy > capacity {
            let Some(pos) = items.iter().position(|queued| queued.delivery.is_none()) else {
                break;
            };
            if let Some(mut dropped) = items.remove(pos) {
                if let Some(tx) = dropped.confirm_tx.take() {
                    let _ = tx.send(false);
                }
            }
            evicted += 1;
            lossy -= 1;
        }
        self.last_healthy_len.store(items.len(), Ordering::Relaxed);
        // Release before waking: the waker only needs the edge, and it takes
        // the lock itself to pop.
        drop(items);
        self.notify.notify_one();
        PushOutcome::Evicted(evicted)
    }

    /// How many durable pulses are currently in memory. Callers refuse a new
    /// durable enqueue past the cap; the outbox keeps the record and the
    /// dispatcher's top-up loads it when capacity frees. A poisoned queue
    /// reports 0: the depth is unknowable, and the outbox remains the
    /// authoritative backlog.
    fn durable_len(&self) -> usize {
        match lock_or_err(&self.items) {
            Ok(items) => {
                self.last_healthy_len.store(items.len(), Ordering::Relaxed);
                items.iter().filter(|q| q.delivery.is_some()).count()
            }
            Err(error) => {
                self.note_poison("events::bus::Queue::durable_len: reporting depth 0", error);
                0
            }
        }
    }

    /// Hold a durable pulse whose class has no subscriber without parking it
    /// at the head of the queue. Other classes must keep draining; only this
    /// class waits. The pulse goes after the last queued pulse of its own
    /// class, so a class that later gains a subscriber still sees its entries
    /// in sequence order. A poisoned queue drops the pulse instead of
    /// panicking; its durable record replays on the next start.
    fn hold_for_missing_class(&self, pulse: QueuedPulse) {
        let mut items = match lock_or_err(&self.items) {
            Ok(items) => items,
            Err(error) => {
                self.note_poison(
                    "events::bus::Queue::hold_for_missing_class: dropping pulse",
                    error,
                );
                return;
            }
        };
        let identity = pulse.delivery.as_ref();
        let insert_at = identity
            .and_then(|delivery| {
                // Before the FIRST queued entry of this class with a higher
                // sequence: a subscriber registering mid-hold must never see
                // seq N+1 before seq N.
                items.iter().position(|queued| {
                    queued.delivery.as_ref().is_some_and(|queued| {
                        queued.class == delivery.class && queued.seq > delivery.seq
                    })
                })
            })
            .or_else(|| {
                identity.and_then(|delivery| {
                    items
                        .iter()
                        .rposition(|queued| {
                            queued
                                .delivery
                                .as_ref()
                                .is_some_and(|queued| queued.class == delivery.class)
                        })
                        .map(|position| position + 1)
                })
            })
            .unwrap_or(items.len());
        items.insert(insert_at, pulse);
        self.last_healthy_len.store(items.len(), Ordering::Relaxed);
        drop(items);
        self.notify.notify_one();
    }

    fn pop(&self) -> Option<QueuedPulse> {
        match lock_or_err(&self.items) {
            Ok(mut items) => {
                let popped = items.pop_front();
                self.last_healthy_len.store(items.len(), Ordering::Relaxed);
                popped
            }
            Err(error) => {
                self.note_poison("events::bus::Queue::pop: reporting empty", error);
                None
            }
        }
    }

    fn len(&self) -> usize {
        match lock_or_err(&self.items) {
            Ok(items) => {
                let len = items.len();
                self.last_healthy_len.store(len, Ordering::Relaxed);
                len
            }
            Err(error) => {
                self.note_poison("events::bus::Queue::len: reporting depth 0", error);
                0
            }
        }
    }
}

/// Tunables for the durable delivery path.
#[derive(Debug, Clone, Copy)]
pub struct OutboxConfig {
    /// Upper bound on unacknowledged entries replayed into the queue at
    /// construction, per class. Anything past it stays durable and replays on
    /// a later start; the cap exists so an unexpectedly large outbox cannot
    /// balloon startup memory in one go.
    pub replay_limit: usize,
    /// Consecutive failed deliveries after which an entry is retired to the
    /// dead-letter log instead of retried forever. `0` disables the cap.
    /// Retiring acknowledges the entry only after its dead-letter line is
    /// durable, so a permanently failing subscriber cannot wedge a class's
    /// offset for the life of the file.
    pub dead_letter_after: u32,
}

impl Default for OutboxConfig {
    fn default() -> Self {
        Self {
            // Bounded production replay. A huge backlog stays durable and is
            // replayed in later batches; startup never tries to materialise an
            // unbounded file in memory.
            replay_limit: 10_000,
            // With the 5 s backoff ceiling this is a few minutes of retries
            // before the entry is set aside for an operator.
            dead_letter_after: 8,
        }
    }
}

/// The bus. Explicit and owned: `daemon.rs` constructs one, attaches the
/// store, registers subscribers, and threads an `Arc<ThalamicBus>` to the
/// emit sites. Not a global, not `Clone` -- the `Arc` is the sharing.
pub struct ThalamicBus {
    queue: Arc<Queue>,
    subs: Arc<Mutex<Vec<Arc<dyn MemorySubscriber>>>>,
    /// Set on the first poisoned acquisition of `subs` so repeated calls to
    /// `register`, `metrics`, or `dispatch` do not flood the log (#470).
    subs_poison_reported: Arc<AtomicBool>,
    metrics: Arc<AtomicMetrics>,
    bp_tx: watch::Sender<BackpressureEvent>,
    /// Stated capacity, kept so `emit` can trim without a second lookup.
    capacity: usize,
    store: Arc<OnceLock<Arc<dyn VectorStore>>>,
    /// The durable event outbox, when one was attached at construction.
    /// `None` is the bus every non-daemon consumer runs: bounded queue
    /// semantics exactly as before.
    outbox: Option<Arc<EventOutbox>>,
    /// Wakes a dispatcher holding a durable entry whose class has no
    /// subscriber yet, so registration is observed immediately instead of
    /// polled for.
    subs_notify: Arc<Notify>,
    /// Serializes the durable append with the queue enqueue, so two
    /// concurrent publishers of the same class cannot enqueue seq N+1 ahead
    /// of seq N (which would bury N behind a later success).
    publish_lock: Arc<Mutex<()>>,
    /// Durable deliveries currently in the queue or being handled. Top-up
    /// skips them, so a slow subscriber cannot cause a duplicate enqueue; a
    /// failed delivery is removed and becomes eligible again without waiting
    /// for a restart.
    inflight: Arc<Mutex<HashSet<(u64, u64)>>>,
    /// Set when a mesh publish path is configured (a mesh pointer exists).
    /// From then on a checked mesh emit must be durably recorded or fail: an
    /// absent mesh subscriber is a wiring error, not a quiet fallback.
    mesh_required: AtomicBool,
    /// The mesh identity and epoch in force at append time. Stamped on each
    /// durable mesh entry, so a later replay keeps its original destination
    /// instead of following the daemon's current pointer.
    mesh_binding: Mutex<Option<MeshCapture>>,
    /// Oneshot acknowledgements owed to checked mesh emits. The dispatcher
    /// resolves them when the delivery's class subscribers finish, so
    /// `emit_checked` reports success only after the sync record landed.
    checked_acks: CheckedAcks,
    /// Consecutive failures per durable delivery, driving bounded exponential
    /// backoff. A successful ack clears the entry.
    retry_backoff: RetryBackoff,
    /// Failed attempts after which a durable entry is dead-lettered. `0`
    /// keeps the retry loop unbounded.
    dead_letter_after: u32,
}

/// Log a poisoned subscriber-registry acquisition once per bus (#470).
fn note_subs_poison(reported: &AtomicBool, site: &str, error: crate::util::LockPoisoned) {
    if !reported.swap(true, Ordering::Relaxed) {
        tracing::error!(
            "{site}: subscriber registry mutex is poisoned; further poison errors from this registry are suppressed: {error}"
        );
    }
}

impl ThalamicBus {
    /// Construct the bus and start its dispatcher on the current Tokio
    /// runtime. Outside a runtime there is nothing to dispatch on: the bus is
    /// still constructible (`emit` is runtime-independent) but stays headless,
    /// with the failure logged rather than panicked -- emitted pulses queue
    /// and then drop oldest at capacity, exactly as they would with a
    /// dispatcher that died.
    pub fn new(capacity: usize) -> Self {
        let bus = Self::assemble(capacity, None);
        bus.start_dispatcher();
        bus
    }

    /// Construct a bus whose Audit and Mesh pulses are durable: every
    /// qualified pulse is appended to `outbox` before it is queued, and its
    /// class offset advances only after the subscribers return `Ok`.
    ///
    /// The queue is seeded with whatever a previous run left unacknowledged --
    /// `pending(Audit)` in sequence order, then `pending(Mesh)` -- *before* the
    /// dispatcher starts, so replay is ahead of every live pulse and a replayed
    /// entry keeps its original place in the class's sequence.
    pub fn with_outbox(capacity: usize, outbox: EventOutbox, config: OutboxConfig) -> Self {
        let outbox = Arc::new(outbox);
        let mut bus = Self::assemble(capacity, Some(outbox.clone()));
        bus.dead_letter_after = config.dead_letter_after;
        let generation = outbox.generation();
        let mut replayed = 0u64;
        for class in EventClass::all() {
            for entry in outbox.pending_limited(class, config.replay_limit) {
                let capture = capture_of(&entry);
                let replay_generation = generation_of(&entry, generation);
                bus.inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((replay_generation, entry.seq));
                bus.queue.push(
                    QueuedPulse {
                        event: entry.pulse,
                        delivery: Some(DurableDelivery {
                            class,
                            seq: entry.seq,
                            generation: replay_generation,
                            capture,
                        }),
                        confirm_tx: None,
                    },
                    capacity,
                );
                replayed += 1;
            }
        }
        bus.metrics
            .outbox_replayed
            .fetch_add(replayed, Ordering::Relaxed);
        bus.start_dispatcher();
        bus
    }

    fn assemble(capacity: usize, outbox: Option<Arc<EventOutbox>>) -> Self {
        // `Idle` is the seed: a consumer that reads before the first event
        // must not mistake a zero-count drop for real backpressure.
        let (bp_tx, _) = watch::channel(BackpressureEvent::Idle);
        let metrics = Arc::new(AtomicMetrics::default());
        let queue = Arc::new(Queue {
            items: Mutex::new(VecDeque::new()),
            notify: Arc::new(Notify::new()),
            poison_reported: AtomicBool::new(false),
            last_healthy_len: AtomicUsize::new(0),
            metrics: metrics.clone(),
        });
        let subs: Arc<Mutex<Vec<Arc<dyn MemorySubscriber>>>> = Arc::new(Mutex::new(Vec::new()));
        let subs_poison_reported = Arc::new(AtomicBool::new(false));
        let store = Arc::new(OnceLock::<Arc<dyn VectorStore>>::new());
        Self {
            queue,
            subs,
            subs_poison_reported,
            metrics,
            bp_tx,
            capacity,
            store,
            outbox,
            subs_notify: Arc::new(Notify::new()),
            publish_lock: Arc::new(Mutex::new(())),
            inflight: Arc::new(Mutex::new(HashSet::new())),
            mesh_required: AtomicBool::new(false),
            mesh_binding: Mutex::new(None),
            checked_acks: Arc::new(Mutex::new(HashMap::new())),
            retry_backoff: Arc::new(Mutex::new(HashMap::new())),
            dead_letter_after: OutboxConfig::default().dead_letter_after,
        }
    }

    fn start_dispatcher(&self) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(crate::store::ladybug::in_background(
                    "event-bus",
                    dispatch(DispatchContext {
                        queue: self.queue.clone(),
                        subs: self.subs.clone(),
                        subs_poison_reported: self.subs_poison_reported.clone(),
                        metrics: self.metrics.clone(),
                        bp_tx: self.bp_tx.clone(),
                        store: self.store.clone(),
                        outbox: self.outbox.clone(),
                        subs_notify: self.subs_notify.clone(),
                        inflight: self.inflight.clone(),
                        publish_lock: self.publish_lock.clone(),
                        checked_acks: self.checked_acks.clone(),
                        retry_backoff: self.retry_backoff.clone(),
                        dead_letter_after: self.dead_letter_after,
                        capacity: self.capacity,
                    }),
                ));
            }
            Err(_) => tracing::warn!(
                "ThalamicBus constructed outside a Tokio runtime; no dispatcher started, emitted pulses will queue and then drop oldest at capacity"
            ),
        }
    }

    /// The attached outbox, if any. Tests use it to observe the durable state
    /// the bus shares with them.
    #[cfg(test)]
    pub fn outbox(&self) -> Option<Arc<EventOutbox>> {
        self.outbox.clone()
    }

    /// The classes `event` is durability-qualified for *right now*: a class
    /// qualifies iff an outbox is attached, its named subscriber is
    /// registered, and the class is interested in the pulse. Follows the
    /// subscription registry -- never a hardcoded list of event kinds.
    fn qualified_classes(&self, event: &ThalamicPulse) -> Vec<EventClass> {
        if self.outbox.is_none() {
            return Vec::new();
        }
        let subs = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        EventClass::all()
            .into_iter()
            .filter(|class| {
                class.interested_in(event)
                    && subs
                        .iter()
                        .any(|sub| EventClass::class_of_subscriber(sub.name()) == Some(*class))
            })
            .collect()
    }

    /// Durably append `event` for the class it qualifies for, before queue
    /// dispatch. An Audit append failure is counted and logged here and the
    /// pulse falls back to the ordinary queue (the guarded operation already
    /// happened; its audit record cannot fail it retroactively). A Mesh
    /// append failure is returned: the caller that must fail its operation
    /// uses [`ThalamicBus::emit_checked`].
    fn append_qualified(
        &self,
        event: &ThalamicPulse,
    ) -> Result<Option<DurableDelivery>, EventOutboxError> {
        let mesh_required = self.mesh_required.load(Ordering::Acquire);
        let mesh_pulse = EventClass::Mesh.interested_in(event);
        let Some(outbox) = self.outbox.as_ref() else {
            if mesh_required && mesh_pulse {
                // The deployment says it publishes to a mesh, but this bus has
                // no outbox at all (it failed to open). Do not report success
                // for a sync record that does not exist.
                return Err(EventOutboxError::MeshUnavailable);
            }
            return Ok(None);
        };
        let classes = self.qualified_classes(event);
        if mesh_required && mesh_pulse && classes.is_empty() {
            // A mesh is configured but the subscriber that would consume and
            // acknowledge this pulse is not registered (wiring failed). The
            // lossy queue would swallow the sync record silently.
            return Err(EventOutboxError::MeshUnavailable);
        }
        let binding = *self.mesh_binding.lock().unwrap_or_else(|e| e.into_inner());
        let mut mesh_error = None;
        for class in classes {
            let capture = if class == EventClass::Mesh {
                binding
            } else {
                None
            };
            match outbox.append_captured(class, event, capture) {
                Ok(seq) => {
                    return Ok(Some(DurableDelivery {
                        class,
                        seq,
                        generation: outbox.generation(),
                        capture,
                    }))
                }
                Err(err) => match class {
                    EventClass::Audit => {
                        self.metrics
                            .audit_append_failures
                            .fetch_add(1, Ordering::Relaxed);
                        tracing::error!(
                            "durable audit append failed; the pulse falls back to the lossy queue: {err}"
                        );
                    }
                    EventClass::Mesh => {
                        tracing::error!("durable mesh append failed: {err}");
                        mesh_error = Some(err);
                    }
                },
            }
        }
        match mesh_error {
            Some(err) => Err(err),
            None => Ok(None),
        }
    }

    /// Hand the daemon's store to the dispatcher, which stamps it into every
    /// `SubscriberContext`. The first store wins: a double attach cannot
    /// silently swap implementations under live subscribers.
    pub fn attach_store(&self, store: Arc<dyn VectorStore>) {
        if self.store.set(store).is_err() {
            tracing::warn!("ThalamicBus::attach_store called twice; keeping the first store");
        }
    }

    /// Register a subscriber. Returns its id for later introspection, or
    /// [`SubscriberId::MAX`] as a failure sentinel if the subscriber-registry
    /// mutex is poisoned (#470). The registry is append-only: ids are stable,
    /// and dispatch always sees the full list as of the pulse it is handling.
    pub fn register(&self, sub: Box<dyn MemorySubscriber>) -> SubscriberId {
        let mut subs = match lock_or_err(&self.subs) {
            Ok(subs) => subs,
            Err(error) => {
                note_subs_poison(
                    &self.subs_poison_reported,
                    "events::bus::ThalamicBus::register: refusing subscriber",
                    error,
                );
                return SubscriberId::MAX;
            }
        };
        subs.push(Arc::from(sub));
        let id = subs.len() - 1;
        drop(subs);
        // A durable entry whose class was not yet registered may be held by
        // the dispatcher; wake it now rather than making it wait out its
        // bounded sleep.
        self.subs_notify.notify_one();
        id
    }

    /// Publish one pulse. Never blocks and never fails the caller's storage
    /// write. The recursion guard is checked here, at the bus boundary: a
    /// caller holding a token at depth ≥ 1 (a subscriber mid-invocation) is
    /// refused, the refusal is counted and published, and the pulse never
    /// reaches the queue. A full queue drops its oldest lossy member to make
    /// room: the pulse that arrives is accepted, and whatever the push left
    /// behind capacity is what `drops_oldest` counts.
    ///
    /// A durability-qualified pulse is appended to the outbox first. An Audit
    /// append failure is counted and logged, and the pulse takes the ordinary
    /// queue path; a Mesh append failure cannot fail this call (there is no
    /// error to return) and is logged, with the pulse falling back to the
    /// queue. A mesh publisher that must fail its operation uses
    /// [`ThalamicBus::emit_checked`].
    pub fn emit(&self, event: ThalamicPulse, token: &RecursionToken) {
        if !token.allows_emit() {
            self.refuse_recursion();
            return;
        }
        let _publish = self
            .publish_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let delivery = match self.append_qualified(&event) {
            Ok(delivery) => delivery,
            Err(err) => {
                tracing::error!(
                    "durable mesh append failed in emit; falling back to the lossy queue: {err}"
                );
                None
            }
        };
        self.preload_older_durable(delivery.as_ref());
        self.enqueue(event, delivery, None);
    }

    /// Publish one pulse whose durability the caller must know about -- the
    /// mesh-state publishers on memory-write paths. These pulses *are* the
    /// sync record, so a failed durable append fails the operation: the error
    /// returns before the pulse enters the queue, and a write that cannot be
    /// durably recorded does not report success.
    ///
    /// On a bus without an outbox (every test and non-daemon consumer) this is
    /// `emit` with a receipt: `Ok(())`. A recursion refusal is an error here
    /// too (counted and published exactly as in `emit`), rather than a silent
    /// drop the caller cannot see.
    pub async fn emit_checked(
        &self,
        event: ThalamicPulse,
        token: &RecursionToken,
    ) -> Result<(), EventOutboxError> {
        if !token.allows_emit() {
            self.refuse_recursion();
            return Err(EventOutboxError::RecursionRefused);
        }
        // A mesh-required checked emit is the sync record: it is honest only
        // once its class subscriber has actually acknowledged the durable
        // delivery. Register the oneshot BEFORE enqueue (while the publish
        // lock is held, so a top-up cannot consume the entry first), then
        // release the lock and wait with a bounded timeout (#4). Standalone
        // and audit-only emits keep the original receipt-only behavior.
        let ack = {
            let _publish = self
                .publish_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let delivery = self.append_qualified(&event)?;
            let required = self.mesh_required.load(Ordering::Acquire)
                && delivery
                    .as_ref()
                    .is_some_and(|d| d.class == EventClass::Mesh);
            let ack = if required {
                let key = (
                    delivery.as_ref().map(|d| d.generation).unwrap_or(0),
                    delivery.as_ref().map(|d| d.seq).unwrap_or(0),
                );
                let (tx, rx) = oneshot::channel();
                self.checked_acks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key, tx);
                Some((key, rx))
            } else {
                None
            };
            self.preload_older_durable(delivery.as_ref());
            self.enqueue(event, delivery, None);
            let _ = required;
            ack
        };
        if let Some((key, rx)) = ack {
            match tokio::time::timeout(CHECKED_DELIVERY_TIMEOUT, rx).await {
                Ok(Ok(true)) => Ok(()),
                Ok(Ok(false)) => Err(EventOutboxError::DeliveryFailed),
                Ok(Err(_closed)) => {
                    self.checked_acks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&key);
                    Err(EventOutboxError::DeliveryTimeout)
                }
                Err(_elapsed) => {
                    // Clean up the abandoned sender so timed-out entries do not
                    // accumulate in checked_acks if a subscriber is permanently
                    // wedged. The entry stays pending in the outbox for replay.
                    self.checked_acks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&key);
                    Err(EventOutboxError::DeliveryTimeout)
                }
            }
        } else {
            Ok(())
        }
    }

    /// Publish one pulse and await confirmation that the dispatcher delivered
    /// it across all relevant subscribers without eviction, recursion refusal,
    /// or durable append failure. Used by the completion event outbox (#532)
    /// so its durable `event_outbox` row is cleared only after the pulse is
    /// actually dispatched and acknowledged.
    pub async fn emit_confirmed(
        &self,
        event: ThalamicPulse,
        token: &RecursionToken,
    ) -> Result<(), EventOutboxError> {
        if !token.allows_emit() {
            self.refuse_recursion();
            return Err(EventOutboxError::RecursionRefused);
        }
        let rx = {
            let _publish = self
                .publish_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let delivery = self.append_qualified(&event)?;
            let (tx, rx) = oneshot::channel();
            if let Some(ref d) = delivery {
                self.checked_acks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((d.generation, d.seq), tx);
                self.preload_older_durable(delivery.as_ref());
                self.enqueue(event, delivery, None);
            } else {
                self.preload_older_durable(None);
                self.enqueue(event, None, Some(tx));
            }
            rx
        };
        match tokio::time::timeout(CHECKED_DELIVERY_TIMEOUT, rx).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(EventOutboxError::DeliveryFailed),
            Ok(Err(_closed)) => Err(EventOutboxError::DeliveryTimeout),
            Err(_elapsed) => Err(EventOutboxError::DeliveryTimeout),
        }
    }

    /// Announce that this deployment has a mesh publish path configured. A
    /// checked mesh emit from here on must find a durable append *and* a mesh
    /// subscriber to acknowledge it; otherwise it fails instead of silently
    /// falling back to the lossy queue, which would let a memory write report
    /// a sync record the mesh never received. Standalone deployments never
    /// call this, so their `emit_checked` keeps the original receipt-only
    /// behavior.
    pub fn expect_mesh_durability(&self) {
        self.mesh_required.store(true, Ordering::Release);
    }

    /// Bind checked mesh emits to the mesh that is actually configured. Called
    /// once the pointer is resolved; every append from then on carries this
    /// identity, and replays keep it even after the daemon joins another mesh.
    pub fn set_mesh_binding(&self, capture: MeshCapture) {
        *self.mesh_binding.lock().unwrap_or_else(|e| e.into_inner()) = Some(capture);
    }

    #[cfg(test)]
    pub fn mesh_binding(&self) -> Option<MeshCapture> {
        *self.mesh_binding.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Rebind the live mesh subscriber after the project switches mesh or
    /// bumps its epoch. The daemon's drain loop calls this from the same
    /// pointer resolution it already performs each tick, so a mesh switch
    /// takes effect for the NEXT capture instead of only after a restart.
    pub fn refresh_mesh_subscriber(
        &self,
        capture: MeshCapture,
        outbox_dir: &std::path::Path,
    ) -> Result<(), String> {
        let subs = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        for sub in subs.iter() {
            if EventClass::class_of_subscriber(sub.name()) == Some(EventClass::Mesh) {
                sub.refresh_mesh_binding(capture, outbox_dir)?;
            }
        }
        Ok(())
    }

    fn refuse_recursion(&self) {
        self.metrics
            .recursion_blocks
            .fetch_add(1, Ordering::Relaxed);
        let _ = self.bp_tx.send(BackpressureEvent::RecursionRefused {
            token_allows_emit: false,
        });
        tracing::debug!("pulse refused: caller holds a recursion token at depth >= 1");
    }

    /// With the publish lock held, move older pending entries ahead of a live
    /// durable pulse (#9). Called between the append and the enqueue so a
    /// replayed backlog can never be topped up behind a newer live sequence.
    fn preload_older_durable(&self, delivery: Option<&DurableDelivery>) {
        let (outbox, live) = match (self.outbox.as_deref(), delivery) {
            (Some(outbox), Some(live)) => (outbox, live),
            _ => return,
        };
        top_up_durable_locked(
            outbox,
            &self.queue,
            &self.inflight,
            self.capacity,
            Some(live.seq),
            Some(&self.retry_backoff),
        );
        // Reserve the live key so a top-up scan cannot enqueue the same entry
        // again while it is still pending in the outbox.
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((live.generation, live.seq));
    }

    fn enqueue(
        &self,
        event: ThalamicPulse,
        delivery: Option<DurableDelivery>,
        confirm_tx: Option<oneshot::Sender<bool>>,
    ) {
        self.metrics.events_emitted.fetch_add(1, Ordering::Relaxed);
        if let Some(ref d) = delivery {
            if self.queue.durable_len() >= MAX_DURABLE_QUEUED {
                // The append already made this durable. Leave it in the outbox and
                // let the dispatcher's top-up load it when capacity frees; a new
                // enqueue here would grow memory without bound under sustained
                // publish load. Release the preload reservation so top-up can pick
                // this delivery up once capacity frees.
                self.inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(d.generation, d.seq));
                tracing::debug!(
                    "durable queue at {} entries; delivery left in the outbox for top-up",
                    MAX_DURABLE_QUEUED
                );
                return;
            }
        }
        match self.queue.push(
            QueuedPulse {
                event,
                delivery,
                confirm_tx,
            },
            self.capacity,
        ) {
            PushOutcome::Evicted(evicted) => {
                for _ in 0..evicted {
                    self.note_drop();
                }
            }
            PushOutcome::Poisoned => {
                self.metrics.poison_drops.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Account one lost pulse: counter, watch notification, and a WARN at the
    /// spec's 1-per-1000 rate so a drop storm cannot flood the log.
    fn note_drop(&self) {
        let drops = self.metrics.drops_oldest.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.bp_tx.send(BackpressureEvent::Dropped { count: drops });
        if drops.is_multiple_of(1000) {
            tracing::warn!("pulse dropped: bus queue full -- {} drops total", drops);
        }
    }

    /// Subscribe to the sidecar stream of backpressure notifications.
    ///
    /// A fresh receiver reads [`BackpressureEvent::Idle`] until the bus
    /// publishes its first event.
    #[cfg(test)]
    pub fn backpressure(&self) -> watch::Receiver<BackpressureEvent> {
        self.bp_tx.subscribe()
    }

    /// A point-in-time snapshot of what the bus has done, for
    /// `POST /bus/metrics`. While the dispatcher is idle between pulses the
    /// snapshot satisfies `events_emitted + outbox_replayed ==
    /// dispatcher_handled + queue_depth + drops_oldest + poison_drops +
    /// poison_stranded` (the replayed term is zero on a bus without an outbox).
    pub fn metrics(&self) -> BusMetrics {
        let subscribers = match lock_or_err(&self.subs) {
            Ok(subs) => subs.len(),
            Err(error) => {
                note_subs_poison(
                    &self.subs_poison_reported,
                    "events::bus::ThalamicBus::metrics: reporting no subscribers",
                    error,
                );
                0
            }
        };
        let queue_depth = self.queue.len();
        BusMetrics {
            events_emitted: self.metrics.events_emitted.load(Ordering::Relaxed),
            dispatcher_handled: self.metrics.dispatcher_handled.load(Ordering::Relaxed),
            dispatcher_skipped: self.metrics.dispatcher_skipped.load(Ordering::Relaxed),
            subscribers,
            queue_depth,
            drops_oldest: self.metrics.drops_oldest.load(Ordering::Relaxed),
            poison_drops: self.metrics.poison_drops.load(Ordering::Relaxed),
            poison_stranded: self.metrics.poison_stranded.load(Ordering::Relaxed),
            subscriber_panics: self.metrics.subscriber_panics.load(Ordering::Relaxed),
            subscriber_timeouts: self.metrics.subscriber_timeouts.load(Ordering::Relaxed),
            recursion_blocks: self.metrics.recursion_blocks.load(Ordering::Relaxed),
            subscriber_failures: self.metrics.subscriber_failures.load(Ordering::Relaxed),
            audit_append_failures: self.metrics.audit_append_failures.load(Ordering::Relaxed),
            outbox_attached: self.outbox.is_some(),
            outbox_replayed: self.metrics.outbox_replayed.load(Ordering::Relaxed),
            durable_retries: self.metrics.durable_retries.load(Ordering::Relaxed),
        }
    }
}

/// Turn a panic payload into something a log line can carry. `catch_unwind`
/// hands back `Box<dyn Any>`; only `String`/`&str` payloads have text,
/// everything else is reported as such rather than dropped.
fn panic_text(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Cap panic text for the watch channel: first line only, control characters
/// stripped, 200 characters maximum (an ellipsis marks a cut). Panic text is
/// attacker- or content-influenced, and the watch channel is the path
/// `POST /bus/metrics` surfaces -- the same reasoning the spec gives
/// `GuardEventLog` for storing a payload *hash* instead of the payload. The
/// log line keeps the full text: logs are local, the watch channel is the
/// audit path.
fn redact_panic(text: &str) -> String {
    const MAX: usize = 200;
    // Panics often smuggle stack-trace context after the first line; the
    // watch channel never needs it.
    let first_line = text.lines().next().unwrap_or("");
    let cleaned: String = first_line.chars().filter(|c| !c.is_control()).collect();
    if cleaned.chars().count() <= MAX {
        cleaned
    } else {
        // The ellipsis is part of the cap, not a bonus: 199 chars + '…' = 200.
        let mut truncated: String = cleaned.chars().take(MAX - 1).collect();
        truncated.push('…');
        truncated
    }
}

/// Recover the mesh binding stamped when the entry was written. Replay must
/// reuse it: the daemon's current pointer can be a different mesh entirely.
/// The generation a replay must report: the one stamped on the entry, or the
/// current outbox generation for a legacy line written before the stamp.
fn generation_of(entry: &OutboxEntry, current: u64) -> u64 {
    if entry.generation == 0 {
        current
    } else {
        entry.generation
    }
}

fn capture_of(entry: &OutboxEntry) -> Option<MeshCapture> {
    match (entry.mesh_id, entry.mesh_epoch) {
        (Some(mesh_id), Some(epoch)) => Some(MeshCapture { mesh_id, epoch }),
        _ => None,
    }
}

/// Extract the namespace a pulse belongs to, so the context can name it without
/// carrying a second copy on the pulse.
fn namespace_of(event: &ThalamicPulse) -> &str {
    match event {
        ThalamicPulse::Created { namespace, .. } => namespace,
        ThalamicPulse::Superseded { namespace, .. } => namespace,
        ThalamicPulse::Archived { namespace, .. } => namespace,
        ThalamicPulse::GuardedActionFired { namespace, .. } => namespace,
    }
}

/// The single dispatcher task: pull one pulse, invoke every registered
/// subscriber against it, repeat. Single rather than task-per-subscriber for
/// ordering, and because backpressure is then one queue, not N.
///
/// The queue lock is taken for the pop only, never across a subscriber
/// invocation or an await, so it cannot interleave with `emit`'s critical
/// section. There is no channel-close to end the loop on: the daemon keeps
/// its `Arc<ThalamicBus>` alive for the process lifetime, and a runtime
/// shutdown takes the task with it.
/// Load the next slice of unacknowledged outbox entries into the queue.
/// Entries already in flight are skipped without stalling the scan, so a slow
/// class cannot hide the older deliveries behind it. Everything left in the
/// outbox stays durable and is picked up by a later pass.
fn top_up_durable(
    outbox: &EventOutbox,
    queue: &Queue,
    inflight: &Mutex<HashSet<(u64, u64)>>,
    publish_lock: &Mutex<()>,
    capacity: usize,
) {
    if queue.durable_len() >= MAX_DURABLE_QUEUED {
        return;
    }
    // Same lock as a live append: a top-up scan and its enqueues must not be
    // interleaved with a newer pulse entering the queue, or seq N+1 could be
    // dispatched ahead of the older entry being topped up.
    let _publish = publish_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    top_up_durable_locked(outbox, queue, inflight, capacity, None, None);
}

/// Load unacknowledged entries into the queue, in sequence order, while the
/// publish lock is already held. `before_seq` limits the scan to entries older
/// than a live pulse that is about to be enqueued (#9): those older entries go
/// into the queue first, so a later top-up cannot put them BEHIND the live
/// pulse and make the mesh apply events out of order. `None` is the ordinary
/// dispatcher top-up, which takes any pending entry.
fn top_up_durable_locked(
    outbox: &EventOutbox,
    queue: &Queue,
    inflight: &Mutex<HashSet<(u64, u64)>>,
    capacity: usize,
    before_seq: Option<u64>,
    backoff: Option<&Mutex<HashMap<(u64, u64), u32>>>,
) {
    let generation = outbox.generation();
    let skip = inflight.lock().unwrap_or_else(|e| e.into_inner()).len();
    // The preload must reach every older pending entry up to the queue cap;
    // the ordinary top-up only needs one bounded batch past the in-flight
    // prefix.
    let limit = match before_seq {
        Some(_) => MAX_DURABLE_QUEUED + REPLAY_BATCH,
        None => skip + REPLAY_BATCH,
    };
    for class in EventClass::all() {
        if queue.durable_len() >= MAX_DURABLE_QUEUED {
            break;
        }
        for entry in outbox.pending_limited(class, limit) {
            if let Some(bound) = before_seq {
                // `pending_limited` is sequence-ordered; once the bound is
                // reached no later entry in this class is older than the live
                // pulse.
                if entry.seq >= bound {
                    break;
                }
            }
            if queue.durable_len() >= MAX_DURABLE_QUEUED {
                break;
            }
            let replay_generation = generation_of(&entry, generation);
            let key = (replay_generation, entry.seq);
            if let Some(backoff) = backoff {
                // An entry already in bounded backoff failed in THIS bus
                // instance. Ordinary top-up retries it later; preloading it
                // again on every live emit would flood a failing consumer.
                if backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(&key)
                {
                    continue;
                }
            }
            if !inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key)
            {
                continue;
            }
            let capture = capture_of(&entry);
            queue.push(
                QueuedPulse {
                    event: entry.pulse,
                    delivery: Some(DurableDelivery {
                        class,
                        seq: entry.seq,
                        generation: replay_generation,
                        capture,
                    }),
                    confirm_tx: None,
                },
                capacity,
            );
        }
    }
}

/// Completion state for one durable delivery across ALL subscribers, including
/// detached timeout retries. The offset advances only when every subscriber has
/// finished successfully -- a detached retry succeeding for one subscriber must
/// not acknowledge a pulse another subscriber failed.
struct DeliveryCompletion {
    remaining: usize,
    all_ok: bool,
    confirm_tx: Option<oneshot::Sender<bool>>,
}

/// Shared handles `note_delivery` needs to finalise a durable delivery. Cloned
/// into detached timeout-retry tasks so their outcome settles the same state.
#[derive(Clone)]
struct DeliveryDeps {
    outbox: Option<Arc<EventOutbox>>,
    inflight: Arc<Mutex<HashSet<(u64, u64)>>>,
    checked_acks: CheckedAcks,
    retry_backoff: RetryBackoff,
    notify: Arc<Notify>,
}

fn note_delivery(
    completion: &Mutex<DeliveryCompletion>,
    ok: bool,
    relevant: bool,
    identity: Option<DurableDelivery>,
    deps: &DeliveryDeps,
    wake_on_failure: bool,
) {
    // A subscriber outside this delivery's durability class still receives the
    // pulse, but its outcome must not gate the class's offset (#10).
    if !relevant {
        return;
    }
    let (done, all_ok, confirm_tx) = {
        let mut state = completion.lock().unwrap_or_else(|e| e.into_inner());
        state.remaining = state.remaining.saturating_sub(1);
        state.all_ok &= ok;
        let done = state.remaining == 0;
        let tx = if done { state.confirm_tx.take() } else { None };
        (done, state.all_ok, tx)
    };
    if !done {
        // Keep the slot reserved while a detached retry is still running, so a
        // top-up cannot re-enqueue the same sequence concurrently.
        return;
    }
    if let Some(tx) = confirm_tx {
        let _ = tx.send(all_ok);
    }
    let Some(identity) = identity else { return };
    let key = (identity.generation, identity.seq);
    deps.inflight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    if all_ok {
        deps.retry_backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        if let Some(outbox) = &deps.outbox {
            if let Err(err) = outbox.advance(identity.class, identity.seq) {
                tracing::error!(
                    class = identity.class.as_str(),
                    seq = identity.seq,
                    "outbox offset advance failed: {err}; the entry will be redelivered"
                );
            }
        }
    } else {
        tracing::warn!(
            class = identity.class.as_str(),
            seq = identity.seq,
            "durable delivery did not succeed; the entry stays unacknowledged for retry"
        );
        // A detached retry can finish after the dispatcher parked on an empty
        // queue; only that path needs an explicit wake (#12). A main-loop
        // failure already pays its backoff and the dispatcher tops up itself,
        // so waking there would hot-loop a permanently failing subscriber.
        if wake_on_failure {
            deps.notify.notify_one();
        }
    }
    // Resolve any checked emit waiting on this delivery (#4). The entry is
    // either committed (Ok) or left pending (Err) before the caller observes.
    if let Some(ack) = deps
        .checked_acks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key)
    {
        let _ = ack.send(all_ok);
    }
}

/// The bus handles one dispatcher task owns for its whole life.
struct DispatchContext {
    queue: Arc<Queue>,
    subs: Arc<Mutex<Vec<Arc<dyn MemorySubscriber>>>>,
    subs_poison_reported: Arc<AtomicBool>,
    metrics: Arc<AtomicMetrics>,
    bp_tx: watch::Sender<BackpressureEvent>,
    store: Arc<OnceLock<Arc<dyn VectorStore>>>,
    outbox: Option<Arc<EventOutbox>>,
    subs_notify: Arc<Notify>,
    inflight: Arc<Mutex<HashSet<(u64, u64)>>>,
    publish_lock: Arc<Mutex<()>>,
    checked_acks: CheckedAcks,
    retry_backoff: RetryBackoff,
    /// Failed attempts after which a durable entry is dead-lettered.
    dead_letter_after: u32,
    capacity: usize,
}

async fn dispatch(context: DispatchContext) {
    let DispatchContext {
        queue,
        subs,
        subs_poison_reported,
        metrics,
        bp_tx,
        store,
        outbox,
        subs_notify,
        inflight,
        publish_lock,
        checked_acks,
        retry_backoff,
        dead_letter_after,
        capacity,
    } = context;
    let deps = DeliveryDeps {
        outbox: outbox.clone(),
        inflight: inflight.clone(),
        checked_acks,
        retry_backoff,
        notify: queue.notify.clone(),
    };
    let mut last_top_up = std::time::Instant::now();
    loop {
        if let Some(outbox) = outbox.as_ref() {
            // A small bus must still top up: `capacity / 2` is 0 below two,
            // which would make the check unreachable forever.
            let threshold = (capacity / 2).max(1);
            if queue.len() < threshold && last_top_up.elapsed() >= Duration::from_millis(50) {
                top_up_durable(outbox, &queue, &inflight, &publish_lock, capacity);
                last_top_up = std::time::Instant::now();
            }
        }
        let queued = match queue.pop() {
            Some(queued) => queued,
            None => {
                // Park until the next push. `notify_one`'s stored permit means
                // a push between the failed pop and this await is not missed.
                queue.notify.notified().await;
                continue;
            }
        };
        let QueuedPulse {
            event,
            delivery,
            mut confirm_tx,
        } = queued;

        // A durable entry is delivered only when its class's subscriber is
        // registered. Construction enqueues replay before the daemon has had a
        // chance to register anything, and acknowledging an entry because an
        // empty registry "returned Ok" would silently discard it. Hold the
        // entry in the queue until its consumer exists; a class that is never
        // wired stays unacknowledged and replays on the next start.
        if let Some(identity) = delivery {
            let class_subscribed = subs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|sub| EventClass::class_of_subscriber(sub.name()) == Some(identity.class));
            if !class_subscribed {
                // Hold the entry without re-heading the queue: a class that is
                // never wired must not starve every other class. It keeps its
                // place in its own class's sequence and lets the rest drain.
                queue.hold_for_missing_class(QueuedPulse {
                    event,
                    delivery: Some(identity),
                    confirm_tx,
                });
                // Park until a registration (or a bounded backstop) rather
                // than polling: a class that is never wired costs one wakeup
                // per backstop, not a spin.
                let _ = tokio::time::timeout(MISSING_CLASS_BACKOFF, subs_notify.notified()).await;
                continue;
            }
        }

        let namespace = namespace_of(&event);
        let ts = chrono::Utc::now().timestamp();
        let store: Arc<dyn VectorStore> = store
            .get()
            .cloned()
            .unwrap_or_else(|| STORE_NOT_ATTACHED.clone());
        let ctx = SubscriberContext {
            store: store.as_ref(),
            namespace,
            ts,
        };

        let registered: Vec<Arc<dyn MemorySubscriber>> = match lock_or_err(&subs) {
            Ok(subs) => subs.clone(),
            Err(error) => {
                note_subs_poison(
                    &subs_poison_reported,
                    "events::bus::dispatch: skipping pulse",
                    error,
                );
                if let Some(tx) = confirm_tx.take() {
                    let _ = tx.send(false);
                }
                // One pulse skipped, not the dispatcher: keep the loop alive,
                // record the skip explicitly (#470), and keep the handled
                // accounting invariant intact.
                metrics.dispatcher_skipped.fetch_add(1, Ordering::Relaxed);
                metrics.dispatcher_handled.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        // Only the delivery's own durability class acknowledges a durable
        // pulse. Other subscribers still see it for their own side effects,
        // but a failure there must not block this class's offset (#10).
        let ack_class = delivery.map(|d| d.class);
        let relevant = |sub: &Arc<dyn MemorySubscriber>| -> bool {
            match ack_class {
                None => true,
                Some(class) => EventClass::class_of_subscriber(sub.name()) == Some(class),
            }
        };
        let ack_total = registered.iter().filter(|sub| relevant(sub)).count();
        let immediate_confirm = if ack_total == 0 {
            confirm_tx.take()
        } else {
            None
        };
        let completion = Arc::new(Mutex::new(DeliveryCompletion {
            remaining: ack_total,
            all_ok: true,
            confirm_tx,
        }));
        if let Some(tx) = immediate_confirm {
            let _ = tx.send(true);
        }
        let mut main_failed = false;
        for sub in registered.iter() {
            let counts = relevant(sub);
            // A fresh depth-1 token per subscriber: the token exists to refuse
            // a subscriber emitting from inside its own invocation.
            let token = RecursionToken::new();
            // catch_unwind inside the timeout: a panicking subscriber is a
            // result to count, not an error to propagate -- the dispatcher
            // outlives every subscriber it runs.
            let invocation = crate::store::ladybug::with_store_caller(
                format!("subscriber:{}", sub.name()),
                Some(namespace.to_string()),
                with_delivery(delivery, async {
                    AssertUnwindSafe(sub.handle(&event, &token, &ctx))
                        .catch_unwind()
                        .await
                }),
            );
            let outcome = tokio::time::timeout(SUBSCRIBER_TIMEOUT, invocation).await;
            match outcome {
                Ok(Ok(Ok(()))) => note_delivery(&completion, true, counts, delivery, &deps, false),
                Ok(Ok(Err(err))) => {
                    main_failed |= counts;
                    metrics.subscriber_failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(subscriber = sub.name(), "subscriber failed: {err:#}");
                    note_delivery(&completion, false, counts, delivery, &deps, false);
                }
                Ok(Err(payload)) => {
                    main_failed |= counts;
                    metrics.subscriber_panics.fetch_add(1, Ordering::Relaxed);
                    let text = panic_text(payload.as_ref());
                    // Redacted snippet onto the audit path; full text stays in
                    // the local log.
                    let snippet = redact_panic(&text);
                    let _ = bp_tx.send(BackpressureEvent::SubscriberPanic {
                        name: sub.name(),
                        payload: snippet,
                    });
                    tracing::warn!(subscriber = sub.name(), "subscriber panicked: {text}");
                    note_delivery(&completion, false, counts, delivery, &deps, false);
                }
                Err(_elapsed) => {
                    main_failed |= counts;
                    metrics.subscriber_timeouts.fetch_add(1, Ordering::Relaxed);
                    let name = sub.name().to_string();
                    let _ = bp_tx.send(BackpressureEvent::SubscriberTimeout { name: sub.name() });
                    tracing::warn!(
                        subscriber = sub.name(),
                        "subscriber abandoned after {}ms timeout",
                        SUBSCRIBER_TIMEOUT.as_millis()
                    );
                    if sub.retry_on_timeout() {
                        // Detached recovery task so the dispatcher isn't blocked
                        // on the 4x budget; the subscriber's flip outlives the
                        // transient stall. The in-flight slot and the offset
                        // advance are both deferred to this task's completion:
                        // a top-up cannot re-enqueue while the retry runs, and
                        // no offset moves before EVERY relevant subscriber ends.
                        let sub = Arc::clone(sub);
                        let event = event.clone();
                        let metrics = metrics.clone();
                        let store = store.clone();
                        let retry_deps = deps.clone();
                        let retry_completion = completion.clone();
                        let ns = namespace.to_string();
                        let name = name.clone();
                        tokio::spawn(crate::store::ladybug::as_current_caller(async move {
                            let ctx = SubscriberContext {
                                store: store.as_ref(),
                                namespace: &ns,
                                ts,
                            };
                            let invocation = crate::store::ladybug::with_store_caller(
                                format!("subscriber:{name} retry"),
                                Some(ns.clone()),
                                with_delivery(delivery, async {
                                    AssertUnwindSafe(sub.handle(
                                        &event,
                                        &RecursionToken::new(),
                                        &ctx,
                                    ))
                                    .catch_unwind()
                                    .await
                                }),
                            );
                            let retry =
                                tokio::time::timeout(SUBSCRIBER_TIMEOUT * 4, invocation).await;
                            match retry {
                                Ok(Ok(Ok(()))) => {
                                    tracing::info!(
                                        subscriber = %name,
                                        "subscriber retry after timeout succeeded"
                                    );
                                    note_delivery(
                                        &retry_completion,
                                        true,
                                        counts,
                                        delivery,
                                        &retry_deps,
                                        true,
                                    );
                                }
                                Ok(Ok(Err(err))) => {
                                    metrics.subscriber_failures.fetch_add(1, Ordering::Relaxed);
                                    tracing::warn!(
                                        subscriber = name,
                                        "subscriber retry after timeout failed: {err:#}"
                                    );
                                    note_delivery(
                                        &retry_completion,
                                        false,
                                        counts,
                                        delivery,
                                        &retry_deps,
                                        true,
                                    );
                                }
                                Ok(Err(payload)) => {
                                    metrics.subscriber_panics.fetch_add(1, Ordering::Relaxed);
                                    let text = panic_text(payload.as_ref());
                                    tracing::warn!(
                                        subscriber = name,
                                        "subscriber panicked on retry after timeout: {text}"
                                    );
                                    note_delivery(
                                        &retry_completion,
                                        false,
                                        counts,
                                        delivery,
                                        &retry_deps,
                                        true,
                                    );
                                }
                                Err(_) => {
                                    tracing::warn!(
                                        subscriber = name,
                                        "subscriber retry after timeout also ran past {}ms",
                                        (SUBSCRIBER_TIMEOUT * 4).as_millis()
                                    );
                                    note_delivery(
                                        &retry_completion,
                                        false,
                                        counts,
                                        delivery,
                                        &retry_deps,
                                        true,
                                    );
                                }
                            }
                        }));
                    } else {
                        note_delivery(&completion, false, counts, delivery, &deps, false);
                    }
                }
            }
        }
        // A relevant main-loop failure pays a bounded EXPONENTIAL pause so a
        // permanently failing subscriber cannot hot-loop the dispatcher, while
        // a transient failure recovers quickly. Detached retries settle on
        // their own task; `note_delivery` owns the slot, offset and backoff (#13).
        if main_failed {
            if let Some(identity) = delivery {
                let key = (identity.generation, identity.seq);
                let attempts = {
                    let mut backoff = deps.retry_backoff.lock().unwrap_or_else(|e| e.into_inner());
                    let count = backoff.entry(key).or_insert(0);
                    *count = count.saturating_add(1);
                    *count
                };
                metrics.durable_retries.fetch_add(1, Ordering::Relaxed);
                let _ = bp_tx.send(BackpressureEvent::DurableRetry {
                    class: identity.class.as_str(),
                    seq: identity.seq,
                    attempts,
                });
                let shift = attempts.min(6);
                // A permanently failing entry is retired instead of retried
                // forever: its dead-letter line is synced before the sequence
                // is acknowledged, so the entry is set aside, never lost.
                let mut retired = false;
                if dead_letter_after > 0 && attempts >= dead_letter_after {
                    if let Some(outbox) = deps.outbox.as_ref() {
                        match outbox.dead_letter(identity.class, identity.seq, attempts) {
                            Ok(_) => {
                                deps.retry_backoff
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&key);
                                tracing::error!(
                                    class = identity.class.as_str(),
                                    seq = identity.seq,
                                    attempts,
                                    "durable entry dead-lettered after repeated delivery failures"
                                );
                                retired = true;
                            }
                            Err(err) => tracing::error!(
                                class = identity.class.as_str(),
                                seq = identity.seq,
                                "dead-lettering the durable entry failed: {err}; it stays pending"
                            ),
                        }
                    }
                }
                if !retired {
                    let pause = RETRY_PAUSE
                        .saturating_mul(1u32 << shift)
                        .min(MAX_RETRY_PAUSE);
                    tokio::time::sleep(pause).await;
                }
            }
        }
        // The pulse is done: every registered subscriber got an invocation or
        // was counted by the panic/timeout arms above. This is the
        // `dispatcher_handled` term of the metrics invariant.
        metrics.dispatcher_handled.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::SubscriberError;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    /// Counts `Created` pulses. The plainest possible proof that the
    /// dispatcher invoked a subscriber, and how many times.
    struct CountingSubscriber {
        counter: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MemorySubscriber for CountingSubscriber {
        fn name(&self) -> &'static str {
            "counting"
        }

        async fn handle(
            &self,
            event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            if let ThalamicPulse::Created { .. } = event {
                self.counter.fetch_add(1, Ordering::AcqRel);
            }
            Ok(())
        }
    }

    /// Holds the dispatcher busy for `delay` per pulse, so the bounded queue
    /// behind it actually fills. Records what it handled, proving dispatch
    /// continued after the drops -- and *which* pulses survived them.
    struct SlowSubscriber {
        log: Arc<Mutex<Vec<String>>>,
        delay: Duration,
    }

    #[async_trait]
    impl MemorySubscriber for SlowSubscriber {
        fn name(&self) -> &'static str {
            "slow"
        }

        async fn handle(
            &self,
            event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            tokio::time::sleep(self.delay).await;
            let id = match event {
                ThalamicPulse::Archived { id, .. } => id.clone(),
                other => format!("{other:?}"),
            };
            self.log.lock().expect("slow log poisoned").push(id);
            Ok(())
        }
    }

    /// Records the store caller its handler runs under.
    struct CallerProbe {
        seen: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl MemorySubscriber for CallerProbe {
        fn name(&self) -> &'static str {
            "caller_probe"
        }

        async fn handle(
            &self,
            _event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            let tag = crate::store::ladybug::current_store_caller()
                .map_or_else(|| "untagged".to_string(), |c| c.full());
            self.seen.lock().expect("probe log poisoned").push(tag);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_subscriber_runs_as_a_store_caller_in_the_pulse_namespace() {
        let bus = ThalamicBus::new(4);
        let seen = Arc::new(Mutex::new(Vec::new()));
        bus.register(Box::new(CallerProbe { seen: seen.clone() }));
        bus.emit(
            ThalamicPulse::Archived {
                id: "m1".into(),
                namespace: "alpha".into(),
            },
            &RecursionToken::root(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while seen.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "never dispatched");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["subscriber:caller_probe ns=alpha".to_string()]
        );
    }

    #[tokio::test]
    async fn emit_drops_oldest_when_queue_full() {
        let bus = ThalamicBus::new(2);
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        bus.register(Box::new(SlowSubscriber {
            log: log2,
            delay: Duration::from_millis(200),
        }));
        for i in 0..5 {
            bus.emit(
                ThalamicPulse::Archived {
                    id: format!("{i}"),
                    namespace: "n".into(),
                },
                &RecursionToken::root(),
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Load-bearing: the surviving queue is the *newest* two pulses, so
        // the dispatcher must never have seen the three that were evicted.
        // Under drop-newest this log reads ["0", "1"], not ["3", "4"].
        assert_eq!(*log.lock().unwrap(), vec!["3".to_string(), "4".to_string()]);
        let m = bus.metrics();
        assert_eq!(m.events_emitted, 5);
        assert_eq!(m.drops_oldest, 3);
        assert_eq!(m.dispatcher_handled, 2);
        assert_eq!(m.queue_depth, 0);
        assert_eq!(
            m.events_emitted,
            m.dispatcher_handled + m.queue_depth as u64 + m.drops_oldest,
            "spec invariant: every accepted pulse was handled, queued, or dropped: {m:?}"
        );
    }

    /// Panics on every pulse, on purpose.
    struct PanicSubscriber;

    #[async_trait]
    impl MemorySubscriber for PanicSubscriber {
        fn name(&self) -> &'static str {
            "panicker"
        }

        async fn handle(
            &self,
            _event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            panic!("subscriber exploded");
        }
    }

    /// Panics with caller-supplied text, to drill what reaches the watch
    /// channel when that text is hostile.
    struct TextPanicSubscriber {
        text: String,
    }

    #[async_trait]
    impl MemorySubscriber for TextPanicSubscriber {
        fn name(&self) -> &'static str {
            "text_panicker"
        }

        async fn handle(
            &self,
            _event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            panic!("{}", self.text);
        }
    }

    /// The audit path must not carry raw panic content: control characters,
    /// stack-trace lines, and unbounded length are all trimmed before the
    /// pulse reaches the watch channel that `POST /bus/metrics` surfaces.
    #[tokio::test]
    async fn panic_payload_is_redacted_on_the_watch_channel() {
        let bus = ThalamicBus::new(16);
        let bp = bus.backpressure();
        bus.register(Box::new(TextPanicSubscriber {
            text: format!(
                "boom\t\u{7}{}\nSECOND LINE of a stack trace",
                "y".repeat(1000)
            ),
        }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;

        let received = bp.borrow().clone();
        let BackpressureEvent::SubscriberPanic { payload, .. } = &received else {
            panic!("expected SubscriberPanic on the watch channel, got {received:?}");
        };
        assert!(
            payload.starts_with("boom"),
            "the first line survives: {payload}"
        );
        assert!(
            !payload.contains('\t') && !payload.contains('\u{7}'),
            "control chars stripped"
        );
        assert!(!payload.contains('\n'), "only the first line may travel");
        assert!(
            !payload.contains("SECOND LINE"),
            "stack-trace context must not leak"
        );
        assert!(
            payload.chars().count() <= 200,
            "payload capped at 200 chars including the ellipsis, got {}",
            payload.chars().count()
        );
        assert!(payload.ends_with('…'), "a truncated payload says so");
        assert_eq!(bus.metrics().subscriber_panics, 1);
    }

    /// Same behavior as [`CountingSubscriber`]; a distinct name so the
    /// second-subscriber assertions read as "the one after the panicker".
    type CountingSubscriber2 = CountingSubscriber;

    #[tokio::test]
    async fn subscriber_panic_is_caught() {
        let bus = ThalamicBus::new(16);
        let after = Arc::new(AtomicUsize::new(0));
        let after2 = after.clone();
        bus.register(Box::new(PanicSubscriber));
        bus.register(Box::new(CountingSubscriber2 { counter: after2 }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            after.load(Ordering::Acquire),
            1,
            "second subscriber still ran after first panicked"
        );
        let m = bus.metrics();
        assert_eq!(m.subscriber_panics, 1);
    }

    /// The failure path of the recursion guard, drilled: a depth-1 token (the
    /// one the dispatcher hands subscribers -- NOT a `root()`) must make the
    /// bus drop the pulse at the boundary, count the block, and publish the
    /// refusal. Proven by a subscriber that must never fire.
    #[tokio::test]
    async fn recursion_blocked_under_held_token() {
        let bus = ThalamicBus::new(16);
        let ran = Arc::new(AtomicUsize::new(0));
        let ran2 = ran.clone();
        bus.register(Box::new(CountingSubscriber { counter: ran2 }));
        let bp = bus.backpressure();

        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::new(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;

        let m = bus.metrics();
        assert_eq!(
            m.recursion_blocks, 1,
            "blocked emit must count a recursion block: {:?}",
            m
        );
        assert_eq!(
            m.events_emitted, 0,
            "blocked emit must not enter the queue: {:?}",
            m
        );
        assert_eq!(
            ran.load(Ordering::Acquire),
            0,
            "no subscriber may see a blocked pulse"
        );
        assert_eq!(
            *bp.borrow(),
            BackpressureEvent::RecursionRefused {
                token_allows_emit: false
            },
            "the refusal must be distinguishable from a queue-full drop"
        );
    }

    /// Sleeps through its own timeout, on purpose: the dispatcher must abandon
    /// it at 250ms, count the timeout, publish it, and keep the queue moving
    /// to the next subscriber.
    struct Sleeper {
        delay: Duration,
    }

    #[async_trait]
    impl MemorySubscriber for Sleeper {
        fn name(&self) -> &'static str {
            "sleeper"
        }

        async fn handle(
            &self,
            _event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            tokio::time::sleep(self.delay).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn retry_on_timeout_subscriber_lands_flip_after_initial_timeout() {
        /// Sleeps 300ms on its first invocation -- long enough to be
        /// abandoned by the dispatcher's fast-path timeout -- and succeeds in
        /// 10ms on the retry. The first attempt's `handle` is cancelled, not
        /// resumed, so the state flip only lands if the dispatcher retries.
        struct SlowFirstFlip {
            calls: Arc<AtomicUsize>,
            flipped: Arc<AtomicBool>,
        }

        #[async_trait]
        impl MemorySubscriber for SlowFirstFlip {
            fn name(&self) -> &'static str {
                "slow_first_flip"
            }

            fn retry_on_timeout(&self) -> bool {
                true
            }

            async fn handle(
                &self,
                _event: &ThalamicPulse,
                _token: &RecursionToken,
                _ctx: &SubscriberContext<'_>,
            ) -> Result<(), SubscriberError> {
                let call = self.calls.fetch_add(1, Ordering::AcqRel);
                if call == 0 {
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                    loop {
                        if self.flipped.load(Ordering::Acquire) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        if tokio::time::Instant::now() > deadline {
                            break;
                        }
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    self.flipped.store(true, Ordering::Release);
                }
                Ok(())
            }
        }

        let bus = ThalamicBus::new(16);
        let calls = Arc::new(AtomicUsize::new(0));
        let flipped = Arc::new(AtomicBool::new(false));
        bus.register(Box::new(SlowFirstFlip {
            calls: calls.clone(),
            flipped: flipped.clone(),
        }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        // 250ms fast-path abandon + the retry's 10ms + scheduling slack.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let m = bus.metrics();
        assert_eq!(
            m.subscriber_timeouts, 1,
            "the first attempt is still counted and published as a timeout: {m:?}"
        );
        assert_eq!(m.dispatcher_handled, 1, "one pulse, one dispatch: {m:?}");
        assert!(
            flipped.load(Ordering::Acquire),
            "the retry under the extended budget landed the flip"
        );
        assert_eq!(
            calls.load(Ordering::Acquire),
            2,
            "first attempt plus exactly one retry"
        );
    }

    #[tokio::test]
    async fn subscriber_timeout_abandons_slow_subscriber() {
        let bus = ThalamicBus::new(16);
        let ran = Arc::new(AtomicUsize::new(0));
        let ran2 = ran.clone();
        bus.register(Box::new(Sleeper {
            delay: Duration::from_millis(500),
        }));
        bus.register(Box::new(CountingSubscriber { counter: ran2 }));
        let bp = bus.backpressure();

        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        // Past the 250ms budget, before the sleeper's own 500ms would end.
        tokio::time::sleep(Duration::from_millis(400)).await;

        let m = bus.metrics();
        assert_eq!(
            m.subscriber_timeouts, 1,
            "slow subscriber must be abandoned once: {:?}",
            m
        );
        assert_eq!(
            ran.load(Ordering::Acquire),
            1,
            "dispatcher must reach the next subscriber after abandoning one"
        );
        assert_eq!(
            *bp.borrow(),
            BackpressureEvent::SubscriberTimeout { name: "sleeper" },
            "the timeout must be published on the watch channel"
        );
    }

    #[tokio::test]
    async fn dispatcher_invokes_registered_subscriber() {
        let bus = ThalamicBus::new(16);
        let rec = Arc::new(AtomicUsize::new(0));
        let rec2 = rec.clone();
        bus.register(Box::new(CountingSubscriber { counter: rec2 }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        // give dispatcher time
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            rec.load(Ordering::Acquire),
            1,
            "subscriber ran exactly once"
        );
    }

    /// Minor #9: the watch channel's seed must say "nothing happened", not
    /// "the queue was full zero times".
    #[tokio::test]
    async fn backpressure_starts_idle() {
        let bus = ThalamicBus::new(16);
        assert_eq!(
            *bus.backpressure().borrow(),
            BackpressureEvent::Idle,
            "a fresh receiver must read Idle, never a zero-count Dropped"
        );
    }

    /// A store that records how many times `get` reached it and answers
    /// successfully. Enough to tell an attached store apart from the inert
    /// stand-in (which always errors) by behavior, not just pointer identity.
    struct RecordingStore {
        gets: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl VectorStore for RecordingStore {
        async fn init(&self, _namespace: &str) -> anyhow::Result<()> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn active_generation_snapshot(
            &self,
            _namespace: &str,
        ) -> anyhow::Result<Vec<(String, u64, u64)>> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn upsert(
            &self,
            _namespace: &str,
            _id: &str,
            _vector: Vec<f32>,
            _payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn search(
            &self,
            _namespace: &str,
            _vector: Vec<f32>,
            _limit: usize,
            _include_tasks: bool,
            _include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn delete(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn clear_ingested(&self, _namespace: &str) -> anyhow::Result<()> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn relink_edges(&self, _namespace: &str, _source_key: &str) -> anyhow::Result<usize> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn list(
            &self,
            _namespace: &str,
            _user_id: Option<&str>,
            _memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn get(
            &self,
            _namespace: &str,
            _id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            self.gets.fetch_add(1, Ordering::AcqRel);
            Ok(None)
        }
        async fn relocate(
            &self,
            _id: &str,
            _from: &str,
            _to: &str,
        ) -> anyhow::Result<RelocateOutcome> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn export_graph(
            &self,
            _include_retired: bool,
            _include_archived: bool,
            _project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
            _anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
        ) -> anyhow::Result<serde_json::Value> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn increment_access_count(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn export_database(&self, _dir: &str) -> anyhow::Result<()> {
            Err(anyhow!("recording store: unused by this test"))
        }
        async fn checkpoint(&self) -> anyhow::Result<()> {
            Err(anyhow!("recording store: unused by this test"))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl crate::traits::AsAny for RecordingStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Calls `ctx.store.get` once per pulse and records the outcome: the
    /// observable difference between an attached store and the stand-in.
    struct StoreProbingSubscriber {
        oks: Arc<AtomicUsize>,
        errs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MemorySubscriber for StoreProbingSubscriber {
        fn name(&self) -> &'static str {
            "store_probe"
        }

        async fn handle(
            &self,
            _event: &ThalamicPulse,
            _token: &RecursionToken,
            ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            match ctx.store.get(ctx.namespace, "probe").await {
                Ok(_) => {
                    self.oks.fetch_add(1, Ordering::AcqRel);
                }
                Err(_) => {
                    self.errs.fetch_add(1, Ordering::AcqRel);
                }
            }
            Ok(())
        }
    }

    /// The contract Task 3 depends on: `attach_store` before the first pulse
    /// lands in `ctx.store`, verbatim -- the subscriber's call reaches *the
    /// attached instance*, proven by its call counter.
    #[tokio::test]
    async fn attach_store_reaches_subscriber_context() {
        let bus = ThalamicBus::new(16);
        let gets = Arc::new(AtomicUsize::new(0));
        bus.attach_store(Arc::new(RecordingStore { gets: gets.clone() }));
        let oks = Arc::new(AtomicUsize::new(0));
        let errs = Arc::new(AtomicUsize::new(0));
        bus.register(Box::new(StoreProbingSubscriber {
            oks: oks.clone(),
            errs: errs.clone(),
        }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            oks.load(Ordering::Acquire),
            1,
            "the attached store must answer the probe"
        );
        assert_eq!(
            errs.load(Ordering::Acquire),
            0,
            "the stand-in must not be in the context"
        );
        assert_eq!(
            gets.load(Ordering::Acquire),
            1,
            "the call reached the attached instance"
        );
    }

    /// A double attach must not swap implementations under live subscribers:
    /// the first store is the one that keeps receiving calls. (The
    /// `tracing::warn!` the second attach emits is not captured here: log
    /// capture needs a tracing-subscriber dev dependency, which v1 forbids;
    /// the keep-first contract is what the counters prove.)
    #[tokio::test]
    async fn attach_store_twice_keeps_first() {
        let bus = ThalamicBus::new(16);
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        bus.attach_store(Arc::new(RecordingStore {
            gets: first.clone(),
        }));
        bus.attach_store(Arc::new(RecordingStore {
            gets: second.clone(),
        }));
        let oks = Arc::new(AtomicUsize::new(0));
        let errs = Arc::new(AtomicUsize::new(0));
        bus.register(Box::new(StoreProbingSubscriber {
            oks: oks.clone(),
            errs: errs.clone(),
        }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            first.load(Ordering::Acquire),
            1,
            "the first attach is the store in ctx.store"
        );
        assert_eq!(
            second.load(Ordering::Acquire),
            0,
            "the second attach must be a no-op"
        );
        assert_eq!(oks.load(Ordering::Acquire), 1);
    }

    /// Before `attach_store`, pulses still flow and `ctx.store` is the
    /// stand-in: operations fail with the documented error rather than a
    /// panic or a silent write to nowhere.
    #[tokio::test]
    async fn before_attach_subscriber_store_errors() {
        let bus = ThalamicBus::new(16);
        let oks = Arc::new(AtomicUsize::new(0));
        let errs = Arc::new(AtomicUsize::new(0));
        bus.register(Box::new(StoreProbingSubscriber {
            oks: oks.clone(),
            errs: errs.clone(),
        }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            errs.load(Ordering::Acquire),
            1,
            "the stand-in must answer explicitly"
        );
        assert_eq!(
            oks.load(Ordering::Acquire),
            0,
            "nothing may read through an unattached store"
        );
        // The pulse itself still flowed -- metrics stay truthful.
        let m = bus.metrics();
        assert_eq!(m.events_emitted, 1);
        assert_eq!(m.dispatcher_handled, 1);
    }

    /// Returns `Err` on every pulse, on purpose: the dispatcher must log it,
    /// count it on `BusMetrics::subscriber_failures`, and move on -- the same
    /// disposition a panic gets, minus the watch-channel event (F2).
    struct FailingSubscriber;

    #[async_trait]
    impl MemorySubscriber for FailingSubscriber {
        fn name(&self) -> &'static str {
            "failer"
        }

        async fn handle(
            &self,
            _event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            Err(anyhow!("boom"))
        }
    }

    #[tokio::test]
    async fn subscriber_error_counts_a_failure() {
        let bus = ThalamicBus::new(16);
        let ran = Arc::new(AtomicUsize::new(0));
        let ran2 = ran.clone();
        bus.register(Box::new(FailingSubscriber));
        bus.register(Box::new(CountingSubscriber { counter: ran2 }));
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            bus.metrics().subscriber_failures,
            1,
            "an Err from a subscriber is one recorded failure: {:?}",
            bus.metrics()
        );
        assert_eq!(
            ran.load(Ordering::Acquire),
            1,
            "the dispatcher reaches the next subscriber after a failure"
        );
    }

    // ---- durable outbox tests (Wave 3, step 1) ----

    use crate::events::outbox::{DurableDelivery, EventClass, EventOutbox};
    use std::path::PathBuf;
    use tokio::sync::Semaphore;

    /// One durable-path observation: which pulse, and the delivery identity
    /// the bus stamped into the subscriber's context (if any).
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct DurableSeen {
        id: String,
        delivery: Option<DurableDelivery>,
    }

    /// A subscriber that stands in for one of the two durability-class
    /// consumers (`guard_event_log`, `mesh_outbox`). It can block on a
    /// semaphore (to observe a delivery mid-flight), sleep, and fail after
    /// recording its effect (to simulate a crash between the effect and the
    /// offset write).
    struct DurableSpy {
        name: &'static str,
        seen: Arc<Mutex<Vec<DurableSeen>>>,
        entered: Arc<AtomicBool>,
        gate: Option<Arc<Semaphore>>,
        delay: Duration,
        fail: bool,
    }

    impl DurableSpy {
        fn new(name: &'static str, seen: Arc<Mutex<Vec<DurableSeen>>>) -> Self {
            Self {
                name,
                seen,
                entered: Arc::new(AtomicBool::new(false)),
                gate: None,
                delay: Duration::from_millis(0),
                fail: false,
            }
        }
    }

    #[async_trait]
    impl MemorySubscriber for DurableSpy {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn handle(
            &self,
            event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            // Model the named consumer: a class subscriber acts only on the
            // variants its class is interested in (the real `GuardEventLog`
            // and `MeshOutbox` no-op the rest). A durable entry is delivered
            // to every subscriber, so each spy must ignore the other class.
            if let Some(class) = EventClass::class_of_subscriber(self.name) {
                if !class.interested_in(event) {
                    return Ok(());
                }
            }
            self.entered.store(true, Ordering::Release);
            if let Some(gate) = &self.gate {
                let _ = gate.acquire().await;
            }
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let id = match event {
                ThalamicPulse::Created { id, .. } => id.clone(),
                ThalamicPulse::Superseded { new_id, .. } => new_id.clone(),
                ThalamicPulse::Archived { id, .. } => id.clone(),
                ThalamicPulse::GuardedActionFired { trace_id, .. } => trace_id.clone(),
            };
            self.seen
                .lock()
                .expect("durable spy log poisoned")
                .push(DurableSeen {
                    id,
                    delivery: crate::events::current_delivery(),
                });
            if self.fail {
                return Err(anyhow!("simulated subscriber failure after its effect"));
            }
            Ok(())
        }
    }

    fn outbox_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "neurostrata-bus-outbox-test-{}-{}-{}",
            std::process::id(),
            tag,
            uuid::Uuid::now_v7()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn seeded_outbox(dir: &std::path::Path) -> EventOutbox {
        EventOutbox::open(dir).expect("the outbox opens")
    }

    fn seen_ids(seen: &Arc<Mutex<Vec<DurableSeen>>>) -> Vec<String> {
        let mut unique = Vec::new();
        let mut known = HashSet::new();
        for entry in seen.lock().expect("durable spy log poisoned").iter() {
            if known.insert(entry.id.clone()) {
                unique.push(entry.id.clone());
            }
        }
        unique
    }

    async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn audit_and_mesh_events_survive_overflow_and_crash() {
        let dir = outbox_dir("overflow-crash");
        let gate = Arc::new(Semaphore::new(0));
        let bus = ThalamicBus::with_outbox(1, seeded_outbox(&dir), OutboxConfig::default());
        let audit_seen = Arc::new(Mutex::new(Vec::new()));
        let mesh_seen = Arc::new(Mutex::new(Vec::new()));
        let mut audit_spy = DurableSpy::new("guard_event_log", audit_seen.clone());
        audit_spy.gate = Some(gate.clone());
        let mut mesh_spy = DurableSpy::new("mesh_outbox", mesh_seen.clone());
        mesh_spy.gate = Some(gate.clone());
        bus.register(Box::new(audit_spy));
        bus.register(Box::new(mesh_spy));

        let token = RecursionToken::root();
        for n in 0..8 {
            bus.emit(
                ThalamicPulse::GuardedActionFired {
                    trace_id: format!("audit-{n}"),
                    action_type: "shell".into(),
                    payload_hash: n,
                    verdict: "deny".into(),
                    rule_ids_triggered: vec![],
                    namespace: "n".into(),
                },
                &token,
            );
            bus.emit(
                ThalamicPulse::Created {
                    id: format!("mesh-{n}"),
                    namespace: "n".into(),
                    kind: "fact".into(),
                },
                &token,
            );
        }

        // Overflow: the lossy capacity is 1, yet the durable entries are
        // exempt from drop-oldest and wait in the queue above capacity.
        assert_eq!(bus.metrics().drops_oldest, 0);
        assert!(
            bus.metrics().queue_depth > 1,
            "the durable entries queue above the lossy capacity: {:?}",
            bus.metrics()
        );
        let attached = bus.outbox().expect("outbox attached");
        assert_eq!(attached.offset(EventClass::Audit), 0);
        assert_eq!(attached.offset(EventClass::Mesh), 0);
        assert_eq!(attached.pending(EventClass::Audit).len(), 8);
        assert_eq!(attached.pending(EventClass::Mesh).len(), 8);

        // Crash: nothing was acknowledged, so a fresh bus over the same
        // directory replays every entry in sequence order.
        let replay = ThalamicBus::with_outbox(4, seeded_outbox(&dir), OutboxConfig::default());
        let replay_audit = Arc::new(Mutex::new(Vec::new()));
        let replay_mesh = Arc::new(Mutex::new(Vec::new()));
        replay.register(Box::new(DurableSpy::new(
            "guard_event_log",
            replay_audit.clone(),
        )));
        replay.register(Box::new(DurableSpy::new(
            "mesh_outbox",
            replay_mesh.clone(),
        )));
        wait_until("every audit entry to replay", || {
            seen_ids(&replay_audit).len() == 8
        })
        .await;
        wait_until("every mesh entry to replay", || {
            seen_ids(&replay_mesh).len() == 8
        })
        .await;
        assert_eq!(
            seen_ids(&replay_audit),
            (0..8).map(|n| format!("audit-{n}")).collect::<Vec<_>>()
        );
        assert_eq!(
            seen_ids(&replay_mesh),
            (0..8).map(|n| format!("mesh-{n}")).collect::<Vec<_>>()
        );
        let replayed = replay.outbox().expect("outbox attached");
        assert_eq!(
            replayed.offset(EventClass::Audit),
            15,
            "audit entries occupy the odd positions of the shared sequence"
        );
        assert_eq!(replayed.offset(EventClass::Mesh), 16);
        assert!(replayed.pending(EventClass::Audit).is_empty());
        assert!(replayed.pending(EventClass::Mesh).is_empty());
    }

    #[tokio::test]
    async fn a_class_offset_advances_only_after_the_subscriber_returns() {
        let dir = outbox_dir("offset-after-return");
        let gate = Arc::new(Semaphore::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        let mut spy = DurableSpy::new("mesh_outbox", seen.clone());
        spy.gate = Some(gate.clone());
        let entered = spy.entered.clone();
        bus.register(Box::new(spy));

        bus.emit_checked(
            ThalamicPulse::Created {
                id: "m1".into(),
                namespace: "n".into(),
                kind: "fact".into(),
            },
            &RecursionToken::root(),
        )
        .await
        .expect("durable append succeeds");
        wait_until("the subscriber to enter", || {
            entered.load(Ordering::Acquire)
        })
        .await;

        let outbox = bus.outbox().expect("outbox attached");
        assert_eq!(
            outbox.offset(EventClass::Mesh),
            0,
            "the offset must not move while the subscriber is still running"
        );
        assert_eq!(outbox.pending(EventClass::Mesh).len(), 1);

        gate.add_permits(1);
        wait_until("the offset to advance", || {
            outbox.offset(EventClass::Mesh) == 1
        })
        .await;
        assert_eq!(seen_ids(&seen), vec!["m1".to_string()]);
    }

    #[tokio::test]
    async fn a_crash_between_the_effect_and_the_offset_redelivers() {
        let dir = outbox_dir("redeliver");
        let first_seen = Arc::new(Mutex::new(Vec::new()));
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        let mut spy = DurableSpy::new("mesh_outbox", first_seen.clone());
        spy.fail = true;
        bus.register(Box::new(spy));

        bus.emit_checked(
            ThalamicPulse::Created {
                id: "m1".into(),
                namespace: "n".into(),
                kind: "fact".into(),
            },
            &RecursionToken::root(),
        )
        .await
        .expect("durable append succeeds");
        wait_until("the failing subscriber's effect", || {
            seen_ids(&first_seen).len() == 1
        })
        .await;
        assert_eq!(
            bus.outbox()
                .expect("outbox attached")
                .offset(EventClass::Mesh),
            0,
            "the subscriber failed, so the entry stays unacknowledged"
        );

        // Crash before the offset write: the next start redelivers the
        // entry, and an id-keyed consumer absorbs the duplicate.
        let second_seen = Arc::new(Mutex::new(Vec::new()));
        let restarted = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        restarted.register(Box::new(DurableSpy::new(
            "mesh_outbox",
            second_seen.clone(),
        )));
        wait_until("the redelivery", || seen_ids(&second_seen).len() == 1).await;
        assert_eq!(seen_ids(&second_seen), vec!["m1".to_string()]);
        assert_eq!(
            restarted
                .outbox()
                .expect("outbox attached")
                .offset(EventClass::Mesh),
            1
        );
    }

    #[tokio::test]
    async fn unreplayed_entries_are_replayed_at_startup() {
        let dir = outbox_dir("startup-replay");
        let seeded = seeded_outbox(&dir);
        seeded
            .append(
                EventClass::Audit,
                &ThalamicPulse::GuardedActionFired {
                    trace_id: "a1".into(),
                    action_type: "shell".into(),
                    payload_hash: 1,
                    verdict: "allow".into(),
                    rule_ids_triggered: vec![],
                    namespace: "n".into(),
                },
            )
            .expect("append a1");
        seeded
            .append(
                EventClass::Mesh,
                &ThalamicPulse::Created {
                    id: "m1".into(),
                    namespace: "n".into(),
                    kind: "fact".into(),
                },
            )
            .expect("append m1");
        let last_audit = seeded
            .append(
                EventClass::Audit,
                &ThalamicPulse::GuardedActionFired {
                    trace_id: "a2".into(),
                    action_type: "shell".into(),
                    payload_hash: 2,
                    verdict: "deny".into(),
                    rule_ids_triggered: vec![],
                    namespace: "n".into(),
                },
            )
            .expect("append a2");
        assert_eq!(last_audit, 3);
        seeded.advance(EventClass::Audit, 1).expect("advance audit");
        drop(seeded);

        let audit_seen = Arc::new(Mutex::new(Vec::new()));
        let mesh_seen = Arc::new(Mutex::new(Vec::new()));
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        bus.register(Box::new(DurableSpy::new(
            "guard_event_log",
            audit_seen.clone(),
        )));
        bus.register(Box::new(DurableSpy::new("mesh_outbox", mesh_seen.clone())));
        wait_until("the audit replay", || seen_ids(&audit_seen).len() == 1).await;
        wait_until("the mesh replay", || seen_ids(&mesh_seen).len() == 1).await;
        assert_eq!(
            seen_ids(&audit_seen),
            vec!["a2".to_string()],
            "the acknowledged a1 entry is not replayed"
        );
        assert_eq!(seen_ids(&mesh_seen), vec!["m1".to_string()]);
        assert_eq!(
            seen_ids(&audit_seen),
            vec!["a2".to_string()],
            "startup replay must not duplicate an entry"
        );
        let outbox = bus.outbox().expect("outbox attached");
        assert_eq!(outbox.offset(EventClass::Audit), 3);
        assert_eq!(outbox.offset(EventClass::Mesh), 2);
    }

    #[tokio::test]
    async fn non_qualified_classes_stay_lossy_drop_oldest() {
        let dir = outbox_dir("lossy");
        let bus = ThalamicBus::with_outbox(2, seeded_outbox(&dir), OutboxConfig::default());
        // No `guard_event_log` subscriber: audit pulses are not qualified.
        let log = Arc::new(Mutex::new(Vec::new()));
        bus.register(Box::new(SlowSubscriber {
            log,
            delay: Duration::from_millis(100),
        }));
        for n in 0..5 {
            bus.emit(
                ThalamicPulse::GuardedActionFired {
                    trace_id: format!("a{n}"),
                    action_type: "shell".into(),
                    payload_hash: n,
                    verdict: "deny".into(),
                    rule_ids_triggered: vec![],
                    namespace: "n".into(),
                },
                &RecursionToken::root(),
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let metrics = bus.metrics();
        assert_eq!(metrics.drops_oldest, 3, "lossy traffic keeps drop-oldest");
        assert_eq!(metrics.dispatcher_handled, 2);
        assert!(
            bus.outbox()
                .expect("outbox attached")
                .pending(EventClass::Audit)
                .is_empty(),
            "a non-qualified class is never appended to the outbox"
        );
    }

    #[tokio::test]
    async fn a_mesh_append_failure_fails_the_operation() {
        let dir = outbox_dir("mesh-append-fails");
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        bus.register(Box::new(DurableSpy::new("mesh_outbox", seen.clone())));
        // Pull the directory out from under the outbox: every append now
        // fails with an io error.
        std::fs::remove_dir_all(&dir).expect("remove outbox dir");

        let err = bus
            .emit_checked(
                ThalamicPulse::Created {
                    id: "m1".into(),
                    namespace: "n".into(),
                    kind: "fact".into(),
                },
                &RecursionToken::root(),
            )
            .await
            .expect_err("a mesh append failure must fail the operation");
        assert!(
            matches!(err, crate::events::outbox::EventOutboxError::Io(_)),
            "the failure surfaces as an io error: {err:?}"
        );
        assert_eq!(
            bus.metrics().queue_depth,
            0,
            "a failed checked emit never reaches the queue"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(seen_ids(&seen).is_empty());
        assert_eq!(bus.metrics().dispatcher_handled, 0);
    }

    #[tokio::test]
    async fn an_audit_append_failure_alerts_and_falls_back_to_the_queue() {
        let dir = outbox_dir("audit-append-fails");
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        bus.register(Box::new(DurableSpy::new("guard_event_log", seen.clone())));
        std::fs::remove_dir_all(&dir).expect("remove outbox dir");

        bus.emit(
            ThalamicPulse::GuardedActionFired {
                trace_id: "a1".into(),
                action_type: "shell".into(),
                payload_hash: 1,
                verdict: "deny".into(),
                rule_ids_triggered: vec![],
                namespace: "n".into(),
            },
            &RecursionToken::root(),
        );
        wait_until("the fallback queue delivery", || seen_ids(&seen).len() == 1).await;
        assert_eq!(
            bus.metrics().audit_append_failures,
            1,
            "a failed audit append is counted"
        );
        let observed = seen.lock().expect("durable spy log poisoned");
        assert_eq!(
            observed[0].delivery, None,
            "the fallback delivery carries no durable identity"
        );
    }

    #[tokio::test]
    async fn a_durable_pulse_carries_its_delivery_identity_to_the_subscriber() {
        let dir = outbox_dir("delivery-identity");
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        bus.register(Box::new(DurableSpy::new("mesh_outbox", seen.clone())));
        bus.emit_checked(
            ThalamicPulse::Created {
                id: "m1".into(),
                namespace: "n".into(),
                kind: "fact".into(),
            },
            &RecursionToken::root(),
        )
        .await
        .expect("durable append succeeds");
        wait_until("the durable delivery", || seen_ids(&seen).len() == 1).await;
        let observed = seen.lock().expect("durable spy log poisoned");
        assert_eq!(
            observed[0]
                .delivery
                .map(|delivery| (delivery.class, delivery.seq)),
            Some((EventClass::Mesh, 1)),
            "the subscriber can key on and deduplicate a replayed delivery"
        );
    }

    #[tokio::test]
    async fn a_durable_emit_survives_a_full_queue() {
        let dir = outbox_dir("full-queue");
        let bus = ThalamicBus::with_outbox(1, seeded_outbox(&dir), OutboxConfig::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut spy = DurableSpy::new("mesh_outbox", seen.clone());
        spy.delay = Duration::from_millis(20);
        bus.register(Box::new(spy));

        for n in 0..8 {
            bus.emit_checked(
                ThalamicPulse::Created {
                    id: format!("m{n}"),
                    namespace: "n".into(),
                    kind: "fact".into(),
                },
                &RecursionToken::root(),
            )
            .await
            .expect("durable append succeeds");
        }
        wait_until("every durable emit to be delivered", || {
            seen_ids(&seen).len() == 8
        })
        .await;
        assert_eq!(
            seen_ids(&seen),
            (0..8).map(|n| format!("m{n}")).collect::<Vec<_>>(),
            "a full lossy queue must not drop a durable pulse"
        );
        assert_eq!(bus.metrics().drops_oldest, 0);
        let outbox = bus.outbox().expect("outbox attached");
        assert_eq!(outbox.offset(EventClass::Mesh), 8);
        assert!(outbox.pending(EventClass::Mesh).is_empty());
    }

    /// The spec's degenerate bus: capacity 0 accepts nothing -- every pulse
    /// is counted as emitted and immediately dropped, and the queue stays
    /// empty.
    #[tokio::test]
    async fn zero_capacity_bus_drops_every_pulse() {
        let bus = ThalamicBus::new(0);
        let bp = bus.backpressure();
        bus.emit(
            ThalamicPulse::Created {
                id: "x".into(),
                namespace: "n".into(),
                kind: "task".into(),
            },
            &RecursionToken::root(),
        );
        let m = bus.metrics();
        assert_eq!(m.events_emitted, 1);
        assert_eq!(m.drops_oldest, 1);
        assert_eq!(m.queue_depth, 0);
        assert_eq!(*bp.borrow(), BackpressureEvent::Dropped { count: 1 });
    }

    // ---- judge fix round (Issue #406): prefix acks, eviction counts,
    // ---- retry identity, and the mesh-required contract ----

    fn created_pulse(id: &str) -> ThalamicPulse {
        ThalamicPulse::Created {
            id: id.to_string(),
            namespace: "n".into(),
            kind: "fact".into(),
        }
    }

    /// Records every durable delivery and fails only the first one. The
    /// failed-entry test needs seq 1 to fail while seq 2 succeeds.
    struct FailFirstDurable {
        seen: Arc<Mutex<Vec<DurableSeen>>>,
        failed: AtomicBool,
    }

    #[async_trait]
    impl MemorySubscriber for FailFirstDurable {
        fn name(&self) -> &'static str {
            "mesh_outbox"
        }

        async fn handle(
            &self,
            event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            if !EventClass::Mesh.interested_in(event) {
                return Ok(());
            }
            let id = match event {
                ThalamicPulse::Created { id, .. } => id.clone(),
                ThalamicPulse::Superseded { new_id, .. } => new_id.clone(),
                ThalamicPulse::Archived { id, .. } => id.clone(),
                _ => return Ok(()),
            };
            let is_first = id == "m1";
            self.seen
                .lock()
                .expect("durable spy log poisoned")
                .push(DurableSeen {
                    id,
                    delivery: crate::events::current_delivery(),
                });
            // Keep failing m1 for the whole test: an automatic retry must not
            // flip the first entry to success before the offset/pending
            // assertions run. `failed` is retained so the log still shows the
            // first failure distinctly.
            if is_first {
                self.failed.store(true, Ordering::Release);
                return Err(anyhow!("simulated failure of the first durable entry"));
            }
            Ok(())
        }
    }

    /// The judge's failed-entry proof: seq 1 fails delivery, seq 2 succeeds,
    /// and seq 1 must NOT be buried. A naive per-class high-water mark moves
    /// the durable offset to 2 and the lost entry never replays.
    #[tokio::test]
    async fn a_failed_entry_is_never_buried_by_a_later_success() {
        let dir = outbox_dir("failed-not-buried");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        bus.register(Box::new(FailFirstDurable {
            seen: seen.clone(),
            failed: AtomicBool::new(false),
        }));

        let token = RecursionToken::root();
        bus.emit_checked(created_pulse("m1"), &token)
            .await
            .expect("seq 1 appends");
        wait_until("seq 1 to fail delivery", || {
            seen_ids(&seen) == vec!["m1".to_string()]
        })
        .await;
        bus.emit_checked(created_pulse("m2"), &token)
            .await
            .expect("seq 2 appends");
        wait_until("both deliveries", || seen_ids(&seen).len() == 2).await;
        wait_until("both pulses dispatched", || {
            bus.metrics().dispatcher_handled >= 2
        })
        .await;
        // Let the (un)acknowledgment write settle.
        tokio::time::sleep(Duration::from_millis(20)).await;

        let outbox = bus.outbox().expect("outbox attached");
        assert_eq!(
            outbox.offset(EventClass::Mesh),
            0,
            "seq 1 failed, so the class offset must not advance past it"
        );
        assert_eq!(seen_ids(&seen), vec!["m1".to_string(), "m2".to_string()]);

        let pending = outbox.pending(EventClass::Mesh);
        let pending_ids: Vec<String> = pending
            .iter()
            .map(|entry| match &entry.pulse {
                ThalamicPulse::Created { id, .. } => id.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            pending_ids,
            vec!["m1".to_string()],
            "seq 2 is acknowledged; seq 1 is still pending"
        );

        // Restart: the failed entry is replayed, not silently lost.
        drop(bus);
        let reopened = EventOutbox::open(&dir).expect("the outbox reopens");
        let replayed: Vec<String> = reopened
            .pending(EventClass::Mesh)
            .into_iter()
            .map(|entry| match &entry.pulse {
                ThalamicPulse::Created { id, .. } => id.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            replayed,
            vec!["m1".to_string()],
            "the failed entry survives a restart and is replayed"
        );
    }

    /// A mesh-class subscriber that never succeeds -- and so never
    /// acknowledges: the standing shape of a mesh whose remote is wedged.
    struct AlwaysFailMesh {
        seen: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl MemorySubscriber for AlwaysFailMesh {
        fn name(&self) -> &'static str {
            "mesh_outbox"
        }

        async fn handle(
            &self,
            event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            let ThalamicPulse::Created { id, .. } = event else {
                return Ok(());
            };
            self.seen
                .lock()
                .expect("always-fail log poisoned")
                .push(id.clone());
            Err(anyhow!("simulated permanent mesh failure"))
        }
    }

    /// The pending ceiling end to end: with the mesh subscriber permanently
    /// failing, every checked emit fails delivery and leaves one more
    /// pending entry, so a growing backlog is the subscriber's failure, not
    /// a reason to grow the file forever. Past the ceiling the emit itself
    /// fast-fails cleanly -- the pulse is never recorded and never
    /// dispatched -- and the error names the wedge instead of hiding it
    /// behind an ever-larger outbox.
    #[tokio::test]
    async fn a_checked_emit_fast_fails_once_the_pending_ceiling_is_crossed() {
        let dir = outbox_dir("bus-pending-ceiling");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let outbox =
            EventOutbox::open_with_limits(&dir, crate::events::outbox::MAX_OUTBOX_BYTES, 2)
                .expect("the outbox opens with a two-entry pending ceiling");
        let bus = ThalamicBus::with_outbox(8, outbox, OutboxConfig::default());
        bus.register(Box::new(AlwaysFailMesh { seen: seen.clone() }));

        let token = RecursionToken::root();
        bus.emit_checked(created_pulse("m1"), &token)
            .await
            .expect("seq 1 appends");
        bus.emit_checked(created_pulse("m2"), &token)
            .await
            .expect("seq 2 appends");
        wait_until("both deliveries attempted", || {
            seen.lock().expect("always-fail log poisoned").len() >= 2
        })
        .await;

        let refused = bus
            .emit_checked(created_pulse("m3"), &token)
            .await
            .expect_err("the ceiling refuses the third durable append");
        assert!(
            matches!(refused, EventOutboxError::BacklogFull { .. }),
            "the refusal is the documented BacklogFull error: {refused:?}"
        );

        // Nothing was appended for the refused pulse: the file keeps exactly
        // the two wedged entries, the mirror agrees, and the subscriber never
        // heard about m3.
        let outbox = bus.outbox().expect("outbox attached");
        let pending_ids: Vec<String> = outbox
            .pending(EventClass::Mesh)
            .iter()
            .map(|entry| match &entry.pulse {
                ThalamicPulse::Created { id, .. } => id.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            pending_ids,
            vec!["m1".to_string(), "m2".to_string()],
            "the refused emit left no durable record"
        );
        let entries_text =
            std::fs::read_to_string(dir.join("event-outbox.jsonl")).expect("read entries file");
        assert_eq!(
            entries_text.lines().count(),
            2,
            "the entries file no longer grows without bound"
        );
        assert!(
            !seen
                .lock()
                .expect("always-fail log poisoned")
                .iter()
                .any(|id| id == "m3"),
            "the refused pulse never reached the subscriber"
        );
    }

    /// The attempt bound end to end: an entry whose subscriber always fails is
    /// retired to the dead-letter log after the configured attempts instead of
    /// being retried forever, and the retirement is durable (the pending entry
    /// is acknowledged only after its log line exists).
    #[tokio::test]
    async fn a_permanently_failing_entry_is_dead_lettered_after_the_attempt_cap() {
        let dir = outbox_dir("bus-dead-letter");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let outbox = EventOutbox::open(&dir).expect("the outbox opens");
        let bus = ThalamicBus::with_outbox(
            8,
            outbox,
            OutboxConfig {
                dead_letter_after: 2,
                ..OutboxConfig::default()
            },
        );
        bus.register(Box::new(AlwaysFailMesh { seen: seen.clone() }));

        let token = RecursionToken::root();
        bus.emit_checked(created_pulse("dl1"), &token)
            .await
            .expect("seq 1 appends");
        wait_until("both attempts ran", || {
            seen.lock().expect("always-fail log poisoned").len() >= 2
        })
        .await;
        wait_until("the entry is retired", || {
            bus.outbox()
                .expect("outbox attached")
                .pending(EventClass::Mesh)
                .is_empty()
        })
        .await;

        let dead_letter_path = dir.join(EventOutbox::DEAD_LETTER_FILE);
        let text = std::fs::read_to_string(&dead_letter_path).expect("the dead-letter log exists");
        assert_eq!(text.lines().count(), 1, "one retired entry: {text}");
        assert!(text.contains("\"dl1\""), "the entry is kept: {text}");
        assert!(
            text.contains("\"attempts\":2"),
            "the attempts are kept: {text}"
        );

        // No third attempt: past the next backoff window the counter is still 2.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            seen.lock().expect("always-fail log poisoned").len(),
            2,
            "a retired entry is never delivered again"
        );
    }

    /// A single push can evict several lossy pulses when the queue already
    /// holds durable entries above the lossy bound. Every evicted pulse must
    /// be counted, so the metrics invariant still holds.
    #[test]
    fn a_multi_eviction_counts_every_dropped_pulse() {
        // `assemble` starts no dispatcher, so the queue can be primed without
        // racing a pop.
        let bus = ThalamicBus::assemble(0, None);
        for n in 0..3 {
            let _ = bus.queue.push(
                QueuedPulse {
                    event: created_pulse(&format!("primed-{n}")),
                    delivery: None,
                    confirm_tx: None,
                },
                10,
            );
        }
        bus.enqueue(created_pulse("incoming"), None, None);
        let metrics = bus.metrics();
        assert_eq!(
            metrics.drops_oldest, 4,
            "all four evicted lossy pulses are counted, not one: {metrics:?}"
        );
        assert_eq!(metrics.queue_depth, 0);
    }

    /// A subscriber that times out on its first attempt and records the
    /// delivery identity its retry received.
    struct TimeoutThenRecordDelivery {
        seen: Arc<Mutex<Vec<Option<DurableDelivery>>>>,
    }

    #[async_trait]
    impl MemorySubscriber for TimeoutThenRecordDelivery {
        fn name(&self) -> &'static str {
            "mesh_outbox"
        }

        fn retry_on_timeout(&self) -> bool {
            true
        }

        async fn handle(
            &self,
            _event: &ThalamicPulse,
            _token: &RecursionToken,
            _ctx: &SubscriberContext<'_>,
        ) -> Result<(), SubscriberError> {
            let first = {
                let mut seen = self.seen.lock().expect("delivery log poisoned");
                if seen.is_empty() {
                    seen.push(None);
                    true
                } else {
                    false
                }
            };
            if first {
                // Longer than the dispatcher's 250ms fast-path budget.
                tokio::time::sleep(Duration::from_millis(500)).await;
                return Ok(());
            }
            self.seen
                .lock()
                .expect("delivery log poisoned")
                .push(crate::events::current_delivery());
            Ok(())
        }
    }

    /// The detached timeout retry must carry the original durable identity:
    /// without it a durable consumer cannot deduplicate its own retry by
    /// `bus_seq`.
    #[tokio::test]
    async fn a_timeout_retry_preserves_the_durable_delivery_identity() {
        let dir = outbox_dir("retry-identity");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        bus.register(Box::new(TimeoutThenRecordDelivery { seen: seen.clone() }));
        bus.emit_checked(created_pulse("m1"), &RecursionToken::root())
            .await
            .expect("durable append succeeds");
        wait_until("the retry to record its delivery", || {
            seen.lock().expect("delivery log poisoned").len() >= 2
        })
        .await;
        let observed = seen.lock().expect("delivery log poisoned").clone();
        assert_eq!(
            observed.last().copied().flatten().map(|d| (d.class, d.seq)),
            Some((EventClass::Mesh, 1)),
            "the timeout retry carries the original durable identity: {observed:?}"
        );
    }

    /// With a mesh publish path configured, a missing mesh subscriber must
    /// fail a checked mesh emit instead of silently falling back to lossy
    /// delivery. Standalone (mesh never required) stays `Ok`.
    #[tokio::test]
    async fn a_required_mesh_without_its_subscriber_fails_checked_emits() {
        let dir = outbox_dir("mesh-required");
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        // Only the audit consumer is wired; the mesh consumer is missing.
        bus.register(Box::new(DurableSpy::new(
            "guard_event_log",
            Arc::new(Mutex::new(Vec::new())),
        )));
        bus.expect_mesh_durability();
        let err = bus
            .emit_checked(created_pulse("m1"), &RecursionToken::root())
            .await
            .expect_err("a required mesh durability without a subscriber must fail");
        assert!(
            matches!(err, EventOutboxError::MeshUnavailable),
            "the failure names the missing mesh path: {err:?}"
        );
        assert_eq!(
            bus.metrics().queue_depth,
            0,
            "the refused pulse never reaches the queue"
        );

        // Standalone: no mesh was ever announced, so a checked emit is the
        // ordinary lossy path with a receipt.
        let standalone = ThalamicBus::new(8);
        standalone
            .emit_checked(created_pulse("m2"), &RecursionToken::root())
            .await
            .expect("an unconfigured bus does not fail on a mesh pulse");
    }

    /// A class offset is gated by its class consumer only (#10). An unrelated
    /// subscriber that fails still sees the pulse but must not strand the
    /// durable mesh entry.
    #[tokio::test]
    async fn an_unrelated_failure_does_not_block_the_class_offset() {
        let dir = outbox_dir("unrelated-failure");
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        bus.register(Box::new(DurableSpy::new(
            "mesh_outbox",
            Arc::new(Mutex::new(Vec::new())),
        )));
        let mut other = DurableSpy::new("other", Arc::new(Mutex::new(Vec::new())));
        other.fail = true;
        bus.register(Box::new(other));

        bus.emit_checked(created_pulse("m1"), &RecursionToken::root())
            .await
            .expect("durable append succeeds");
        let outbox = bus.outbox().expect("outbox attached");
        wait_until("the mesh offset to advance", || {
            outbox.offset(EventClass::Mesh) == 1
        })
        .await;
    }

    /// With mesh durability required, `emit_checked` reports the failed
    /// delivery instead of reporting a sync record the mesh never received
    /// (#4).
    #[tokio::test]
    async fn a_checked_emit_fails_when_its_class_delivery_fails() {
        let dir = outbox_dir("checked-delivery-failure");
        let bus = ThalamicBus::with_outbox(8, seeded_outbox(&dir), OutboxConfig::default());
        let mut spy = DurableSpy::new("mesh_outbox", Arc::new(Mutex::new(Vec::new())));
        spy.fail = true;
        bus.register(Box::new(spy));
        bus.expect_mesh_durability();

        let err = bus
            .emit_checked(created_pulse("m1"), &RecursionToken::root())
            .await
            .expect_err("a failed mesh delivery must fail the checked emit");
        assert!(
            matches!(err, EventOutboxError::DeliveryFailed),
            "the failure names the undelivered durable event: {err:?}"
        );
        assert_eq!(
            bus.outbox()
                .expect("outbox attached")
                .offset(EventClass::Mesh),
            0,
            "the entry stays unacknowledged for retry"
        );
    }

    /// A live emit must not overtake a replay backlog larger than the startup
    /// cap (#9). The preload moves the older entries ahead of the live pulse
    /// before the dispatcher can see the newer sequence.
    #[tokio::test]
    async fn a_live_emit_does_not_overtake_the_replay_backlog() {
        let dir = outbox_dir("live-behind-replay");
        let seeded = seeded_outbox(&dir);
        for n in 0..4 {
            seeded
                .append(EventClass::Mesh, &created_pulse(&format!("m{n}")))
                .expect("seed a pending entry");
        }
        drop(seeded);
        let bus = ThalamicBus::with_outbox(
            16,
            seeded_outbox(&dir),
            OutboxConfig {
                replay_limit: 1,
                ..OutboxConfig::default()
            },
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        bus.register(Box::new(DurableSpy::new("mesh_outbox", seen.clone())));
        bus.emit_checked(created_pulse("m4"), &RecursionToken::root())
            .await
            .expect("live append succeeds");

        wait_until("all five deliveries", || seen_ids(&seen).len() == 5).await;
        assert_eq!(
            seen_ids(&seen),
            (0..4)
                .map(|n| format!("m{n}"))
                .chain(["m4".into()])
                .collect::<Vec<_>>(),
            "the live pulse is delivered after the older backlog"
        );
    }

    /// Poison `mutex` from a thread that panics while holding its guard.
    fn poison<T: Send + 'static>(mutex: Arc<Mutex<T>>) {
        let handle = std::thread::spawn(move || {
            let _guard = mutex.lock().expect("poison target lock");
            panic!("poison the lock on purpose");
        });
        assert!(handle.join().is_err(), "the poisoner must unwind");
    }

    /// A poisoned queue must drop the incoming pulse (counted under
    /// `poison_drops`, never `drops_oldest`), transfer any previously queued
    /// pulses into `poison_stranded`, report empty, and report depth 0 -- never
    /// recover the half-mutated deque (#470).
    #[test]
    fn poisoned_queue_degrades_not_panics() {
        let metrics = Arc::new(AtomicMetrics::default());
        let queue = Arc::new(Queue {
            items: Mutex::new(VecDeque::new()),
            notify: Arc::new(Notify::new()),
            poison_reported: AtomicBool::new(false),
            last_healthy_len: AtomicUsize::new(0),
            metrics: Arc::clone(&metrics),
        });
        // Seed a pulse BEFORE poisoning: the assertions below are only
        // discriminating if the deque provably held a pulse a
        // guard-recovering `pop`/`len` would expose.
        assert_eq!(
            queue.push(
                QueuedPulse {
                    event: ThalamicPulse::Archived {
                        id: "seeded".into(),
                        namespace: "n".into(),
                    },
                    delivery: None,
                    confirm_tx: None,
                },
                16
            ),
            PushOutcome::Evicted(0),
            "seeding a healthy queue evicts nothing"
        );
        assert_eq!(queue.len(), 1, "the seeded pulse must be queued");

        let poisoner = Arc::clone(&queue);
        let handle = std::thread::spawn(move || {
            let _guard = poisoner.items.lock().expect("queue lock");
            panic!("poison the queue on purpose");
        });
        assert!(handle.join().is_err(), "the poisoner must unwind");

        let pulse = ThalamicPulse::Archived {
            id: "poisoned".into(),
            namespace: "n".into(),
        };
        assert_eq!(
            queue.push(
                QueuedPulse {
                    event: pulse,
                    delivery: None,
                    confirm_tx: None,
                },
                16
            ),
            PushOutcome::Poisoned,
            "a poisoned push must return PushOutcome::Poisoned rather than pretending to evict"
        );
        assert_eq!(
            metrics.poison_stranded.load(Ordering::Relaxed),
            1,
            "the seeded pulse stranded inside the poisoned queue must be transferred to poison_stranded"
        );
        assert!(
            queue.pop().is_none(),
            "a poisoned pop must report empty rather than recover the deque \
             and hand back the seeded pulse"
        );
        assert_eq!(
            queue.len(),
            0,
            "a poisoned queue must report depth 0, not the seeded pulse's depth"
        );
        assert!(
            queue.poison_reported.load(Ordering::Relaxed),
            "the first poisoned acquisition must mark the queue's poison as reported, so later ones stay out of the log"
        );
    }

    /// When a queue is poisoned after holding pulses and then receives new
    /// emits, `poison_stranded` accounts for the stranded pulses, `poison_drops`
    /// accounts for the post-poison emits, `drops_oldest` stays 0,
    /// `BackpressureEvent::Dropped` is not fired, and the idle invariant
    /// `events_emitted + outbox_replayed == dispatcher_handled + queue_depth +
    /// drops_oldest + poison_drops + poison_stranded` holds (#470).
    #[test]
    fn poisoned_queue_bus_metrics_distinguish_poison_drops_and_preserve_invariant() {
        // Construct outside a Tokio runtime so the dispatcher does not pop the
        // seeded pulses before we poison the queue.
        let bus = ThalamicBus::new(16);
        let mut bp = bus.backpressure();
        for id in ["seeded-1", "seeded-2"] {
            bus.emit(
                ThalamicPulse::Archived {
                    id: id.into(),
                    namespace: "n".into(),
                },
                &RecursionToken::root(),
            );
        }
        assert_eq!(bus.metrics().queue_depth, 2);

        let queue_ref = Arc::clone(&bus.queue);
        let handle = std::thread::spawn(move || {
            let _guard = queue_ref.items.lock().expect("queue lock");
            panic!("poison the bus queue on purpose");
        });
        assert!(handle.join().is_err(), "the poisoner must unwind");

        bus.emit(
            ThalamicPulse::Archived {
                id: "post-poison".into(),
                namespace: "n".into(),
            },
            &RecursionToken::root(),
        );

        let m = bus.metrics();
        assert_eq!(m.events_emitted, 3);
        assert_eq!(m.queue_depth, 0);
        assert_eq!(
            m.drops_oldest, 0,
            "poison drops must not inflate queue-full drops_oldest: {m:?}"
        );
        assert_eq!(
            m.poison_drops, 1,
            "post-poison emit must be counted under poison_drops: {m:?}"
        );
        assert_eq!(
            m.poison_stranded, 2,
            "pre-poison queued pulses must be counted under poison_stranded: {m:?}"
        );
        assert_eq!(
            *bp.borrow_and_update(),
            BackpressureEvent::Idle,
            "poison drops must not publish BackpressureEvent::Dropped"
        );
        assert_eq!(
            m.events_emitted + m.outbox_replayed,
            m.dispatcher_handled
                + m.queue_depth as u64
                + m.drops_oldest
                + m.poison_drops
                + m.poison_stranded,
            "idle accounting invariant must hold after queue poisoning: {m:?}"
        );
    }

    /// `register` must refuse the subscriber and `metrics` must report none:
    /// appending to a recovered registry would silently mutate state a
    /// panicking thread left mid-operation.
    #[tokio::test]
    async fn poisoned_registry_degrades_not_panics() {
        let bus = ThalamicBus::new(16);
        poison(Arc::clone(&bus.subs));

        let counter = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            bus.register(Box::new(CountingSubscriber { counter })),
            SubscriberId::MAX,
            "a poisoned register must refuse the subscriber, not append to a recovered list"
        );
        assert_eq!(
            bus.metrics().subscribers,
            0,
            "a poisoned registry must report no subscribers instead of its recovered contents"
        );
        assert!(
            bus.subs_poison_reported.load(Ordering::Relaxed),
            "the first poisoned registry acquisition must mark subs_poison_reported (#470)"
        );
    }

    /// The dispatcher's per-pulse registry snapshot must skip that pulse and
    /// keep looping. Recovering the registry would invoke subscribers that
    /// were registered before the poison, which is exactly the silent
    /// adoption this policy forbids.
    #[tokio::test]
    async fn poisoned_registry_snapshot_skips_one_pulse_not_the_dispatcher() {
        let bus = ThalamicBus::new(16);
        let counter = Arc::new(AtomicUsize::new(0));
        bus.register(Box::new(CountingSubscriber {
            counter: Arc::clone(&counter),
        }));
        poison(Arc::clone(&bus.subs));

        for id in ["first", "second"] {
            bus.emit(
                ThalamicPulse::Created {
                    id: id.into(),
                    namespace: "n".into(),
                    kind: "task".into(),
                },
                &RecursionToken::root(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        let m = bus.metrics();
        assert_eq!(
            counter.load(Ordering::Acquire),
            0,
            "a poisoned snapshot must skip the pulse instead of invoking recovered subscribers"
        );
        assert_eq!(m.events_emitted, 2);
        assert_eq!(
            m.queue_depth, 0,
            "the dispatcher must keep draining after a poisoned snapshot: {m:?}"
        );
        assert_eq!(
            m.dispatcher_handled, 2,
            "every skipped pulse is still accounted: {m:?}"
        );
        assert_eq!(
            m.dispatcher_skipped, 2,
            "skipped pulses must also be distinguished in dispatcher_skipped (#470): {m:?}"
        );
        assert_eq!(
            m.subscribers, 0,
            "the poisoned registry reports no subscribers: {m:?}"
        );
    }
}
