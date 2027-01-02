//! `ExportFreshnessDirty` -- the export-freshness gate, given a signal.
//!
//! The `export-freshness` wire has always answered one question -- is the
//! committed export behind the store? -- by probing file mtimes, because that
//! was all the store offered. This subscriber replaces the probe with a fact it
//! can read in one call: every storage mutation flips a per-namespace `dirty`
//! flag, and a future `export-graph` reads it and clears it.
//!
//! The flag is a sentinel row rather than a counter because the question is
//! "since the last export, did anything change?" -- a boolean survives a missed
//! flip, and a count cannot be reset without a separate write. It is one row
//! per namespace, in the namespace it describes, so two projects dirtying each
//! other is not possible.
//!
//! It is a row, not a file, because the gate and the `export-graph --clear`
//! run that serves it both read from the store; a flag on disk would need a
//! second path to the same answer and a way to stay consistent with it.

use crate::events::{
    MemorySubscriber, RecursionToken, SubscriberContext, SubscriberError, ThalamicPulse,
};
use crate::traits::{MemoryPayload, VectorStore};
use async_trait::async_trait;
use serde_json::json;

/// The `memory_type` that marks a row as the sentinel rather than a memory, so
/// the export-freshness gate can find it without guessing an id.
const FRESHNESS_FLAG_TYPE: &str = "freshness_flag";

/// The id suffix the sentinel carries. The qualified id leads with the row's
/// own namespace, because `upsert` MERGEs on id alone, across every namespace
/// in the store: two namespaces sharing one id would make the second flip
/// overwrite the first namespace's flag, and each would silently stop
/// reporting its own staleness. Leading with the namespace also makes the id
/// name its owner, the DR-1 shape the strict write gate accepts. The id is
/// short by construction (`<namespace>::export_freshness`, at most 64 + 2 + 17
/// characters), so it is a valid qualified address under DR-2's DR-1 prefix
/// rule and non-empty path rule.
const FRESHNESS_FLAG_ID_PREFIX: &str = "export_freshness";

/// The `user_id` a machine-written row carries. `system` is the same value the
/// rest of the codebase writes for rows no user authored.
const SYSTEM_USER_ID: &str = "system";

/// Marks a namespace's committed export as behind the store.
///
/// `dimensions` is the store's embedding width, because the sentinel is a row
/// like any other and `Memory.embedding` is a fixed-size `FLOAT[N]`. It is
/// taken at construction rather than read back per pulse: the width is a
/// property of the store the daemon opened, and asking it would cost a call on
/// the dispatcher's task for every pulse.
pub struct ExportFreshnessDirty {
    dimensions: usize,
}

impl ExportFreshnessDirty {
    /// `dimensions` is the same width the daemon built the store with, so the
    /// sentinel's zero vector is the width the engine will accept.
    pub fn new(dimensions: usize) -> Self {
        Self { dimensions }
    }
}

#[async_trait]
impl MemorySubscriber for ExportFreshnessDirty {
    fn name(&self) -> &'static str {
        "export_freshness_dirty"
    }

    /// The flip is the bookkeeping losing its signal, not the write behind it:
    /// a transient >250ms stall must not leave the committed export reported
    /// clean. The dispatcher retries once with an extended budget before it
    /// writes the timeout off (#168).
    fn retry_on_timeout(&self) -> bool {
        true
    }

    async fn handle(
        &self,
        event: &ThalamicPulse,
        _token: &RecursionToken,
        ctx: &SubscriberContext<'_>,
    ) -> Result<(), SubscriberError> {
        // Every variant of the pulse is a storage mutation, and every storage
        // mutation means the committed export is behind. Matched by shape
        // rather than by arm so a new pulse kind inherits the flip instead of
        // silently going unrecorded. A guard verdict is not itself a mutation,
        // but `GuardEventLog` writes a row for it in this same round, so the
        // flag waits rather than claiming the export is clean.
        let reason = match event {
            ThalamicPulse::Created { .. } => "created",
            ThalamicPulse::Superseded { .. } => "superseded",
            ThalamicPulse::Archived { .. } => "archived",
            ThalamicPulse::GuardedActionFired { .. } => "guarded_action",
        };

        // The namespace comes off the context, which the dispatcher derived
        // from this same pulse -- so the row lands where the mutation was, not
        // where the subscriber was constructed.
        let namespace = ctx.namespace;
        // `put_record`, not `upsert`: the flag declares nothing to resolve, and
        // the bus abandons this write at 250 ms. `upsert`'s pre-write reads ran
        // the same kind of write to 170-373 ms on a large store.
        ctx.store
            .put_record(
                namespace,
                &flag_id(namespace),
                vec![0.0; self.dimensions],
                dirty_payload(namespace, reason, ctx.ts),
            )
            .await
    }
}

