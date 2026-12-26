//! `GuardEventLog` -- the guard's calls, on the record.
//!
//! `neurostrata_guard_validate` answers one question and leaves nothing behind:
//! it returns a verdict, and once the agent has read it, nothing anywhere
//! records that the call was ever made. That is enough for a guard and not
//! enough for an audit trail -- the deferred `export-graph --causal` needs the
//! *sequence* of what was allowed and what was refused, joined to the memories
//! that came after, and there is no way to reconstruct a call that left no
//! row.
//!
//! So every verdict leaves one `memory_type: "guard_event"` row, and the row
//! records what was decided rather than what was decided *about*: the action's
//! payload is present only as a 32-bit [`ThalamicPulse::GuardedActionFired`]
//! digest. A guard call is handed whatever the agent was about to do -- file
//! contents, shell arguments, whatever was in a diff -- and this row is the
//! artifact most likely to be exported, shipped and read by a third party, so
//! it commits to the payload without carrying it.
//!
//! One row per call, never one per trace. `trace_id` is a correlation id for
//! joining to the response the caller received, not an identity for the call:
//! a validator is retried, an agent retries with it, and an audit trail that
//! silently collapsed those into one row would be a trail of *verdicts* rather
//! than of *calls* -- and the retry is usually the interesting part.

use crate::events::{
    DurableDelivery, EventClass, MemorySubscriber, RecursionToken, SubscriberContext,
    SubscriberError, ThalamicPulse,
};
use crate::traits::MemoryPayload;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The `memory_type` that marks a row as a guard audit record rather than a
/// memory, so a reader can find the trail without guessing from the content.
const GUARD_EVENT_TYPE: &str = "guard_event";

/// The id suffix every audit row carries. A live call's trailing part is a
/// fresh v4, which is what makes the no-dedup guarantee structural rather
/// than a promise: a unique id is the only thing stopping a second guard call
/// on one trace from landing on the first. A durable delivery's trailing part
/// is its outbox identity instead (see `audit_id`).
const GUARD_EVENT_ID_PREFIX: &str = "guard_event";

/// The `memory_type` and id segment of the row that records a poisoned durable
/// audit entry: a fixed audit id holding a row that is not the delivered call.
/// Its own type keeps it out of the audit trail proper while making it trivial
/// to find.
const GUARD_EVENT_QUARANTINE_TYPE: &str = "guard_event_quarantine";
const GUARD_EVENT_QUARANTINE_PREFIX: &str = "guard_event_quarantine";

/// The `memory_type` and id segment of the row that records a dropped audit
/// delivery whose pulse namespace disagrees with the subscriber's context.
/// The row is written under the context namespace (the store the subscriber
/// was actually handed) and names both namespaces in its metadata, so the
/// divergence is recoverable without ever filing an audit row under the wrong
/// owner.
const GUARD_EVENT_DROP_TYPE: &str = "guard_event_drop";
const GUARD_EVENT_DROP_PREFIX: &str = "guard_event_drop";

/// The `user_id` a machine-written row carries. `system` is the same value the
/// rest of the codebase writes for rows no user authored.
const SYSTEM_USER_ID: &str = "system";

/// Writes one audit row per guard verdict.
///
/// `dimensions` is the store's embedding width, because the row is a row like
/// any other and `Memory.embedding` is a fixed-size `FLOAT[N]`. Taken at
/// construction for the same reason as `ExportFreshnessDirty`'s: the width is a
/// property of the store the daemon opened, and asking it per pulse would cost
/// a call on the dispatcher's task.
pub struct GuardEventLog {
    dimensions: usize,
    /// Namespace-mismatch drops this instance durably recorded. The evidence
    /// row is the durable half; the counter is the countable half, so an
    /// operator can see a drop happened even before scanning the store.
    namespace_mismatch_drops: AtomicU64,
    /// Evidence ids already counted by this instance, in insertion order so
    /// the oldest can be evicted. A retry on the counting instance must not
    /// count twice, while a fresh instance replaying a crash-after-append
    /// delivery must count the durable row it finds. Bounded: the counter is
    /// a diagnostic, and an unbounded set would grow for the daemon's life.
    counted_drops: Mutex<CountedDrops>,
}

/// How many evidence ids one instance remembers. Eviction can only let an id
/// far older than the window be counted again, which inflates the diagnostic
/// by one; it never hides a drop.
const MAX_COUNTED_DROPS: usize = 4096;

#[derive(Default)]
struct CountedDrops {
    seen: HashSet<String>,
    order: std::collections::VecDeque<String>,
}

/// The pulse facts of one namespace-mismatch drop, recorded as durable evidence
/// under the context namespace.
struct MismatchDrop<'a> {
    pulse_namespace: &'a str,
    trace_id: &'a str,
    action_type: &'a str,
    payload_hash: u32,
    verdict: &'a str,
    rule_ids_triggered: &'a [String],
}

/// The call a committed audit row must record to be acked as a replay.
struct ExpectedCall<'a> {
    namespace: &'a str,
    trace_id: &'a str,
    action_type: &'a str,
    payload_hash: u32,
    verdict: &'a str,
    rule_ids_triggered: &'a [String],
    /// The stamp of this attempt. It is not identity (see `records_this_call`),
    /// but the facet history is materialized from it rather than from the
    /// stored row, so the comparison never feeds itself.
    ts: i64,
}

impl GuardEventLog {
    /// `dimensions` is the same width the daemon built the store with, so the
    /// audit row's zero vector is the width the engine will accept.
    pub fn new(dimensions: usize) -> Self {
        Self {
            dimensions,
            namespace_mismatch_drops: AtomicU64::new(0),
            counted_drops: Mutex::new(CountedDrops::default()),
        }
    }

    /// Count one durable drop evidence row at most once per instance (within
    /// the bounded window).
    fn count_drop(&self, id: &str) {
        // A poisoned lock means another thread panicked, not that the counter
        // is wrong: keep counting through it.
        let mut counted = self
            .counted_drops
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if counted.seen.insert(id.to_string()) {
            self.namespace_mismatch_drops.fetch_add(1, Ordering::SeqCst);
            counted.order.push_back(id.to_string());
            if counted.order.len() > MAX_COUNTED_DROPS {
                if let Some(oldest) = counted.order.pop_front() {
                    counted.seen.remove(&oldest);
                }
            }
        }
    }

    /// How many namespace-mismatch drops this instance recorded as durable
    /// evidence. A retry that finds the row an earlier attempt committed does
    /// not count twice.
    #[cfg(test)]
    pub fn namespace_mismatch_drops(&self) -> u64 {
        self.namespace_mismatch_drops.load(Ordering::SeqCst)
    }

    /// Record why a delivery was dropped and only then let the caller ack it.
    ///
    /// A pulse/context namespace mismatch is permanent, so returning an error
    /// would retry the same divergent pair forever; but acking with no record
    /// would leave the audit trail with a hole and no operator signal. The
    /// evidence row lives under the context namespace -- the store the
    /// subscriber was handed -- and its metadata names both namespaces, the
    /// trace, the action and the verdict. A store failure is returned (the
    /// entry stays pending) unless an earlier attempt already committed the
    /// identical row, which is the idempotent replay case.
    async fn record_namespace_mismatch_drop(
        &self,
        ctx: &SubscriberContext<'_>,
        mismatch: &MismatchDrop<'_>,
    ) -> Result<(), SubscriberError> {
        let namespace = ctx.namespace;
        let delivery = crate::events::current_delivery();
        let id = drop_evidence_id(namespace, delivery);
        let payload = drop_evidence_payload(
            namespace,
            mismatch.pulse_namespace,
            mismatch.trace_id,
            mismatch.action_type,
            mismatch.payload_hash,
            mismatch.verdict,
            mismatch.rule_ids_triggered,
            ctx.ts,
        );
        tracing::error!(
            namespace = namespace,
            pulse_namespace = mismatch.pulse_namespace,
            id = %id,
            trace_id = mismatch.trace_id,
            action_type = mismatch.action_type,
            verdict = mismatch.verdict,
            "guard_event_log: namespace mismatch; recording drop evidence under the context namespace"
        );
        match ctx
            .store
            .append_record(namespace, &id, vec![0.0; self.dimensions], payload)
            .await
        {
            Ok(()) => {
                self.count_drop(&id);
                Ok(())
            }
            Err(error) => {
                // Rebuilt rather than cloned before the write: the happy path
                // pays no clone, and the error path needs the same identity.
                let payload = drop_evidence_payload(
                    namespace,
                    mismatch.pulse_namespace,
                    mismatch.trace_id,
                    mismatch.action_type,
                    mismatch.payload_hash,
                    mismatch.verdict,
                    mismatch.rule_ids_triggered,
                    ctx.ts,
                );
                match ctx.store.get(namespace, &id).await {
                    Ok(Some((_, found)))
                        if same_payload(&found, &payload, GUARD_EVENT_DROP_TYPE) =>
                    {
                        // The row was already committed by an earlier attempt whose
                        // append was abandoned (the crash-after-append replay). The
                        // durable row is the drop: count it on this instance too,
                        // or the counter reports 0 while the evidence exists. The
                        // counted-id set keeps a retry on the counting instance
                        // from counting the same row twice.
                        self.count_drop(&id);
                        Ok(())
                    }
                    _ => Err(error),
                }
            }
        }
    }

    /// Record that a durable audit id holds a row that is not the delivered
    /// call, then ack the entry.
    ///
    /// A genuine mismatch is poison: the id is fixed per outbox entry, so an
    /// error return would retry the identical comparison forever with no
    /// operator-visible difference from a transient store failure. The
    /// quarantine row is the operator signal -- its id names the entry and its
    /// metadata carries the found identity -- and the loud log line is the
    /// second half of it (#632 P2 #6).
    async fn quarantine(
        &self,
        ctx: &SubscriberContext<'_>,
        namespace: &str,
        conflicted_id: &str,
        generation: u64,
        seq: u64,
        found: &MemoryPayload,
    ) -> Result<(), SubscriberError> {
        let quarantine_id =
            format!("{namespace}::{GUARD_EVENT_QUARANTINE_PREFIX}::{generation}::{seq}");
        tracing::error!(
            namespace = namespace,
            conflicted_id = conflicted_id,
            quarantine_id = %quarantine_id,
            found_trace_id = %found.metadata.get("trace_id").map(|v| v.to_string()).unwrap_or_else(|| "none".to_string()),
            "guard_event_log: a durable audit id holds a different call; quarantining the entry (operator attention required)"
        );
        let payload = quarantine_payload(namespace, conflicted_id, generation, seq, found);
        match ctx
            .store
            .append_record(
                namespace,
                &quarantine_id,
                vec![0.0; self.dimensions],
                payload,
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => {
                // Rebuilt rather than cloned before the write: the happy path
                // pays no clone, and the error path needs the same identity.
                let payload = quarantine_payload(namespace, conflicted_id, generation, seq, found);
                // An earlier retry already quarantined this entry: ack only when
                // the existing row is the same quarantine payload (not some
                // unrelated row that happens to share the id).
                match ctx.store.get(namespace, &quarantine_id).await {
                    Ok(Some((_id, found_row))) if same_quarantine(&found_row, &payload) => Ok(()),
                    // The id is held by a row that is not this quarantine and
                    // nothing here ever overwrites it, so the append can never
                    // succeed: a retry would loop forever with no change an
                    // operator could see. Record the drop under the fallback id
                    // and ack the entry (#664 P2-7).
                    Ok(Some((_id, found_row))) => {
                        self.record_quarantine_fallback(
                            ctx,
                            namespace,
                            conflicted_id,
                            generation,
                            seq,
                            found,
                            &quarantine_id,
                            &found_row,
                        )
                        .await
                    }
                    // Nothing was written and nothing is there: a retry may yet
                    // succeed, so the entry stays pending.
                    _ => Err(error),
                }
            }
        }
    }

