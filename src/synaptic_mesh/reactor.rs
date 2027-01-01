//! `MeshReactor` — per-stratum inbound/outbound frame coordinator, conflict
//! preservation, Lock-2 task completion enforcement, and anti-entropy catch-up.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use openssl::pkey::{PKey, Private};

use crate::synaptic_mesh::attention::AttentionFilter;
use crate::synaptic_mesh::conflict::{self, ConflictKind};
use crate::synaptic_mesh::frame::{
    strip_procedure_runtime_counters, validate_egress_candidate, validate_ingress_frame, MeshFrame,
    MeshPayloadKind, SovereigntyGateError, SyncHello, TaskMeshAction,
};
use crate::synaptic_mesh::outbox::Outbox;
use crate::synaptic_mesh::record::MeshRecord;
use crate::synaptic_mesh::transport::{LeaseVerdict, MeshTransport};
use crate::traits::{Embedder, MemoryPayload, VectorStore};
use serde_json::Value;

/// Outcome of applying a verified inbound [`MeshFrame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReactorApplyOutcome {
    Applied,
    NoOpDuplicate,
    BufferedOutOfOrder { expected_seq: u64, got_seq: u64 },
    ConflictPreserved { id: String },
    LeaseArbitrated(LeaseVerdict),
}

/// Errors returned when publishing or applying a [`MeshFrame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReactorApplyError {
    Sovereignty(SovereigntyGateError),
    PrivateCollision(String),
    Lock2Violation(String),
    Storage(String),
}

impl std::fmt::Display for ReactorApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sovereignty(e) => write!(f, "sovereignty gate violation: {e}"),
            Self::PrivateCollision(id) => {
                write!(f, "refusing mesh import over sovereign private row {id}")
            }
            Self::Lock2Violation(task_id) => {
                write!(
                    f,
                    "Lock 2 violation: remote task `{task_id}` completed with zero extracted memories"
                )
            }
            Self::Storage(e) => write!(f, "reactor storage error: {e}"),
        }
    }
}

impl std::error::Error for ReactorApplyError {}

#[derive(Debug, Clone)]
struct TwinVarCell {
    value: f64,
    lamport_ts: u64,
    origin_node_id: String,
}

#[derive(Debug, Clone, Default)]
struct TwinMirrorState {
    version: u64,
    vars: BTreeMap<String, TwinVarCell>,
}

const MAX_REORDER_BUFFER_PER_PEER: usize = 64;

/// Mirror of `SHAREABLE_MEMORY_TYPES` in `synaptic_mesh/import.rs`: the mesh
/// is closed over these memory types, and private/structural rows never
/// cross onto a store.
fn record_is_mesh_eligible(record: &MeshRecord) -> bool {
    matches!(
        record.memory_type.as_str(),
        "rule" | "fact" | "procedure" | "action_type" | "thesis" | "concept"
    )
}

/// The `metadata.mesh` provenance object for a row the live reactor persists
/// into an attached store. Mirrors the import-path shape (`import.rs`
/// `mesh_provenance`) with a distinct funnel name so the worker's feedback
/// guard recognizes the row as mesh-applied and never re-exports it, and a
/// reader can tell a mesh-mirrored row from a locally authored one.
fn mesh_live_provenance(
    mesh_id: &str,
    origin_node_id: &str,
    subject_id: &str,
    origin_mesh_epoch: u32,
    lifecycle_state: &str,
) -> Value {
    serde_json::json!({
        "mesh_id": mesh_id,
        "subject_id": subject_id,
        "origin": "mesh-p2p",
        "origin_node_id": origin_node_id,
        "origin_mesh_epoch": origin_mesh_epoch,
        "lifecycle_state": lifecycle_state,
        "recorded_at": chrono::Utc::now().to_rfc3339(),
    })
}