/// The sentinel's id for one namespace. Deterministic, so a second flip in the
/// same namespace MERGEs the same row rather than appending another. The id
/// names the namespace that owns the row, so the strict write gate accepts it
/// without exempting system rows from the cross-namespace rule.
fn flag_id(namespace: &str) -> String {
    format!("{namespace}::{FRESHNESS_FLAG_ID_PREFIX}")
}

/// The sentinel's id as releases before DR-1 wrote it (`export_freshness::<ns>`):
/// the prefix named the row's kind, not its owner, so the strict write gate
/// refuses that spelling. Databases opened from those releases can still hold
/// a dirty legacy row, and the gate keeps honoring it -- a pre-upgrade
/// mutation that was never exported is exactly the staleness this module
/// exists to refuse. The clear path removes such a row rather than updating
/// it: a foreign-prefixed id can never pass `upsert` again, and a flag row's
/// absence already reads as clean.
fn legacy_flag_id(namespace: &str) -> String {
    format!("{FRESHNESS_FLAG_ID_PREFIX}::{namespace}")
}

/// The sentinel row: the flag, when it was last flipped, and what flipped it.
///
/// `dirty_reason` is for a human reading the row -- "superseded" says more than
/// a bare `true` -- and `source` is what `has_source` looks for, so the row is
/// auditable the same way a memory is.
fn dirty_payload(namespace: &str, reason: &str, ts: i64) -> MemoryPayload {
    MemoryPayload {
        content: format!("Committed export for {namespace} is behind the store ({reason})."),
        user_id: SYSTEM_USER_ID.to_string(),
        memory_type: FRESHNESS_FLAG_TYPE.to_string(),
        agent_name: Some("thalamic_bus".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "dirty": true,
            "dirty_at": ts,
            "dirty_reason": reason,
            "namespace": namespace,
            "source": "thalamic_bus:export_freshness_dirty",
        }),
    }
}

/// The reader of the flag. The A4 wire.
///
/// Walks every namespace the store knows about and refuses if any holds a
/// `freshness_flag` row with `metadata.dirty == true`. Called from
/// `neurostrata-mcp export-graph` before the export itself, so an unflushed
/// namespace turns into a non-zero exit instead of a silently stale graph.
///
/// A namespace that has never been mutated has no flag row; that is clean,
/// not a failure -- the gate is "behind the last export?", not "ever had a
/// memory?". An operator who has confirmed the export is current can flip
/// `dirty` to `false` themselves; the gate trusts the flag.
pub async fn check_export_freshness(store: &dyn VectorStore) -> Result<(), String> {
    let namespaces = store
        .list_namespaces()
        .await
        .map_err(|e| format!("Failed to list namespaces: {e}"))?;
    let mut dirty: Vec<String> = Vec::new();
    for ns in &namespaces {
        match store.get(ns, &flag_id(ns)).await {
            Ok(Some((_, payload))) => {
                if payload.metadata.get("dirty") == Some(&serde_json::json!(true)) {
                    dirty.push(ns.clone());
                }
            }
            // A missing current flag still falls through to the legacy
            // probe below: a pre-DR-1 database holds only the legacy row.
            Ok(None) => {}
            Err(e) => return Err(format!("Failed to read freshness flag for {ns}: {e}")),
        }
        // A dirty flag written by a pre-DR-1 release still means "behind",
        // so it refuses the export the same way a current row does.
        match store.get(ns, &legacy_flag_id(ns)).await {
            Ok(Some((_, payload))) => {
                if payload.metadata.get("dirty") == Some(&serde_json::json!(true)) {
                    dirty.push(ns.clone());
                }
            }
            Ok(None) => continue,
            Err(e) => return Err(format!("Failed to read freshness flag for {ns}: {e}")),
        }
    }
    if dirty.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Refusing to export: {} namespace(s) have an unflushed freshness flag: [{}]. Run `export-graph` after the mutations land, or flip each flag's `dirty` field to false once the export is current.",
            dirty.len(),
            dirty.join(", ")
        ))
    }
}