    /// The quarantine id was already held by a different row, so the
    /// quarantine can never be written there. Record the drop under the
    /// fallback evidence id instead. A failed fallback is retried only while a
    /// later attempt could succeed: a fallback id held by a foreign row is
    /// permanent too, so it acks with the loud log as the operator signal.
    #[allow(clippy::too_many_arguments)]
    async fn record_quarantine_fallback(
        &self,
        ctx: &SubscriberContext<'_>,
        namespace: &str,
        conflicted_id: &str,
        generation: u64,
        seq: u64,
        found: &MemoryPayload,
        quarantine_id: &str,
        held: &MemoryPayload,
    ) -> Result<(), SubscriberError> {
        let id = format!("{namespace}::{GUARD_EVENT_DROP_PREFIX}::{generation}::{seq}");
        let payload = quarantine_fallback_payload(
            namespace,
            conflicted_id,
            generation,
            seq,
            found,
            quarantine_id,
            held,
        );
        tracing::error!(
            namespace = namespace,
            id = %id,
            quarantine_id = %quarantine_id,
            "guard_event_log: the quarantine id is held by a different row; recording a fallback drop and acking the entry"
        );
        let error = match ctx
            .store
            .append_record(namespace, &id, vec![0.0; self.dimensions], payload)
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        // Rebuilt rather than cloned before the write: the happy path pays no
        // clone, and the error path needs the same identity.
        let payload = quarantine_fallback_payload(
            namespace,
            conflicted_id,
            generation,
            seq,
            found,
            quarantine_id,
            held,
        );
        match ctx.store.get(namespace, &id).await {
            // Our own earlier fallback (its append was abandoned after the
            // commit): ack, as for a replayed audit row.
            Ok(Some((_, row))) if same_payload(&row, &payload, GUARD_EVENT_DROP_TYPE) => Ok(()),
            // A foreign row holds the fallback id too: retrying cannot change
            // either id, so ack and let the two error lines be the record.
            Ok(Some((_, row))) => {
                tracing::error!(
                    namespace = namespace,
                    id = %id,
                    held_memory_type = %row.memory_type,
                    "guard_event_log: the fallback drop id is also held by a different row; acking with the log as the only record"
                );
                Ok(())
            }
            // The read failed or found nothing: the next attempt may still
            // write the fallback, so the entry stays pending.
            _ => Err(error),
        }
    }
}

/// The row that records a poisoned durable entry whose quarantine id is held
/// by another row, so the quarantine itself can never be written. Built from
/// stable fields only -- no error text -- so a retry's read-back can recognize
/// its own earlier attempt.
fn quarantine_fallback_payload(
    namespace: &str,
    conflicted_id: &str,
    generation: u64,
    seq: u64,
    found: &MemoryPayload,
    quarantine_id: &str,
    held: &MemoryPayload,
) -> MemoryPayload {
    MemoryPayload {
        content: format!(
            "guard_event quarantine fallback: durable id {conflicted_id} (generation {generation}, seq {seq}) is poisoned and its quarantine id {quarantine_id} is held by a different row, so the quarantine could not be written"
        ),
        user_id: SYSTEM_USER_ID.to_string(),
        memory_type: GUARD_EVENT_DROP_TYPE.to_string(),
        agent_name: Some("thalamic_bus".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "conflicted_id": conflicted_id,
            "generation": generation,
            "seq": seq,
            "quarantine_id": quarantine_id,
            "held_memory_type": held.memory_type,
            "held_content": held.content.chars().take(200).collect::<String>(),
            "found_trace_id": found.metadata.get("trace_id"),
            "found_action_type": found.metadata.get("action_type"),
            "found_payload_hash": found.metadata.get("payload_hash"),
            "found_verdict": found.metadata.get("verdict"),
            "found_rule_ids_triggered": found.metadata.get("rule_ids_triggered"),
            "namespace": namespace,
            "source": "thalamic_bus:guard_event_log",
        }),
    }
}

/// The row that records a poisoned durable entry. Built once so the write and
/// the retry comparison can never disagree about what a quarantine is.
fn quarantine_payload(
    namespace: &str,
    conflicted_id: &str,
    generation: u64,
    seq: u64,
    found: &MemoryPayload,
) -> MemoryPayload {
    MemoryPayload {
        content: format!(
            "guard_event quarantine: durable id {conflicted_id} (generation {generation}, seq {seq}) holds a row that does not record the delivered call"
        ),
        user_id: SYSTEM_USER_ID.to_string(),
        memory_type: GUARD_EVENT_QUARANTINE_TYPE.to_string(),
        agent_name: Some("thalamic_bus".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "conflicted_id": conflicted_id,
            "generation": generation,
            "seq": seq,
            "found_trace_id": found.metadata.get("trace_id"),
            "found_action_type": found.metadata.get("action_type"),
            "found_payload_hash": found.metadata.get("payload_hash"),
            "found_verdict": found.metadata.get("verdict"),
            "found_rule_ids_triggered": found.metadata.get("rule_ids_triggered"),
            "namespace": namespace,
            "source": "thalamic_bus:guard_event_log",
        }),
    }
}

/// The id of the row that records a dropped namespace-mismatched delivery.
///
/// A durable delivery gets the deterministic outbox identity, so a retry can
/// only find -- never duplicate -- the evidence an earlier attempt committed.
///
/// A lossy delivery deliberately keeps a fresh v4, and that is complete rather
/// than a gap:
/// - There is nothing to dedupe. A lossy pulse has no outbox entry, no offset,
///   and `GuardEventLog` does not opt into `retry_on_timeout`, so the bus
///   invokes it exactly once per pulse; there is no replay path that could
///   observe one delivery twice.
/// - No deterministic identity is even available. Without a delivery identity
///   the only inputs are the pulse fields and the context stamp, and two
///   distinct guard calls can agree on all of them (the stamp is
///   second-resolution). Any deterministic function of those inputs maps the
///   two to one id, which would silently merge two real drops -- the exact
///   loss this trail must never have. A fresh v4 is injective across
///   observations, so the worst case is an extra row, never a missing one.
///
/// If lossy delivery ever gains a retry, it must mint a durable identity where
/// the retry is created; hashing the content is not a substitute.
fn drop_evidence_id(namespace: &str, delivery: Option<DurableDelivery>) -> String {
    match durable_audit_identity(delivery) {
        Some((generation, seq)) => {
            format!("{namespace}::{GUARD_EVENT_DROP_PREFIX}::{generation}::{seq}")
        }
        None => format!(
            "{namespace}::{GUARD_EVENT_DROP_PREFIX}::{}",
            uuid::Uuid::new_v4()
        ),
    }
}

/// The row that makes a namespace-mismatch drop durable and diagnosable. It is
/// written under the context namespace and names both namespaces, so an
/// operator can see the routing divergence that caused the drop.
#[allow(clippy::too_many_arguments)]
fn drop_evidence_payload(
    context_namespace: &str,
    pulse_namespace: &str,
    trace_id: &str,
    action_type: &str,
    payload_hash: u32,
    verdict: &str,
    rule_ids_triggered: &[String],
    ts: i64,
) -> MemoryPayload {
    MemoryPayload {
        content: format!(
            "guard_event drop: namespace mismatch for trace {trace_id} (action {action_type}, verdict {verdict}); pulse namespace '{pulse_namespace}' does not match context namespace '{context_namespace}'"
        ),
        user_id: SYSTEM_USER_ID.to_string(),
        memory_type: GUARD_EVENT_DROP_TYPE.to_string(),
        agent_name: Some("thalamic_bus".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "drop_reason": "namespace_mismatch",
            "trace_id": trace_id,
            "action_type": action_type,
            "payload_hash": payload_hash,
            "verdict": verdict,
            "rule_ids_triggered": rule_ids_triggered,
            "pulse_namespace": pulse_namespace,
            "context_namespace": context_namespace,
            "ts": ts,
            "namespace": context_namespace,
            "source": "thalamic_bus:guard_event_log",
        }),
    }
}

/// Whether a row found under the deterministic quarantine id is the quarantine
/// a retry would write. Compares the whole payload, not a checklist of routing
/// fields: a lookalike that agrees on every field the checklist named but
/// carries other text is a collision, not the prior quarantine (#714 P2-8).
fn same_quarantine(found: &MemoryPayload, expected: &MemoryPayload) -> bool {
    same_payload(found, expected, GUARD_EVENT_QUARANTINE_TYPE)
}

/// Whole-payload equality through the store's facet normalizer for one row
/// type. The store materializes facet fields on every write, so raw objects
/// must not be compared directly.
fn same_payload(found: &MemoryPayload, expected: &MemoryPayload, memory_type: &str) -> bool {
    let mut found_metadata = found.metadata.clone();
    let mut expected_metadata = expected.metadata.clone();
    crate::domain::materialize_facets_bitemporal(memory_type, &mut found_metadata, 0);
    crate::domain::materialize_facets_bitemporal(memory_type, &mut expected_metadata, 0);
    // `ts` is when the drop was observed, not part of its identity: a
    // redelivery of the same durable entry can carry a new stamp, and
    // treating that as a different row would keep committed evidence pending
    // forever. Every identity field is still compared.
    if memory_type == GUARD_EVENT_DROP_TYPE {
        if let Some(metadata) = found_metadata.as_object_mut() {
            metadata.remove("ts");
        }
        if let Some(metadata) = expected_metadata.as_object_mut() {
            metadata.remove("ts");
        }
    }
    normalize_identity_metadata(&mut found_metadata);
    normalize_identity_metadata(&mut expected_metadata);
    found.content == expected.content
        && found.user_id == expected.user_id
        && found.memory_type == expected.memory_type
        && found.agent_name == expected.agent_name
        && found.location == expected.location
        && found.location_lines == expected.location_lines
        && found_metadata == expected_metadata
}

/// Removes the two presentation-only differences from a metadata object
/// before identity comparison: `rule_ids_triggered` is a set (its order is
/// not identity) and an explicit `null` is the same as an absent key (the
/// store may materialize either shape).
fn normalize_identity_metadata(metadata: &mut Value) {
    let Some(object) = metadata.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(rules)) = object.get_mut("rule_ids_triggered") {
        let mut sorted: Vec<String> = rules
            .iter()
            .map(|rule| rule.as_str().unwrap_or_default().to_string())
            .collect();
        sorted.sort_unstable();
        *rules = sorted.into_iter().map(Value::String).collect();
    }
    object.retain(|_, value| !value.is_null());
}