/// Best-effort `MeshRecord` -> `MemoryPayload` projection used when an
/// inbound record is persisted into a `VectorStore`.
fn mesh_record_to_memory_payload(record: &MeshRecord) -> Option<MemoryPayload> {
    let content = match &record.content {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string(other).ok()?,
    };
    let metadata = record.metadata.clone();
    let user_id = metadata
        .get("user_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| record.signer_did.clone())
        .unwrap_or_else(|| "did:key:unknown".to_string());
    let location = metadata
        .get("location")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(MemoryPayload {
        content,
        user_id,
        memory_type: record.memory_type.clone(),
        agent_name: None,
        location,
        location_lines: String::new(),
        metadata,
    })
}

/// Coordinates outbound frame signing/publishing and inbound per-stratum state merges.
pub struct MeshReactor {
    mesh_id: String,
    epoch: u64,
    local_did: String,
    privkey: PKey<Private>,
    outbox: Arc<Outbox>,
    transport: Arc<dyn MeshTransport>,
    attention: Arc<AttentionFilter>,
    conflicts_dir: PathBuf,
    next_seq: AtomicU64,
    lamport_clock: AtomicU64,
    seen_frames: Mutex<BTreeSet<(String, u64)>>,
    last_contiguous_seq: Mutex<BTreeMap<String, u64>>,
    reorder_buffer: Mutex<BTreeMap<String, BTreeMap<u64, MeshFrame>>>,
    local_private_ids: Mutex<BTreeSet<String>>,
    cognitive_records: Mutex<BTreeMap<String, MeshRecord>>,
    tasks: Mutex<BTreeMap<String, serde_json::Value>>,
    twins: Mutex<BTreeMap<String, TwinMirrorState>>,
    store: Option<Arc<dyn VectorStore>>,
    embedder: Option<Arc<dyn Embedder>>,
}

impl MeshReactor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mesh_id: String,
        epoch: u64,
        local_did: String,
        privkey: PKey<Private>,
        outbox: Arc<Outbox>,
        transport: Arc<dyn MeshTransport>,
        attention: Arc<AttentionFilter>,
        conflicts_dir: PathBuf,
    ) -> Self {
        Self::build(
            mesh_id,
            epoch,
            local_did,
            privkey,
            outbox,
            transport,
            attention,
            conflicts_dir,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    // Store-backed constructor: built by the M1 wire-persistence test
    // today; the daemon's store-backed node wiring lives outside this
    // module and lands with the daemon integration.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_store(
        mesh_id: String,
        epoch: u64,
        local_did: String,
        privkey: PKey<Private>,
        outbox: Arc<Outbox>,
        transport: Arc<dyn MeshTransport>,
        attention: Arc<AttentionFilter>,
        conflicts_dir: PathBuf,
        store: Arc<dyn VectorStore>,
        embedder: Arc<dyn Embedder>,
    ) -> Self {
        Self::build(
            mesh_id,
            epoch,
            local_did,
            privkey,
            outbox,
            transport,
            attention,
            conflicts_dir,
            Some(store),
            Some(embedder),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        mesh_id: String,
        epoch: u64,
        local_did: String,
        privkey: PKey<Private>,
        outbox: Arc<Outbox>,
        transport: Arc<dyn MeshTransport>,
        attention: Arc<AttentionFilter>,
        conflicts_dir: PathBuf,
        store: Option<Arc<dyn VectorStore>>,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Self {
        let initial_seq = outbox.max_seq_for(&local_did).unwrap_or(0);
        let initial_cursors = outbox.all_peer_cursors().unwrap_or_default();
        let mut initial_seen = BTreeSet::new();
        for (peer, &max_s) in &initial_cursors {
            for s in 1..=max_s {
                initial_seen.insert((peer.clone(), s));
            }
        }
        Self {
            mesh_id,
            epoch,
            local_did,
            privkey,
            outbox,
            transport,
            attention,
            conflicts_dir,
            next_seq: AtomicU64::new(initial_seq),
            lamport_clock: AtomicU64::new(initial_seq),
            seen_frames: Mutex::new(initial_seen),
            last_contiguous_seq: Mutex::new(initial_cursors),
            reorder_buffer: Mutex::new(BTreeMap::new()),
            local_private_ids: Mutex::new(BTreeSet::new()),
            cognitive_records: Mutex::new(BTreeMap::new()),
            tasks: Mutex::new(BTreeMap::new()),
            twins: Mutex::new(BTreeMap::new()),
            store,
            embedder,
        }
    }

    /// Mark `id` as a sovereign local private row that can never be overwritten by mesh peers.
    // Exercised by the sovereignty tests today; daemon-side private-row
    // registration arrives with the daemon integration.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn register_local_private_id(&self, id: &str) {
        if let Ok(mut set) = self.local_private_ids.lock() {
            set.insert(id.to_string());
        }
    }

    /// Sign, durably log to `frames.wal`, and publish a payload fail-soft across `MeshTransport`.
    pub async fn publish_payload(
        &self,
        namespace: &str,
        visible_to: Vec<String>,
        mut kind: MeshPayloadKind,
    ) -> Result<MeshFrame, ReactorApplyError> {
        match &mut kind {
            MeshPayloadKind::CognitiveDelta { record, .. } => {
                strip_procedure_runtime_counters(&mut record.metadata);
                strip_procedure_runtime_counters(&mut record.content);
                validate_egress_candidate(&record.memory_type, &record.metadata)
                    .map_err(ReactorApplyError::Sovereignty)?;
            }
            MeshPayloadKind::TwinDelta {
                changed_variables, ..
            } => {
                for (k, v) in changed_variables.iter() {
                    if !v.is_finite() {
                        return Err(ReactorApplyError::Sovereignty(
                            SovereigntyGateError::NonFiniteTwinValue(k.clone()),
                        ));
                    }
                }
            }
            MeshPayloadKind::TaskDelta { .. } => {
                return Err(ReactorApplyError::Sovereignty(
                    SovereigntyGateError::ForbiddenMemoryType("task".to_string()),
                ));
            }
            MeshPayloadKind::TaskLeaseDelta { .. } | MeshPayloadKind::SyncHello(_) => {}
        }

        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let lamport_ts = self.lamport_clock.fetch_add(1, Ordering::SeqCst) + 1;
        let mut frame = MeshFrame {
            mesh_id: self.mesh_id.clone(),
            epoch: self.epoch,
            origin_node_id: self.local_did.clone(),
            seq,
            lamport_ts,
            timestamp_ms: Utc::now().timestamp_millis(),
            namespace: namespace.to_string(),
            visible_to,
            kind,
            signature: String::new(),
        };
        frame.sign_frame(&self.privkey).map_err(|e| {
            ReactorApplyError::Sovereignty(SovereigntyGateError::InvalidSignature(e))
        })?;

        self.outbox
            .append_frame(&frame)
            .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;

        // Fail-soft transport publish: frame is already durable in frames.wal
        let _ = self.transport.publish(&frame).await;
        Ok(frame)
    }

    /// Validate and apply an inbound [`MeshFrame`] according to Tri-Strata + World State rules.
    pub async fn apply_inbound_frame(
        &self,
        frame: MeshFrame,
        now_ms: i64,
    ) -> Result<ReactorApplyOutcome, ReactorApplyError> {
        validate_ingress_frame(&frame, &self.mesh_id, self.epoch, &self.local_did)
            .map_err(ReactorApplyError::Sovereignty)?;

        // Check duplicate and per-origin sequence continuity via formal kernel
        let key = (frame.origin_node_id.clone(), frame.seq);
        let already_seen = self
            .seen_frames
            .lock()
            .map_err(|_| ReactorApplyError::Storage("seen_frames lock poisoned".into()))?
            .contains(&key);
        let expected_seq = self
            .last_contiguous_seq
            .lock()
            .map_err(|_| ReactorApplyError::Storage("last_contiguous_seq lock".into()))?
            .get(&frame.origin_node_id)
            .copied()
            .unwrap_or(0)
            + 1;
        match crate::formal_kernel::evaluate_seq_continuity(already_seen, expected_seq, frame.seq) {
            crate::formal_kernel::KernelSeqDecision::DuplicateIgnore => {
                return Ok(ReactorApplyOutcome::NoOpDuplicate);
            }
            crate::formal_kernel::KernelSeqDecision::BufferOutOfOrder => {
                let mut buf = self
                    .reorder_buffer
                    .lock()
                    .map_err(|_| ReactorApplyError::Storage("reorder_buffer lock".into()))?;
                let peer_buf = buf.entry(frame.origin_node_id.clone()).or_default();
                if peer_buf.len() < MAX_REORDER_BUFFER_PER_PEER {
                    peer_buf.insert(frame.seq, frame.clone());
                }
                return Ok(ReactorApplyOutcome::BufferedOutOfOrder {
                    expected_seq,
                    got_seq: frame.seq,
                });
            }
            crate::formal_kernel::KernelSeqDecision::ApplyAndAdvance => {}
        }

        let origin = frame.origin_node_id.clone();
        let seq = frame.seq;
        let outcome = self.apply_single_verified_frame(frame, now_ms).await?;
        self.advance_contiguous_seq(&origin, seq)?;

        // Drain any buffered contiguous follow-up frames for this origin
        loop {
            let next_expected = self
                .last_contiguous_seq
                .lock()
                .map_err(|_| ReactorApplyError::Storage("last_contiguous_seq lock".into()))?
                .get(&origin)
                .copied()
                .unwrap_or(0)
                + 1;
            let next_frame = self
                .reorder_buffer
                .lock()
                .map_err(|_| ReactorApplyError::Storage("reorder_buffer lock".into()))?
                .get_mut(&origin)
                .and_then(|m| m.remove(&next_expected));
            let Some(buffered) = next_frame else {
                break;
            };
            let b_seq = buffered.seq;
            match self
                .apply_single_verified_frame(buffered.clone(), now_ms)
                .await
            {
                Ok(_) => {
                    self.advance_contiguous_seq(&origin, b_seq)?;
                }
                Err(_) => {
                    if let Ok(mut buf) = self.reorder_buffer.lock() {
                        buf.entry(origin.clone())
                            .or_default()
                            .insert(b_seq, buffered);
                    }
                    break;
                }
            }
        }

        Ok(outcome)
    }

    fn advance_contiguous_seq(&self, origin: &str, seq: u64) -> Result<(), ReactorApplyError> {
        let mut map = self
            .last_contiguous_seq
            .lock()
            .map_err(|_| ReactorApplyError::Storage("last_contiguous_seq lock".into()))?;
        let entry = map.entry(origin.to_string()).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
        Ok(())
    }

    /// Persist an accepted record into the attached `VectorStore`
    /// (LadybugStore). Sovereignty rules:
    ///
    /// * a row that already exists in the store with no `metadata.mesh`
    ///   provenance is locally authored — left untouched, never overwritten;
    /// * a row that exists with `metadata.mesh` provenance is a mesh-mirrored
    ///   row — the mesh owns it, so the merged record is written in place;
    /// * a row this reactor creates is stamped with `metadata.mesh`
    ///   provenance before the write, so the worker's outbox feedback guard
    ///   recognizes it and never re-exports it.
    ///
    /// Store write errors (and embedder errors) propagate — never swallowed.
    async fn persist_record_to_store(
        &self,
        record: &MeshRecord,
        origin_node_id: &str,
    ) -> Result<(), ReactorApplyError> {
        let Some(store) = self.store.as_ref() else {
            return Ok(());
        };
        if !record_is_mesh_eligible(record) {
            return Ok(());
        }
        let id = record.id.to_string();
        let existing = store
            .get(&record.namespace, &id)
            .await
            .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
        if let Some((_, existing_payload)) = &existing {
            let locally_authored = existing_payload
                .metadata
                .get("mesh")
                .is_none_or(|v| v.is_null());
            if locally_authored {
                return Ok(());
            }
        }
        let mut payload = mesh_record_to_memory_payload(record).ok_or_else(|| {
            ReactorApplyError::Storage(format!("record {id} has no MemoryPayload form"))
        })?;
        let provenance = mesh_live_provenance(
            &self.mesh_id,
            origin_node_id,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
            &record.lifecycle.state.to_string(),
        );
        match payload.metadata.as_object_mut() {
            Some(meta) => {
                meta.insert("mesh".to_string(), provenance);
            }
            None => {
                payload.metadata = serde_json::json!({ "mesh": provenance });
            }
        }
        let vector = self.embed_for_store(&payload.content).await?;
        match existing {
            Some(_) => {
                store
                    .upsert(&record.namespace, &id, vector, payload)
                    .await
                    .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
            }
            None => {
                store
                    .append_record(&record.namespace, &id, vector, payload)
                    .await
                    .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
            }
        }
        Ok(())
    }

    /// Embed content for a store write. Fails closed on an embedder error —
    /// a row must not land without its vector while the caller believes the
    /// write complete. No embedder attached means no vector is available:
    /// the row is stored without one, exactly like hand-written machine
    /// records, and lexical search still reaches it.
    async fn embed_for_store(&self, content: &str) -> Result<Vec<f32>, ReactorApplyError> {
        match self.embedder.as_ref() {
            None => Ok(vec![]),
            Some(embedder) => embedder.embed(content).await.map_err(|e| {
                ReactorApplyError::Storage(format!("embedding for mesh store write failed: {e:#}"))
            }),
        }
    }

    /// Is `id` registered as a sovereign local-private row?
    fn is_local_private_id(&self, id: &str) -> Result<bool, ReactorApplyError> {
        self.local_private_ids
            .lock()
            .map_err(|_| ReactorApplyError::Storage("local_private_ids lock".into()))
            .map(|set| set.contains(id))
    }

    /// Persist the merged distributed-task row into the attached store as a
    /// `memory_type: "task"` row under the task's own id (task rows are
    /// keyed by task id). Mesh provenance is stamped, the eligibility filter
    /// keeps task rows from ever egressing, and the worker's guard skips
    /// mesh-provenance rows — mirroring cannot bounce the row back out.
    /// Write errors propagate.
    async fn persist_task_delta_to_store(
        &self,
        task_id: &str,
        merged: &serde_json::Value,
        frame: &MeshFrame,
    ) -> Result<(), ReactorApplyError> {
        let Some(store) = self.store.as_ref() else {
            return Ok(());
        };
        let content = merged
            .get("title")
            .and_then(serde_json::Value::as_str)
            .or_else(|| merged.get("content").and_then(serde_json::Value::as_str))
            .unwrap_or(task_id)
            .to_string();
        let mut metadata = merged.as_object().cloned().unwrap_or_default();
        metadata.remove("title");
        metadata.remove("content");
        metadata.insert(
            "mesh".to_string(),
            mesh_live_provenance(
                &self.mesh_id,
                &frame.origin_node_id,
                task_id,
                0,
                merged
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown"),
            ),
        );
        let user_id = merged
            .get("assignee")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("mesh-p2p")
            .to_string();
        let vector = self.embed_for_store(&content).await?;
        let payload = MemoryPayload {
            content,
            user_id,
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::Value::Object(metadata),
        };
        // Fixed id (the task id): updated in place when this namespace owns
        // the row, created when absent, refused when another namespace owns
        // it — the same contract as the local task engine's own writes.
        store
            .put_record(&frame.namespace, task_id, vector, payload)
            .await
            .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
        Ok(())
    }

    /// Persist the merged twin mirror state into the attached store as a
    /// `memory_type: "digital_twin"` row under a deterministic mesh id, with
    /// the merged variables under `metadata.twin` matching the twin engine's
    /// row shape. Mesh provenance is stamped; write errors propagate.
    async fn persist_twin_delta_to_store(
        &self,
        twin_id: &str,
        version: u64,
        merged_vars: &BTreeMap<String, f64>,
        frame: &MeshFrame,
    ) -> Result<(), ReactorApplyError> {
        let Some(store) = self.store.as_ref() else {
            return Ok(());
        };
        let mut variables = serde_json::Map::new();
        for (name, value) in merged_vars {
            variables.insert(name.clone(), serde_json::json!(value));
        }
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "twin".to_string(),
            serde_json::json!({
                "id": twin_id,
                "version": version,
                "variables": variables,
            }),
        );
        metadata.insert(
            "mesh".to_string(),
            mesh_live_provenance(&self.mesh_id, &frame.origin_node_id, twin_id, 0, "active"),
        );
        let content = serde_json::to_string(&merged_vars)
            .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
        let vector = self.embed_for_store(&content).await?;
        let payload = MemoryPayload {
            content,
            user_id: "mesh-p2p".to_string(),
            memory_type: "digital_twin".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::Value::Object(metadata),
        };
        // The row id is a bare deterministic id: the store's qualified-id
        // rule (DR-2) reads any `::` as a namespace prefix that must match
        // the row's namespace, and the twin engine's own rows are bare UUID
        // ids with identity in `metadata.twin.id` — so a `mesh-twin-*` id
        // can never collide with a locally authored twin row.
        store
            .put_record(
                &frame.namespace,
                &format!("mesh-twin-{twin_id}"),
                vector,
                payload,
            )
            .await
            .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
        Ok(())
    }

    async fn apply_single_verified_frame(
        &self,
        frame: MeshFrame,
        now_ms: i64,
    ) -> Result<ReactorApplyOutcome, ReactorApplyError> {
        let key = (frame.origin_node_id.clone(), frame.seq);
        let outcome = match &frame.kind {
            MeshPayloadKind::CognitiveDelta { record, .. } => {
                let rec_id = record.id.to_string();
                let is_private = self
                    .local_private_ids
                    .lock()
                    .map_err(|_| ReactorApplyError::Storage("local_private_ids lock".into()))?
                    .contains(&rec_id);
                if is_private {
                    return Err(ReactorApplyError::PrivateCollision(rec_id));
                }

                let persist_new = {
                    let mut persist_update: Option<MeshRecord> = None;
                    let mut store = self
                        .cognitive_records
                        .lock()
                        .map_err(|_| ReactorApplyError::Storage("cognitive_records lock".into()))?;
                    if let Some(existing) = store.get(&rec_id).cloned() {
                        if existing.update_id == record.update_id {
                            self.commit_accepted_frame(&frame, key)?;
                            return Ok(ReactorApplyOutcome::NoOpDuplicate);
                        }
                        let local_k = existing.lifecycle.state.to_kernel();
                        let cand_k = record.lifecycle.state.to_kernel();
                        let content_changed = existing.content != record.content;
                        let explicit_supersede = record.lifecycle.superseded_by
                            == Some(existing.update_id)
                            || record.lifecycle.superseded_by == Some(existing.id)
                            || existing.lifecycle.superseded_by == Some(record.id);
                        let concurrent = !explicit_supersede && content_changed;
                        let same_sup =
                            existing.lifecycle.superseded_by == record.lifecycle.superseded_by;
                        let merge_decision = crate::formal_kernel::classify_merge_decision(
                            local_k,
                            cand_k,
                            same_sup,
                            content_changed,
                            concurrent,
                        );
                        match merge_decision {
                            crate::formal_kernel::KernelMergeDecision::Apply => {
                                store.insert(rec_id, record.clone());
                                persist_update = Some(record.clone());
                            }
                            crate::formal_kernel::KernelMergeDecision::ApplyCombinationArchiveEdit => {
                                let edited_content = if existing.lifecycle.state
                                    == crate::synaptic_mesh::record::LifecycleState::Archived
                                {
                                    record.content.clone()
                                } else {
                                    existing.content.clone()
                                };
                                let archived_at = record
                                    .lifecycle
                                    .archived_at
                                    .or(existing.lifecycle.archived_at)
                                    .or_else(|| Some(Utc::now()));
                                let mut combined = record.clone();
                                combined.content = edited_content;
                                combined.lifecycle.state =
                                    crate::synaptic_mesh::record::LifecycleState::Archived;
                                combined.lifecycle.archived_at = archived_at;
                                store.insert(rec_id, combined.clone());
                                persist_update = Some(combined);
                            }
                            crate::formal_kernel::KernelMergeDecision::SupersedeWinsPreserveEdit => {
                                let losing_edit = if existing.lifecycle.state
                                    == crate::synaptic_mesh::record::LifecycleState::Superseded
                                {
                                    record.clone()
                                } else {
                                    store.insert(rec_id.clone(), record.clone());
                                    persist_update = Some(record.clone());
                                    existing.clone()
                                };
                                conflict::register_conflict(
                                    &self.conflicts_dir,
                                    &frame.namespace,
                                    &rec_id,
                                    &losing_edit.update_id.to_string(),
                                    "supersede wins; concurrent edit preserved",
                                    ConflictKind::Preserved,
                                    &losing_edit,
                                )
                                .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
                                let mut preserved = losing_edit;
                                preserved.id = uuid::Uuid::new_v4();
                                preserved.update_id = uuid::Uuid::new_v4();
                                preserved.signature = None;
                                preserved.public_key = None;
                                preserved.signer_did = None;
                                preserved.lifecycle.state =
                                    crate::synaptic_mesh::record::LifecycleState::Active;
                                preserved.lifecycle.superseded_by = None;
                                preserved.lifecycle.archived_at = None;
                                preserved.lifecycle.tombstoned_at = None;
                                if !preserved
                                    .relationships
                                    .iter()
                                    .any(|r| r.kind == "references" && r.target == existing.id)
                                {
                                    preserved.relationships.push(
                                        crate::synaptic_mesh::record::Relationship {
                                            kind: "references".to_string(),
                                            target: existing.id,
                                        },
                                    );
                                }
                                store.insert(preserved.id.to_string(), preserved);
                            }
                            crate::formal_kernel::KernelMergeDecision::Skip
                            | crate::formal_kernel::KernelMergeDecision::RefuseTombstoneWins
                            | crate::formal_kernel::KernelMergeDecision::RefuseStaleRestore
                            | crate::formal_kernel::KernelMergeDecision::RefuseIllegalTransition => {
                                drop(store);
                                self.commit_accepted_frame(&frame, key)?;
                                return Ok(ReactorApplyOutcome::NoOpDuplicate);
                            }
                            crate::formal_kernel::KernelMergeDecision::ConflictTwoReplacements
                            | crate::formal_kernel::KernelMergeDecision::ConflictRestoreArchive
                            | crate::formal_kernel::KernelMergeDecision::ConflictIncompatibleEdits => {
                                let reason = match merge_decision {
                                    crate::formal_kernel::KernelMergeDecision::ConflictTwoReplacements => {
                                        "two different replacements"
                                    }
                                    crate::formal_kernel::KernelMergeDecision::ConflictRestoreArchive => {
                                        "restore + archive"
                                    }
                                    _ => "incompatible content edits",
                                };
                                conflict::register_conflict(
                                    &self.conflicts_dir,
                                    &frame.namespace,
                                    &rec_id,
                                    &record.update_id.to_string(),
                                    reason,
                                    ConflictKind::Unresolved,
                                    record,
                                )
                                .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
                                self.commit_accepted_frame(&frame, key)?;
                                return Ok(ReactorApplyOutcome::ConflictPreserved { id: rec_id });
                            }
                        }
                        persist_update
                    } else {
                        store.insert(rec_id, record.clone());
                        Some(record.clone())
                    }
                };
                if let Some(record) = persist_new {
                    self.persist_record_to_store(&record, &frame.origin_node_id)
                        .await?;
                }
                ReactorApplyOutcome::Applied
            }
            MeshPayloadKind::TaskDelta {
                task_id,
                action,
                task_json,
                extracted_memory_ids,
            } => {
                if *action == TaskMeshAction::Completed && extracted_memory_ids.is_empty() {
                    return Err(ReactorApplyError::Lock2Violation(task_id.clone()));
                }
                let merged = {
                    let mut tasks = self
                        .tasks
                        .lock()
                        .map_err(|_| ReactorApplyError::Storage("tasks lock".into()))?;
                    let merged = match tasks.get(task_id) {
                        None => task_json.clone(),
                        Some(existing) => merge_task_json(existing, task_json),
                    };
                    tasks.insert(task_id.clone(), merged.clone());
                    merged
                };
                // Mirror the merged task row into the attached store unless
                // the task id is sovereign local-private.
                if !self.is_local_private_id(task_id)? {
                    self.persist_task_delta_to_store(task_id, &merged, &frame)
                        .await?;
                }
                ReactorApplyOutcome::Applied
            }
            MeshPayloadKind::TaskLeaseDelta { lease } => {
                let verdict = self
                    .transport
                    .acquire_or_renew_lease(lease, now_ms)
                    .await
                    .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
                ReactorApplyOutcome::LeaseArbitrated(verdict)
            }
            MeshPayloadKind::TwinDelta {
                twin_id,
                version,
                changed_variables,
                ..
            } => {
                let (mirror_version, mirror_vars) = {
                    let mut twins = self
                        .twins
                        .lock()
                        .map_err(|_| ReactorApplyError::Storage("twins lock".into()))?;
                    let entry = twins.entry(twin_id.clone()).or_default();
                    if *version > entry.version {
                        entry.version = *version;
                    }
                    for (var_name, &val) in changed_variables {
                        let should_update = match entry.vars.get(var_name) {
                            None => true,
                            Some(cell) => {
                                (frame.lamport_ts, &frame.origin_node_id)
                                    > (cell.lamport_ts, &cell.origin_node_id)
                            }
                        };
                        if should_update {
                            entry.vars.insert(
                                var_name.clone(),
                                TwinVarCell {
                                    value: val,
                                    lamport_ts: frame.lamport_ts,
                                    origin_node_id: frame.origin_node_id.clone(),
                                },
                            );
                        }
                    }
                    let vars = entry
                        .vars
                        .iter()
                        .map(|(k, cell)| (k.clone(), cell.value))
                        .collect();
                    (entry.version, vars)
                };
                // Mirror the merged twin state into the attached store unless
                // the twin id is sovereign local-private.
                if !self.is_local_private_id(twin_id)? {
                    self.persist_twin_delta_to_store(twin_id, mirror_version, &mirror_vars, &frame)
                        .await?;
                }
                ReactorApplyOutcome::Applied
            }
            MeshPayloadKind::SyncHello(hello) => {
                if let Some(ep) = &hello.endpoint {
                    self.transport.register_peer_endpoint(ep);
                }
                if let Ok(catchup) = self.handle_sync_hello(hello) {
                    for missing_frame in catchup {
                        let _ = self.transport.publish(&missing_frame).await;
                    }
                }
                ReactorApplyOutcome::Applied
            }
        };

        self.commit_accepted_frame(&frame, key)?;
        Ok(outcome)
    }

    fn commit_accepted_frame(
        &self,
        frame: &MeshFrame,
        key: (String, u64),
    ) -> Result<(), ReactorApplyError> {
        loop {
            let curr = self.lamport_clock.load(Ordering::SeqCst);
            let next = curr.max(frame.lamport_ts) + 1;
            if self
                .lamport_clock
                .compare_exchange_weak(curr, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break;
            }
        }
        self.seen_frames
            .lock()
            .map_err(|_| ReactorApplyError::Storage("seen_frames lock poisoned".into()))?
            .insert(key);
        self.outbox
            .append_frame(frame)
            .map_err(|e| ReactorApplyError::Storage(e.to_string()))?;
        let _ = self.attention.evaluate_inbound_frame(frame);
        Ok(())
    }

    /// Snapshot the current merged variable map and version for a Digital Twin.
    // Read by the wire-persistence tests today; daemon status surfaces it
    // once the daemon integration lands.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn get_twin_state(&self, twin_id: &str) -> Option<(u64, BTreeMap<String, f64>)> {
        let twins = self.twins.lock().ok()?;
        let state = twins.get(twin_id)?;
        let vars = state
            .vars
            .iter()
            .map(|(k, cell)| (k.clone(), cell.value))
            .collect();
        Some((state.version, vars))
    }

    /// Snapshot the current merged JSON state for a distributed Central Executive task.
    // Read by the sovereignty/wire-persistence tests today; daemon status
    // surfaces it once the daemon integration lands.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn get_task_state(&self, task_id: &str) -> Option<serde_json::Value> {
        self.tasks.lock().ok()?.get(task_id).cloned()
    }

    /// Snapshot the underlying transport status (`active`, `connected_peers`, `frames_rejected`).
    pub fn transport_status(&self) -> crate::synaptic_mesh::transport::TransportStatus {
        self.transport.status()
    }

    /// Request missing frames from the underlying transport for `hello`.
    // Driven by the catch-up test today; the daemon's join-time catch-up
    // trigger arrives with the daemon integration.
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn request_transport_catchup(
        &self,
        hello: SyncHello,
    ) -> Result<Vec<MeshFrame>, crate::synaptic_mesh::transport::MeshTransportError> {
        self.transport.request_catchup(hello).await
    }

    /// Compute missing frames from `frames.wal` to satisfy a peer's [`SyncHello`] cursor map.
    pub fn handle_sync_hello(&self, hello: &SyncHello) -> anyhow::Result<Vec<MeshFrame>> {
        if hello.mesh_id != self.mesh_id {
            anyhow::bail!(
                "SyncHello mesh_id mismatch: expected {}, got {}",
                self.mesh_id,
                hello.mesh_id
            );
        }
        if hello.epoch != self.epoch {
            anyhow::bail!(
                "SyncHello epoch mismatch: expected {}, got {}",
                self.epoch,
                hello.epoch
            );
        }
        let local_cursors = self.outbox.all_peer_cursors()?;
        let mut replay = Vec::new();
        for (origin, &max_seq) in &local_cursors {
            let peer_seq = hello.peer_cursors.get(origin).copied().unwrap_or(0);
            if max_seq > peer_seq {
                let mut slice = self
                    .outbox
                    .replay_frames_range(origin, peer_seq + 1, max_seq)?;
                replay.append(&mut slice);
            }
        }
        replay.sort_by_key(|f| (f.lamport_ts, f.seq));
        Ok(replay)
    }
}