/// Clears the per-namespace `dirty` flag set by `ExportFreshnessDirty`.
///
/// Walks every namespace, finds any `freshness_flag` row with
/// `metadata.dirty == true`, and flips it back to `false` so the
/// export-freshness gate (`check_export_freshness`) passes.
///
/// Two call sites clear it: the `export-graph --clear` CLI path, and the
/// post-ingest normalization subscriber (`post_ingest_normalize`), which
/// clears the flags as part of its `ingest_done` pass — the flags are
/// propagated to the dispatcher, so a failed clear is a subscriber error
/// the bus records, never a silent no-op.
pub async fn clear_export_freshness(store: &dyn VectorStore) -> Result<(), String> {
    let namespaces = store
        .list_namespaces()
        .await
        .map_err(|e| format!("Failed to list namespaces: {e}"))?;
    for ns in &namespaces {
        clear_export_freshness_for_namespace(store, ns)
            .await
            .map_err(|e| format!("{e:#}"))?;
    }
    Ok(())
}

/// Clears the `dirty` freshness flag of a single namespace only.
///
/// A post-`ingest_done` pass just normalized the records of one namespace,
/// so it must not mark every other namespace's flag as clean: a namespace
/// whose mutations have not been exported yet would silently pass the
/// export-freshness gate. Flips the flag row of `namespace` only — a
/// missing flag row is a no-op, never an error.
pub async fn clear_export_freshness_for_namespace(
    store: &dyn VectorStore,
    namespace: &str,
) -> anyhow::Result<()> {
    match store.get(namespace, &flag_id(namespace)).await {
        Ok(Some((vector, mut payload))) => {
            if payload.metadata.get("dirty") == Some(&serde_json::json!(true)) {
                payload.metadata["dirty"] = serde_json::json!(false);
                store
                    .upsert(namespace, &flag_id(namespace), vector, payload)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to clear freshness flag for {namespace}: {e}")
                    })?;
            }
        }
        Ok(None) => {}
        Err(e) => {
            return Err(anyhow::anyhow!(
                "Failed to read freshness flag for {namespace}: {e}"
            ));
        }
    }
    clear_legacy_export_freshness(store, namespace).await
}