#[async_trait]
impl MemorySubscriber for GuardEventLog {
    fn name(&self) -> &'static str {
        "guard_event_log"
    }

    async fn handle(
        &self,
        event: &ThalamicPulse,
        _token: &RecursionToken,
        ctx: &SubscriberContext<'_>,
    ) -> Result<(), SubscriberError> {
        // Only the guard verdict is this subscriber's business; a storage
        // mutation is someone else's pulse, and an unmatched variant is a no-op
        // rather than an error.
        let ThalamicPulse::GuardedActionFired {
            trace_id,
            action_type,
            payload_hash,
            verdict,
            rule_ids_triggered,
            namespace,
        } = event
        else {
            return Ok(());
        };

        // The dispatcher derives the context namespace from this same pulse, so
        // a divergence means the subscriber was handed a store for a namespace
        // the call never named. Writing anyway would file the audit row (and
        // key the replay ack) under the wrong owner (#632 P3 #18). This is a
        // permanent mismatch: retrying cannot make the namespaces agree, so ack
        // the delivery after a loud log instead of looping forever.
        if namespace.as_str() != ctx.namespace {
            self.record_namespace_mismatch_drop(
                ctx,
                &MismatchDrop {
                    pulse_namespace: namespace,
                    trace_id,
                    action_type,
                    payload_hash: *payload_hash,
                    verdict,
                    rule_ids_triggered,
                },
            )
            .await?;
            return Ok(());
        }

        // The namespace comes off the context, which the dispatcher derived
        // from this same pulse -- so the row lands where the call was made, not
        // where the subscriber was constructed.
        let namespace = ctx.namespace;
        let delivery = crate::events::current_delivery();
        let id = audit_id(namespace, delivery);
        // `append_record`, not `upsert`: the row is new and declares nothing
        // to resolve, and the bus abandons this write at 250 ms. Measured on
        // a large store, `upsert`'s pre-write reads ran it to 170-373 ms
        // (median), and a write cancelled before its statement starts is lost.
        let written = ctx
            .store
            .append_record(
                namespace,
                &id,
                vec![0.0; self.dimensions],
                audit_payload(
                    namespace,
                    trace_id,
                    action_type,
                    *payload_hash,
                    verdict,
                    rule_ids_triggered,
                    ctx.ts,
                ),
            )
            .await;
        let Err(error) = written else {
            return Ok(());
        };
        // Never silent: the replay path below may forgive this error, and an
        // acked failure that left no record is an audit trail with a hole in
        // it (#632 P3 #9).
        tracing::warn!(
            namespace = namespace,
            id = %id,
            "guard_event_log: the audit append failed: {error:#}"
        );
        // Only a durable audit delivery has a fixed id to find its own row
        // under. A lossy delivery minted a fresh id, so there is nothing a
        // retry could legitimately ack.
        let Some((generation, seq)) = durable_audit_identity(delivery) else {
            return Err(error);
        };
        match ctx.store.get(namespace, &id).await {
            // A durable retry can find its own row: the bus abandoned an
            // earlier attempt at 250 ms, but that write still committed. The
            // fixed id names one outbox entry, so a row there recording this
            // call means the delivery already happened -- including the entry
            // #605 left stuck. Failing it would keep the entry pending and the
            // dispatcher retrying it forever (#632 P2 #5).
            Ok(Some((stored_vector, row)))
                if records_this_call(
                    &row,
                    &stored_vector,
                    self.dimensions,
                    &ExpectedCall {
                        namespace,
                        trace_id,
                        action_type,
                        payload_hash: *payload_hash,
                        verdict,
                        rule_ids_triggered,
                        ts: ctx.ts,
                    },
                ) =>
            {
                tracing::info!(
                    namespace,
                    id = %id,
                    "guard_event_log: acking a durable replay whose row is already committed"
                );
                Ok(())
            }
            // Poison: the fixed id holds a row that is not this call, so every
            // retry would fail the same way forever. Quarantine it -- a loud
            // operator signal plus a row to find -- and ack the entry, rather
            // than loop indistinguishably (#632 P2 #6).
            Ok(Some((_, row))) => {
                self.quarantine(ctx, namespace, &id, generation, seq, &row)
                    .await
            }
            // The append failed and left nothing behind: a retry may yet
            // succeed, so the entry stays pending.
            Ok(None) => Err(error),
            Err(read_error) => {
                tracing::error!(
                    namespace,
                    id = %id,
                    "guard_event_log: the row could not be read back after a failed append: {read_error:#}"
                );
                Err(error)
            }
        }
    }
}

/// The outbox identity of a durable audit delivery, if this is one.
///
/// Both the deterministic id shape and the replay ack key off this single
/// match, so the two can never disagree about what counts as a durable audit
/// delivery (#632 P3 #12).
fn durable_audit_identity(delivery: Option<DurableDelivery>) -> Option<(u64, u64)> {
    match delivery {
        Some(DurableDelivery {
            class: EventClass::Audit,
            generation,
            seq,
            ..
        }) => Some((generation, seq)),
        _ => None,
    }
}

/// Whether a committed row under a durable id records exactly the call this
/// delivery carries.
///
/// It compares the whole written row, not a few identifying fields: a planted
/// or half-written row under the predictable id must not be acked just because
/// its trace and verdict agree. `ts` is excluded from identity on both sides --
/// the bus stamps it afresh on every attempt while the committed row keeps the
/// first attempt's -- and the facet fields are compared through the store's own
/// normalizer, which materializes them on every write.
///
/// `payload_hash` is 32 bits, so two different payloads collide with
/// probability 2^-32 -- but the digest is not the binding here and a collision
/// alone acks nothing. The row is reached only through the id derived from
/// this delivery's outbox identity, and every field below (trace, action,
/// verdict, rule multiset, content, namespace, source, owner, the metadata
/// object and the zero vector) must agree as well (#632 P2 #3).
fn records_this_call(
    row: &MemoryPayload,
    stored_vector: &[f32],
    dimensions: usize,
    expected: &ExpectedCall<'_>,
) -> bool {
    // A rule list that is not entirely strings is not this subscriber's row.
    let Some(stored_rules) = row
        .metadata
        .get("rule_ids_triggered")
        .and_then(|rules| rules.as_array())
        .and_then(|rules| {
            rules
                .iter()
                .map(|rule| rule.as_str())
                .collect::<Option<Vec<_>>>()
        })
    else {
        return false;
    };
    let mut stored_sorted = stored_rules.clone();
    stored_sorted.sort_unstable();
    let mut expected_sorted: Vec<&str> = expected
        .rule_ids_triggered
        .iter()
        .map(String::as_str)
        .collect();
    expected_sorted.sort_unstable();

    let stored_rules_owned: Vec<String> =
        stored_rules.iter().map(|rule| rule.to_string()).collect();

    // The store materializes the facet fields into every written metadata
    // object, so the expected row is built through the same normalizer instead
    // of hand-listing keys: an extra, missing or altered key is a mismatch.
    // `ts` is not identity -- the bus stamps it afresh on every attempt while
    // the row keeps the first attempt's -- so it is compared on neither side
    // (see `same_payload` for the same exclusion on drop rows). The rule list
    // is compared as the multiset below, so both metadata copies are sorted
    // first: a reordered replay is the same call.
    let Some(stored_ts) = row.metadata.get("ts").and_then(|ts| ts.as_i64()) else {
        return false;
    };
    let mut expected_rules: Vec<String> = expected
        .rule_ids_triggered
        .iter()
        .map(String::from)
        .collect();
    expected_rules.sort_unstable();
    let mut expected_metadata = json!({
        "trace_id": expected.trace_id,
        "action_type": expected.action_type,
        "payload_hash": expected.payload_hash,
        "verdict": expected.verdict,
        "rule_ids_triggered": expected_rules,
        "namespace": expected.namespace,
        "source": "thalamic_bus:guard_event_log",
    });
    // Materialized from THIS attempt's stamp, never the stored row's: the facet
    // history must be compared, not copied from the row it is compared to.
    crate::domain::materialize_facets_bitemporal(
        GUARD_EVENT_TYPE,
        &mut expected_metadata,
        expected.ts,
    );
    // Compare through the same normalization instead of requiring the facet
    // fields literally: a store with its own write path materializes them, the
    // trait default (plain `upsert`) does not, and both must recognize the same
    // committed call. Any other extra, missing or altered key still mismatches.
    let mut stored_metadata = row.metadata.clone();
    if let Some(metadata) = stored_metadata.as_object_mut() {
        metadata.remove("ts");
        if let Some(Value::Array(rules)) = metadata.get_mut("rule_ids_triggered") {
            let mut sorted: Vec<String> = rules
                .iter()
                .map(|rule| rule.as_str().unwrap_or_default().to_string())
                .collect();
            sorted.sort_unstable();
            *rules = sorted.into_iter().map(Value::String).collect();
        }
    }
    crate::domain::materialize_facets_bitemporal(GUARD_EVENT_TYPE, &mut stored_metadata, stored_ts);
    // The facet timestamps are the write's clock, which is the one thing a
    // replay legitimately changes; the facet names and their active/retracted
    // state are identity and stay compared.
    normalize_facet_history(&mut expected_metadata);
    normalize_facet_history(&mut stored_metadata);

    row.memory_type == GUARD_EVENT_TYPE
        && row.user_id == SYSTEM_USER_ID
        && row.agent_name.as_deref() == Some("thalamic_bus")
        && row.location.is_empty()
        && row.location_lines.is_empty()
        && stored_vector.len() == dimensions
        && stored_vector.iter().all(|value| *value == 0.0)
        && stored_metadata == expected_metadata
        && stored_sorted == expected_sorted
        // The rule ids are compared as a multiset, so content is checked
        // against the row's own (original) order: a replay with a reordered
        // list is the same call, and its committed line is still canonical
        // (#632 P3 #8).
        && row.content
            == audit_line(
                expected.action_type,
                expected.verdict,
                expected.trace_id,
                &stored_rules_owned,
                expected.payload_hash,
            )
}

/// Drop the timestamps from a materialized facet history before identity
/// comparison: `valid_from`/`valid_to` are the write's clock, and a replay is
/// stamped afresh. The facet name, its `inferred` flag and whether it is active
/// (`valid_to` null) or retracted stay compared; entries are sorted so history
/// order is not identity either.
fn normalize_facet_history(metadata: &mut Value) {
    let Some(entries) = metadata
        .get_mut("facets_bitemporal")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for entry in entries.iter_mut() {
        let Some(object) = entry.as_object_mut() else {
            continue;
        };
        for key in ["valid_from", "valid_to"] {
            if object.get(key).map(|value| !value.is_null()) == Some(true) {
                object.insert(key.to_string(), json!("when"));
            }
        }
    }
    entries.sort_by_key(|entry| entry.to_string());
}