fn task_status_rank(status: &str) -> u8 {
    let k_status = match status {
        "done" => crate::formal_kernel::KernelTaskStatus::Done,
        "in_progress" => crate::formal_kernel::KernelTaskStatus::InProgress,
        "blocked" => crate::formal_kernel::KernelTaskStatus::Blocked,
        _ => crate::formal_kernel::KernelTaskStatus::Open,
    };
    crate::formal_kernel::task_status_rank(k_status)
}

fn merge_task_json(
    existing: &serde_json::Value,
    incoming: &serde_json::Value,
) -> serde_json::Value {
    let mut merged = incoming.clone();
    let old_status = existing
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("open");
    let new_status = incoming
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("open");
    if task_status_rank(old_status) > task_status_rank(new_status) {
        if let Some(obj) = merged.as_object_mut() {
            obj.insert(
                "status".to_string(),
                serde_json::Value::String(old_status.to_string()),
            );
        }
    }
    if let (Some(old_notes), Some(new_notes)) = (
        existing.get("notes").and_then(|v| v.as_array()),
        incoming.get("notes").and_then(|v| v.as_array()),
    ) {
        let mut union_notes = old_notes.clone();
        for n in new_notes {
            if !union_notes.contains(n) {
                union_notes.push(n.clone());
            }
        }
        if let Some(obj) = merged.as_object_mut() {
            obj.insert("notes".to_string(), serde_json::Value::Array(union_notes));
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::did::generate_keypair;
    use crate::synaptic_mesh::attention::AttentionFilter;
    use crate::synaptic_mesh::frame::{MeshPayloadKind, TaskMeshAction};
    use crate::synaptic_mesh::manifest::Trust;
    use crate::synaptic_mesh::outbox::Outbox;
    use crate::synaptic_mesh::p2p::P2pMeshTransport;
    use crate::synaptic_mesh::record::{
        Lifecycle, LifecycleState, MeshRecord, MESH_RECORD_SCHEMA_VERSION,
    };
    use chrono::Utc;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use uuid::Uuid;

    #[tokio::test]
    async fn reactor_enforces_private_sovereignty_lock2_conflict_preservation_and_twin_lww() {
        let psk = [0x55u8; 32];
        let tmp = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp.path().join("a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp.path().join("b.outbox")).unwrap());
        let trans_a = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_a.clone())
            .await
            .unwrap();
        let trans_b = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_b.clone())
            .await
            .unwrap();

        let (pkey_a, did_a, _) = generate_keypair().unwrap();
        let (pkey_b, did_b, _) = generate_keypair().unwrap();

        let reactor_a = MeshReactor::new(
            "m1".into(),
            1,
            did_a.clone(),
            pkey_a,
            outbox_a,
            trans_a,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("a.conflicts"),
        );
        let reactor_b = MeshReactor::new(
            "m1".into(),
            1,
            did_b.clone(),
            pkey_b,
            outbox_b,
            trans_b,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("b.conflicts"),
        );

        // 1. Private row sovereignty: Node B owns private id -> refuses Node A's frame
        let priv_uuid = Uuid::new_v4();
        reactor_b.register_local_private_id(&priv_uuid.to_string());
        let rec = MeshRecord {
            schema_version: MESH_RECORD_SCHEMA_VERSION.into(),
            id: priv_uuid,
            namespace: "ns".into(),
            memory_type: "rule".into(),
            lifecycle: Lifecycle {
                state: LifecycleState::Active,
                created_at: Utc::now(),
                created_by: did_a.clone(),
                superseded_by: None,
                archived_at: None,
                tombstoned_at: None,
            },
            content: serde_json::json!("shared rule"),
            metadata: serde_json::json!({ "eligibility": "shareable" }),
            rdf: None,
            relationships: vec![],
            update_id: Uuid::new_v4(),
            bus_seq: None,
            bus_generation: None,
            applied_origins: Default::default(),
            origin_mesh_epoch: 1,
            trust: Trust::Trusted,
            signature: None,
            signer_did: Some(did_a.clone()),
            public_key: None,
            signature_scheme: None,
            patch: None,
        };
        // 1. Egress TaskDelta is rejected per repository sovereignty boundary
        let task_egress = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TaskDelta {
                    task_id: "t-1".into(),
                    action: TaskMeshAction::Completed,
                    task_json: serde_json::json!({ "id": "t-1", "status": "done" }),
                    extracted_memory_ids: vec![],
                },
            )
            .await;
        assert!(matches!(
            task_egress,
            Err(ReactorApplyError::Sovereignty(
                SovereigntyGateError::ForbiddenMemoryType(ref t)
            )) if t == "task"
        ));
        assert!(reactor_b.get_task_state("t-1").is_none());

        // 2. Concurrent TwinDelta updates merge per-variable by (lamport_ts, origin_node_id)
        let f_twin_a = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "reactor-1".into(),
                    version: 1,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([
                        ("temp".into(), 100.0),
                        ("pressure".into(), 2.0),
                    ]),
                },
            )
            .await
            .unwrap();
        let f_twin_b = reactor_b
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "reactor-1".into(),
                    version: 2,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([
                        ("pressure".into(), 5.5),
                        ("flow".into(), 12.0),
                    ]),
                },
            )
            .await
            .unwrap();
        reactor_b
            .apply_inbound_frame(f_twin_b.clone(), 1000)
            .await
            .unwrap();
        reactor_b
            .apply_inbound_frame(f_twin_a.clone(), 1000)
            .await
            .unwrap();
        let (_, merged) = reactor_b.get_twin_state("reactor-1").unwrap();
        assert_eq!(merged.get("temp"), Some(&100.0));
        assert_eq!(merged.get("flow"), Some(&12.0));
        // On equal lamport_ts (1 vs 1), deterministic DID tie-breaker selects the winner
        let expected_pressure = if did_a > did_b { 2.0 } else { 5.5 };
        assert_eq!(merged.get("pressure"), Some(&expected_pressure));

        // 3. Concurrent shareable rule divergence preserves both variants in conflict overlay
        let shared_id = Uuid::new_v4();
        let mut rec_v1 = rec.clone();
        rec_v1.id = shared_id;
        rec_v1.update_id = Uuid::new_v4();
        let mut rec_v2 = rec.clone();
        rec_v2.id = shared_id;
        rec_v2.update_id = Uuid::new_v4();
        rec_v2.content = serde_json::json!("divergent rule content");

        let frame_v1 = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::CognitiveDelta {
                    record: rec_v1,
                    rdf_patch: String::new(),
                    concept_iris: vec![],
                    file_targets: vec![],
                },
            )
            .await
            .unwrap();
        let frame_v2 = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::CognitiveDelta {
                    record: rec_v2,
                    rdf_patch: String::new(),
                    concept_iris: vec![],
                    file_targets: vec![],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            reactor_b.apply_inbound_frame(frame_v1, 1000).await.unwrap(),
            ReactorApplyOutcome::Applied
        );
        assert_eq!(
            reactor_b.apply_inbound_frame(frame_v2, 1000).await.unwrap(),
            ReactorApplyOutcome::ConflictPreserved {
                id: shared_id.to_string()
            }
        );

        // 4. Rejected PrivateCollision frame at seq=4 does NOT advance contiguous cursor past 3
        let frame_priv = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::CognitiveDelta {
                    record: rec.clone(),
                    rdf_patch: String::new(),
                    concept_iris: vec![],
                    file_targets: vec![],
                },
            )
            .await
            .unwrap();
        assert_eq!(frame_priv.seq, 4);
        assert!(matches!(
            reactor_b.apply_inbound_frame(frame_priv, 1000).await,
            Err(ReactorApplyError::PrivateCollision(_))
        ));

        // Frame at seq=5 is held as BufferedOutOfOrder because seq=4 did not advance cursor
        let frame_seq5 = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "reactor-2".into(),
                    version: 1,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([("rpm".into(), 1200.0)]),
                },
            )
            .await
            .unwrap();
        assert_eq!(frame_seq5.seq, 5);
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_seq5, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::BufferedOutOfOrder {
                expected_seq: 4,
                got_seq: 5
            }
        );

        let hello = SyncHello {
            node_id: did_b,
            mesh_id: "m1".into(),
            epoch: 1,
            peer_cursors: BTreeMap::from([(did_a, 3)]),
            endpoint: None,
        };
        let catchup = reactor_a.handle_sync_hello(&hello).unwrap();
        assert_eq!(catchup.len(), 2);
        assert_eq!(reactor_a.transport_status().frames_rejected, 0);
        let transport_catchup = reactor_a.request_transport_catchup(hello).await.unwrap();
        assert_eq!(transport_catchup.len(), 2);
    }

    #[tokio::test]
    async fn reactor_fixes_egress_validation_wal_dedup_gap_buffering_notes_and_hello_check() {
        let psk = [0x66u8; 32];
        let tmp = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp.path().join("a2.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp.path().join("b2.outbox")).unwrap());
        let trans_a = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_a.clone())
            .await
            .unwrap();
        let trans_b = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_b.clone())
            .await
            .unwrap();

        let (pkey_a, did_a, _) = generate_keypair().unwrap();
        let (pkey_b, did_b, _) = generate_keypair().unwrap();

        let reactor_a = MeshReactor::new(
            "m1".into(),
            1,
            did_a.clone(),
            pkey_a,
            outbox_a.clone(),
            trans_a,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("a2.conflicts"),
        );
        let reactor_b = MeshReactor::new(
            "m1".into(),
            1,
            did_b.clone(),
            pkey_b.clone(),
            outbox_b.clone(),
            trans_b.clone(),
            Arc::new(AttentionFilter::new()),
            tmp.path().join("b2.conflicts"),
        );

        // 1. Egress TwinDelta with NaN is rejected before sequencing
        let nan_res = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "t1".into(),
                    version: 1,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([("temp".into(), f64::NAN)]),
                },
            )
            .await;
        assert!(matches!(
            nan_res,
            Err(ReactorApplyError::Sovereignty(
                SovereigntyGateError::NonFiniteTwinValue(_)
            ))
        ));

        // 2. Egress TaskDelta is rejected before sequencing
        let priv_task_res = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TaskDelta {
                    task_id: "t-priv".into(),
                    action: TaskMeshAction::Created,
                    task_json: serde_json::json!({
                        "id": "t-priv",
                        "status": "open",
                        "metadata": { "eligibility": "private" }
                    }),
                    extracted_memory_ids: vec![],
                },
            )
            .await;
        assert!(matches!(
            priv_task_res,
            Err(ReactorApplyError::Sovereignty(
                SovereigntyGateError::ForbiddenMemoryType(ref t)
            )) if t == "task"
        ));

        // 3. Out-of-order gap buffering: seq 1 and seq 2 published by A; B receives seq 2 first
        let f1 = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "t-gap".into(),
                    version: 1,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([("v1".into(), 10.0)]),
                },
            )
            .await
            .unwrap();
        let f2 = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "t-gap".into(),
                    version: 2,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([("v2".into(), 20.0)]),
                },
            )
            .await
            .unwrap();

        assert_eq!(
            reactor_b.apply_inbound_frame(f2, 1000).await.unwrap(),
            ReactorApplyOutcome::BufferedOutOfOrder {
                expected_seq: 1,
                got_seq: 2
            }
        );
        // Applying f1 applies f1 AND drains buffered f2
        assert_eq!(
            reactor_b
                .apply_inbound_frame(f1.clone(), 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        let (ver, vars) = reactor_b.get_twin_state("t-gap").unwrap();
        assert_eq!(ver, 2);
        assert_eq!(vars.get("v1"), Some(&10.0));
        assert_eq!(vars.get("v2"), Some(&20.0));

        // 4. Restarted reactor seeds seen_frames from outbox and deduplicates f1
        let reactor_b_restarted = MeshReactor::new(
            "m1".into(),
            1,
            did_b.clone(),
            pkey_b,
            outbox_b,
            trans_b,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("b2.conflicts"),
        );
        assert_eq!(
            reactor_b_restarted
                .apply_inbound_frame(f1, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::NoOpDuplicate
        );

        // 5. handle_sync_hello rejects wrong mesh_id or epoch
        assert!(reactor_a
            .handle_sync_hello(&SyncHello {
                node_id: did_b,
                mesh_id: "wrong-mesh".into(),
                epoch: 1,
                peer_cursors: BTreeMap::new(),
                endpoint: None,
            })
            .is_err());
    }

    #[tokio::test]
    async fn reactor_rejects_seq_zero_as_duplicate_and_allows_valid_lifecycle_advance() {
        let psk = [0x77u8; 32];
        let tmp = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp.path().join("a3.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp.path().join("b3.outbox")).unwrap());
        let trans_a = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_a.clone())
            .await
            .unwrap();
        let trans_b = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_b.clone())
            .await
            .unwrap();

        let (pkey_a, did_a, _) = generate_keypair().unwrap();
        let (pkey_b, did_b, _) = generate_keypair().unwrap();

        let reactor_a = MeshReactor::new(
            "m1".into(),
            1,
            did_a.clone(),
            pkey_a.clone(),
            outbox_a,
            trans_a,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("a3.conflicts"),
        );
        let reactor_b = MeshReactor::new(
            "m1".into(),
            1,
            did_b.clone(),
            pkey_b,
            outbox_b,
            trans_b,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("b3.conflicts"),
        );

        // 1. A signed frame at seq=0 is below the initial expected_seq (1) and is
        //    refused as a duplicate instead of being applied out of sequence.
        let mut frame_zero = MeshFrame {
            mesh_id: "m1".into(),
            epoch: 1,
            origin_node_id: did_a.clone(),
            seq: 0,
            lamport_ts: 1,
            timestamp_ms: Utc::now().timestamp_millis(),
            namespace: "ns".into(),
            visible_to: vec![],
            kind: MeshPayloadKind::TwinDelta {
                twin_id: "seq-zero".into(),
                version: 1,
                source: "sensor".into(),
                rdf_patch: String::new(),
                changed_variables: BTreeMap::from([("v".into(), 1.0)]),
            },
            signature: String::new(),
        };
        frame_zero.sign_frame(&pkey_a).unwrap();
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_zero, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::NoOpDuplicate
        );

        // 2. A sequential Active -> Archived update on an existing shared record,
        //    with identical content and a fresh update_id, is applied and the
        //    stored record transitions to Archived.
        let shared_id = Uuid::new_v4();
        let expected_did = did_a.clone();
        let base_record = |state: LifecycleState, update_id: Uuid| MeshRecord {
            schema_version: MESH_RECORD_SCHEMA_VERSION.into(),
            id: shared_id,
            namespace: "ns".into(),
            memory_type: "rule".into(),
            lifecycle: Lifecycle {
                state,
                created_at: Utc::now(),
                created_by: expected_did.clone(),
                superseded_by: None,
                archived_at: None,
                tombstoned_at: None,
            },
            content: serde_json::json!("stable shared rule"),
            metadata: serde_json::json!({ "eligibility": "shareable" }),
            rdf: None,
            relationships: vec![],
            bus_seq: None,
            bus_generation: None,
            applied_origins: Default::default(),
            update_id,
            origin_mesh_epoch: 1,
            trust: Trust::Trusted,
            signature: None,
            signer_did: Some(expected_did.clone()),
            public_key: None,
            signature_scheme: None,
            patch: None,
        };
        let rec_active = base_record(LifecycleState::Active, Uuid::new_v4());
        let frame_active = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::CognitiveDelta {
                    record: rec_active,
                    rdf_patch: String::new(),
                    concept_iris: vec![],
                    file_targets: vec![],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_active, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );

        let mut rec_archived = base_record(LifecycleState::Archived, Uuid::new_v4());
        rec_archived.lifecycle.archived_at = Some(Utc::now());
        let frame_archived = reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::CognitiveDelta {
                    record: rec_archived,
                    rdf_patch: String::new(),
                    concept_iris: vec![],
                    file_targets: vec![],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_archived, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        let stored = reactor_b
            .cognitive_records
            .lock()
            .expect("cognitive_records lock")
            .get(&shared_id.to_string())
            .cloned()
            .expect("the shared record is stored");
        assert_eq!(stored.lifecycle.state, LifecycleState::Archived);
    }

    #[tokio::test]
    async fn reactor_dispatches_archive_edit_supersede_edit_skip_and_tombstone_refuse() {
        let psk = [0x78u8; 32];
        let tmp = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp.path().join("a4.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp.path().join("b4.outbox")).unwrap());
        let trans_a = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_a.clone())
            .await
            .unwrap();
        let trans_b = P2pMeshTransport::bind("127.0.0.1:0", "m1".into(), 1, psk, outbox_b.clone())
            .await
            .unwrap();

        let (pkey_a, did_a, _) = generate_keypair().unwrap();
        let (pkey_b, did_b, _) = generate_keypair().unwrap();
        let conflicts_b = tmp.path().join("b4.conflicts");

        let reactor_a = MeshReactor::new(
            "m1".into(),
            1,
            did_a.clone(),
            pkey_a,
            outbox_a,
            trans_a,
            Arc::new(AttentionFilter::new()),
            tmp.path().join("a4.conflicts"),
        );
        let reactor_b = MeshReactor::new(
            "m1".into(),
            1,
            did_b.clone(),
            pkey_b,
            outbox_b,
            trans_b,
            Arc::new(AttentionFilter::new()),
            conflicts_b.clone(),
        );

        let mk_record =
            |id: Uuid, state: LifecycleState, update_id: Uuid, content: serde_json::Value| {
                MeshRecord {
                    schema_version: MESH_RECORD_SCHEMA_VERSION.into(),
                    id,
                    namespace: "ns".into(),
                    memory_type: "rule".into(),
                    lifecycle: Lifecycle {
                        state,
                        created_at: Utc::now(),
                        created_by: did_a.clone(),
                        superseded_by: None,
                        archived_at: None,
                        tombstoned_at: None,
                    },
                    content,
                    metadata: serde_json::json!({ "eligibility": "shareable" }),
                    bus_seq: None,
                    bus_generation: None,
                    applied_origins: Default::default(),
                    rdf: None,
                    relationships: vec![],
                    update_id,
                    origin_mesh_epoch: 1,
                    trust: Trust::Trusted,
                    signature: None,
                    signer_did: Some(did_a.clone()),
                    public_key: None,
                    signature_scheme: None,
                    patch: None,
                }
            };
        let publish = |record: MeshRecord| {
            let reactor = &reactor_a;
            async move {
                reactor
                    .publish_payload(
                        "ns",
                        vec![],
                        MeshPayloadKind::CognitiveDelta {
                            record,
                            rdf_patch: String::new(),
                            concept_iris: vec![],
                            file_targets: vec![],
                        },
                    )
                    .await
                    .unwrap()
            }
        };

        // 1. Skip: idempotent same state + same content, different update_id ->
        //    NoOpDuplicate, no conflict artifact.
        let skip_id = Uuid::new_v4();
        let frame_skip_1 = publish(mk_record(
            skip_id,
            LifecycleState::Active,
            Uuid::new_v4(),
            serde_json::json!("skip rule"),
        ))
        .await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_skip_1, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        let frame_skip_2 = publish(mk_record(
            skip_id,
            LifecycleState::Active,
            Uuid::new_v4(),
            serde_json::json!("skip rule"),
        ))
        .await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_skip_2, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::NoOpDuplicate
        );
        assert_eq!(
            crate::synaptic_mesh::conflict::load_overlay(&conflicts_b)
                .conflicts
                .len(),
            0,
            "Skip must not register a conflict artifact"
        );

        // 2. ApplyCombinationArchiveEdit: Archived local + Active incoming with
        //    edited content -> Applied, stored record stays Archived with the edit.
        let combo_id = Uuid::new_v4();
        let mut rec_combo_archived = mk_record(
            combo_id,
            LifecycleState::Archived,
            Uuid::new_v4(),
            serde_json::json!("combo rule"),
        );
        rec_combo_archived.lifecycle.archived_at = Some(Utc::now());
        let frame_combo_1 = publish(rec_combo_archived).await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_combo_1, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        let frame_combo_2 = publish(mk_record(
            combo_id,
            LifecycleState::Active,
            Uuid::new_v4(),
            serde_json::json!("combo rule EDITED"),
        ))
        .await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_combo_2, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        {
            let store = reactor_b
                .cognitive_records
                .lock()
                .expect("cognitive_records lock");
            let stored = store
                .get(&combo_id.to_string())
                .expect("combo record stored");
            assert_eq!(stored.lifecycle.state, LifecycleState::Archived);
            assert_eq!(stored.content, serde_json::json!("combo rule EDITED"));
        }

        // 3. SupersedeWinsPreserveEdit: Active local + incoming Superseded with
        //    edited content -> Applied, original id goes Superseded, losing edit
        //    preserved as a new Active record referencing the original id, and a
        //    Preserved (not Unresolved) conflict entry is registered.
        let sw_id = Uuid::new_v4();
        let sw_update_1 = Uuid::new_v4();
        let frame_sw_1 = publish(mk_record(
            sw_id,
            LifecycleState::Active,
            sw_update_1,
            serde_json::json!("supersede rule v1"),
        ))
        .await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_sw_1, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        let mut rec_sw_superseded = mk_record(
            sw_id,
            LifecycleState::Superseded,
            Uuid::new_v4(),
            serde_json::json!("supersede rule v2 EDITED"),
        );
        rec_sw_superseded.lifecycle.superseded_by = Some(sw_update_1);
        let frame_sw_2 = publish(rec_sw_superseded).await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_sw_2, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        {
            let store = reactor_b
                .cognitive_records
                .lock()
                .expect("cognitive_records lock");
            let stored = store.get(&sw_id.to_string()).expect("sw record stored");
            assert_eq!(stored.lifecycle.state, LifecycleState::Superseded);
            let preserved = store
                .values()
                .find(|r| {
                    r.id != sw_id
                        && r.lifecycle.state == LifecycleState::Active
                        && r.content == serde_json::json!("supersede rule v1")
                })
                .expect("losing edit preserved as a new Active record");
            assert!(preserved
                .relationships
                .iter()
                .any(|r| { r.kind == "references" && r.target == sw_id }));
        }
        let overlay = crate::synaptic_mesh::conflict::load_overlay(&conflicts_b);
        assert!(overlay
            .conflicts
            .iter()
            .any(|e| e.id == sw_id.to_string() && e.kind == ConflictKind::Preserved));
        assert_eq!(
            overlay
                .conflicts
                .iter()
                .filter(|e| e.kind == ConflictKind::Unresolved)
                .count(),
            0,
            "SupersedeWinsPreserveEdit must not register an Unresolved conflict"
        );

        // 4. RefuseTombstoneWins: Tombstoned local + incoming Active ->
        //    NoOpDuplicate, stored record stays Tombstoned, no conflict artifact.
        let tomb_id = Uuid::new_v4();
        let mut rec_tomb = mk_record(
            tomb_id,
            LifecycleState::Tombstoned,
            Uuid::new_v4(),
            serde_json::json!("tomb rule"),
        );
        rec_tomb.lifecycle.tombstoned_at = Some(Utc::now());
        let frame_tomb_1 = publish(rec_tomb).await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_tomb_1, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::Applied
        );
        let frame_tomb_2 = publish(mk_record(
            tomb_id,
            LifecycleState::Active,
            Uuid::new_v4(),
            serde_json::json!("tomb rule"),
        ))
        .await;
        assert_eq!(
            reactor_b
                .apply_inbound_frame(frame_tomb_2, 1000)
                .await
                .unwrap(),
            ReactorApplyOutcome::NoOpDuplicate
        );
        {
            let store = reactor_b
                .cognitive_records
                .lock()
                .expect("cognitive_records lock");
            let stored = store.get(&tomb_id.to_string()).expect("tomb record stored");
            assert_eq!(stored.lifecycle.state, LifecycleState::Tombstoned);
        }
        let overlay = crate::synaptic_mesh::conflict::load_overlay(&conflicts_b);
        assert_eq!(
            overlay
                .conflicts
                .iter()
                .filter(|e| e.id == tomb_id.to_string())
                .count(),
            0,
            "RefuseTombstoneWins must not write a conflict artifact"
        );
    }

    /// Deterministic 4-dim embeddings matching the test store's dimension.
    struct FixedEmbedder;

    #[async_trait::async_trait]
    impl Embedder for FixedEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.5; 4])
        }

        fn dimensions(&self) -> usize {
            4
        }
    }

    /// M1: two real LadybugStore-backed nodes over the real P2P wire. Node
    /// A publishes a CognitiveDelta and a TwinDelta across TCP; node B's
    /// reactor must persist both into its attached LadybugStore with mesh
    /// provenance, and the rows must survive closing and reopening the
    /// receiving store. A signed TaskDelta pushed across the same wire must
    /// be refused on the receiving side — task rows never travel (AGENTS.md
    /// §3b), so the transport rejects the frame and the reactor's ingress
    /// gate refuses it, leaving no row and no mirror.
    #[tokio::test]
    async fn reactor_persists_inbound_deltas_into_ladybug_store_across_reopen() {
        let psk = [0x66u8; 32];
        let tmp = tempfile::tempdir().unwrap();
        let outbox_a = Arc::new(Outbox::open(&tmp.path().join("m1-a.outbox")).unwrap());
        let outbox_b = Arc::new(Outbox::open(&tmp.path().join("m1-b.outbox")).unwrap());
        let trans_a =
            P2pMeshTransport::bind("127.0.0.1:0", "m-store".into(), 1, psk, outbox_a.clone())
                .await
                .unwrap();
        let trans_b =
            P2pMeshTransport::bind("127.0.0.1:0", "m-store".into(), 1, psk, outbox_b.clone())
                .await
                .unwrap();

        let (pkey_a, did_a, _) = generate_keypair().unwrap();
        let (pkey_b, did_b, _) = generate_keypair().unwrap();

        // Real receiving store: LadybugDB-backed VectorStore at a stable path.
        let store_path = tmp.path().join("b.ladybug");
        let store_b: Arc<dyn VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(&store_path, 4).expect("open receiving store"),
        );
        store_b.init("ns").await.unwrap();

        let reactor_a = MeshReactor::new(
            "m-store".into(),
            1,
            did_a.clone(),
            pkey_a.clone(),
            outbox_a,
            trans_a.clone(),
            Arc::new(AttentionFilter::new()),
            tmp.path().join("m1-a.conflicts"),
        );
        let reactor_b = Arc::new(MeshReactor::with_store(
            "m-store".into(),
            1,
            did_b.clone(),
            pkey_b,
            outbox_b,
            trans_b.clone(),
            Arc::new(AttentionFilter::new()),
            tmp.path().join("m1-b.conflicts"),
            store_b.clone(),
            Arc::new(FixedEmbedder),
        ));

        // B's inbound pump over the real wire.
        let mut rx_b = trans_b.subscribe().await.unwrap();
        let pump_reactor = reactor_b.clone();
        let pump = tokio::spawn(async move {
            while let Ok(frame) = rx_b.recv().await {
                let now_ms = Utc::now().timestamp_millis();
                if let Err(e) = pump_reactor.apply_inbound_frame(frame, now_ms).await {
                    eprintln!("[m1-pump] apply error: {e:?}");
                }
            }
        });

        trans_a
            .connect_peer(&trans_b.local_addr().to_string())
            .await
            .expect("dial node B over TCP");

        // 1. CognitiveDelta: mesh-eligible fact, shareable.
        let cog_id = Uuid::new_v4();
        let cog_record = MeshRecord {
            schema_version: MESH_RECORD_SCHEMA_VERSION.into(),
            id: cog_id,
            namespace: "ns".into(),
            memory_type: "fact".into(),
            lifecycle: Lifecycle {
                state: LifecycleState::Active,
                created_at: Utc::now(),
                created_by: did_a.clone(),
                superseded_by: None,
                archived_at: None,
                tombstoned_at: None,
            },
            content: serde_json::json!("mesh-persisted fact"),
            metadata: serde_json::json!({ "eligibility": "shareable" }),
            rdf: None,
            relationships: vec![],
            update_id: Uuid::new_v4(),
            bus_seq: None,
            bus_generation: None,
            applied_origins: Default::default(),
            origin_mesh_epoch: 1,
            trust: Trust::Trusted,
            signature: None,
            signer_did: Some(did_a.clone()),
            public_key: None,
            signature_scheme: None,
            patch: None,
        };
        reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::CognitiveDelta {
                    record: cog_record,
                    rdf_patch: String::new(),
                    concept_iris: vec![],
                    file_targets: vec![],
                },
            )
            .await
            .unwrap();

        // 2. TwinDelta with one changed variable.
        reactor_a
            .publish_payload(
                "ns",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "twin-m1".into(),
                    version: 3,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([("temp".into(), 21.5)]),
                },
            )
            .await
            .unwrap();

        // 3. TaskDelta never travels: sovereignty keeps task rows off the
        // mesh wire (validate_wire_envelope refuses the payload kind), so
        // push a signed TaskDelta across the same wire and prove the
        // receiving side enforces the boundary end-to-end — the transport
        // rejects it (frames_rejected) and the reactor's ingress gate
        // refuses it with ForbiddenMemoryType, leaving no row and no
        // in-memory mirror.
        let mut task_frame = MeshFrame {
            mesh_id: "m-store".into(),
            epoch: 1,
            origin_node_id: did_a.clone(),
            seq: 3,
            lamport_ts: 3,
            timestamp_ms: Utc::now().timestamp_millis(),
            namespace: "ns".into(),
            visible_to: vec![],
            kind: MeshPayloadKind::TaskDelta {
                task_id: "task-m1".into(),
                action: TaskMeshAction::Updated,
                task_json: serde_json::json!({
                    "id": "task-m1",
                    "title": "mesh task",
                    "status": "updated",
                    "assignee": "lane-c2",
                }),
                extracted_memory_ids: vec![],
            },
            signature: String::new(),
        };
        task_frame.sign_frame(&pkey_a).unwrap();
        trans_a
            .publish(&task_frame)
            .await
            .expect("wire-deliver TaskDelta to node B");

        // Bounded wait for B's transport-level rejection to land.
        let mut transport_rejected = false;
        for _ in 0..200 {
            if reactor_b.transport_status().frames_rejected >= 1 {
                transport_rejected = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            transport_rejected,
            "the transport must reject a wire-delivered TaskDelta"
        );
        let ingress = reactor_b
            .apply_inbound_frame(task_frame, Utc::now().timestamp_millis())
            .await;
        assert!(
            matches!(
                &ingress,
                Err(ReactorApplyError::Sovereignty(
                    SovereigntyGateError::ForbiddenMemoryType(t)
                )) if t == "task"
            ),
            "the reactor's ingress gate must refuse a TaskDelta: {ingress:?}"
        );
        assert!(store_b.get("ns", "task-m1").await.unwrap().is_none());
        assert!(reactor_b.get_task_state("task-m1").is_none());

        // Bounded convergence: wire delivery is concurrent, so poll the
        // receiving store until both traveling rows and the twin mirror
        // land (or fail loudly at the deadline).
        let mut converged = false;
        for _ in 0..200 {
            let cog = store_b
                .get("ns", &cog_id.to_string())
                .await
                .unwrap()
                .is_some();
            let twin = store_b
                .get("ns", "mesh-twin-twin-m1")
                .await
                .unwrap()
                .is_some();
            let twin_mirror = reactor_b
                .get_twin_state("twin-m1")
                .is_some_and(|(v, vars)| v == 3 && vars.get("temp") == Some(&21.5));
            if cog && twin && twin_mirror {
                converged = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            converged,
            "all traveling deltas must land in the receiving store"
        );

        // Row shapes: memory types, twin variables, and mesh provenance.
        let (_, cog_row) = store_b
            .get("ns", &cog_id.to_string())
            .await
            .unwrap()
            .expect("cognitive row");
        assert_eq!(cog_row.memory_type, "fact");
        assert!(
            cog_row.metadata.get("mesh").is_some_and(|m| !m.is_null()),
            "cognitive row must carry metadata.mesh provenance"
        );
        let (_, twin_row) = store_b
            .get("ns", "mesh-twin-twin-m1")
            .await
            .unwrap()
            .expect("twin row");
        assert_eq!(twin_row.memory_type, "digital_twin");
        assert_eq!(
            twin_row
                .metadata
                .pointer("/twin/variables/temp")
                .and_then(serde_json::Value::as_f64),
            Some(21.5)
        );
        assert!(twin_row.metadata.get("mesh").is_some_and(|m| !m.is_null()));

        // Durability: stop the pump, drop every handle on the receiving
        // store (reactor included), reopen at the same path — the rows must
        // survive, or the mesh mirror was never real.
        pump.abort();
        let _ = pump.await;
        drop(reactor_b);
        drop(store_b);
        let reopened: Arc<dyn VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(&store_path, 4)
                .expect("reopen receiving store"),
        );
        reopened.init("ns").await.unwrap();
        let (_, cog_row) = reopened
            .get("ns", &cog_id.to_string())
            .await
            .unwrap()
            .expect("cognitive row survives reopen");
        assert!(cog_row.metadata.get("mesh").is_some_and(|m| !m.is_null()));
        let (_, twin_row) = reopened
            .get("ns", "mesh-twin-twin-m1")
            .await
            .unwrap()
            .expect("twin row survives reopen");
        assert_eq!(
            twin_row
                .metadata
                .pointer("/twin/variables/temp")
                .and_then(serde_json::Value::as_f64),
            Some(21.5)
        );
    }
}