/// The legacy half of a clear pass: pre-DR-1 releases wrote the flag as
/// `export_freshness::<ns>`, a spelling the strict write gate now refuses, so
/// the only available clear for such a row is deleting it -- and a missing
/// flag row has always meant clean. Only a dirty legacy row is touched; an
/// inert one (dirty already false) is left as historical data.
async fn clear_legacy_export_freshness(
    store: &dyn VectorStore,
    namespace: &str,
) -> anyhow::Result<()> {
    match store.get(namespace, &legacy_flag_id(namespace)).await {
        Ok(Some((_, payload))) => {
            if payload.metadata.get("dirty") == Some(&serde_json::json!(true)) {
                store
                    .delete(namespace, &legacy_flag_id(namespace))
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to clear legacy freshness flag for {namespace}: {e}"
                        )
                    })?;
            }
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(e) => Err(anyhow::anyhow!(
            "Failed to read legacy freshness flag for {namespace}: {e}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{RecursionToken, ThalamicBus, ThalamicPulse};
    use crate::store::LadybugStore;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// The store the flag row has to fit in. LadybugDB's `Memory.embedding` is
    /// a fixed-size `FLOAT[N]`, so this number is contract, not a fixture
    /// convenience: a subscriber that wrote the wrong length would have its
    /// write rejected by the engine.
    const TEST_DIMENSIONS: usize = 4;

    /// Long enough for the dispatcher to pop the queue and run every subscriber
    /// against the pulse, as the bus's own tests do.
    const DISPATCH_WAIT: Duration = Duration::from_millis(50);

    /// How long a test waits for a flag row to appear.
    ///
    /// Longer than the dispatcher's 250ms per-subscriber budget on purpose:
    /// the flag must land because the subscriber wrote it, not because a
    /// generous sleep papered over a slow write.
    const FLAG_WAIT: Duration = Duration::from_secs(5);

    /// A fresh store per test, in a directory named after the test, so a
    /// leftover from an earlier run can never be read back as this run's output.
    fn scratch(tag: &str) -> (PathBuf, LadybugStore) {
        let dir = std::env::temp_dir().join(format!(
            "neurostrata-freshness-dirty-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = LadybugStore::for_testing(
            dir.join("freshness.lbug").to_string_lossy().to_string(),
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
        bus.register(Box::new(ExportFreshnessDirty::new(TEST_DIMENSIONS)));
        (dir, bus, store)
    }

    async fn flag_of(store: &LadybugStore, namespace: &str) -> Option<MemoryPayload> {
        store
            .get(namespace, &flag_id(namespace))
            .await
            .ok()
            .flatten()
            .map(|(_, payload)| payload)
    }

    /// Waits for the flag to land. The bus dispatches on its own task, so the
    /// write finishes a moment after the pulse is emitted; polling is the
    /// honest way to wait for it rather than sleeping a guessed interval.
    async fn await_flag(store: &LadybugStore, namespace: &str) -> MemoryPayload {
        let deadline = Instant::now() + FLAG_WAIT;
        loop {
            if let Some(payload) = flag_of(store, namespace).await {
                tokio::task::yield_now().await;
                return payload;
            }
            assert!(
                Instant::now() < deadline,
                "no freshness flag landed for {namespace:?} within {FLAG_WAIT:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn created(namespace: &str) -> ThalamicPulse {
        ThalamicPulse::Created {
            id: format!("{namespace}-mem"),
            namespace: namespace.to_string(),
            kind: "task".to_string(),
        }
    }

    fn superseded(namespace: &str) -> ThalamicPulse {
        ThalamicPulse::Superseded {
            old_id: format!("{namespace}-old"),
            new_id: format!("{namespace}-new"),
            namespace: namespace.to_string(),
        }
    }

    fn archived(namespace: &str) -> ThalamicPulse {
        ThalamicPulse::Archived {
            id: format!("{namespace}-mem"),
            namespace: namespace.to_string(),
        }
    }

    #[tokio::test]
    async fn every_storage_mutation_marks_its_namespace_dirty() {
        let (_dir, bus, store) = wired("mutations", &["made", "revised", "retired"]).await;

        bus.emit(created("made"), &RecursionToken::root());
        bus.emit(superseded("revised"), &RecursionToken::root());
        bus.emit(archived("retired"), &RecursionToken::root());
        tokio::time::sleep(DISPATCH_WAIT).await;

        for (namespace, reason) in [
            ("made", "created"),
            ("revised", "superseded"),
            ("retired", "archived"),
        ] {
            let payload = await_flag(&store, namespace).await;
            assert_eq!(
                payload.memory_type, FRESHNESS_FLAG_TYPE,
                "{namespace}: the row is the sentinel, not a memory"
            );
            assert_eq!(
                payload.metadata["dirty"],
                serde_json::json!(true),
                "{namespace}: the flag is set"
            );
            assert_eq!(
                payload.metadata["dirty_reason"],
                serde_json::json!(reason),
                "{namespace}: the row names the mutation that dirtied it"
            );
            assert_eq!(
                payload.metadata["namespace"],
                serde_json::json!(namespace),
                "{namespace}: the row names its own namespace"
            );
            assert!(
                payload.metadata["dirty_at"]
                    .as_i64()
                    .expect("the flip is stamped")
                    > 0,
                "{namespace}: the flip carries a timestamp"
            );
        }

        // The dispatcher_free metric write trails subscriber completion, and
        // under a loaded test process a fixed wait can race it: poll until the
        // handled count reaches the emitted count (deadline-bounded), exactly
        // as await_flag does for the flags themselves.
        let deadline = Instant::now() + FLAG_WAIT;
        loop {
            let m = bus.metrics().dispatcher_handled;
            if m >= 3 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "dispatcher did not handle all 3 pulses within {FLAG_WAIT:?} (handled {m})"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            bus.metrics().dispatcher_handled,
            3,
            "every pulse reached the subscriber"
        );
    }

    /// Step 5's drill, plus the concurrent pair. One namespace dirtied by a
    /// `Created` and another by an `Archived` must not bleed into each other,
    /// and a second pair of pulses landing in the same dispatch round must
    /// leave one row per namespace rather than one per pulse -- `upsert` MERGEs
    /// on id, so the second flip updates the first row's row instead of adding
    /// another.
    #[tokio::test]
    async fn the_flag_is_scoped_to_one_namespace_and_one_flip_stays_one_row() {
        let (_dir, bus, store) = wired("drill", &["a", "b"]).await;

        // The drill: `a` is dirtied by a Created, `b` by an Archived, and
        // neither pulse may say anything about the other namespace.
        bus.emit(created("a"), &RecursionToken::root());
        bus.emit(archived("b"), &RecursionToken::root());
        tokio::time::sleep(DISPATCH_WAIT).await;

        let a = await_flag(&store, "a").await;
        let b = await_flag(&store, "b").await;
        assert_eq!(
            a.metadata["dirty_reason"],
            serde_json::json!("created"),
            "a was dirtied by its own pulse"
        );
        assert_eq!(
            b.metadata["dirty_reason"],
            serde_json::json!("archived"),
            "b was dirtied by its own pulse"
        );
        assert_eq!(a.metadata["namespace"], serde_json::json!("a"));
        assert_eq!(b.metadata["namespace"], serde_json::json!("b"));

        // No cross-contamination: neither namespace holds a row naming the
        // other. `upsert` merges on id alone, not on (namespace, id), so two
        // namespaces sharing one id would leave one of these reads answering
        // with the other namespace's row.
        let ids_in_a: Vec<String> = store
            .list("a", None, None)
            .await
            .expect("a lists")
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(
            ids_in_a,
            vec![flag_id("a")],
            "namespace a holds its own flag and nothing else"
        );

        // The concurrent pair: two pulses for different namespaces emitted back
        // to back, so the dispatcher runs them in the same round. Because each
        // namespace already holds a flag row from the first pair, `await_flag`
        // alone would return immediately with the first pair's payload if the
        // second round is still in flight after `DISPATCH_WAIT`; poll until
        // both updated reasons land and all 4 pulses are handled.
        bus.emit(superseded("a"), &RecursionToken::root());
        bus.emit(created("b"), &RecursionToken::root());
        tokio::time::sleep(DISPATCH_WAIT).await;
        let deadline = Instant::now() + FLAG_WAIT;
        loop {
            let a_ready = flag_of(&store, "a")
                .await
                .map(|p| p.metadata["dirty_reason"] == serde_json::json!("superseded"))
                .unwrap_or(false);
            let b_ready = flag_of(&store, "b")
                .await
                .map(|p| p.metadata["dirty_reason"] == serde_json::json!("created"))
                .unwrap_or(false);
            if a_ready && b_ready && bus.metrics().dispatcher_handled >= 4 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "dispatcher did not finish second-wave pulses within {FLAG_WAIT:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let a = await_flag(&store, "a").await;
        let b = await_flag(&store, "b").await;
        assert_eq!(
            a.metadata["dirty_reason"],
            serde_json::json!("superseded"),
            "a took its own second flip"
        );
        assert_eq!(
            b.metadata["dirty_reason"],
            serde_json::json!("created"),
            "b took its own second flip"
        );

        let ids_in_a: Vec<String> = store
            .list("a", None, None)
            .await
            .expect("a lists")
            .into_iter()
            .map(|r| r.id)
            .collect();
        let ids_in_b: Vec<String> = store
            .list("b", None, None)
            .await
            .expect("b lists")
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(
            ids_in_a,
            vec![flag_id("a")],
            "two flips in one namespace are one row, updated"
        );
        assert_eq!(
            ids_in_b,
            vec![flag_id("b")],
            "two flips in one namespace are one row, updated"
        );

        // Same poll-until discipline as every flag assertion: the handled
        // counter write can trail the flags themselves under load.
        let deadline = Instant::now() + FLAG_WAIT;
        while bus.metrics().dispatcher_handled < 4 {
            assert!(
                Instant::now() < deadline,
                "dispatcher did not handle all 4 pulses within {FLAG_WAIT:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            bus.metrics().dispatcher_handled,
            4,
            "every pulse reached the subscriber"
        );
    }

    /// The sentinel's embedding has to be the store's width. `Memory.embedding`
    /// is `FLOAT[N]`, so a zero vector of the wrong length is rejected at the
    /// write -- the flag would silently never land.
    #[tokio::test]
    async fn the_flag_row_round_trips_at_the_store_width() {
        let (_dir, bus, store) = wired("width", &["sized"]).await;

        bus.emit(created("sized"), &RecursionToken::root());
        tokio::time::sleep(DISPATCH_WAIT).await;
        await_flag(&store, "sized").await;

        let (vector, _payload) = store
            .get("sized", &flag_id("sized"))
            .await
            .expect("a read")
            .expect("the flag row");
        assert_eq!(
            vector.len(),
            TEST_DIMENSIONS,
            "the sentinel stores a zero vector of the store's width"
        );
        assert!(
            vector.iter().all(|f| *f == 0.0),
            "and it is the zero vector: {vector:?}"
        );
    }

    /// A guard verdict is not a storage mutation, but it is about to become
    /// one: `GuardEventLog` writes an audit row for it in the same dispatch
    /// round. Leaving the flag clean here would let `export-graph` report the
    /// namespace fresh and skip an audit row that is already in the store --
    /// a hole in the trail the flag exists to keep, and one that only opens on
    /// the quiet namespace where a guard is called rarely.
    #[tokio::test]
    async fn a_guard_verdict_also_marks_the_namespace_dirty() {
        let (_dir, bus, store) = wired("guarded", &["audited"]).await;

        bus.emit(
            ThalamicPulse::GuardedActionFired {
                trace_id: "guard-validate-4-4".to_string(),
                action_type: "shell".to_string(),
                payload_hash: 0xDEAD_BEEF,
                verdict: "deny".to_string(),
                rule_ids_triggered: vec!["rule.no-rm-rf".to_string()],
                namespace: "audited".to_string(),
            },
            &RecursionToken::root(),
        );
        tokio::time::sleep(DISPATCH_WAIT).await;

        let payload = await_flag(&store, "audited").await;
        let deadline = Instant::now() + FLAG_WAIT;
        while bus.metrics().dispatcher_handled < 1 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            payload.metadata["dirty_reason"],
            serde_json::json!("guarded_action"),
            "the row names the guard call that dirtied the namespace"
        );
        assert_eq!(payload.metadata["dirty"], serde_json::json!(true));
        assert_eq!(
            bus.metrics().dispatcher_handled,
            1,
            "the pulse reached the subscriber"
        );
    }

    /// The flag must go through `put_record`, the one-statement write.
    /// Through `upsert` it reads the store first, which on a large store runs
    /// past the bus's 250 ms budget.
    #[tokio::test]
    async fn the_flag_is_written_with_put_record_not_upsert() {
        let store = Arc::new(super::super::test_store::WriteRecordingStore::default());
        let bus = ThalamicBus::new(16);
        bus.attach_store(store.clone());
        bus.register(Box::new(ExportFreshnessDirty::new(4)));

        bus.emit(
            ThalamicPulse::Created {
                id: "recorded::some-memory".to_string(),
                namespace: "recorded".to_string(),
                kind: "fact".to_string(),
            },
            &RecursionToken::root(),
        );
        let deadline = Instant::now() + FLAG_WAIT;
        while bus.metrics().dispatcher_handled < 1 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert_eq!(store.writes(), (0, 1, 0), "one put, no append, no upsert");
        assert_eq!(bus.metrics().subscriber_failures, 0);
    }

    // ---- A4 gate consumer -----------------------------------------------
    //
    // The subscriber above writes the flag; `check_export_freshness` reads it.
    // It runs from `neurostrata-mcp export-graph` before the export itself, so
    // an unflushed namespace makes the command refuse (exit 1) instead of
    // silently shipping a stale graph.

    /// Refuses when any namespace holds a freshness flag with `dirty: true`.
    /// A namespace that has never seen a mutation has no flag row at all, and
    /// is treated as clean — the gate is "behind the last export?", not
    /// "ever had a memory?".
    #[tokio::test]
    async fn the_check_refuses_when_any_namespace_has_a_dirty_flag() {
        let (_dir, store) = scratch("refuses");
        store.init("a").await.expect("init a");
        store.init("b").await.expect("init b");
        store
            .upsert(
                "a",
                &flag_id("a"),
                vec![0.0; TEST_DIMENSIONS],
                dirty_payload("a", "created", 1_000),
            )
            .await
            .expect("seed the dirty flag for a");

        let err = check_export_freshness(&store)
            .await
            .expect_err("the gate refuses");
        assert!(
            err.contains("a"),
            "the error names the dirty namespace: {err}"
        );
        assert!(
            !err.contains("b"),
            "the error does not name a clean namespace: {err}"
        );
    }

    /// A clean namespace — no flag row, or a flag row with `dirty: false` —
    /// does not stop the export.
    #[tokio::test]
    async fn the_check_passes_when_no_flag_is_set() {
        let (_dir, store) = scratch("clean");
        store.init("only").await.expect("init");
        check_export_freshness(&store)
            .await
            .expect("no flag set means nothing to refuse");
    }

    /// A flag row whose `dirty` field has been flipped to `false` is treated
    /// as clean. The export-freshness wire is what an operator reads; an
    /// operator who has confirmed the export is current can flip the flag
    /// and the gate must believe them.
    #[tokio::test]
    async fn the_check_passes_when_flag_exists_but_dirty_is_false() {
        let (_dir, store) = scratch("manual-clear");
        store.init("a").await.expect("init a");
        let mut payload = dirty_payload("a", "created", 1_000);
        payload.metadata["dirty"] = serde_json::json!(false);
        store
            .upsert("a", &flag_id("a"), vec![0.0; TEST_DIMENSIONS], payload)
            .await
            .expect("seed the cleared flag");

        check_export_freshness(&store)
            .await
            .expect("dirty=false means the gate trusts the operator");
    }

    /// Multiple dirty namespaces must all be named in the error: a single
    /// failure point is what makes a gate useful, and a refusal that hides
    /// the second namespace leaves the operator guessing.
    #[tokio::test]
    async fn the_check_lists_every_dirty_namespace_in_the_error() {
        let (_dir, store) = scratch("multi");
        store.init("a").await.expect("init a");
        store.init("b").await.expect("init b");
        store.init("c").await.expect("init c");
        store
            .upsert(
                "a",
                &flag_id("a"),
                vec![0.0; TEST_DIMENSIONS],
                dirty_payload("a", "created", 1_000),
            )
            .await
            .expect("a dirty");
        store
            .upsert(
                "c",
                &flag_id("c"),
                vec![0.0; TEST_DIMENSIONS],
                dirty_payload("c", "archived", 1_000),
            )
            .await
            .expect("c dirty");

        let err = check_export_freshness(&store)
            .await
            .expect_err("the gate refuses");
        assert!(err.contains("a"), "names a: {err}");
        assert!(err.contains("c"), "names c: {err}");
        assert!(
            !err.contains("'b'") && !err.contains(" b "),
            "does not name b: {err}"
        );
    }

    /// The `export-graph` CLI runs `check_export_freshness` before
    /// `vector_store.export_graph`. A failing check turns into a non-zero
    /// exit, the same shape every other refusal in the CLI already has, so
    /// the gate surface is uniform rather than bespoke per release.
    #[tokio::test]
    async fn the_check_refuses_when_invoked_via_the_cli_shape() {
        let (_dir, store) = scratch("cli-shape");
        store.init("a").await.expect("init a");
        store
            .upsert(
                "a",
                &flag_id("a"),
                vec![0.0; TEST_DIMENSIONS],
                dirty_payload("a", "created", 1_000),
            )
            .await
            .expect("dirty");

        // The CLI shape: a Result<(), String> from the gate, mapped to
        // exit(1) on Err. Asserting the Result suffices; the mapping is a
        // one-line wrapper at the call site.
        let gate: Result<(), String> = check_export_freshness(&store).await;
        assert!(gate.is_err(), "the CLI shape refuses: {gate:?}");
    }

    /// Seed a dirty flag row in the pre-DR-1 spelling (`export_freshness::<ns>`):
    /// the exact id releases before the namespace rule wrote, which the strict
    /// write gate now refuses, so it cannot be seeded through `upsert`. The
    /// row is written directly, the way it already sits in a database opened
    /// from an older binary.
    async fn seed_legacy_flag(store: &LadybugStore, namespace: &str) {
        let id = legacy_flag_id(namespace);
        let payload = dirty_payload(namespace, "created", 1_000);
        let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: 'system', memory_type: '{}', agent_name: 'thalamic_bus', location: '', location_lines: '', metadata: '{}'}})",
            crate::store::ladybug::escape_ladybug_string(&id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            crate::store::ladybug::escape_ladybug_string(&payload.content),
            crate::store::ladybug::escape_ladybug_string(&payload.memory_type),
            crate::store::ladybug::escape_ladybug_string(&payload.metadata.to_string()),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("seed the legacy flag row");
    }

    /// A dirty flag a pre-DR-1 release wrote still refuses the export: the
    /// mutation behind it may never have been exported, and silently reading
    /// it as clean is the staleness this module exists to prevent.
    #[tokio::test]
    async fn the_check_refuses_a_dirty_flag_written_before_dr1() {
        let (_dir, store) = scratch("legacy-refuses");
        store.init("a").await.expect("init a");
        seed_legacy_flag(&store, "a").await;

        let err = check_export_freshness(&store)
            .await
            .expect_err("the gate refuses a legacy dirty flag");
        assert!(
            err.contains("a"),
            "the error names the legacy-dirty namespace: {err}"
        );
    }

    /// The clear pass must be able to clear a legacy dirty flag, or an
    /// upgraded database could never export again. The strict write gate
    /// refuses to update the legacy spelling, so the clear deletes the row
    /// -- a missing flag row has always meant clean -- and the gate passes.
    #[tokio::test]
    async fn the_clear_pass_removes_a_dirty_flag_written_before_dr1() {
        let (_dir, store) = scratch("legacy-clear");
        store.init("a").await.expect("init a");
        seed_legacy_flag(&store, "a").await;

        clear_export_freshness_for_namespace(&store, "a")
            .await
            .expect("the clear pass handles the legacy row");

        assert!(
            store
                .get("a", &legacy_flag_id("a"))
                .await
                .expect("the legacy row is still addressable")
                .is_none(),
            "the legacy flag row is gone: its absence reads clean"
        );
        check_export_freshness(&store)
            .await
            .expect("a cleared legacy flag no longer refuses the export");
    }
}