/// One row's id, owned by the namespace the call was made in.
///
/// The id leads with the row's own namespace, so it names its owner (the DR-1
/// shape the strict write gate accepts) without softening the cross-namespace
/// rule for system rows; the kind suffix keeps the trail greppable.
///
/// A durable delivery gets a deterministic, namespace-qualified id derived from
/// its generation and sequence (`<namespace>::guard_event::<generation>::<seq>`),
/// so a replay after the write but before the offset advance cannot create a
/// second row: `append_record` refuses the id, and `handle` acks the replay
/// when the row it finds records the same call. The lossy path keeps a fresh v4
/// per call (`<namespace>::guard_event::<uuid>`): two calls sharing a
/// `trace_id` are still two rows, because the id is the only thing standing
/// between a retry and a silently overwritten audit trail.
fn audit_id(namespace: &str, delivery: Option<DurableDelivery>) -> String {
    match durable_audit_identity(delivery) {
        Some((generation, seq)) => {
            format!("{namespace}::{GUARD_EVENT_ID_PREFIX}::{generation}::{seq}")
        }
        None => format!(
            "{namespace}::{GUARD_EVENT_ID_PREFIX}::{}",
            uuid::Uuid::new_v4()
        ),
    }
}

/// The audit row: what was decided, about what, and on whose call.
///
/// Everything here is the pulse's own fields. The action's payload is not among
/// them and never will be -- only its digest is, and a digest that fits in a
/// `u32` cannot carry a file's contents with it.
fn audit_payload(
    namespace: &str,
    trace_id: &str,
    action_type: &str,
    payload_hash: u32,
    verdict: &str,
    rule_ids_triggered: &[String],
    ts: i64,
) -> MemoryPayload {
    MemoryPayload {
        content: audit_line(
            action_type,
            verdict,
            trace_id,
            rule_ids_triggered,
            payload_hash,
        ),
        user_id: SYSTEM_USER_ID.to_string(),
        memory_type: GUARD_EVENT_TYPE.to_string(),
        agent_name: Some("thalamic_bus".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "trace_id": trace_id,
            "action_type": action_type,
            "payload_hash": payload_hash,
            "verdict": verdict,
            "rule_ids_triggered": rule_ids_triggered,
            "ts": ts,
            "namespace": namespace,
            "source": "thalamic_bus:guard_event_log",
        }),
    }
}

/// The row's one-line text, for a human grepping the store.
///
/// Repeats fields the metadata already carries on purpose: `search` and every
/// other reader of the namespace sees this line, and a reader that has to open
/// the metadata to learn which verdict a row records is a reader that skips it.
/// The rule ids are joined for the same reason -- `metadata` keeps them as the
/// array they were.
fn audit_line(
    action_type: &str,
    verdict: &str,
    trace_id: &str,
    rule_ids_triggered: &[String],
    payload_hash: u32,
) -> String {
    let rules = if rule_ids_triggered.is_empty() {
        "none".to_string()
    } else {
        rule_ids_triggered.join(",")
    };
    format!(
        "guard_validate [{verdict}] {action_type}: trace {trace_id}, payload_hash {payload_hash}, rules {rules}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{ThalamicBus, ThalamicPulse};
    use crate::store::LadybugStore;
    use crate::traits::VectorStore;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// The store the audit row has to fit in. LadybugDB's `Memory.embedding` is
    /// a fixed-size `FLOAT[N]`, so this number is contract, not a fixture
    /// convenience: a subscriber that wrote the wrong length would have its
    /// write rejected by the engine.
    const TEST_DIMENSIONS: usize = 4;

    /// Long enough for the dispatcher to pop the queue and run every subscriber
    /// against the pulse, as the bus's own tests do.
    const DISPATCH_WAIT: Duration = Duration::from_millis(50);

    /// How long a test waits for audit rows to appear. Longer than the
    /// dispatcher's 250ms per-subscriber budget on purpose: a row must land
    /// because the subscriber wrote it, not because a generous sleep papered
    /// over a slow write.
    const ROW_WAIT: Duration = Duration::from_secs(5);

    /// A fresh store per test, in a directory named after the test, so a
    /// leftover from an earlier run can never be read back as this run's output.
    fn scratch(tag: &str) -> (PathBuf, LadybugStore) {
        let dir = std::env::temp_dir().join(format!(
            "neurostrata-guard-event-log-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = LadybugStore::for_testing(
            dir.join("guard.lbug").to_string_lossy().to_string(),
            TEST_DIMENSIONS,
        )
        .expect("a throwaway store opens");
        (dir, store)
    }

    /// A bus carrying the real store and the real subscriber -- the wiring the
    /// daemon builds, so nothing in the test can pass while production fails.
    ///
    /// `init` is what the daemon's own write path does on the way into an add,
    /// so a namespace that has just seen a mutation always has the `Memory`
    /// table. A fixture that skipped it would fail with `Table Memory does not
    /// exist` and prove nothing about the subscriber.
    async fn wired(tag: &str, namespaces: &[&str]) -> (PathBuf, ThalamicBus, Arc<LadybugStore>) {
        let (dir, store) = scratch(tag);
        for namespace in namespaces {
            store
                .init(namespace)
                .await
                .expect("the namespace's table exists");
        }
        let store = Arc::new(store);
        let bus = ThalamicBus::new(16);
        bus.attach_store(store.clone());
        bus.register(Box::new(GuardEventLog::new(TEST_DIMENSIONS)));
        (dir, bus, store)
    }

    /// Every audit row in a namespace, oldest first.
    async fn audit_rows(store: &LadybugStore, namespace: &str) -> Vec<MemoryPayload> {
        store
            .list(namespace, None, None)
            .await
            .expect("the namespace lists")
            .into_iter()
            .map(|r| r.payload)
            .filter(|p| p.memory_type == GUARD_EVENT_TYPE)
            .collect()
    }

    /// Waits for exactly `expected` audit rows. The bus dispatches on its own
    /// task, so writes finish a moment after the pulse is emitted; polling is
    /// the honest way to wait rather than sleeping a guessed interval. The
    /// deadline also bounds the *negative*: a run that stops short of `expected`
    /// has to fail, which is what makes this able to catch a dropped row.
    async fn await_rows(
        store: &LadybugStore,
        namespace: &str,
        expected: usize,
    ) -> Vec<MemoryPayload> {
        let deadline = Instant::now() + ROW_WAIT;
        loop {
            let rows = audit_rows(store, namespace).await;
            if rows.len() == expected {
                return rows;
            }
            assert!(
                Instant::now() < deadline,
                "expected {expected} guard_event row(s) in {namespace:?}, saw {} within {ROW_WAIT:?}",
                rows.len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn guarded(namespace: &str, trace_id: &str) -> ThalamicPulse {
        ThalamicPulse::GuardedActionFired {
            trace_id: trace_id.to_string(),
            action_type: "shell".to_string(),
            payload_hash: 0xDEAD_BEEF,
            verdict: "deny".to_string(),
            rule_ids_triggered: vec!["rule.no-rm-rf".to_string()],
            namespace: namespace.to_string(),
        }
    }

    fn guarded_with_rules(namespace: &str, trace_id: &str, rules: &[&str]) -> ThalamicPulse {
        ThalamicPulse::GuardedActionFired {
            trace_id: trace_id.to_string(),
            action_type: "shell".to_string(),
            payload_hash: 0xDEAD_BEEF,
            verdict: "deny".to_string(),
            rule_ids_triggered: rules.iter().map(|rule| rule.to_string()).collect(),
            namespace: namespace.to_string(),
        }
    }

    fn payload_of(user_id: &str) -> MemoryPayload {
        MemoryPayload {
            content: "a row".to_string(),
            user_id: user_id.to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({}),
        }
    }

    /// Waits for the dispatcher to finish `expected` pulses. Used where the
    /// assertion is about something *not* having been written, so "hasn't
    /// happened yet" and "will never happen" must be told apart -- sleeping a
    /// guessed interval could not.
    async fn await_handled(bus: &ThalamicBus, expected: u64) {
        let deadline = Instant::now() + ROW_WAIT;
        while bus.metrics().dispatcher_handled < expected {
            assert!(
                Instant::now() < deadline,
                "the dispatcher handled {} of {expected} pulses within {ROW_WAIT:?}",
                bus.metrics().dispatcher_handled
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_guard_verdict_persists_an_audit_row() {
        let (_dir, bus, store) = wired("row", &["guarded"]).await;

        bus.emit(
            guarded("guarded", "guard-validate-1-2"),
            &RecursionToken::root(),
        );
        tokio::time::sleep(DISPATCH_WAIT).await;

        let rows = await_rows(&store, "guarded", 1).await;
        let row = &rows[0];
        assert_eq!(
            row.memory_type, GUARD_EVENT_TYPE,
            "the row is an audit record, not a memory"
        );
        assert_eq!(
            row.metadata["trace_id"],
            serde_json::json!("guard-validate-1-2"),
            "the row joins back to the validator's own trace id"
        );
        assert_eq!(row.metadata["action_type"], serde_json::json!("shell"));
        assert_eq!(row.metadata["verdict"], serde_json::json!("deny"));
        assert_eq!(
            row.metadata["rule_ids_triggered"],
            serde_json::json!(["rule.no-rm-rf"])
        );
        assert_eq!(row.metadata["namespace"], serde_json::json!("guarded"));
        assert_eq!(
            row.metadata["payload_hash"].as_u64(),
            Some(0xDEAD_BEEF_u64),
            "the payload is present as a digest"
        );
        assert!(
            row.metadata["ts"].as_i64().expect("the call is stamped") > 0,
            "the row carries the dispatcher's timestamp"
        );
        assert_eq!(
            bus.metrics().dispatcher_handled,
            1,
            "the pulse reached the subscriber"
        );
    }

    /// Step 6's drill. Two calls sharing a `trace_id` are still two calls, and
    /// the row count is the assertion that proves it: `upsert` MERGEs on id, so
    /// a subscriber that derived its id from the trace would pass every
    /// field-level assertion above while leaving one row behind both calls --
    /// a trail of verdicts where a trail of calls was promised.
    #[tokio::test]
    async fn two_calls_on_one_trace_id_are_two_rows() {
        let (_dir, bus, store) = wired("drill", &["retried"]).await;

        bus.emit(
            guarded("retried", "guard-validate-9-9"),
            &RecursionToken::root(),
        );
        tokio::time::sleep(DISPATCH_WAIT).await;
        bus.emit(
            guarded("retried", "guard-validate-9-9"),
            &RecursionToken::root(),
        );
        tokio::time::sleep(DISPATCH_WAIT).await;

        let rows = await_rows(&store, "retried", 2).await;
        for row in &rows {
            assert_eq!(
                row.metadata["trace_id"],
                serde_json::json!("guard-validate-9-9"),
                "both rows carry the shared trace id"
            );
            assert_eq!(
                row.metadata["payload_hash"].as_u64(),
                Some(0xDEAD_BEEF_u64),
                "the identical digest is recorded twice, not merged"
            );
        }
        assert_eq!(
            bus.metrics().dispatcher_handled,
            2,
            "both pulses reached the subscriber"
        );
    }

    /// The row records the payload's *digest*, and the digest is 32 bits. Two
    /// ways this could silently rot, both invisible to the tests above:
    /// `payload_hash` widening into a `u64` (or a string) in the row while the
    /// pulse still says `u32`, and someone helpfully adding the payload to the
    /// content line. The first is asserted against `u32::MAX`, the widest
    /// value a 32-bit digest can hold; the second against a payload that would
    /// be unmistakable in a row if it were ever written down.
    #[tokio::test]
    async fn the_row_carries_a_32_bit_digest_and_never_the_payload() {
        const SECRET: &str = "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI";
        let (_dir, bus, store) = wired("digest", &["hashed"]).await;

        bus.emit(
            ThalamicPulse::GuardedActionFired {
                trace_id: "guard-validate-7-7".to_string(),
                action_type: "env_read".to_string(),
                payload_hash: u32::MAX,
                verdict: "allow".to_string(),
                // An allow fires no rule, and the row must say so rather than
                // leaving the field absent for a reader to guess at.
                rule_ids_triggered: vec![],
                namespace: "hashed".to_string(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(DISPATCH_WAIT).await;

        let rows = await_rows(&store, "hashed", 1).await;
        let row = &rows[0];
        assert!(
            row.metadata["payload_hash"].is_number(),
            "the digest is a number, not a stringified one: {}",
            row.metadata["payload_hash"]
        );
        assert_eq!(
            row.metadata["payload_hash"].as_u64(),
            Some(u32::MAX as u64),
            "the full 32-bit range round-trips -- a u64 field would still hold this, so the width is pinned by the pulse's type, not by this value"
        );
        assert_eq!(
            row.metadata["rule_ids_triggered"],
            serde_json::json!([]),
            "an allow names no rule"
        );
        assert_eq!(row.metadata["verdict"], serde_json::json!("allow"));

        let whole_row = format!("{} {}", row.content, row.metadata);
        assert!(
            !whole_row.contains(SECRET),
            "the audit row commits to the payload without carrying it: {whole_row}"
        );
    }

    /// A storage mutation is not a guard call, and the trail only records
    /// verdicts. Getting this wrong is not a cosmetic over-count: the audit
    /// rows would outnumber the guard calls by whatever the store writes, and
    /// every reader would have to work out which of them were real calls.
    #[tokio::test]
    async fn a_storage_mutation_writes_no_audit_row() {
        let (_dir, bus, store) = wired("ignored", &["ignored"]).await;

        bus.emit(
            guarded("ignored", "guard-validate-1-1"),
            &RecursionToken::root(),
        );
        await_rows(&store, "ignored", 1).await;

        bus.emit(
            ThalamicPulse::Created {
                id: "some-memory".to_string(),
                namespace: "ignored".to_string(),
                kind: "fact".to_string(),
            },
            &RecursionToken::root(),
        );
        await_handled(&bus, 2).await;

        let rows = audit_rows(&store, "ignored").await;
        assert_eq!(
            rows.len(),
            1,
            "the Created pulse reached the subscriber and wrote nothing"
        );
        assert_eq!(
            rows[0].metadata["trace_id"],
            serde_json::json!("guard-validate-1-1"),
            "and the one row that exists is still the guard call"
        );
    }

    /// The audit row must go through `append_record`, the one-statement
    /// write. Through `upsert` it reads the store first, which on a large
    /// store runs past the bus's 250 ms budget, and a write cancelled before
    /// its statement starts is lost.
    #[tokio::test]
    async fn the_audit_row_is_written_with_append_record_not_upsert() {
        let store = Arc::new(super::super::test_store::WriteRecordingStore::default());
        let bus = ThalamicBus::new(16);
        bus.attach_store(store.clone());
        bus.register(Box::new(GuardEventLog::new(TEST_DIMENSIONS)));

        bus.emit(
            guarded("recorded", "guard-validate-3-3"),
            &RecursionToken::root(),
        );
        await_handled(&bus, 1).await;

        assert_eq!(store.writes(), (1, 0, 0), "one append, no put, no upsert");
        assert_eq!(bus.metrics().subscriber_failures, 0);
    }

    /// One durable audit delivery, run the way the dispatcher runs it: with
    /// the outbox identity in scope, against the real store.
    async fn deliver(
        store: &dyn VectorStore,
        namespace: &str,
        delivery: DurableDelivery,
        pulse: &ThalamicPulse,
        ts: i64,
    ) -> Result<(), SubscriberError> {
        let subscriber = GuardEventLog::new(TEST_DIMENSIONS);
        let ctx = SubscriberContext::new(store, namespace, ts);
        crate::events::with_delivery(
            Some(delivery),
            subscriber.handle(pulse, &RecursionToken::root(), &ctx),
        )
        .await
    }

    fn audit_delivery(generation: u64, seq: u64) -> DurableDelivery {
        DurableDelivery {
            class: EventClass::Audit,
            seq,
            generation,
            capture: None,
        }
    }

    /// The bus abandons a subscriber at 250 ms, but the write it started
    /// still commits, so the durable retry finds the row already there. The
    /// replay is the same event, so it must count as delivered: an error here
    /// keeps the outbox entry pending and the dispatcher retrying forever.
    #[tokio::test]
    async fn a_replayed_durable_delivery_is_acked_and_leaves_one_row() {
        let (_dir, store) = scratch("replay");
        store
            .init("replayed")
            .await
            .expect("the namespace's table exists");
        let pulse = guarded("replayed", "guard-validate-5-5");
        let delivery = audit_delivery(77, 12);

        let first_ts = chrono::Utc::now().timestamp();
        deliver(&store, "replayed", delivery, &pulse, first_ts)
            .await
            .expect("the first delivery writes the row");
        let first = audit_rows(&store, "replayed").await;
        // The bus stamps each attempt afresh; a later stamp makes a rewrite
        // of the committed row visible in its `ts`.
        deliver(&store, "replayed", delivery, &pulse, first_ts + 60)
            .await
            .expect("a replay of a committed delivery is acked, not retried");

        let rows = audit_rows(&store, "replayed").await;
        assert_eq!(rows.len(), 1, "the replay adds no second row");
        assert_eq!(
            rows[0].metadata, first[0].metadata,
            "the replay leaves the committed row as it was"
        );
    }

    /// A store without its own `append_record` gets the trait's default. A
    /// replay there must find the committed row as it was: the default may
    /// not overwrite it with the retry's later stamp.
    #[tokio::test]
    async fn a_replay_on_a_default_store_keeps_the_committed_row() {
        let store = crate::guard::testkit::MockStore::new();
        let pulse = guarded("defaulted", "guard-validate-9-9");
        let delivery = audit_delivery(77, 15);

        let first_ts = chrono::Utc::now().timestamp();
        deliver(&store, "defaulted", delivery, &pulse, first_ts)
            .await
            .expect("the first delivery writes the row");
        deliver(&store, "defaulted", delivery, &pulse, first_ts + 60)
            .await
            .expect("a replay of a committed delivery is acked, not retried");

        let id = audit_id("defaulted", Some(delivery));
        let (_, row) = store
            .get("defaulted", &id)
            .await
            .expect("the read succeeds")
            .expect("the committed row is there");
        assert_eq!(
            row.metadata["ts"],
            serde_json::json!(first_ts),
            "the replay leaves the committed row as it was"
        );
        assert_eq!(store.upsert_calls(), 1, "only the first delivery writes");
    }

    /// The ack above rests on "same id, same event". A row under the id that
    /// records a different call must not be acked as a replay: the entry is
    /// quarantined -- a loud signal and a findable row -- and only then acked,
    /// because retrying the same comparison forever helps nobody. The row that
    /// was there stays untouched.
    #[tokio::test]
    async fn a_durable_id_holding_a_different_call_is_quarantined_not_acked_as_a_replay() {
        let (_dir, store) = scratch("mismatch");
        store
            .init("clashing")
            .await
            .expect("the namespace's table exists");
        let delivery = audit_delivery(77, 13);

        deliver(
            &store,
            "clashing",
            delivery,
            &guarded("clashing", "guard-validate-6-6"),
            chrono::Utc::now().timestamp(),
        )
        .await
        .expect("the first delivery writes the row");
        deliver(
            &store,
            "clashing",
            delivery,
            &guarded("clashing", "guard-validate-8-8"),
            chrono::Utc::now().timestamp(),
        )
        .await
        .expect("a poisoned entry is quarantined and acked, not retried forever");

        let rows = audit_rows(&store, "clashing").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].metadata["trace_id"],
            serde_json::json!("guard-validate-6-6"),
            "the committed row is never overwritten"
        );
        let quarantine = store
            .get("clashing", "clashing::guard_event_quarantine::77::13")
            .await
            .expect("read the quarantine row")
            .expect("the mismatch leaves an operator-findable row");
        assert_eq!(
            quarantine.1.metadata["found_trace_id"],
            serde_json::json!("guard-validate-6-6")
        );
    }

    /// The rule list is part of the call: a row with the same trace, action,
    /// hash and verdict but other rules is a different record, not a replay.
    #[tokio::test]
    async fn a_durable_id_holding_other_rules_is_quarantined_not_acked_as_a_replay() {
        let (_dir, store) = scratch("rules");
        store
            .init("ruled")
            .await
            .expect("the namespace's table exists");
        let delivery = audit_delivery(77, 14);
        let first = guarded("ruled", "guard-validate-7-7");
        let ThalamicPulse::GuardedActionFired {
            trace_id,
            action_type,
            payload_hash,
            verdict,
            namespace,
            ..
        } = first.clone()
        else {
            unreachable!("guarded builds a guarded-action pulse")
        };
        let other_rules = ThalamicPulse::GuardedActionFired {
            trace_id,
            action_type,
            payload_hash,
            verdict,
            rule_ids_triggered: vec!["rule.no-force-push".to_string()],
            namespace,
        };

        deliver(
            &store,
            "ruled",
            delivery,
            &first,
            chrono::Utc::now().timestamp(),
        )
        .await
        .expect("the first delivery writes the row");
        deliver(
            &store,
            "ruled",
            delivery,
            &other_rules,
            chrono::Utc::now().timestamp(),
        )
        .await
        .expect("a different rule list is quarantined and acked");

        let rows = audit_rows(&store, "ruled").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].metadata["rule_ids_triggered"],
            serde_json::json!(["rule.no-rm-rf"]),
            "the committed row is never overwritten"
        );
        assert!(
            store
                .get("ruled", "ruled::guard_event_quarantine::77::14")
                .await
                .expect("read the quarantine row")
                .is_some(),
            "the mismatch is on record"
        );
    }

    /// #714 P2-8 + #664 P2-7: the quarantine ack is payload equality, not a
    /// field checklist. A row under the deterministic quarantine id that
    /// agrees with every compared field but carries different content is not
    /// the prior quarantine -- and because nothing ever overwrites that id,
    /// retrying can never succeed. The entry is acked after a fallback drop
    /// row records the poison, instead of retrying forever.
    #[tokio::test]
    async fn a_quarantine_id_holding_a_different_payload_is_acked_with_a_fallback_drop() {
        let (_dir, store) = scratch("quarantine-payload");
        store.init("poisoned").await.expect("init");
        let delivery = audit_delivery(77, 21);
        let first = guarded("poisoned", "guard-validate-2-2");

        deliver(
            &store,
            "poisoned",
            delivery,
            &first,
            chrono::Utc::now().timestamp(),
        )
        .await
        .expect("the first delivery writes the audit row");
        let audit = audit_id("poisoned", Some(delivery));
        let (_, committed) = store
            .get("poisoned", &audit)
            .await
            .expect("read the audit row")
            .expect("the audit row is there");

        // Every routing field agrees with what `quarantine` would write; only
        // the payload's own text differs.
        let quarantine_id = "poisoned::guard_event_quarantine::77::21".to_string();
        let planted = MemoryPayload {
            content: "a planted row, not the quarantine record".to_string(),
            user_id: SYSTEM_USER_ID.to_string(),
            memory_type: GUARD_EVENT_QUARANTINE_TYPE.to_string(),
            agent_name: Some("thalamic_bus".to_string()),
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "conflicted_id": audit,
                "generation": 77,
                "seq": 21,
                "found_trace_id": committed.metadata.get("trace_id"),
                "found_action_type": committed.metadata.get("action_type"),
                "found_payload_hash": committed.metadata.get("payload_hash"),
                "found_verdict": committed.metadata.get("verdict"),
                "found_rule_ids_triggered": committed.metadata.get("rule_ids_triggered"),
                "namespace": "poisoned",
                "source": "thalamic_bus:guard_event_log",
            }),
        };
        store
            .append_record(
                "poisoned",
                &quarantine_id,
                vec![0.0; TEST_DIMENSIONS],
                planted,
            )
            .await
            .expect("plant the lookalike");

        let refused = deliver(
            &store,
            "poisoned",
            delivery,
            &guarded("poisoned", "guard-validate-3-3"),
            chrono::Utc::now().timestamp(),
        )
        .await;
        refused.expect("a permanent quarantine conflict is acked, not retried");
        let (_, fallback) = store
            .get("poisoned", "poisoned::guard_event_drop::77::21")
            .await
            .expect("read the fallback drop")
            .expect("the fallback drop records the poison");
        assert_eq!(fallback.memory_type, "guard_event_drop");
        assert_eq!(
            fallback.metadata["quarantine_id"],
            serde_json::json!(quarantine_id),
            "the drop names the id that could not be written"
        );
    }

    /// The rule list is compared as a multiset: a durable replay that carries
    /// the same rules in another order (and a later stamp) is the same call and
    /// must ack, or a re-serialised outbox entry would poison itself.
    #[tokio::test]
    async fn a_reordered_rule_list_is_acked_as_a_replay() {
        let (_dir, store) = scratch("reordered");
        store
            .init("ordered")
            .await
            .expect("the namespace's table exists");
        let delivery = audit_delivery(77, 16);
        let first = guarded_with_rules("ordered", "guard-validate-4-4", &["rule.one", "rule.two"]);
        let reordered =
            guarded_with_rules("ordered", "guard-validate-4-4", &["rule.two", "rule.one"]);

        let first_ts = chrono::Utc::now().timestamp();
        deliver(&store, "ordered", delivery, &first, first_ts)
            .await
            .expect("the first delivery writes the row");
        deliver(&store, "ordered", delivery, &reordered, first_ts + 60)
            .await
            .expect("a reordered replay is acked");

        let rows = audit_rows(&store, "ordered").await;
        assert_eq!(rows.len(), 1, "the replay adds no second row");
        assert_eq!(rows[0].metadata["ts"], serde_json::json!(first_ts));
        assert!(
            store
                .get("ordered", "ordered::guard_event_quarantine::77::16")
                .await
                .expect("read")
                .is_none(),
            "an honest replay is not quarantined"
        );
    }

    /// A row under the durable id that differs in any one compared field is not
    /// this call. Each case plants its own row under its own delivery id, so
    /// dropping any single comparison fails exactly one case.
    #[tokio::test]
    async fn a_durable_row_differing_in_one_compared_field_is_quarantined() {
        let (_dir, store) = scratch("whole-row");
        store
            .init("whole")
            .await
            .expect("the namespace's table exists");
        let base = ThalamicPulse::GuardedActionFired {
            trace_id: "trace-whole".to_string(),
            action_type: "shell".to_string(),
            payload_hash: 0xABCD_1234,
            verdict: "deny".to_string(),
            rule_ids_triggered: vec!["rule.a".to_string(), "rule.b".to_string()],
            namespace: "whole".to_string(),
        };

        // (what differs, how to mutate the planted payload, vector mutation)
        type Mutation = fn(&mut MemoryPayload, &mut Vec<f32>);
        let cases: Vec<(&str, Mutation)> = vec![
            ("content", |row, _| row.content = "a different line".into()),
            ("user_id", |row, _| row.user_id = "someone".into()),
            ("memory_type", |row, _| row.memory_type = "fact".into()),
            ("agent_name", |row, _| {
                row.agent_name = Some("elsewhere".into())
            }),
            ("namespace", |row, _| {
                row.metadata["namespace"] = serde_json::json!("other")
            }),
            ("source", |row, _| {
                row.metadata["source"] = serde_json::json!("somewhere:else")
            }),
            ("extra metadata", |row, _| {
                row.metadata["extra"] = serde_json::json!(true)
            }),
            ("payload_hash", |row, _| {
                row.metadata["payload_hash"] = serde_json::json!(1)
            }),
            ("non-integer ts", |row, _| {
                row.metadata["ts"] = serde_json::json!("later")
            }),
            ("rule_ids_triggered", |row, _| {
                row.metadata["rule_ids_triggered"] = serde_json::json!(["rule.c"])
            }),
            ("retracted facet", |row, _| {
                row.metadata["facets_bitemporal"] = serde_json::json!([{
                    "facet": "enforced-rule",
                    "inferred": true,
                    "valid_from": 5,
                    "valid_to": 6
                }]);
                row.metadata["facets"] = serde_json::json!(["enforced-rule"]);
            }),
            ("nonzero vector", |_, vector| vector[0] = 1.0),
        ];

        for (index, (field, mutate)) in cases.iter().enumerate() {
            let seq = 100 + index as u64;
            let delivery = audit_delivery(77, seq);
            let id = audit_id("whole", Some(delivery));
            let mut planted = audit_payload(
                "whole",
                "trace-whole",
                "shell",
                0xABCD_1234,
                "deny",
                &["rule.b".to_string(), "rule.a".to_string()],
                999,
            );
            let mut planted_vector = vec![0.0; TEST_DIMENSIONS];
            mutate(&mut planted, &mut planted_vector);
            store
                .append_record("whole", &id, planted_vector, planted.clone())
                .await
                .expect("plant the row");

            deliver(&store, "whole", delivery, &base, 4242)
                .await
                .unwrap_or_else(|e| {
                    panic!("case '{field}' must be quarantined, not refused: {e:#}")
                });

            let (_, row) = store
                .get("whole", &id)
                .await
                .expect("read the planted row")
                .expect("the planted row survives");
            assert_eq!(
                row.content, planted.content,
                "case '{field}': the row is never overwritten"
            );
            assert!(
                store
                    .get(
                        "whole",
                        &format!("whole::guard_event_quarantine::77::{seq}")
                    )
                    .await
                    .expect("read the quarantine row")
                    .is_some(),
                "case '{field}': the mismatch is on record"
            );
        }
    }

    /// A refused append that leaves no row behind is not poison: a retry may
    /// succeed, so the entry stays pending. The row is planted in another
    /// namespace so the id is owned but unreadable from this one.
    #[tokio::test]
    async fn a_refused_append_with_no_row_to_read_is_not_acked() {
        let (_dir, store) = scratch("no-row");
        store.init("mine").await.expect("init mine");
        store.init("other").await.expect("init other");
        let delivery = audit_delivery(77, 17);
        let id = audit_id("mine", Some(delivery));
        store
            .with_conn({
                let id = id.clone();
                move |conn| {
                    conn.query(&format!(
                        "CREATE (m:Memory {{id: '{id}', namespace: 'other', content: 'planted', user_id: 'system', memory_type: 'guard_event', agent_name: 'thalamic_bus', location: '', location_lines: '', metadata: '{{}}', embedding: [0.0, 0.0, 0.0, 0.0]}})"
                    ))?;
                    Ok(())
                }
            })
            .await
            .expect("plant the foreign row");

        let refused = deliver(
            &store,
            "mine",
            delivery,
            &guarded("mine", "trace-foreign"),
            1,
        )
        .await;
        assert!(
            refused.is_err(),
            "an unreadable row under the id is never acked"
        );
        assert!(
            store
                .get("mine", "mine::guard_event_quarantine::77::17")
                .await
                .expect("read")
                .is_none(),
            "nothing is quarantined when no row could be read"
        );
    }

    /// A get error after the failed append is not an ack either: the retry
    /// stays pending until the store can answer.
    #[tokio::test]
    async fn a_get_error_after_a_failed_append_is_not_acked() {
        let store = crate::guard::testkit::MockStore::new();
        store.set_get_fails(true);
        let delivery = audit_delivery(77, 18);

        let refused = deliver(
            &store,
            "unreadable",
            delivery,
            &guarded("unreadable", "t"),
            1,
        )
        .await;
        assert!(refused.is_err(), "a broken existence check is not an ack");
        assert_eq!(
            store.upsert_calls(),
            0,
            "and the default append never risks an overwrite"
        );
    }

    /// The trait-default `append_record` cannot prove a broken `get` free either:
    /// it fails closed and writes nothing (see its docs).
    #[tokio::test]
    async fn the_default_append_fails_closed_when_existence_cannot_be_checked() {
        let store = crate::guard::testkit::MockStore::new();
        store.set_get_fails(true);

        let error = store
            .append_record(
                "ns",
                "ns::id",
                vec![0.0; TEST_DIMENSIONS],
                payload_of("owner"),
            )
            .await
            .expect_err("an unreadable store cannot be proven free");
        assert!(
            format!("{error:#}").contains("no write was attempted"),
            "the refusal says nothing was written: {error:#}"
        );
        assert_eq!(store.upsert_calls(), 0);
    }

    /// The pulse's namespace is what the dispatcher puts on the context; a
    /// divergence means the subscriber was wired to the wrong store. Retrying
    /// cannot fix a permanent mismatch, so the handler acks (no-retry) after
    /// recording the evidence under the context namespace -- and files nothing
    /// under the namespace the call never named.
    #[tokio::test]
    async fn a_pulse_namespace_that_differs_from_the_context_is_acked_with_evidence() {
        let store = crate::guard::testkit::MockStore::new();
        let ctx = SubscriberContext::new(&store, "context-ns", 1);
        let sub = GuardEventLog::new(TEST_DIMENSIONS);
        let result = sub
            .handle(
                &guarded("pulse-ns", "trace-ns"),
                &RecursionToken::root(),
                &ctx,
            )
            .await;
        assert!(
            result.is_ok(),
            "a mismatched namespace is permanent/no-retry (acked), not an infinite retry: {result:?}"
        );
        assert_eq!(sub.namespace_mismatch_drops(), 1);
        assert!(
            store
                .list("pulse-ns", None, None)
                .await
                .expect("the pulse namespace is readable")
                .is_empty(),
            "nothing is filed under the namespace the call never named"
        );
        let rows = store
            .list("context-ns", None, None)
            .await
            .expect("the context namespace is readable");
        assert_eq!(rows.len(), 1, "one evidence row, no audit row");
        assert_eq!(rows[0].payload.memory_type, GUARD_EVENT_DROP_TYPE);
    }

    /// The crash-after-append replay: an earlier attempt committed the evidence
    /// row but its append reported an error. A fresh instance replays the same
    /// delivery, the append refuses the existing id, the read-back matches --
    /// and the drop must still be counted. Reporting 0 while the durable row
    /// exists is a lie an operator cannot debug.
    #[tokio::test]
    async fn a_replayed_drop_evidence_append_counts_the_drop_once() {
        let store = crate::guard::testkit::MockStore::new();
        let delivery = audit_delivery(77, 44);
        let ts = 1_700_000_000;
        let pulse = guarded("pulse-ns", "trace-drop");
        let token = RecursionToken::root();

        let first = GuardEventLog::new(TEST_DIMENSIONS);
        let ctx = SubscriberContext::new(&store, "context-ns", ts);
        crate::events::with_delivery(Some(delivery), first.handle(&pulse, &token, &ctx))
            .await
            .expect("the first delivery records the evidence");
        assert_eq!(first.namespace_mismatch_drops(), 1);

        // Same delivery, same stamp: the evidence id and payload are identical,
        // so the append now fails on the existing row and the replay acks.
        let replay = GuardEventLog::new(TEST_DIMENSIONS);
        let ctx = SubscriberContext::new(&store, "context-ns", ts);
        crate::events::with_delivery(Some(delivery), replay.handle(&pulse, &token, &ctx))
            .await
            .expect("the replay of committed evidence is acked");
        assert_eq!(
            replay.namespace_mismatch_drops(),
            1,
            "the durable evidence row proves the drop happened, even though this append failed"
        );
    }

    /// A redelivery can carry a new observation stamp for the same durable
    /// entry. The stamp is not identity: the committed evidence row must still
    /// be recognized, counted once, and acked -- otherwise the entry retries
    /// forever on a row it already wrote.
    #[tokio::test]
    async fn a_replayed_drop_evidence_with_a_new_stamp_counts_once() {
        let store = crate::guard::testkit::MockStore::new();
        let delivery = audit_delivery(78, 45);
        let pulse = guarded("pulse-ns", "trace-stamp");
        let token = RecursionToken::root();

        let first = GuardEventLog::new(TEST_DIMENSIONS);
        let ctx = SubscriberContext::new(&store, "context-ns", 1_700_000_000);
        crate::events::with_delivery(Some(delivery), first.handle(&pulse, &token, &ctx))
            .await
            .expect("the first delivery records the evidence");
        assert_eq!(first.namespace_mismatch_drops(), 1);

        let replay = GuardEventLog::new(TEST_DIMENSIONS);
        let later = SubscriberContext::new(&store, "context-ns", 1_700_000_123);
        crate::events::with_delivery(Some(delivery), replay.handle(&pulse, &token, &later))
            .await
            .expect("the replay with a new stamp is acked, not retried forever");
        assert_eq!(
            replay.namespace_mismatch_drops(),
            1,
            "the row is the same drop, so it is counted once"
        );
    }

    /// A deterministic drop id that already holds a row for a *different* drop
    /// must not be acked as this one. Only `ts` is excluded from comparison;
    /// an identity field difference (here `trace_id`) is a collision to
    /// surface, not evidence to swallow.
    #[tokio::test]
    async fn a_replayed_drop_evidence_with_a_different_identity_field_is_not_acked() {
        let store = crate::guard::testkit::MockStore::new();
        let delivery = audit_delivery(79, 46);
        let pulse = guarded("pulse-ns", "trace-real");
        let token = RecursionToken::root();
        let ctx = SubscriberContext::new(&store, "context-ns", 1_700_000_000);

        // Plant a row at the deterministic drop-evidence id but for a different
        // trace. The id is the same (same delivery identity), the identity is not.
        // Every other identity field matches the real pulse/context payload so a
        // future comparison that wrongly excludes only trace_id would fail this.
        let id = drop_evidence_id("context-ns", Some(delivery));
        let wrong = drop_evidence_payload(
            "context-ns",
            "pulse-ns",
            "trace-WRONG",
            "shell",
            0xDEAD_BEEF,
            "deny",
            &["rule.no-rm-rf".to_string()],
            1_700_000_000,
        );
        store
            .append_record("context-ns", &id, vec![0.0; TEST_DIMENSIONS], wrong)
            .await
            .expect("plant the colliding row");

        let sub = GuardEventLog::new(TEST_DIMENSIONS);
        let res =
            crate::events::with_delivery(Some(delivery), sub.handle(&pulse, &token, &ctx)).await;
        assert!(
            res.is_err(),
            "a row that differs in an identity field must not be acked as this drop: {res:?}"
        );
        assert_eq!(sub.namespace_mismatch_drops(), 0, "no drop was recorded");
    }

    /// Two content-identical lossy drops are two observations. This is the
    /// discriminating half of the lossy-identity argument: a deterministic id
    /// derived from the pulse fields (the only inputs a lossy delivery has)
    /// would map both to one row and hide the second drop, so the fresh v4 is
    /// the only identity that cannot lose evidence.
    #[tokio::test]
    async fn two_identical_lossy_drops_stay_two_rows() {
        let store = crate::guard::testkit::MockStore::new();
        let ctx = SubscriberContext::new(&store, "context-ns", 1_700_000_000);
        let sub = GuardEventLog::new(TEST_DIMENSIONS);
        let token = RecursionToken::root();
        let pulse = guarded("pulse-ns", "trace-lossy");

        sub.handle(&pulse, &token, &ctx)
            .await
            .expect("the first lossy drop records evidence");
        sub.handle(&pulse, &token, &ctx)
            .await
            .expect("the second lossy drop records evidence");

        let rows = store
            .list("context-ns", None, None)
            .await
            .expect("the context namespace is readable");
        assert_eq!(
            rows.len(),
            2,
            "identical pulse fields are still two drops: a content-derived id would hide one"
        );
        assert_ne!(rows[0].id, rows[1].id, "the ids are per observation");
        assert_eq!(sub.namespace_mismatch_drops(), 2);
    }

    /// The quarantine identity compares rule ids as a set and treats an
    /// explicit null as an absent key: a retry that rewrites either shape is
    /// the same quarantine, while a different rule is not (#714 P3-3, P3-4).
    #[test]
    fn same_payload_normalizes_rule_order_and_explicit_nulls() {
        let row = |metadata: serde_json::Value| MemoryPayload {
            content: "q".to_string(),
            user_id: SYSTEM_USER_ID.to_string(),
            memory_type: GUARD_EVENT_QUARANTINE_TYPE.to_string(),
            agent_name: Some("thalamic_bus".to_string()),
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        let base = json!({"rule_ids_triggered": ["a", "b"], "trace_id": "t"});
        let reordered = json!({"rule_ids_triggered": ["b", "a"], "trace_id": "t"});
        let nulled = json!({"rule_ids_triggered": ["a", "b"], "trace_id": "t", "verdict": null});
        let changed = json!({"rule_ids_triggered": ["a", "c"], "trace_id": "t"});
        assert!(same_payload(
            &row(base.clone()),
            &row(reordered),
            GUARD_EVENT_QUARANTINE_TYPE
        ));
        assert!(same_payload(
            &row(base.clone()),
            &row(nulled),
            GUARD_EVENT_QUARANTINE_TYPE
        ));
        assert!(!same_payload(
            &row(base),
            &row(changed),
            GUARD_EVENT_QUARANTINE_TYPE
        ));
    }

    /// `ts` is the one field excluded from identity on purpose (the bus stamps
    /// each attempt afresh while the row keeps the first), but everything else
    /// is compared against the incoming call -- never against the stored row.
    #[test]
    fn records_this_call_excludes_only_the_attempt_stamp() {
        let row = audit_payload(
            "ns",
            "trace",
            "shell",
            7,
            "deny",
            &["b".to_string(), "a".to_string()],
            100,
        );
        let vector = vec![0.0; TEST_DIMENSIONS];
        let rules = vec!["a".to_string(), "b".to_string()];
        let expected = |ts: i64| ExpectedCall {
            namespace: "ns",
            trace_id: "trace",
            action_type: "shell",
            payload_hash: 7,
            verdict: "deny",
            rule_ids_triggered: &rules,
            ts,
        };
        assert!(records_this_call(
            &row,
            &vector,
            TEST_DIMENSIONS,
            &expected(100)
        ));
        assert!(
            records_this_call(&row, &vector, TEST_DIMENSIONS, &expected(999)),
            "a later attempt stamp is the same call"
        );
        let mut wrong_rules = row.clone();
        wrong_rules.metadata["rule_ids_triggered"] = json!(["a", "c"]);
        assert!(
            !records_this_call(&wrong_rules, &vector, TEST_DIMENSIONS, &expected(100)),
            "the rule list is compared against the call, not itself"
        );
    }

    /// The counted-id set is a diagnostic window, not a ledger: it must not
    /// grow without bound for the daemon's life, and eviction must not stop
    /// counting.
    #[test]
    fn the_counted_drop_window_is_bounded() {
        let sub = GuardEventLog::new(TEST_DIMENSIONS);
        let total = MAX_COUNTED_DROPS + 16;
        for i in 0..total {
            sub.count_drop(&format!("ctx-ns::guard_event_drop::1::{i}"));
        }
        assert_eq!(sub.namespace_mismatch_drops(), total as u64);
        {
            let counted = sub.counted_drops.lock().unwrap();
            assert_eq!(counted.seen.len(), MAX_COUNTED_DROPS);
            assert_eq!(counted.order.len(), MAX_COUNTED_DROPS);
            // FIFO boundary: the oldest 16 were evicted, the rest remain in order.
            assert!(!counted.seen.contains("ctx-ns::guard_event_drop::1::0"));
            assert!(!counted.seen.contains("ctx-ns::guard_event_drop::1::15"));
            assert!(counted.seen.contains("ctx-ns::guard_event_drop::1::16"));
            assert!(
                counted
                    .seen
                    .contains(&format!("ctx-ns::guard_event_drop::1::{}", total - 1))
            );
            assert_eq!(
                counted.order.front().cloned(),
                Some("ctx-ns::guard_event_drop::1::16".to_string()),
                "the oldest retained id is the first one not evicted"
            );
            assert_eq!(
                counted.order.back().cloned(),
                Some(format!("ctx-ns::guard_event_drop::1::{}", total - 1)),
                "the newest retained id is the last one inserted"
            );
        }

        // A still-retained id is not counted again.
        let before = sub.namespace_mismatch_drops();
        sub.count_drop(&format!("ctx-ns::guard_event_drop::1::{}", total - 1));
        assert_eq!(
            sub.namespace_mismatch_drops(),
            before,
            "a retained id must not inflate the counter"
        );

        // An evicted id may be counted again: the window is bounded, so this
        // inflates the diagnostic by one rather than hiding a drop.
        sub.count_drop("ctx-ns::guard_event_drop::1::0");
        assert_eq!(
            sub.namespace_mismatch_drops(),
            before + 1,
            "an evicted id can be counted again; the window trades a possible +1 for bounded memory"
        );
    }

    /// The evidence is the ack's precondition: when the store cannot take it,
    /// the delivery stays pending (Err) rather than being acked with a hole in
    /// the audit trail.
    #[tokio::test]
    async fn namespace_mismatch_is_not_acked_when_evidence_cannot_be_written() {
        let mock = crate::guard::testkit::MockStore::new();
        // `append_record` proves the id free with `get`; a failing read means
        // neither the write nor the read-back can happen.
        mock.set_get_fails(true);
        let ctx = crate::events::SubscriberContext::new(&mock, "ctx-ns", 123);
        let sub = GuardEventLog::new(4);
        let token = crate::events::RecursionToken::root();
        let res = crate::events::with_delivery(
            Some(audit_delivery(77, 32)),
            sub.handle(&guarded("pulse-ns", "t2"), &token, &ctx),
        )
        .await;
        assert!(
            res.is_err(),
            "without durable evidence the mismatch must not be acked: {res:?}"
        );
        assert_eq!(sub.namespace_mismatch_drops(), 0, "nothing was recorded");
        assert_eq!(mock.upsert_calls(), 0, "no write was attempted");
    }

    /// The quarantine id is deterministic, so the retry's read-back can land
    /// on a stale or partial row. When its routing fields agree but the found
    /// call's details do not, it is a collision, not the prior quarantine:
    /// acking it as the prior one would leave operators holding the wrong
    /// record (#714). But the id can never be freed by retrying, so the entry
    /// is acked after a fallback drop row instead of looping forever (#664
    /// P2-7).
    #[tokio::test]
    async fn a_quarantine_id_collision_acks_after_a_fallback_drop() {
        let (_dir, store) = scratch("quarantine-collision");
        store
            .init("collide")
            .await
            .expect("the namespace's table exists");
        let delivery = audit_delivery(77, 21);
        let durable_id = audit_id("collide", Some(delivery));
        // The durable id holds a different call, so the delivery is poisoned
        // and its quarantine append will collide with the planted row below.
        store
            .append_record(
                "collide",
                &durable_id,
                vec![0.0; TEST_DIMENSIONS],
                audit_payload(
                    "collide",
                    "the-wrong-call",
                    "shell",
                    1,
                    "deny",
                    &["rule.x".to_string()],
                    1,
                ),
            )
            .await
            .expect("plant the colliding audit row");
        let quarantine_id = "collide::guard_event_quarantine::77::21".to_string();
        // Routing fields agree; found_trace_id names some other call, so this
        // row is not the quarantine the retry is about to write.
        let planted = MemoryPayload {
            content: "a stale quarantine".to_string(),
            user_id: SYSTEM_USER_ID.to_string(),
            memory_type: GUARD_EVENT_QUARANTINE_TYPE.to_string(),
            agent_name: Some("thalamic_bus".to_string()),
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "conflicted_id": durable_id,
                "generation": 77,
                "seq": 21,
                "found_trace_id": "some-other-trace",
                "found_action_type": "shell",
                "found_payload_hash": 1,
                "found_verdict": "deny",
                "found_rule_ids_triggered": ["rule.x"],
                "namespace": "collide",
                "source": "thalamic_bus:guard_event_log",
            }),
        };
        store
            .append_record(
                "collide",
                &quarantine_id,
                vec![0.0; TEST_DIMENSIONS],
                planted.clone(),
            )
            .await
            .expect("plant the stale quarantine row");

        let pulse = guarded("collide", "retry-trace");
        deliver(&store, "collide", delivery, &pulse, 4242)
            .await
            .expect("a permanent quarantine collision is acked after the fallback");
        let (_, row) = store
            .get("collide", &quarantine_id)
            .await
            .expect("read the quarantine row")
            .expect("the planted row survives");
        assert_eq!(
            row.content, planted.content,
            "the stale row is never overwritten"
        );
        assert_eq!(
            row.metadata["found_trace_id"],
            json!("some-other-trace"),
            "and its found-call details are untouched"
        );
        let fallback_id = "collide::guard_event_drop::77::21";
        let (_, fallback) = store
            .get("collide", fallback_id)
            .await
            .expect("read the fallback row")
            .expect("the fallback drop is recorded");
        assert_eq!(fallback.memory_type, GUARD_EVENT_DROP_TYPE);
        assert_eq!(fallback.metadata["quarantine_id"], json!(quarantine_id));
        assert_eq!(fallback.metadata["conflicted_id"], json!(durable_id));

        // A replay finds its own fallback row and acks without a second write.
        deliver(&store, "collide", delivery, &pulse, 4243)
            .await
            .expect("the replay of the fallback is acked");
        let fallback_rows: Vec<String> = store
            .list("collide", None, Some(GUARD_EVENT_DROP_TYPE))
            .await
            .expect("list rows")
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(fallback_rows, vec![fallback_id.to_string()]);
    }

    /// When the fallback id is held by a foreign row too, nothing can be
    /// written under either id, so the entry is acked rather than retried
    /// forever; the error log is the record and neither row is touched.
    #[tokio::test]
    async fn a_double_quarantine_collision_acks_without_overwriting() {
        let (_dir, store) = scratch("quarantine-double-collision");
        store
            .init("twice")
            .await
            .expect("the namespace's table exists");
        let delivery = audit_delivery(77, 22);
        let durable_id = audit_id("twice", Some(delivery));
        store
            .append_record(
                "twice",
                &durable_id,
                vec![0.0; TEST_DIMENSIONS],
                audit_payload(
                    "twice",
                    "the-wrong-call",
                    "shell",
                    1,
                    "deny",
                    &["rule.x".to_string()],
                    1,
                ),
            )
            .await
            .expect("plant the colliding audit row");
        let planted = |id: &str| MemoryPayload {
            content: format!("occupied {id}"),
            user_id: SYSTEM_USER_ID.to_string(),
            memory_type: "operator_note".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "note": id }),
        };
        for id in [
            "twice::guard_event_quarantine::77::22",
            "twice::guard_event_drop::77::22",
        ] {
            store
                .append_record("twice", id, vec![0.0; TEST_DIMENSIONS], planted(id))
                .await
                .expect("plant the occupying row");
        }

        deliver(
            &store,
            "twice",
            delivery,
            &guarded("twice", "retry-trace"),
            4242,
        )
        .await
        .expect("a double collision is acked, not retried forever");
        for id in [
            "twice::guard_event_quarantine::77::22",
            "twice::guard_event_drop::77::22",
        ] {
            let (_, row) = store
                .get("twice", id)
                .await
                .expect("read the planted row")
                .expect("the planted row survives");
            assert_eq!(row.content, format!("occupied {id}"));
        }
    }

    /// #664 P2-7 / panel P1: a pulse/context namespace mismatch is a permanent
    /// routing poison, so the handler acks instead of retrying forever -- but
    /// only after recording countable, durable evidence under the context
    /// namespace. The normal audit row is never filed under the wrong owner.
    #[tokio::test]
    async fn namespace_mismatch_acks_after_recording_drop_evidence() {
        let mock = crate::guard::testkit::MockStore::new();
        let ctx = crate::events::SubscriberContext::new(&mock, "ctx-ns", 123);
        let pulse = ThalamicPulse::GuardedActionFired {
            trace_id: "t1".to_string(),
            action_type: "shell".to_string(),
            payload_hash: 1,
            verdict: "deny".to_string(),
            rule_ids_triggered: vec!["rule.no-rm-rf".to_string()],
            namespace: "pulse-ns".to_string(),
        };
        let sub = GuardEventLog::new(4);
        let token = crate::events::RecursionToken::root();
        let delivery = audit_delivery(77, 31);
        let res =
            crate::events::with_delivery(Some(delivery), sub.handle(&pulse, &token, &ctx)).await;
        assert!(
            res.is_ok(),
            "namespace mismatch must be permanent/no-retry (Ok), got: {res:?}"
        );

        let id = "ctx-ns::guard_event_drop::77::31";
        let (_, row) = mock
            .get("ctx-ns", id)
            .await
            .expect("the evidence is readable")
            .expect("the drop evidence is durable");
        assert_eq!(row.memory_type, GUARD_EVENT_DROP_TYPE);
        assert!(
            row.content.contains("pulse-ns") && row.content.contains("ctx-ns"),
            "the evidence names both namespaces: {}",
            row.content
        );
        let metadata = mock.metadata_of("ctx-ns", id).expect("the metadata");
        assert_eq!(metadata["drop_reason"], json!("namespace_mismatch"));
        assert_eq!(metadata["trace_id"], json!("t1"));
        assert_eq!(metadata["action_type"], json!("shell"));
        assert_eq!(metadata["payload_hash"], json!(1));
        assert_eq!(metadata["verdict"], json!("deny"));
        assert_eq!(metadata["pulse_namespace"], json!("pulse-ns"));
        assert_eq!(metadata["context_namespace"], json!("ctx-ns"));
        assert_eq!(metadata["rule_ids_triggered"], json!(["rule.no-rm-rf"]));
        assert_eq!(sub.namespace_mismatch_drops(), 1);
        assert!(
            mock.metadata_of("pulse-ns", id).is_none(),
            "nothing is filed under the namespace the call never named"
        );
        assert_eq!(
            mock.upsert_calls(),
            1,
            "exactly one evidence row; no normal audit row"
        );

        // A retry (the bus may redeliver before the offset advances) finds the
        // evidence already committed: it acks without a second row or count.
        let retry =
            crate::events::with_delivery(Some(delivery), sub.handle(&pulse, &token, &ctx)).await;
        assert!(retry.is_ok(), "the replay is acked: {retry:?}");
        assert_eq!(sub.namespace_mismatch_drops(), 1, "not double counted");
        assert_eq!(mock.upsert_calls(), 1, "and no second row");
    }

    /// The other half of the comparison: a retry that finds the exact
    /// quarantine it would write is the prior one and is acked, or a poisoned
    /// durable entry would stay pending forever.
    #[tokio::test]
    async fn a_repeated_quarantine_of_the_same_mismatch_is_acked() {
        let (_dir, store) = scratch("quarantine-repeat");
        store
            .init("repeated")
            .await
            .expect("the namespace's table exists");
        let delivery = audit_delivery(77, 22);
        let durable_id = audit_id("repeated", Some(delivery));
        store
            .append_record(
                "repeated",
                &durable_id,
                vec![0.0; TEST_DIMENSIONS],
                audit_payload(
                    "repeated",
                    "the-wrong-call",
                    "shell",
                    1,
                    "deny",
                    &["rule.x".to_string()],
                    1,
                ),
            )
            .await
            .expect("plant the colliding audit row");
        let pulse = guarded("repeated", "retry-trace");

        deliver(&store, "repeated", delivery, &pulse, 4242)
            .await
            .expect("the mismatch is quarantined and acked");
        deliver(&store, "repeated", delivery, &pulse, 4243)
            .await
            .expect("the identical quarantine is the prior one and is acked");
    }
}
