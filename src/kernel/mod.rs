//! Central Agentic Kernel – Mediates between ports, workflow, and connectors.

use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::connectors::{
    source_digest_matches, DataConnector, DataConnectorRegistry, DataPointerRecord,
    DataPoolAccessMode, DataPoolSchema, DataSlicePayload, DataSliceRequest, ExternalEffectReceipt,
    ExternalEffectRequest,
};
use crate::events::ThalamicBus;
use crate::formal_kernel::{
    build_resolve_post_gate_input, build_writeback_post_gate_input, evaluate_connector_post_gate,
    evaluate_connector_pre_gate, KernelActionReceiptState, KernelConnectorOp,
    KernelConnectorPostVerdict, KernelConnectorPreGateInput, KernelConnectorPreVerdict,
};
use crate::kernel::ports::{
    ExecutivePort, KernelWorkflowTransitionVerdict, LadybugExecutivePort, LadybugMemoryPort,
    LadybugOntologyPort, MemoryPort, OntologyPort,
};
#[cfg(test)]
use crate::store::LadybugStore;
use crate::traits::VectorStore;
use crate::workflow::connector::{GitWorkflowConnector, WorkflowConnector};
use crate::workflow::machine::WorkflowStage;

/// Serializes pool write-back persistence across kernels in this process.
/// The port performs a read-merge-write of the registry row; without this
/// turn two requests that hydrated the same pool could interleave their
/// reads and erase each other's pointer updates.
static POOL_WRITEBACK_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

pub mod ports;

/// Registry of pluggable workflow connectors keyed by `connector_id`.
pub struct WorkflowRegistry {
    #[allow(dead_code)]
    workspace_root: PathBuf,
    registry: RwLock<HashMap<String, Arc<dyn WorkflowConnector>>>,
}

#[allow(dead_code)]
impl WorkflowRegistry {
    pub fn new_with_defaults(workspace_root: PathBuf) -> Self {
        let reg = WorkflowRegistry {
            workspace_root,
            registry: RwLock::new(HashMap::new()),
        };
        let git = Arc::new(GitWorkflowConnector);
        reg.registry.write().unwrap().insert("git".to_string(), git);
        reg
    }

    pub fn new() -> Self {
        WorkflowRegistry::new_with_defaults(PathBuf::from("."))
    }

    pub fn register(&self, connector: Arc<dyn WorkflowConnector>) -> Result<()> {
        let mut reg = self.registry.write().unwrap();
        let id = connector.connector_id().to_string();
        if reg.contains_key(&id) {
            return Err(anyhow::anyhow!("connector_id '{}' already registered", id));
        }
        reg.insert(id, connector);
        Ok(())
    }

    pub fn get(&self, connector_id: &str) -> Option<Arc<dyn WorkflowConnector>> {
        self.registry.read().unwrap().get(connector_id).cloned()
    }

    pub fn list_connector_ids(&self) -> Vec<String> {
        self.registry.read().unwrap().keys().cloned().collect()
    }
}

/// Central Agentic Kernel facade.
#[allow(dead_code)]
pub struct AgentKernel {
    store: Arc<dyn VectorStore>,
    memory: Arc<dyn MemoryPort>,
    executive: Arc<dyn ExecutivePort>,
    ontology: Arc<dyn OntologyPort>,
    workflows: Arc<WorkflowRegistry>,
    connectors: Arc<DataConnectorRegistry>,
    bus: Arc<ThalamicBus>,
    hydrated_pools: std::sync::Mutex<std::collections::HashSet<(String, String, String)>>,
}

#[allow(dead_code)]
impl AgentKernel {
    /// Construct kernel with default ports/registry.
    ///
    /// Accepts the serving layers' trait object (`Arc<dyn VectorStore>`).
    /// The backend is resolved privately and the kernel fails closed on any
    /// backend other than the LadybugDB concrete store.
    pub fn new(
        store: Arc<dyn VectorStore>,
        bus: Arc<ThalamicBus>,
        workspace_root: PathBuf,
    ) -> Self {
        let workflows = Arc::new(WorkflowRegistry::new_with_defaults(workspace_root.clone()));
        let memory: Arc<dyn MemoryPort> = Arc::new(LadybugMemoryPort::new(store.clone()));
        let executive: Arc<dyn ExecutivePort> = Arc::new(LadybugExecutivePort::new(store.clone()));
        let ontology: Arc<dyn OntologyPort> = Arc::new(LadybugOntologyPort::new(store.clone()));
        AgentKernel {
            store,
            memory,
            executive,
            ontology,
            workflows,
            connectors: Arc::new(DataConnectorRegistry::new_with_defaults(workspace_root)),
            bus,
            hydrated_pools: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    pub fn with_ports(
        store: Arc<dyn VectorStore>,
        bus: Arc<ThalamicBus>,
        memory: Arc<dyn MemoryPort>,
        executive: Arc<dyn ExecutivePort>,
        ontology: Arc<dyn OntologyPort>,
        workflows: Arc<WorkflowRegistry>,
        connectors: Arc<DataConnectorRegistry>,
    ) -> Self {
        AgentKernel {
            store,
            memory,
            executive,
            ontology,
            workflows,
            connectors,
            bus,
            hydrated_pools: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Return the concrete LadybugStore behind the trait object; fail closed on mismatch.
    fn ladybug_store(&self) -> &crate::store::ladybug::LadybugStore {
        crate::traits::VectorStore::as_any(self.store.as_ref())
            .downcast_ref::<crate::store::ladybug::LadybugStore>()
            .expect("kinetic kernel requires the LadybugDB store backend")
    }

    /// Current epoch seconds for dispatcher-level `now_secs` defaults, keeping
    /// CLI/MCP/HTTP parity: a pre-epoch system clock maps to 0 and the pre-gate
    /// then fails closed on the resulting future-clock-skew denial.
    fn current_epoch_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    pub fn memory(&self) -> &Arc<dyn MemoryPort> {
        &self.memory
    }

    pub fn executive(&self) -> &Arc<dyn ExecutivePort> {
        &self.executive
    }

    pub fn ontology(&self) -> &Arc<dyn OntologyPort> {
        &self.ontology
    }

    pub fn workflows(&self) -> &Arc<WorkflowRegistry> {
        &self.workflows
    }

    pub fn connectors(&self) -> &Arc<DataConnectorRegistry> {
        &self.connectors
    }

    pub fn bus(&self) -> &Arc<ThalamicBus> {
        &self.bus
    }

    /// Register or update a data pool schema (and optional initial in-memory
    /// records) under the kernel's ReBAC + pre-gate enforcement, persisting the
    /// definition via `MemoryPort` so subsequent kernel instances hydrate it.
    pub async fn register_pool(
        &self,
        namespace: &str,
        schema: &DataPoolSchema,
        records: Option<&HashMap<String, Vec<Value>>>,
        principal: Option<&str>,
    ) -> Result<DataPoolSchema> {
        let connector_opt = self.connectors.get(&schema.connector_id);
        let rebac_allowed =
            crate::rebac::can_write_namespace(self.ladybug_store(), namespace, principal);
        let verdict = evaluate_connector_pre_gate(KernelConnectorPreGateInput {
            connector_registered: connector_opt.is_some(),
            rebac_allowed,
            op: KernelConnectorOp::RegisterPointer,
            pool_writable: schema.access_mode == DataPoolAccessMode::ReadWrite,
            receipt_state: KernelActionReceiptState::NotRequired,
            requested_rows: 0,
            max_slice_rows: schema.max_slice_rows,
            requested_bytes: 0,
            max_slice_bytes: schema.max_slice_bytes,
            clock_skew_future: false,
            age_secs: 0,
            max_staleness_secs: 0,
        });
        if verdict != KernelConnectorPreVerdict::AllowPreRegister {
            anyhow::bail!("Pre-gate denied pool registration: {:?}", verdict);
        }
        if schema.pool_id.trim().is_empty() {
            anyhow::bail!("pool_id must not be empty");
        }
        if schema.max_slice_rows == 0 || schema.max_slice_bytes == 0 {
            anyhow::bail!("max_slice_rows and max_slice_bytes must be positive");
        }
        let connector = connector_opt.expect("connector present after pre-gate check");
        let scoped_pool_id = Self::scoped_connector_pool_id(namespace, &schema.pool_id);
        let mut connector_schema = schema.clone();
        connector_schema.pool_id = scoped_pool_id.clone();
        let mut registered = connector.register_pool(connector_schema).await?;
        registered.pool_id = schema.pool_id.clone();
        if let Some(recs) = records {
            for (uri, values) in recs {
                connector
                    .seed_records(&scoped_pool_id, uri, values.clone())
                    .await?;
            }
            self.hydrated_pools.lock().unwrap().insert((
                namespace.to_string(),
                registered.connector_id.clone(),
                registered.pool_id.clone(),
            ));
        }
        // Schema updates and write-back persistence share one turn, so a
        // read-only change cannot interleave with a stale write-back commit.
        let _persist = POOL_WRITEBACK_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        self.memory
            .register_data_pool(namespace, &registered, records, principal)
            .await
    }

    fn scoped_connector_pool_id(namespace: &str, pool_id: &str) -> String {
        format!("__ns_pool__:{}:{}:{}", namespace.len(), namespace, pool_id)
    }

    /// Durable retry key: exact values, digest-free, so a source-digest
    /// collision (#351) cannot collapse two effects onto one entry. The
    /// pointer URI comes from the trusted pointer record, never the caller.
    fn effect_dedup_key(req: &ExternalEffectRequest, pointer_uri: &str) -> String {
        serde_json::json!([req.action_receipt_id, pointer_uri, req.idempotency_key]).to_string()
    }

    async fn describe_pool_with_hydration(
        &self,
        namespace: &str,
        connector: &Arc<dyn DataConnector>,
        pool_id: &str,
    ) -> Result<(DataPoolSchema, String)> {
        let persisted = self
            .memory
            .list_data_pools(namespace, Some(connector.connector_id()), None)
            .await?;
        let mut matched: Option<(DataPoolSchema, String)> = None;
        for (schema, records) in persisted {
            let scoped_id = Self::scoped_connector_pool_id(namespace, &schema.pool_id);
            let key = (
                namespace.to_string(),
                schema.connector_id.clone(),
                schema.pool_id.clone(),
            );
            // Claim the pool BEFORE any await: checking membership first and
            // inserting only after the async hydration lets two concurrent
            // calls both pass the check and double-apply seeds or receipts.
            // `insert` returns false when an earlier call already hydrated.
            let claimed = self
                .hydrated_pools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key.clone());
            if claimed {
                let hydration: anyhow::Result<String> = async {
                    let effective_pool_id = if connector.supports_pool_registration() {
                        let mut connector_schema = schema.clone();
                        connector_schema.pool_id = scoped_id.clone();
                        connector.register_pool(connector_schema).await?;
                        scoped_id.clone()
                    } else {
                        schema.pool_id.clone()
                    };
                    if let Some(recs) = records {
                        for (uri, values) in recs {
                            connector
                                .seed_records(&effective_pool_id, &uri, values)
                                .await?;
                        }
                    }
                    // Review 14c61663#r4650345073: retries through a fresh kernel
                    // must see the persisted receipts, not re-apply the effect.
                    // Review 0fce913e#r4650457720: a receipt-load or hydration failure
                    // must fail the request, not silently hydrate without receipts
                    // and let a retry duplicate the effect.
                    let receipts = self.memory.pool_idempotency(namespace, &schema).await?;
                    if !receipts.is_empty() {
                        connector
                            .hydrate_idempotency(&effective_pool_id, &receipts)
                            .await?;
                    }
                    Ok(effective_pool_id)
                }
                .await;
                match hydration {
                    Ok(effective_pool_id) => {
                        if schema.pool_id == pool_id {
                            matched = Some((schema, effective_pool_id));
                        }
                    }
                    Err(err) => {
                        // Roll the claim back so a later attempt retries the
                        // hydration instead of finding a dry pool "done".
                        self.hydrated_pools
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&key);
                        if schema.pool_id != pool_id {
                            tracing::warn!(
                                namespace = %namespace,
                                connector_id = %schema.connector_id,
                                pool_id = %schema.pool_id,
                                error = %err,
                                "describe_pool_with_hydration: skipping unrelated persisted pool that failed hydration"
                            );
                            continue;
                        }
                        return Err(err);
                    }
                }
            } else if schema.pool_id == pool_id {
                // Already hydrated through this kernel: reuse the pool id
                // the earlier registration produced.
                let effective_pool_id = if connector.supports_pool_registration() {
                    scoped_id
                } else {
                    schema.pool_id.clone()
                };
                matched = Some((schema, effective_pool_id));
            }
        }
        if let Some((schema, scoped_id)) = matched {
            return Ok((schema, scoped_id));
        }
        let schema = connector.describe_pool(pool_id).await?;
        Ok((schema, pool_id.to_string()))
    }

    /// Pre-gate helper for `RegisterPointer`.
    async fn evaluate_register_pre_gate(
        &self,
        namespace: &str,
        record: &DataPointerRecord,
        principal: Option<&str>,
    ) -> Result<KernelConnectorPreVerdict> {
        let connector_registered = self.connectors.get(&record.connector_id).is_some();
        let rebac_allowed =
            crate::rebac::can_write_namespace(self.ladybug_store(), namespace, principal);
        Ok(evaluate_connector_pre_gate(KernelConnectorPreGateInput {
            connector_registered,
            rebac_allowed,
            op: KernelConnectorOp::RegisterPointer,
            pool_writable: false,
            receipt_state: KernelActionReceiptState::NotRequired,
            requested_rows: 0,
            max_slice_rows: 0,
            requested_bytes: 0,
            max_slice_bytes: 0,
            clock_skew_future: false,
            age_secs: 0,
            max_staleness_secs: 0,
        }))
    }

    /// Register an external data pointer under the kernel’s ReBAC + pre-gate
    /// enforcement.
    pub async fn register_pointer(
        &self,
        namespace: &str,
        record: &DataPointerRecord,
        principal: Option<&str>,
    ) -> Result<DataPointerRecord> {
        let verdict = self
            .evaluate_register_pre_gate(namespace, record, principal)
            .await?;
        if verdict != KernelConnectorPreVerdict::AllowPreRegister {
            anyhow::bail!("Pre-gate denied pointer registration: {:?}", verdict);
        }
        self.memory
            .register_data_pointer(namespace, record, principal)
            .await
    }

    /// Resolve a bounded slice from a trusted pointer.
    pub async fn resolve_pointer(
        &self,
        namespace: &str,
        req: &DataSliceRequest,
        now_secs: u64,
        principal: Option<&str>,
    ) -> Result<DataSlicePayload> {
        let pointer = self
            .memory
            .get_data_pointer(namespace, &req.pointer_id, None)
            .await?
            .ok_or_else(|| anyhow::anyhow!("pointer_id '{}' not found", req.pointer_id))?;
        let connector_opt = self.connectors.get(&pointer.connector_id);
        let rebac_allowed = self
            .memory
            .get_data_pointer(namespace, &req.pointer_id, principal)
            .await?
            .is_some();
        // Fail closed on unregistered connector or ReBAC denial BEFORE any
        // connector I/O (not even describe_pool runs in that case).
        if connector_opt.is_none() || !rebac_allowed {
            let pre_verdict = evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: connector_opt.is_some(),
                rebac_allowed,
                op: KernelConnectorOp::ResolveSlice,
                pool_writable: false,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: req.limit,
                max_slice_rows: 0,
                requested_bytes: req.max_bytes,
                max_slice_bytes: 0,
                clock_skew_future: now_secs < pointer.captured_at_secs,
                age_secs: now_secs.saturating_sub(pointer.captured_at_secs),
                max_staleness_secs: pointer.max_staleness_secs,
            });
            anyhow::bail!("Pre-gate denied slice resolution: {:?}", pre_verdict);
        }
        let connector = connector_opt.expect("connector present after early-gate check");
        let (schema, connector_pool_id) = self
            .describe_pool_with_hydration(namespace, &connector, &pointer.pool_id)
            .await?;
        let pre_input = KernelConnectorPreGateInput {
            connector_registered: true,
            rebac_allowed,
            op: KernelConnectorOp::ResolveSlice,
            pool_writable: schema.access_mode == DataPoolAccessMode::ReadWrite,
            receipt_state: KernelActionReceiptState::NotRequired,
            requested_rows: req.limit,
            max_slice_rows: schema.max_slice_rows,
            requested_bytes: req.max_bytes,
            max_slice_bytes: schema.max_slice_bytes,
            clock_skew_future: now_secs < pointer.captured_at_secs,
            age_secs: now_secs.saturating_sub(pointer.captured_at_secs),
            max_staleness_secs: pointer.max_staleness_secs,
        };
        let pre_verdict = evaluate_connector_pre_gate(pre_input);
        if pre_verdict != KernelConnectorPreVerdict::AllowPreResolve {
            anyhow::bail!("Pre-gate denied slice resolution: {:?}", pre_verdict);
        }
        let mut slice = connector
            .resolve_slice(
                &connector_pool_id,
                &pointer.pointer_uri,
                req.offset,
                req.limit,
                req.max_bytes,
            )
            .await?;
        slice.pointer_id = pointer.pointer_id.clone();
        slice.pool_id = pointer.pool_id.clone();
        let source_digest_matches = match &pointer.expected_source_sha256 {
            // #351 changed the digest encoding to per-record length prefixes;
            // a pointer captured before that change still carries the legacy
            // digest, so validate against both encodings of the same records.
            Some(expected) => source_digest_matches(expected, &slice.records),
            None => true,
        };
        let post_verdict = evaluate_connector_post_gate(build_resolve_post_gate_input(
            slice.records.len(),
            req.limit,
            schema.max_slice_rows,
            slice.payload_bytes,
            req.max_bytes,
            schema.max_slice_bytes,
            source_digest_matches,
        ));
        if post_verdict != KernelConnectorPostVerdict::AllowPostOutput {
            anyhow::bail!("Post-gate denied slice resolution: {:?}", post_verdict);
        }
        Ok(slice)
    }

    /// Apply an external write-back guarded by receipt + CAS + pre/post gates.
    pub async fn apply_external_effect(
        &self,
        namespace: &str,
        req: &ExternalEffectRequest,
        now_secs: u64,
        principal: Option<&str>,
    ) -> Result<ExternalEffectReceipt> {
        let pointer = self
            .memory
            .get_data_pointer(namespace, &req.pointer_id, None)
            .await?
            .ok_or_else(|| anyhow::anyhow!("pointer_id '{}' not found", req.pointer_id))?;
        let connector_opt = self.connectors.get(&pointer.connector_id);
        let rebac_allowed =
            crate::rebac::can_write_namespace(self.ladybug_store(), namespace, principal);
        // Fail closed on unregistered connector or ReBAC denial BEFORE any
        // connector I/O (not even describe_pool runs in that case).
        if connector_opt.is_none() || !rebac_allowed {
            let pre_verdict = evaluate_connector_pre_gate(KernelConnectorPreGateInput {
                connector_registered: connector_opt.is_some(),
                rebac_allowed,
                op: KernelConnectorOp::ApplyWriteBack,
                pool_writable: false,
                receipt_state: KernelActionReceiptState::NotRequired,
                requested_rows: 0,
                max_slice_rows: 0,
                requested_bytes: 0,
                max_slice_bytes: 0,
                clock_skew_future: now_secs < pointer.captured_at_secs,
                age_secs: now_secs.saturating_sub(pointer.captured_at_secs),
                max_staleness_secs: pointer.max_staleness_secs,
            });
            anyhow::bail!("Pre-gate denied write-back: {:?}", pre_verdict);
        }
        let receipt_state = self
            .ontology
            .verify_active_action_receipt(
                namespace,
                &req.action_receipt_id,
                &pointer.pointer_id,
                &pointer.pool_id,
            )
            .await?;
        let connector = connector_opt.expect("connector present after early-gate check");
        let (schema, connector_pool_id) = self
            .describe_pool_with_hydration(namespace, &connector, &pointer.pool_id)
            .await?;
        let pre_input = KernelConnectorPreGateInput {
            connector_registered: true,
            rebac_allowed,
            op: KernelConnectorOp::ApplyWriteBack,
            pool_writable: schema.access_mode == DataPoolAccessMode::ReadWrite,
            receipt_state,
            requested_rows: 0,
            max_slice_rows: schema.max_slice_rows,
            requested_bytes: 0,
            max_slice_bytes: schema.max_slice_bytes,
            clock_skew_future: now_secs < pointer.captured_at_secs,
            age_secs: now_secs.saturating_sub(pointer.captured_at_secs),
            max_staleness_secs: pointer.max_staleness_secs,
        };
        let pre_verdict = evaluate_connector_pre_gate(pre_input);
        if pre_verdict != KernelConnectorPreVerdict::AllowPreWriteBack {
            anyhow::bail!("Pre-gate denied write-back: {:?}", pre_verdict);
        }
        // #350: one (receipt, pointer, idempotency key) triple names one
        // logical effect. The durable receipt row and the apply/persist
        // sequence share this turn, so a retry through a fresh kernel observes
        // the applied result instead of repeating it.
        let _persist = POOL_WRITEBACK_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let dedup_key = Self::effect_dedup_key(req, &pointer.pointer_uri);
        if let Some(stored) = self
            .memory
            .pool_effect_receipt(namespace, &schema, &dedup_key)
            .await?
        {
            let mut replay = stored;
            replay.pointer_id = pointer.pointer_id.clone();
            replay.pool_id = pointer.pool_id.clone();
            return Ok(replay);
        }
        let mut guarded_req = req.clone();
        if let Some(pointer_expected) = &pointer.expected_source_sha256 {
            if guarded_req
                .expected_source_sha256
                .as_ref()
                .is_some_and(|request_expected| request_expected != pointer_expected)
            {
                anyhow::bail!("Pre-gate denied write-back: DenyCasConflict");
            }
            guarded_req.expected_source_sha256 = Some(pointer_expected.clone());
        }
        let mut receipt = connector
            .apply_external_effect(&connector_pool_id, &pointer.pointer_uri, &guarded_req)
            .await?;
        let pointer_source_digest_matches = match &pointer.expected_source_sha256 {
            Some(expected) => {
                expected == &receipt.prior_source_sha256
                    || expected == &receipt.prior_source_sha256_legacy
            }
            None => true,
        };
        let request_cas_expected_matches = match &req.expected_source_sha256 {
            Some(expected) => {
                expected == &receipt.prior_source_sha256
                    || expected == &receipt.prior_source_sha256_legacy
            }
            None => true,
        };
        let post_verdict = evaluate_connector_post_gate(build_writeback_post_gate_input(
            schema.max_slice_rows,
            schema.max_slice_bytes,
            pointer_source_digest_matches,
            request_cas_expected_matches,
        ));
        if post_verdict != KernelConnectorPostVerdict::AllowPostOutput {
            anyhow::bail!("Post-gate denied write-back: {:?}", post_verdict);
        }
        // #331: a success receipt must describe state a later request can
        // observe. Connectors whose records live only in memory snapshot the
        // written pointer plus their receipts here, and the kernel merges
        // that delta into the registry row the next request hydrates from.
        // Connectors that already persist (json_file) return None and are
        // left alone.
        let snapshot = connector
            .snapshot_write_back(&connector_pool_id, &pointer.pointer_uri)
            .await?;
        if let Some(snapshot) = &snapshot {
            if let Err(e) = self
                .memory
                .register_pool_writeback(
                    namespace,
                    &schema,
                    &pointer.pointer_uri,
                    snapshot,
                    principal,
                )
                .await
            {
                // Review 700fdbe0#r4650486569: the effect mutated this
                // kernel's connector, but it is not durable. Restore the
                // pre-effect state so a reused kernel cannot leak the
                // rejected write or replay its receipt.
                let _ = connector
                    .rollback_write_back(
                        &connector_pool_id,
                        &pointer.pointer_uri,
                        &snapshot.prior_records,
                        &snapshot.idempotency,
                    )
                    .await;
                return Err(e);
            }
        }
        // #350: the retry key is durable even for connectors that persist
        // their own records, so the next kernel can answer the same triple
        // without connector I/O. A failure here fails the request: a success
        // receipt for a retry that could duplicate would be a lie.
        self.memory
            .register_pool_effect_receipt(namespace, &schema, &dedup_key, &receipt, principal)
            .await?;
        receipt.pointer_id = pointer.pointer_id.clone();
        receipt.pool_id = pointer.pool_id.clone();
        Ok(receipt)
    }

    /// Execute a connector command dispatching on `args["operation"]`.
    /// Supported operations: list_connectors, describe_pool, register_pool,
    /// upsert_pool, list_pools, register_pointer, list_pointers,
    /// resolve_pointer, apply_effect, mediate.
    pub async fn execute_connector_command(
        &self,
        namespace: &str,
        args: &serde_json::Value,
        principal: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        let operation = args
            .get("operation")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("missing 'operation' in args"))?;
        match operation {
            "list_connectors" => Ok(serde_json::json!(self.connectors().list_connector_ids())),
            "describe_pool" => {
                let pool_id = args
                    .get("pool_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing 'pool_id' in args"))?;
                let connector_id = args
                    .get("connector_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing 'connector_id' in args"))?;
                let connector = self
                    .connectors()
                    .get(connector_id)
                    .ok_or_else(|| anyhow::anyhow!("connector '{}' not found", connector_id))?;
                let (schema, _) = self
                    .describe_pool_with_hydration(namespace, &connector, pool_id)
                    .await?;
                Ok(serde_json::to_value(&schema)?)
            }
            "register_pool" | "upsert_pool" => {
                let schema: DataPoolSchema = if let Some(s) = args.get("schema") {
                    serde_json::from_value(s.clone())
                        .map_err(|e| anyhow::anyhow!("invalid 'schema' in args: {e}"))?
                } else {
                    serde_json::from_value(args.clone())
                        .map_err(|e| anyhow::anyhow!("missing or invalid 'schema' in args: {e}"))?
                };
                let records: Option<HashMap<String, Vec<Value>>> = args
                    .get("records")
                    .map(|v| {
                        serde_json::from_value(v.clone())
                            .map_err(|e| anyhow::anyhow!("invalid 'records' in args: {e}"))
                    })
                    .transpose()?;
                let result = self
                    .register_pool(namespace, &schema, records.as_ref(), principal)
                    .await?;
                Ok(serde_json::to_value(&result)?)
            }
            "list_pools" => {
                let connector_id = args.get("connector_id").and_then(|v| v.as_str());
                let persisted = self
                    .memory
                    .list_data_pools(namespace, connector_id, principal)
                    .await?;
                let schemas: Vec<DataPoolSchema> = persisted.into_iter().map(|(s, _)| s).collect();
                Ok(serde_json::to_value(&schemas)?)
            }
            "register_pointer" => {
                let record: DataPointerRecord = args
                    .get("record")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .ok_or_else(|| anyhow::anyhow!("missing or invalid 'record' in args"))?;
                let result = self.register_pointer(namespace, &record, principal).await?;
                Ok(serde_json::to_value(&result)?)
            }
            "list_pointers" => {
                let pointers = self
                    .memory
                    .list_data_pointers(namespace, None, principal)
                    .await?;
                Ok(serde_json::json!(pointers))
            }
            "resolve_pointer" => {
                let req: DataSliceRequest = args
                    .get("req")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .ok_or_else(|| anyhow::anyhow!("missing or invalid 'req' in args"))?;
                let now_secs = args
                    .get("now_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_else(Self::current_epoch_secs);
                let result = self
                    .resolve_pointer(namespace, &req, now_secs, principal)
                    .await?;
                Ok(serde_json::to_value(&result)?)
            }
            "apply_effect" => {
                let req: ExternalEffectRequest = args
                    .get("req")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .ok_or_else(|| anyhow::anyhow!("missing or invalid 'req' in args"))?;
                let now_secs = args
                    .get("now_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_else(Self::current_epoch_secs);
                let result = self
                    .apply_external_effect(namespace, &req, now_secs, principal)
                    .await?;
                Ok(serde_json::to_value(&result)?)
            }
            "mediate" => {
                let from_stage: WorkflowStage =
                    match args.get("from_stage").and_then(|v| v.as_str()) {
                        Some(s) => match s.to_lowercase().as_str() {
                            "unpreflighted" => WorkflowStage::Unpreflighted,
                            "contextloaded" => WorkflowStage::ContextLoaded,
                            "claimed" => WorkflowStage::Claimed,
                            "mutating" => WorkflowStage::Mutating,
                            "breathrequired" => WorkflowStage::BreathRequired,
                            "precheckpoint" => WorkflowStage::PreCheckpoint,
                            "prepublish" => WorkflowStage::PrePublish,
                            "completed" => WorkflowStage::Completed,
                            _ => anyhow::bail!("invalid 'from_stage' value: {}", s),
                        },
                        None => anyhow::bail!("missing 'from_stage' in args"),
                    };
                let to_stage: WorkflowStage = match args.get("to_stage").and_then(|v| v.as_str()) {
                    Some(s) => match s.to_lowercase().as_str() {
                        "unpreflighted" => WorkflowStage::Unpreflighted,
                        "contextloaded" => WorkflowStage::ContextLoaded,
                        "claimed" => WorkflowStage::Claimed,
                        "mutating" => WorkflowStage::Mutating,
                        "breathrequired" => WorkflowStage::BreathRequired,
                        "precheckpoint" => WorkflowStage::PreCheckpoint,
                        "prepublish" => WorkflowStage::PrePublish,
                        "completed" => WorkflowStage::Completed,
                        _ => anyhow::bail!("invalid 'to_stage' value: {}", s),
                    },
                    None => anyhow::bail!("missing 'to_stage' in args"),
                };
                let gate_passed = args
                    .get("gate_passed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let slice_req: DataSliceRequest = args
                    .get("slice_req")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .ok_or_else(|| anyhow::anyhow!("missing or invalid 'slice_req' in args"))?;
                let now_secs = args
                    .get("now_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_else(Self::current_epoch_secs);
                let (_, slice) = self
                    .mediate_workflow_data(
                        namespace,
                        from_stage,
                        to_stage,
                        gate_passed,
                        &slice_req,
                        now_secs,
                        principal,
                    )
                    .await?;
                Ok(serde_json::to_value(&slice)?)
            }
            _ => anyhow::bail!("unknown connector operation: {}", operation),
        }
    }

    /// End-to-end: workflow gate -> data slice resolution.
    #[allow(clippy::too_many_arguments)]
    pub async fn mediate_workflow_data(
        &self,
        namespace: &str,
        from_stage: WorkflowStage,
        to_stage: WorkflowStage,
        gate_passed: bool,
        slice_req: &DataSliceRequest,
        now_secs: u64,
        principal: Option<&str>,
    ) -> Result<(WorkflowStage, DataSlicePayload)> {
        let verdict = self
            .executive
            .evaluate_workflow_transition(from_stage, to_stage, gate_passed)
            .await; // returns KernelWorkflowTransitionVerdict, not Result
        if verdict != KernelWorkflowTransitionVerdict::AllowTransition {
            anyhow::bail!("Workflow transition denied: {:?}", verdict);
        }
        let slice = self
            .resolve_pointer(namespace, slice_req, now_secs, principal)
            .await?;
        Ok((to_stage, slice))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::{DataConnector, DataPoolSchema, JsonFilePoolConnector};
    use crate::traits::{MemoryPayload, OntologyStore, VectorStore};
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A configurable spy connector that records every `resolve_slice` /
    /// `apply_external_effect` invocation so the pre-gate can be proven to
    /// perform zero connector I/O on denial paths.
    struct SpyConnector {
        connector_id: String,
        pool_id: String,
        access_mode: DataPoolAccessMode,
        max_slice_rows: u32,
        max_slice_bytes: u32,
        records: Vec<serde_json::Value>,
        bad_source_digest: bool,
        prior_source_sha256_legacy: String,
        inflate_rows: bool,
        inflate_bytes: bool,
        resolve_calls: AtomicUsize,
        apply_calls: AtomicUsize,
    }

    impl SpyConnector {
        fn new(id: &str, access_mode: DataPoolAccessMode, max_rows: u32, max_bytes: u32) -> Self {
            SpyConnector {
                connector_id: id.to_string(),
                pool_id: "pool1".to_string(),
                access_mode,
                max_slice_rows: max_rows,
                max_slice_bytes: max_bytes,
                records: vec![json!({"v": 1})],
                bad_source_digest: false,
                prior_source_sha256_legacy: String::new(),
                inflate_rows: false,
                inflate_bytes: false,
                resolve_calls: AtomicUsize::new(0),
                apply_calls: AtomicUsize::new(0),
            }
        }

        fn schema(&self) -> DataPoolSchema {
            DataPoolSchema {
                connector_id: self.connector_id.clone(),
                pool_id: self.pool_id.clone(),
                access_mode: self.access_mode,
                entity_types: vec![],
                max_slice_rows: self.max_slice_rows,
                max_slice_bytes: self.max_slice_bytes,
                description: "spy".to_string(),
            }
        }
    }

    #[async_trait]
    impl DataConnector for SpyConnector {
        fn connector_id(&self) -> &str {
            &self.connector_id
        }

        async fn describe_pool(&self, _pool_id: &str) -> Result<DataPoolSchema> {
            Ok(self.schema())
        }

        async fn resolve_slice(
            &self,
            _pool_id: &str,
            pointer_uri: &str,
            offset: u32,
            limit: u32,
            _max_bytes: u32,
        ) -> Result<DataSlicePayload> {
            self.resolve_calls.fetch_add(1, Ordering::SeqCst);
            let rows = if self.inflate_rows {
                (0..(self.max_slice_rows + 5) as usize)
                    .map(|i| json!({"i": i}))
                    .collect::<Vec<_>>()
            } else {
                let start = offset as usize;
                let end = (offset + limit) as usize;
                if start >= self.records.len() {
                    Vec::new()
                } else {
                    self.records[start..std::cmp::min(end, self.records.len())].to_vec()
                }
            };
            let payload_bytes = if self.inflate_bytes {
                self.max_slice_bytes + 4096
            } else {
                serde_json::to_vec(&rows)
                    .map(|v| v.len() as u32)
                    .unwrap_or(0)
            };
            let source_sha = if self.bad_source_digest {
                "bad-source-digest".to_string()
            } else {
                "good-source-digest".to_string()
            };
            Ok(DataSlicePayload {
                pointer_id: "unset".to_string(),
                connector_id: self.connector_id.clone(),
                pool_id: self.pool_id.clone(),
                pointer_uri: pointer_uri.to_string(),
                records: rows,
                payload_bytes,
                source_sha256: source_sha,
                slice_sha256: "slice-sha".to_string(),
                observed_at_secs: 0,
            })
        }

        async fn apply_external_effect(
            &self,
            _pool_id: &str,
            _pointer_uri: &str,
            req: &ExternalEffectRequest,
        ) -> Result<ExternalEffectReceipt> {
            self.apply_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ExternalEffectReceipt {
                pointer_id: req.pointer_id.clone(),
                connector_id: self.connector_id.clone(),
                pool_id: self.pool_id.clone(),
                operation: req.operation.clone(),
                idempotency_key: req.idempotency_key.clone(),
                applied: true,
                prior_source_sha256: "prior".to_string(),
                prior_source_sha256_legacy: self.prior_source_sha256_legacy.clone(),
                new_source_sha256: "new-source-digest".to_string(),
                details: "applied".to_string(),
            })
        }
    }

    fn build_kernel(
        connector: Arc<dyn DataConnector>,
    ) -> (AgentKernel, Arc<LadybugStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::new(dir.path().join("db"), 4).expect("store init"));
        let bus = Arc::new(ThalamicBus::new(64));
        let connectors = Arc::new(DataConnectorRegistry::new());
        connectors.register(connector).expect("register connector");
        let kernel = AgentKernel::with_ports(
            store.clone(),
            bus,
            Arc::new(LadybugMemoryPort::new(store.clone())),
            Arc::new(LadybugExecutivePort::new(store.clone())),
            Arc::new(LadybugOntologyPort::new(store.clone())),
            Arc::new(WorkflowRegistry::new()),
            connectors,
        );
        (kernel, store, dir)
    }

    fn pointer_record(
        pointer_id: &str,
        connector: &str,
        captured_at: u64,
        max_staleness: u64,
    ) -> DataPointerRecord {
        DataPointerRecord {
            pointer_id: pointer_id.to_string(),
            connector_id: connector.to_string(),
            pool_id: "pool1".to_string(),
            pointer_uri: "uri1".to_string(),
            entity_type: "item".to_string(),
            expected_source_sha256: None,
            captured_at_secs: captured_at,
            max_staleness_secs: max_staleness,
        }
    }

    fn slice_request(pointer_id: &str, limit: u32, max_bytes: u32) -> DataSliceRequest {
        DataSliceRequest {
            pointer_id: pointer_id.to_string(),
            offset: 0,
            limit,
            max_bytes,
        }
    }

    fn writeback_request(pointer_id: &str, receipt_id: &str) -> ExternalEffectRequest {
        ExternalEffectRequest {
            pointer_id: pointer_id.to_string(),
            operation: "append".to_string(),
            payload: json!({"v": 2}),
            action_receipt_id: receipt_id.to_string(),
            expected_source_sha256: None,
            idempotency_key: format!("idem-{}", receipt_id),
        }
    }

    async fn seed_pointer(
        store: &LadybugStore,
        namespace: &str,
        record: &DataPointerRecord,
        owner: &str,
        visible_to: Option<Vec<&str>>,
    ) {
        let mut metadata = json!({
            "eligibility": "private",
            "pointer": serde_json::to_value(record).unwrap(),
            "source": {"kind": "data_connector", "ref": record.pointer_uri}
        });
        if let Some(vt) = visible_to {
            metadata["visible_to"] = serde_json::to_value(vt).unwrap();
        }
        let payload = MemoryPayload {
            content: format!("data pointer {}", record.pointer_id),
            user_id: owner.to_string(),
            memory_type: "data_pointer".to_string(),
            agent_name: None,
            location: record.pointer_uri.clone(),
            location_lines: String::new(),
            metadata,
        };
        store
            .put_scoped_memory(namespace, &record.pointer_id, &payload)
            .await
            .expect("seed pointer");
    }

    async fn seed_receipt(
        store: &LadybugStore,
        namespace: &str,
        receipt_id: &str,
        pointer_id: &str,
        pool_id: &str,
        reverted: bool,
    ) {
        seed_receipt_with_binding(
            store, namespace, receipt_id, pointer_id, pool_id, reverted, true,
        )
        .await;
    }

    /// Mirrors a receipt written before the target was stamped: the same
    /// reserved parameter pair is nested in the receipt, no explicit fields.
    async fn seed_in_flight_receipt(
        store: &LadybugStore,
        namespace: &str,
        receipt_id: &str,
        pointer_id: &str,
        pool_id: &str,
    ) {
        seed_receipt_with_binding(
            store, namespace, receipt_id, pointer_id, pool_id, false, false,
        )
        .await;
    }

    /// Reproduces the production writer's metadata shape
    /// (`src/rdf/action.rs`): the receipt is nested under
    /// `metadata.action_receipt`, never at the top level.
    async fn seed_receipt_with_binding(
        store: &LadybugStore,
        namespace: &str,
        receipt_id: &str,
        pointer_id: &str,
        pool_id: &str,
        reverted: bool,
        stamped: bool,
    ) {
        let mut receipt = json!({
            "receipt_id": receipt_id,
            "action_slug": "connector-write-back",
            "principal": "alice",
            "executed_at": 1000,
            "params": {"pointer_id": pointer_id, "pool_id": pool_id},
            "superseded_pairs": [],
            "created_ids": [],
            "twin_deltas": [],
            "edge_deltas": [],
            "row_deltas": [],
            "task_deltas": [],
            "reverted_at": null,
            "reverted_by_receipt_id": null,
            "reverts_receipt_id": null,
            "forced_by": null,
            "forced_at": null
        });
        if stamped {
            receipt["target_pointer_id"] = json!(pointer_id);
            receipt["target_pool_id"] = json!(pool_id);
        }
        let mut metadata = json!({
            "eligibility": "private",
            "valid_from": 1000,
            "action_receipt": receipt
        });
        if reverted {
            // The production revert writer retires the row with `valid_to`.
            metadata["valid_to"] = json!(1001);
        }
        let payload = MemoryPayload {
            content: "receipt".to_string(),
            user_id: "alice".to_string(),
            memory_type: "action_receipt".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .put_scoped_memory(namespace, receipt_id, &payload)
            .await
            .expect("seed receipt");
    }

    /// #352: the receipt shape the production writer emits must authorize its
    /// own target, and the same shape bound elsewhere must still deny before
    /// connector I/O.
    #[tokio::test]
    async fn production_receipt_binds_its_write_back_target() {
        let ns = "ns352";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(ns, &pointer_record("ptr_bound", "spy", 1000, 100), Some(ns))
            .await
            .expect("register");
        seed_receipt(&store, ns, "rcpt_bound", "ptr_bound", "pool1", false).await;

        let receipt = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_bound", "rcpt_bound"),
                1000,
                Some(ns),
            )
            .await
            .expect("a production-shaped receipt must authorize its target");
        assert!(receipt.applied);
        assert_eq!(spy.apply_calls.load(Ordering::SeqCst), 1);

        seed_receipt(
            &store,
            ns,
            "rcpt_elsewhere",
            "some_other_pointer",
            "other_pool",
            false,
        )
        .await;
        let err = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_bound", "rcpt_elsewhere"),
                1000,
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(
            spy.apply_calls.load(Ordering::SeqCst),
            1,
            "a wrong-target receipt must deny before connector I/O"
        );
    }

    /// #352: receipts already written before the stamp existed remain usable
    /// through the reserved parameter pair nested in the same payload.
    #[tokio::test]
    async fn in_flight_receipt_binds_via_nested_params() {
        let ns = "ns352_inflight";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(
                ns,
                &pointer_record("ptr_inflight", "spy", 1000, 100),
                Some(ns),
            )
            .await
            .expect("register");
        seed_in_flight_receipt(&store, ns, "rcpt_inflight", "ptr_inflight", "pool1").await;

        let receipt = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_inflight", "rcpt_inflight"),
                1000,
                Some(ns),
            )
            .await
            .expect("an in-flight receipt must bind through nested params");
        assert!(receipt.applied);
        assert_eq!(spy.apply_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pre_gate_deny_performs_zero_connector_io() {
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let spy_ro = Arc::new(SpyConnector::new(
            "spy_ro",
            DataPoolAccessMode::ReadOnly,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        // Register the read-only spy so its write-back can be exercised.
        kernel
            .connectors()
            .register(spy_ro.clone())
            .expect("register ro spy");
        let ns = "ns1";
        store.init(ns).await.expect("init");

        // 1. Unregistered connector pointer registration -> denied, 0 spy calls.
        let ghost = pointer_record("ghost_ptr", "ghost", 1000, 100);
        let err = kernel
            .register_pointer(ns, &ghost, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(spy.resolve_calls.load(Ordering::SeqCst), 0);
        assert_eq!(spy.apply_calls.load(Ordering::SeqCst), 0);

        // 2. ReBAC denial on resolve_pointer (restricted pointer) -> 0 resolve calls.
        let restricted = pointer_record("ptr_restricted", "spy", 1000, 100);
        seed_pointer(&store, ns, &restricted, "alice", Some(vec!["alice"])).await;
        let err = kernel
            .resolve_pointer(
                ns,
                &slice_request("ptr_restricted", 1, 64),
                1000,
                Some("mallory"),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(spy.resolve_calls.load(Ordering::SeqCst), 0);

        // 3. Slice limit exceeded (limit == 0 and limit > max_slice_rows) -> 0 resolve calls.
        kernel
            .register_pointer(ns, &pointer_record("ptr_ok", "spy", 1000, 100), Some(ns))
            .await
            .expect("register pointer");
        let err = kernel
            .resolve_pointer(ns, &slice_request("ptr_ok", 0, 64), 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        let err = kernel
            .resolve_pointer(ns, &slice_request("ptr_ok", 11, 64), 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(spy.resolve_calls.load(Ordering::SeqCst), 0);

        // 4. Future clock skew (now < captured_at) -> 0 resolve calls.
        let err = kernel
            .resolve_pointer(ns, &slice_request("ptr_ok", 1, 64), 999, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(spy.resolve_calls.load(Ordering::SeqCst), 0);

        // 5. Stale pointer (now > captured_at + max_staleness) -> 0 resolve calls.
        let err = kernel
            .resolve_pointer(ns, &slice_request("ptr_ok", 1, 64), 1101, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(spy.resolve_calls.load(Ordering::SeqCst), 0);

        // 6. Write-back on ReadOnly pool -> denied, 0 apply calls.
        kernel
            .register_pointer(ns, &pointer_record("ptr_ro", "spy_ro", 1000, 100), Some(ns))
            .await
            .expect("register ro pointer");
        seed_receipt(&store, ns, "rcpt_ro", "ptr_ro", "pool1", false).await;
        let err = kernel
            .apply_external_effect(ns, &writeback_request("ptr_ro", "rcpt_ro"), 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(spy_ro.apply_calls.load(Ordering::SeqCst), 0);

        // 7. Write-back with missing, reverted, and target-mismatched receipts -> 0 apply calls.
        // missing receipt
        let err = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_ok", "rcpt_missing"),
                1000,
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        // reverted receipt
        seed_receipt(&store, ns, "rcpt_reverted", "ptr_ok", "pool1", true).await;
        let err = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_ok", "rcpt_reverted"),
                1000,
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        // target-mismatched receipt
        seed_receipt(
            &store,
            ns,
            "rcpt_mismatch",
            "some_other_pointer",
            "other_pool",
            false,
        )
        .await;
        let err = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_ok", "rcpt_mismatch"),
                1000,
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");
        assert_eq!(spy.apply_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn post_gate_rejects_source_digest_mismatch_and_observed_bounds() {
        let ns = "ns1";

        // Source-digest mismatch: pointer expects a digest the spy does not return.
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        let mut rec = pointer_record("ptr_digest", "spy", 1000, 100);
        rec.expected_source_sha256 = Some("expected-digest".to_string());
        kernel
            .register_pointer(ns, &rec, Some(ns))
            .await
            .expect("register");
        let err = kernel
            .resolve_pointer(ns, &slice_request("ptr_digest", 1, 64), 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Post-gate"), "unexpected: {err}");

        // Observed rows exceed max_slice_rows.
        let mut spy_rows = SpyConnector::new("spy", DataPoolAccessMode::ReadWrite, 10, 1024);
        spy_rows.inflate_rows = true;
        let spy_rows = Arc::new(spy_rows);
        let (kernel_rows, store_rows, _dir) = build_kernel(spy_rows.clone());
        store_rows.init(ns).await.expect("init");
        kernel_rows
            .register_pointer(ns, &pointer_record("ptr_rows", "spy", 1000, 100), Some(ns))
            .await
            .expect("register");
        let err = kernel_rows
            .resolve_pointer(ns, &slice_request("ptr_rows", 1, 64), 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Post-gate"), "unexpected: {err}");

        // Observed bytes exceed max_slice_bytes.
        let mut spy_bytes = SpyConnector::new("spy", DataPoolAccessMode::ReadWrite, 10, 1024);
        spy_bytes.inflate_bytes = true;
        let spy_bytes = Arc::new(spy_bytes);
        let (kernel_bytes, store_bytes, _dir) = build_kernel(spy_bytes.clone());
        store_bytes.init(ns).await.expect("init");
        kernel_bytes
            .register_pointer(ns, &pointer_record("ptr_bytes", "spy", 1000, 100), Some(ns))
            .await
            .expect("register");
        let err = kernel_bytes
            .resolve_pointer(ns, &slice_request("ptr_bytes", 1, 64), 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Post-gate"), "unexpected: {err}");
    }

    #[tokio::test]
    async fn trusted_pointer_id_resolution_and_writeback_with_active_receipt() {
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        // Register pointer
        kernel
            .register_pointer(
                ns,
                &pointer_record("ptr_trusted", "spy", 1000, 100),
                Some(ns),
            )
            .await
            .expect("register");
        // Seed an active, target-bound action_receipt
        seed_receipt(&store, ns, "rcpt_active", "ptr_trusted", "pool1", false).await;
        // resolve_pointer works
        let slice = kernel
            .resolve_pointer(ns, &slice_request("ptr_trusted", 1, 64), 1000, Some(ns))
            .await
            .expect("resolve");
        assert_eq!(slice.pointer_id, "ptr_trusted");
        // apply_external_effect with active receipt succeeds
        let receipt = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_trusted", "rcpt_active"),
                1000,
                Some(ns),
            )
            .await
            .expect("writeback");
        assert!(receipt.applied);
        assert_eq!(spy.apply_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn duplicate_pointer_id_registration_rejected() {
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        // First registration succeeds
        kernel
            .register_pointer(ns, &pointer_record("dup_ptr", "spy", 1000, 100), Some(ns))
            .await
            .expect("first register");
        // Second registration of same pointer_id fails
        let err = kernel
            .register_pointer(ns, &pointer_record("dup_ptr", "spy", 1000, 100), Some(ns))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "unexpected: {err}"
        );
    }

    #[tokio::test]
    async fn mediate_workflow_data_end_to_end() {
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(ns, &pointer_record("ptr_wf", "spy", 1000, 100), Some(ns))
            .await
            .expect("register");
        // Claimed -> Mutating with gate_passed=true should succeed
        let (stage, slice) = kernel
            .mediate_workflow_data(
                ns,
                WorkflowStage::Claimed,
                WorkflowStage::Mutating,
                true,
                &slice_request("ptr_wf", 1, 64),
                1000,
                Some(ns),
            )
            .await
            .expect("mediate");
        assert_eq!(stage, WorkflowStage::Mutating);
        assert_eq!(slice.pointer_id, "ptr_wf");
        assert_eq!(spy.resolve_calls.load(Ordering::SeqCst), 1);
        // Illegal transition (e.g., Claimed -> Claimed with gate_passed=false) should reject and make zero resolve_slice calls
        let err = kernel
            .mediate_workflow_data(
                ns,
                WorkflowStage::Claimed,
                WorkflowStage::Claimed,
                false,
                &slice_request("ptr_wf", 1, 64),
                1000,
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Workflow transition denied"),
            "unexpected: {err}"
        );
        assert_eq!(spy.resolve_calls.load(Ordering::SeqCst), 1); // no additional call
    }

    #[tokio::test]
    async fn legacy_source_digest_remains_valid_for_resolve_and_writeback() {
        use sha2::{Digest, Sha256};

        // Digest encoding used before #351: plain concatenation of serialized
        // records, with no per-record length prefix.
        let records = vec![json!({"v": 1})];
        let mut hasher = Sha256::new();
        for record in &records {
            hasher.update(serde_json::to_vec(record).expect("serialize record"));
        }
        let legacy_digest = hex::encode(hasher.finalize());
        let ns = "ns1";

        // Resolve: a pointer pinned to the legacy digest still gets its slice.
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        let mut ptr = pointer_record("ptr_legacy", "spy", 1000, 100);
        ptr.expected_source_sha256 = Some(legacy_digest.clone());
        kernel
            .register_pointer(ns, &ptr, Some(ns))
            .await
            .expect("register");
        let slice = kernel
            .resolve_pointer(ns, &slice_request("ptr_legacy", 1, 64), 1000, Some(ns))
            .await
            .expect("legacy-digest pointer must still resolve");
        assert_eq!(slice.records, records);

        // Write-back: the legacy expectation matches the receipt's legacy
        // prior digest even though the receipt's current digest uses the new
        // length-prefixed encoding.
        let mut spy_wb = SpyConnector::new("spy", DataPoolAccessMode::ReadWrite, 10, 1024);
        spy_wb.prior_source_sha256_legacy = legacy_digest.clone();
        let spy_wb = Arc::new(spy_wb);
        let (kernel_wb, store_wb, _dir) = build_kernel(spy_wb.clone());
        store_wb.init(ns).await.expect("init");
        kernel_wb
            .register_pointer(
                ns,
                &pointer_record("ptr_legacy_wb", "spy", 1000, 100),
                Some(ns),
            )
            .await
            .expect("register");
        seed_receipt(
            &store_wb,
            ns,
            "rcpt_legacy",
            "ptr_legacy_wb",
            "pool1",
            false,
        )
        .await;
        let mut req = writeback_request("ptr_legacy_wb", "rcpt_legacy");
        req.expected_source_sha256 = Some(legacy_digest);
        let receipt = kernel_wb
            .apply_external_effect(ns, &req, 1000, Some(ns))
            .await
            .expect("legacy CAS expectation must pass the post-gate");
        assert!(receipt.applied);
    }

    fn now_epoch() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time after UNIX epoch")
            .as_secs()
    }

    #[tokio::test]
    async fn write_back_post_gate_compares_expected_digest_against_prior_source() {
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(ns, &pointer_record("ptr_cas", "spy", 1000, 100), Some(ns))
            .await
            .expect("register");
        seed_receipt(&store, ns, "rcpt_cas", "ptr_cas", "pool1", false).await;

        // expected == prior (the CAS digest is the PRE-write source digest) must
        // pass even though the spy returns a different post-write new digest.
        let mut req_ok = writeback_request("ptr_cas", "rcpt_cas");
        req_ok.expected_source_sha256 = Some("prior".to_string());
        let receipt = kernel
            .apply_external_effect(ns, &req_ok, 1000, Some(ns))
            .await
            .expect("expected==prior must pass the post-gate");
        assert!(receipt.applied);

        // expected == the post-write new digest must now be rejected, and any
        // other digest likewise denies at the post-gate.
        let mut req_new = writeback_request("ptr_cas", "rcpt_cas");
        req_new.expected_source_sha256 = Some("new-source-digest".to_string());
        req_new.idempotency_key = "idem-cas-new".to_string();
        let err = kernel
            .apply_external_effect(ns, &req_new, 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Post-gate"), "unexpected: {err}");
    }

    #[tokio::test]
    async fn omitted_now_secs_defaults_to_current_epoch_for_resolve() {
        let now = now_epoch();
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(
                ns,
                &pointer_record("ptr_now_resolve", "spy", now, 3600),
                Some(ns),
            )
            .await
            .expect("register");

        // Explicit now_secs must still be honored verbatim.
        let err = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_now_resolve", "offset": 0, "limit": 1, "max_bytes": 64},
                    "now_secs": 0
                }),
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Pre-gate"), "unexpected: {err}");

        // Omitted now_secs must track the current epoch, not 0.
        let value = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_now_resolve", "offset": 0, "limit": 1, "max_bytes": 64}
                }),
                Some(ns),
            )
            .await
            .expect("omitted now_secs must resolve against the current epoch");
        assert_eq!(value["pointer_id"], "ptr_now_resolve");
    }

    #[tokio::test]
    async fn omitted_now_secs_defaults_to_current_epoch_for_apply() {
        let now = now_epoch();
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(
                ns,
                &pointer_record("ptr_now_apply", "spy", now, 3600),
                Some(ns),
            )
            .await
            .expect("register");
        seed_receipt(&store, ns, "rcpt_now", "ptr_now_apply", "pool1", false).await;

        let value = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_now_apply",
                        "operation": "append",
                        "payload": {"v": 3},
                        "action_receipt_id": "rcpt_now",
                        "idempotency_key": "idem-now"
                    }
                }),
                Some(ns),
            )
            .await
            .expect("omitted now_secs must apply against the current epoch");
        assert_eq!(value["applied"], true);
    }

    #[tokio::test]
    async fn omitted_now_secs_defaults_to_current_epoch_for_mediate() {
        let now = now_epoch();
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(
                ns,
                &pointer_record("ptr_now_mediate", "spy", now, 3600),
                Some(ns),
            )
            .await
            .expect("register");

        let value = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "mediate",
                    "from_stage": "claimed",
                    "to_stage": "mutating",
                    "gate_passed": true,
                    "slice_req": {"pointer_id": "ptr_now_mediate", "offset": 0, "limit": 1, "max_bytes": 64}
                }),
                Some(ns),
            )
            .await
            .expect("omitted now_secs must mediate against the current epoch");
        assert_eq!(value["pointer_id"], "ptr_now_mediate");
    }

    #[tokio::test]
    async fn list_pointers_excludes_retired_rows_and_keeps_active_visible() {
        let now = now_epoch();
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");

        // One active visible pointer and four retired/inactive pointers across
        // all lifecycle markers (valid_to, archived, retired, superseded_by),
        // all owned by the caller and readable under ReBAC: only retirement —
        // not ReBAC — may hide or block the retired rows.
        let active = pointer_record("ptr_active", "spy", now, 3600);
        seed_pointer(&store, ns, &active, "alice", None).await;
        let retired_cases = [
            (
                "ptr_retired_valid_to",
                json!({"valid_to": now.saturating_sub(1)}),
            ),
            ("ptr_retired_archived", json!({"archived": true})),
            ("ptr_retired_flag", json!({"retired": true})),
            (
                "ptr_retired_superseded",
                json!({"superseded_by": "ptr_active"}),
            ),
        ];
        for (pid, marker) in &retired_cases {
            let rec = pointer_record(pid, "spy", now, 3600);
            let mut metadata = json!({
                "eligibility": "private",
                "pointer": serde_json::to_value(&rec).unwrap(),
                "source": {"kind": "data_connector", "ref": rec.pointer_uri},
            });
            for (k, v) in marker.as_object().unwrap() {
                metadata[k] = v.clone();
            }
            let payload = MemoryPayload {
                content: format!("data pointer {}", rec.pointer_id),
                user_id: "alice".to_string(),
                memory_type: "data_pointer".to_string(),
                agent_name: None,
                location: rec.pointer_uri.clone(),
                location_lines: String::new(),
                metadata,
            };
            store
                .put_scoped_memory(ns, &rec.pointer_id, &payload)
                .await
                .expect("seed retired pointer");
        }

        let value = kernel
            .execute_connector_command(ns, &json!({ "operation": "list_pointers" }), Some("alice"))
            .await
            .expect("list_pointers");
        let ids: Vec<&str> = value
            .as_array()
            .expect("pointers array")
            .iter()
            .map(|v| v["pointer_id"].as_str().expect("pointer_id"))
            .collect();
        assert_eq!(
            ids,
            vec!["ptr_active"],
            "retired data pointers are history, not live connector locators"
        );

        // Resolving any retired/archived/superseded pointer must fail closed
        // before connector I/O (both authenticated and trusted paths).
        for (pid, _) in &retired_cases {
            let req = DataSliceRequest {
                pointer_id: (*pid).to_string(),
                offset: 0,
                limit: 1,
                max_bytes: 256,
            };
            let err = kernel
                .resolve_pointer(ns, &req, now, Some("alice"))
                .await
                .expect_err("retired pointer must not resolve");
            assert!(
                err.to_string().contains("not found"),
                "expected not found for {pid}, got: {err}"
            );
        }
        assert_eq!(
            spy.resolve_calls.load(Ordering::SeqCst),
            0,
            "retired pointer lookup must perform zero connector slice I/O"
        );
    }

    #[tokio::test]
    async fn kernel_construction_and_execution_accept_trait_object_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The serving layers (MCP / daemon / CLI) hold the store as the trait
        // object; the kernel must accept that shape and fail closed on backends
        // that are not the LadybugDB concrete store.
        let store: Arc<dyn VectorStore> =
            Arc::new(LadybugStore::new(dir.path().join("db"), 4).expect("store init"));
        let bus = Arc::new(ThalamicBus::new(64));
        let kernel = AgentKernel::new(store, bus, std::path::PathBuf::from("."));
        let value = kernel
            .execute_connector_command(
                "NeuroStrata",
                &json!({ "operation": "list_connectors" }),
                None,
            )
            .await
            .expect("list_connectors");
        let ids = value.as_array().expect("connector ids array");
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&json!("json_file")));
        assert!(ids.contains(&json!("memory_pool")));
    }

    #[tokio::test]
    async fn post_gate_rejects_rows_exceeding_request_limit_below_schema_cap() {
        struct OverReturningConnector;
        #[async_trait]
        impl DataConnector for OverReturningConnector {
            fn connector_id(&self) -> &str {
                "over_rows"
            }
            async fn describe_pool(&self, _pool_id: &str) -> Result<DataPoolSchema> {
                Ok(DataPoolSchema {
                    connector_id: "over_rows".to_string(),
                    pool_id: "pool1".to_string(),
                    access_mode: DataPoolAccessMode::ReadWrite,
                    entity_types: vec![],
                    max_slice_rows: 10,
                    max_slice_bytes: 1024,
                    description: "over".to_string(),
                })
            }
            async fn resolve_slice(
                &self,
                _pool_id: &str,
                pointer_uri: &str,
                _offset: u32,
                _limit: u32,
                _max_bytes: u32,
            ) -> Result<DataSlicePayload> {
                // Returns 5 rows (<= schema.max_slice_rows=10, but > req.limit=2).
                Ok(DataSlicePayload {
                    pointer_id: "unset".to_string(),
                    connector_id: "over_rows".to_string(),
                    pool_id: "pool1".to_string(),
                    pointer_uri: pointer_uri.to_string(),
                    records: (0..5).map(|i| json!({"i": i})).collect(),
                    payload_bytes: 32,
                    source_sha256: "good-source-digest".to_string(),
                    slice_sha256: "slice-sha".to_string(),
                    observed_at_secs: 0,
                })
            }
            async fn apply_external_effect(
                &self,
                _pool_id: &str,
                _pointer_uri: &str,
                req: &ExternalEffectRequest,
            ) -> Result<ExternalEffectReceipt> {
                Ok(ExternalEffectReceipt {
                    pointer_id: req.pointer_id.clone(),
                    connector_id: "over_rows".to_string(),
                    pool_id: "pool1".to_string(),
                    operation: req.operation.clone(),
                    idempotency_key: req.idempotency_key.clone(),
                    applied: true,
                    prior_source_sha256: "prior".to_string(),
                    prior_source_sha256_legacy: String::new(),
                    new_source_sha256: "new".to_string(),
                    details: "ok".to_string(),
                })
            }
        }

        let ns = "ns1";
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::new(dir.path().join("db"), 4).expect("store init"));
        let bus = Arc::new(ThalamicBus::new(64));
        let store_trait: Arc<dyn VectorStore> = store.clone();
        let memory: Arc<dyn MemoryPort> = Arc::new(LadybugMemoryPort::new(store_trait.clone()));
        let executive: Arc<dyn ExecutivePort> =
            Arc::new(LadybugExecutivePort::new(store_trait.clone()));
        let ontology: Arc<dyn OntologyPort> =
            Arc::new(LadybugOntologyPort::new(store_trait.clone()));
        let workflows = Arc::new(WorkflowRegistry::new());
        let connectors = DataConnectorRegistry::new();
        connectors
            .register(Arc::new(OverReturningConnector))
            .expect("register");
        let kernel = AgentKernel::with_ports(
            store_trait,
            bus,
            memory,
            executive,
            ontology,
            workflows,
            Arc::new(connectors),
        );
        store.init(ns).await.expect("init");
        kernel
            .register_pointer(
                ns,
                &pointer_record("ptr_over", "over_rows", 1000, 100),
                Some(ns),
            )
            .await
            .expect("register");
        let err = kernel
            .resolve_pointer(ns, &slice_request("ptr_over", 2, 256), 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("DenyObservedBoundsExceeded"),
            "expected DenyObservedBoundsExceeded, got: {err}"
        );
    }

    #[tokio::test]
    async fn stale_pointer_digest_rejects_write_without_mutating_source() {
        let ns = "ns1";
        let workspace = tempfile::tempdir().expect("workspace");
        let records_path = workspace.path().join("records.json");
        let original = serde_json::to_string_pretty(&vec![json!({"v": 1})]).unwrap();
        std::fs::write(&records_path, &original).expect("seed records");

        let connector = Arc::new(JsonFilePoolConnector::new(workspace.path().to_path_buf()));
        connector.register_pool(DataPoolSchema {
            connector_id: "json_file".to_string(),
            pool_id: "pool1".to_string(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "CAS integration fixture".to_string(),
        });
        let (kernel, store, _dir) = build_kernel(connector);
        store.init(ns).await.expect("init");

        let mut pointer = pointer_record("ptr_stale", "json_file", 1000, 100);
        pointer.pointer_uri = "records.json".to_string();
        pointer.expected_source_sha256 = Some("stale-pointer-digest".to_string());
        kernel
            .register_pointer(ns, &pointer, Some(ns))
            .await
            .expect("register");
        seed_receipt(&store, ns, "rcpt_stale", "ptr_stale", "pool1", false).await;

        let err = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_stale", "rcpt_stale"),
                1000,
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("CAS conflict"),
            "expected atomic CAS rejection, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(records_path).expect("read records"),
            original,
            "stale pointer must not mutate source data"
        );
    }

    #[tokio::test]
    async fn write_back_post_gate_enforces_pointer_digest_and_cas_conflict_distinctly() {
        let ns = "ns1";
        let spy = Arc::new(SpyConnector::new(
            "spy",
            DataPoolAccessMode::ReadWrite,
            10,
            1024,
        ));
        let (kernel, store, _dir) = build_kernel(spy.clone());
        store.init(ns).await.expect("init");

        // 1. Pointer pins expected_source_sha256 = "pinned-sha" (!= receipt.prior_source_sha256 "prior").
        // Even when req.expected_source_sha256 is None, post-gate must reject with DenySourceDigestMismatch.
        let mut pinned_ptr = pointer_record("ptr_pinned_mismatch", "spy", 1000, 100);
        pinned_ptr.expected_source_sha256 = Some("pinned-sha".to_string());
        kernel
            .register_pointer(ns, &pinned_ptr, Some(ns))
            .await
            .expect("register");
        seed_receipt(
            &store,
            ns,
            "rcpt_pinned",
            "ptr_pinned_mismatch",
            "pool1",
            false,
        )
        .await;
        let err = kernel
            .apply_external_effect(
                ns,
                &writeback_request("ptr_pinned_mismatch", "rcpt_pinned"),
                1000,
                Some(ns),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("DenySourceDigestMismatch"),
            "expected DenySourceDigestMismatch, got: {err}"
        );

        // 2. Pointer digest matches ("prior"), but request CAS expected_source_sha256 mismatches ("wrong-cas").
        // Post-gate must reject with DenyCasConflict.
        let mut matching_ptr = pointer_record("ptr_cas_conflict", "spy", 1000, 100);
        matching_ptr.expected_source_sha256 = Some("prior".to_string());
        kernel
            .register_pointer(ns, &matching_ptr, Some(ns))
            .await
            .expect("register");
        seed_receipt(
            &store,
            ns,
            "rcpt_cas_conflict",
            "ptr_cas_conflict",
            "pool1",
            false,
        )
        .await;
        let mut cas_req = writeback_request("ptr_cas_conflict", "rcpt_cas_conflict");
        cas_req.expected_source_sha256 = Some("wrong-cas".to_string());
        let err = kernel
            .apply_external_effect(ns, &cas_req, 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("DenyCasConflict"),
            "expected DenyCasConflict, got: {err}"
        );

        let apply_calls = spy.apply_calls.load(Ordering::SeqCst);
        let mut conflicting_ptr = pointer_record("ptr_conflicting_cas", "spy", 1000, 100);
        conflicting_ptr.expected_source_sha256 = Some("pointer-digest".to_string());
        kernel
            .register_pointer(ns, &conflicting_ptr, Some(ns))
            .await
            .expect("register");
        seed_receipt(
            &store,
            ns,
            "rcpt_conflicting_cas",
            "ptr_conflicting_cas",
            "pool1",
            false,
        )
        .await;
        let mut conflicting_req = writeback_request("ptr_conflicting_cas", "rcpt_conflicting_cas");
        conflicting_req.expected_source_sha256 = Some("request-digest".to_string());
        let err = kernel
            .apply_external_effect(ns, &conflicting_req, 1000, Some(ns))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Pre-gate denied write-back: DenyCasConflict"),
            "expected pre-write conflict rejection, got: {err}"
        );
        assert_eq!(
            spy.apply_calls.load(Ordering::SeqCst),
            apply_calls,
            "conflicting preconditions must not reach connector write-back"
        );
    }

    #[tokio::test]
    async fn default_registry_and_register_pool_resolve_end_to_end_across_kernel_instances() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("records.json"),
            serde_json::to_string_pretty(&json!([{"id": "r1"}, {"id": "r2"}])).expect("json"),
        )
        .expect("write records.json");

        let store: Arc<dyn VectorStore> =
            Arc::new(LadybugStore::new(dir.path().join("db"), 4).expect("store init"));
        let ns = "ns_pools";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        // 1. Out-of-the-box default pool on json_file resolves without prior register_pool.
        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_default_json",
                        "connector_id": "json_file",
                        "pool_id": "default",
                        "pointer_uri": "records.json",
                        "entity_type": "json_record",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer on default pool");

        let resolved_default = kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {
                        "pointer_id": "ptr_default_json",
                        "offset": 0,
                        "limit": 10,
                        "max_bytes": 1024
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("resolve pointer on default pool");
        assert_eq!(resolved_default["records"].as_array().unwrap().len(), 2);

        // 2. Register a custom pool + seeded records via execute_connector_command("register_pool"),
        // then verify a fresh AgentKernel instance hydrates the persisted pool and resolves a pointer.
        let reg_out = kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "custom_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Persisted in-memory pool"
                    },
                    "records": {
                        "mem://items": [{"name": "alpha"}, {"name": "beta"}]
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register_pool via command");
        assert_eq!(reg_out["pool_id"], "custom_mem");

        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_custom_mem",
                        "connector_id": "memory_pool",
                        "pool_id": "custom_mem",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer on custom_mem");

        // Fresh kernel instance (simulating separate CLI / MCP invocation).
        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let listed = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "list_pools",
                    "connector_id": "memory_pool"
                }),
                Some(ns),
            )
            .await
            .expect("list_pools");
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["pool_id"], "custom_mem");

        let resolved_custom = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {
                        "pointer_id": "ptr_custom_mem",
                        "offset": 0,
                        "limit": 5,
                        "max_bytes": 1024
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("fresh kernel hydrates persisted pool and resolves slice");
        assert_eq!(resolved_custom["records"].as_array().unwrap().len(), 2);

        // 3. Re-register custom_mem omitting `records` (records: None) and updating max_slice_rows,
        // and override built-in `default` pool on memory_pool to read_only; verify a third fresh
        // kernel preserves the seeded records on custom_mem and applies the persisted override on `default`.
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "upsert_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "custom_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 15,
                        "max_slice_bytes": 2048,
                        "description": "Updated schema without records"
                    }
                }),
                Some(ns),
            )
            .await
            .expect("upsert_pool omitting records");

        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "default",
                        "access_mode": "read_only",
                        "entity_types": ["item"],
                        "max_slice_rows": 5,
                        "max_slice_bytes": 512,
                        "description": "Overridden built-in default pool"
                    },
                    "records": {
                        "mem://default-items": [{"name": "gamma"}]
                    }
                }),
                Some(ns),
            )
            .await
            .expect("override built-in default pool");

        let kernel3 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let custom_desc = kernel3
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "describe_pool",
                    "connector_id": "memory_pool",
                    "pool_id": "custom_mem"
                }),
                Some(ns),
            )
            .await
            .expect("describe_pool custom_mem on kernel3");
        assert_eq!(custom_desc["max_slice_rows"], 15);

        let resolved_preserved = kernel3
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {
                        "pointer_id": "ptr_custom_mem",
                        "offset": 0,
                        "limit": 5,
                        "max_bytes": 1024
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("fresh kernel preserves records after schema-only upsert_pool");
        assert_eq!(resolved_preserved["records"].as_array().unwrap().len(), 2);

        let default_desc = kernel3
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "describe_pool",
                    "connector_id": "memory_pool",
                    "pool_id": "default"
                }),
                Some(ns),
            )
            .await
            .expect("describe_pool overridden default on kernel3");
        assert_eq!(default_desc["access_mode"], "read_only");
        assert_eq!(default_desc["max_slice_rows"], 5);

        let other_ns_default = kernel3
            .execute_connector_command(
                "ns_other",
                &json!({
                    "operation": "describe_pool",
                    "connector_id": "memory_pool",
                    "pool_id": "default"
                }),
                Some("ns_other"),
            )
            .await
            .expect("describe_pool built-in default in untouched namespace");
        assert_eq!(other_ns_default["access_mode"], "read_write");
        assert_eq!(other_ns_default["max_slice_rows"], 1000);
    }

    /// #331: a successful `memory_pool` write-back must be durable across the
    /// per-request kernel boundary, not only in the request-local connector.
    #[tokio::test]
    async fn memory_pool_write_back_survives_a_fresh_kernel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_durability";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "durable_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Write-back durability"
                    },
                    "records": {
                        "mem://items": [{"v": 1}]
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");

        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_durable",
                        "connector_id": "memory_pool",
                        "pool_id": "durable_mem",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_durable",
            "ptr_durable",
            "durable_mem",
            false,
        )
        .await;

        let receipt = kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_durable",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_durable",
                        "idempotency_key": "idem-durable"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("apply effect");
        assert_eq!(receipt["applied"], true);
        let new_source_sha = receipt["new_source_sha256"]
            .as_str()
            .expect("new source sha")
            .to_string();

        // The request-local kernel sees the write immediately.
        let same_kernel = kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {
                        "pointer_id": "ptr_durable",
                        "offset": 0,
                        "limit": 10,
                        "max_bytes": 1024
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("same-kernel resolve");
        assert_eq!(same_kernel["records"].as_array().unwrap().len(), 2);

        // A fresh kernel is the production serving shape (one kernel per
        // data-connector request). The receipt promised this state.
        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let fresh = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {
                        "pointer_id": "ptr_durable",
                        "offset": 0,
                        "limit": 10,
                        "max_bytes": 1024
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("fresh-kernel resolve");
        let fresh_records = fresh["records"].as_array().expect("records");
        assert_eq!(
            fresh_records.len(),
            2,
            "the write-back must survive the request boundary: {fresh}"
        );
        assert_eq!(
            fresh["source_sha256"],
            json!(new_source_sha),
            "a fresh read must match the receipt's new source SHA"
        );
    }

    /// Review 14c61663#r4650345071: two kernels that hydrated the same pool
    /// before either wrote must not clobber each other's pointers.
    #[tokio::test]
    async fn concurrent_pool_write_backs_preserve_other_pointers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_concurrent";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "shared_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Shared pool"
                    },
                    "records": {
                        "mem://a": [{"v": 0}],
                        "mem://b": [{"v": 0}]
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        for (pointer_id, pointer_uri) in [("ptr_a", "mem://a"), ("ptr_b", "mem://b")] {
            kernel1
                .execute_connector_command(
                    ns,
                    &json!({
                        "operation": "register_pointer",
                        "record": {
                            "pointer_id": pointer_id,
                            "connector_id": "memory_pool",
                            "pool_id": "shared_mem",
                            "pointer_uri": pointer_uri,
                            "entity_type": "item",
                            "expected_source_sha256": null,
                            "captured_at_secs": now,
                            "max_staleness_secs": 3600
                        }
                    }),
                    Some(ns),
                )
                .await
                .expect("register pointer");
        }
        seed_receipt(&store_impl, ns, "rcpt_a", "ptr_a", "shared_mem", false).await;
        seed_receipt(&store_impl, ns, "rcpt_b", "ptr_b", "shared_mem", false).await;

        // Kernel #2 hydrates the persisted pool before either write lands.
        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_b", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel2 hydrates the shared pool");

        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_a",
                        "operation": "append",
                        "payload": {"a": 1},
                        "action_receipt_id": "rcpt_a",
                        "idempotency_key": "idem-a"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel1 writes pointer a");
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_b",
                        "operation": "append",
                        "payload": {"b": 1},
                        "action_receipt_id": "rcpt_b",
                        "idempotency_key": "idem-b"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel2 writes pointer b");

        let kernel3 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        for pointer_id in ["ptr_a", "ptr_b"] {
            let resolved = kernel3
                .execute_connector_command(
                    ns,
                    &json!({
                        "operation": "resolve_pointer",
                        "req": {"pointer_id": pointer_id, "offset": 0, "limit": 10, "max_bytes": 1024},
                        "now_secs": now
                    }),
                    Some(ns),
                )
                .await
                .expect("fresh resolve after concurrent write-backs");
            assert_eq!(
                resolved["records"].as_array().unwrap().len(),
                2,
                "concurrent write-backs must both survive for {pointer_id}: {resolved}"
            );
        }
    }

    /// Review 14c61663#r4650345073: an idempotent replay through a fresh
    /// kernel must return the original receipt, not append again.
    #[tokio::test]
    async fn idempotent_write_back_replay_through_fresh_kernel_does_not_duplicate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_idempotent";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "idem_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Idempotent pool"
                    },
                    "records": {"mem://items": [{"v": 1}]}
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_idem",
                        "connector_id": "memory_pool",
                        "pool_id": "idem_mem",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(&store_impl, ns, "rcpt_idem", "ptr_idem", "idem_mem", false).await;

        let request = json!({
            "operation": "apply_effect",
            "req": {
                "pointer_id": "ptr_idem",
                "operation": "append",
                "payload": {"v": 2},
                "action_receipt_id": "rcpt_idem",
                "idempotency_key": "idem-retry"
            },
            "now_secs": now
        });
        let first = kernel1
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("first apply");
        assert_eq!(first["applied"], true);

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let replay = kernel2
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("replay through a fresh kernel");
        assert_eq!(replay["applied"], true);
        assert_eq!(
            replay["new_source_sha256"], first["new_source_sha256"],
            "a replay must return the original receipt"
        );

        let resolved = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_idem", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("fresh resolve after replay");
        assert_eq!(
            resolved["records"].as_array().unwrap().len(),
            2,
            "a replay must not duplicate the append: {resolved}"
        );
    }

    /// #350: a genuine (production-shaped receipt) unpinned `json_file`
    /// append retried through a fresh kernel must apply exactly once.
    #[tokio::test]
    async fn json_file_unpinned_append_retry_through_fresh_kernel_applies_once() {
        let dir = tempfile::tempdir().expect("workspace");
        let records_path = dir.path().join("records.json");
        std::fs::write(
            &records_path,
            serde_json::to_string_pretty(&vec![json!({"v": 1})]).unwrap(),
        )
        .expect("seed records");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_json_idempotent";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_json",
                        "connector_id": "json_file",
                        "pool_id": "default",
                        "pointer_uri": "records.json",
                        "entity_type": "json_record",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(&store_impl, ns, "rcpt_json", "ptr_json", "default", false).await;

        let request = json!({
            "operation": "apply_effect",
            "req": {
                "pointer_id": "ptr_json",
                "operation": "append",
                "payload": {"v": 2},
                "action_receipt_id": "rcpt_json",
                "idempotency_key": "retry-json"
            },
            "now_secs": now
        });
        let first = kernel1
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("first apply");
        assert_eq!(first["applied"], true);
        let record_count = || {
            serde_json::from_str::<Vec<Value>>(
                &std::fs::read_to_string(&records_path).expect("read records"),
            )
            .expect("parse records")
            .len()
        };
        assert_eq!(record_count(), 2);

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let replay = kernel2
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("retry through a fresh kernel");
        assert_eq!(replay["applied"], true);
        assert_eq!(
            replay["new_source_sha256"], first["new_source_sha256"],
            "a retry must return the original receipt"
        );
        assert_eq!(
            record_count(),
            2,
            "a fresh-kernel retry must not append twice"
        );
    }

    /// #350 control: same-instance replay stays a no-op, and a stale pinned
    /// CAS request that is not an exact replay still conflicts.
    #[tokio::test]
    async fn json_file_same_instance_replay_and_stale_cas_keep_their_semantics() {
        let dir = tempfile::tempdir().expect("workspace");
        let records_path = dir.path().join("records.json");
        std::fs::write(
            &records_path,
            serde_json::to_string_pretty(&vec![json!({"v": 1})]).unwrap(),
        )
        .expect("seed records");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_json_controls";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_json_ctl",
                        "connector_id": "json_file",
                        "pool_id": "default",
                        "pointer_uri": "records.json",
                        "entity_type": "json_record",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_json_ctl",
            "ptr_json_ctl",
            "default",
            false,
        )
        .await;
        let pre_apply_sha = {
            let records: Vec<Value> = serde_json::from_str(
                &std::fs::read_to_string(&records_path).expect("read records"),
            )
            .expect("parse records");
            let mut hasher = sha2::Sha256::new();
            use sha2::Digest;
            for record in &records {
                hasher.update(serde_json::to_vec(record).expect("serialize"));
            }
            hex::encode(hasher.finalize())
        };

        let request = json!({
            "operation": "apply_effect",
            "req": {
                "pointer_id": "ptr_json_ctl",
                "operation": "append",
                "payload": {"v": 2},
                "action_receipt_id": "rcpt_json_ctl",
                "idempotency_key": "retry-json-ctl"
            },
            "now_secs": now
        });
        kernel1
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("first apply");
        let same_instance = kernel1
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("same-instance replay");
        assert_eq!(same_instance["applied"], true);

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let mut stale = request.clone();
        stale["req"]["idempotency_key"] = json!("retry-json-new");
        stale["req"]["expected_source_sha256"] = json!(pre_apply_sha);
        let err = kernel2
            .execute_connector_command(ns, &stale, Some(ns))
            .await
            .expect_err("a stale pinned CAS request must conflict");
        assert!(
            err.to_string().contains("CAS conflict") || err.to_string().contains("DenyCasConflict"),
            "expected a CAS conflict, got: {err}"
        );
        let records: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(&records_path).expect("read records"))
                .expect("parse records");
        assert_eq!(records.len(), 2, "no duplicate from either control path");
    }

    /// Review 490f0340#r4650391606: a schema-only `upsert_pool` must keep the
    /// durable idempotency receipts alongside the retained records.
    #[tokio::test]
    async fn schema_only_upsert_preserves_idempotency_receipts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_schema_idem";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "schema_idem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Schema update pool"
                    },
                    "records": {"mem://items": [{"v": 1}]}
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_schema",
                        "connector_id": "memory_pool",
                        "pool_id": "schema_idem",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_schema",
            "ptr_schema",
            "schema_idem",
            false,
        )
        .await;

        let request = json!({
            "operation": "apply_effect",
            "req": {
                "pointer_id": "ptr_schema",
                "operation": "append",
                "payload": {"v": 2},
                "action_receipt_id": "rcpt_schema",
                "idempotency_key": "idem-schema"
            },
            "now_secs": now
        });
        let first = kernel1
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("first apply");
        assert_eq!(first["applied"], true);

        // Schema-only update: no `records`, so records and receipts must both
        // survive the row rewrite.
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "upsert_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "schema_idem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 30,
                        "max_slice_bytes": 2048,
                        "description": "Updated schema only"
                    }
                }),
                Some(ns),
            )
            .await
            .expect("schema-only upsert");

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let replay = kernel2
            .execute_connector_command(ns, &request, Some(ns))
            .await
            .expect("replay after schema-only upsert");
        assert_eq!(replay["applied"], true);
        assert_eq!(
            replay["new_source_sha256"], first["new_source_sha256"],
            "the original receipt must survive the schema update"
        );
        let resolved = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_schema", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("resolve after schema update");
        assert_eq!(
            resolved["records"].as_array().unwrap().len(),
            2,
            "the replay must not append after a schema-only update: {resolved}"
        );
    }

    /// Review 490f0340#r4650391609: a receipt from a same-pointer persistence
    /// conflict must not be made durable by a later write to another pointer.
    #[tokio::test]
    async fn failed_pointer_receipt_is_not_persisted_by_another_pointer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_failed_receipt";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "conflict_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Conflict pool"
                    },
                    "records": {
                        "mem://a": [{"v": 0}],
                        "mem://b": [{"v": 0}]
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        for (pointer_id, pointer_uri) in [("ptr_a", "mem://a"), ("ptr_b", "mem://b")] {
            kernel1
                .execute_connector_command(
                    ns,
                    &json!({
                        "operation": "register_pointer",
                        "record": {
                            "pointer_id": pointer_id,
                            "connector_id": "memory_pool",
                            "pool_id": "conflict_mem",
                            "pointer_uri": pointer_uri,
                            "entity_type": "item",
                            "expected_source_sha256": null,
                            "captured_at_secs": now,
                            "max_staleness_secs": 3600
                        }
                    }),
                    Some(ns),
                )
                .await
                .expect("register pointer");
        }
        seed_receipt(&store_impl, ns, "rcpt_a1", "ptr_a", "conflict_mem", false).await;
        seed_receipt(&store_impl, ns, "rcpt_a2", "ptr_a", "conflict_mem", false).await;
        seed_receipt(&store_impl, ns, "rcpt_b", "ptr_b", "conflict_mem", false).await;

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_b", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel2 hydrates before the first write");

        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_a",
                        "operation": "append",
                        "payload": {"k1": 1},
                        "action_receipt_id": "rcpt_a1",
                        "idempotency_key": "idem-a1"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel1 writes pointer a");
        let conflict = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_a",
                        "operation": "append",
                        "payload": {"k2": 1},
                        "action_receipt_id": "rcpt_a2",
                        "idempotency_key": "idem-a2"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            conflict.is_err(),
            "same-pointer stale write must conflict: {conflict:?}"
        );

        // A later, successful write to another pointer must not persist the
        // failed operation's receipt.
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_b",
                        "operation": "append",
                        "payload": {"b": 1},
                        "action_receipt_id": "rcpt_b",
                        "idempotency_key": "idem-b"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel2 writes pointer b");

        let kernel3 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let replay = kernel3
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_a",
                        "operation": "append",
                        "payload": {"k2": 1},
                        "action_receipt_id": "rcpt_a2",
                        "idempotency_key": "idem-a2"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("retry of the failed effect through a fresh kernel");
        assert_eq!(replay["applied"], true);

        let resolved = kernel3
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_a", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("resolve pointer a after retry");
        assert_eq!(
            resolved["records"].as_array().unwrap().len(),
            3,
            "a failed effect's receipt must not make a later retry a no-op: {resolved}"
        );
    }

    /// Review 9227e20f#r4650419233: a write-back must not restore the stale
    /// schema of a pool that another request changed to read-only.
    #[tokio::test]
    async fn write_back_does_not_restore_a_schema_that_became_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_schema_race";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "schema_race",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Schema race pool"
                    },
                    "records": {"mem://items": [{"v": 1}]}
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_schema_race",
                        "connector_id": "memory_pool",
                        "pool_id": "schema_race",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_schema_race",
            "ptr_schema_race",
            "schema_race",
            false,
        )
        .await;

        // Kernel #1 hydrates the read-write schema before the admin change.
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_schema_race", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel1 hydrates");

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "upsert_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "schema_race",
                        "access_mode": "read_only",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Now read-only"
                    }
                }),
                Some(ns),
            )
            .await
            .expect("schema-only read-only update");

        let result = kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_schema_race",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_schema_race",
                        "idempotency_key": "idem-schema-race"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            result.is_err(),
            "the write-back must revalidate the stored read-only schema: {result:?}"
        );

        let kernel3 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let described = kernel3
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "describe_pool",
                    "connector_id": "memory_pool",
                    "pool_id": "schema_race"
                }),
                Some(ns),
            )
            .await
            .expect("describe after rejected write-back");
        assert_eq!(
            described["access_mode"], "read_only",
            "the administrative change must not be undone: {described}"
        );
    }

    /// Review 9227e20f#r4650419237: a stale kernel must not resurrect a
    /// pointer whose records were removed by a newer pool replacement.
    #[tokio::test]
    async fn stale_kernel_cannot_resurrect_a_removed_pointer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_removed_pointer";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "removed_pool",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Removal pool"
                    },
                    "records": {
                        "mem://a": [{"v": 0}],
                        "mem://b": [{"v": 0}]
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_removed_a",
                        "connector_id": "memory_pool",
                        "pool_id": "removed_pool",
                        "pointer_uri": "mem://a",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_removed",
            "ptr_removed_a",
            "removed_pool",
            false,
        )
        .await;

        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_removed_a", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel1 hydrates mem://a");

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "upsert_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "removed_pool",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Replaced records"
                    },
                    "records": {"mem://b": [{"v": 9}]}
                }),
                Some(ns),
            )
            .await
            .expect("record replacement omitting mem://a");

        let result = kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_removed_a",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_removed",
                        "idempotency_key": "idem-removed"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            result.is_err(),
            "a removed pointer must be a conflict, not an insert: {result:?}"
        );

        let kernel3 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let resolved = kernel3
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_removed_a", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            resolved.is_err(),
            "the removed pointer must stay removed: {resolved:?}"
        );
    }

    /// Review 9227e20f#r4650419233 (deterministic port-level form): a stale
    /// read-write commit that lands after a read-only schema update must be
    /// rejected and must not restore the stale schema.
    #[tokio::test]
    async fn write_back_revalidates_the_persisted_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_port_schema";
        store.init(ns).await.expect("init ns");
        let port = LadybugMemoryPort::new(store.clone());

        let read_write = DataPoolSchema {
            connector_id: "memory_pool".to_string(),
            pool_id: "race".to_string(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 25,
            max_slice_bytes: 2048,
            description: "read-write".to_string(),
        };
        let mut records = HashMap::new();
        records.insert("mem://a".to_string(), vec![json!({"v": 0})]);
        port.register_data_pool(ns, &read_write, Some(&records), Some(ns))
            .await
            .expect("register read-write pool");

        let mut read_only = read_write.clone();
        read_only.access_mode = DataPoolAccessMode::ReadOnly;
        port.register_data_pool(ns, &read_only, None, Some(ns))
            .await
            .expect("schema-only read-only update");

        // A writer that hydrated the old schema commits a snapshot now.
        let snapshot = crate::connectors::WriteBackSnapshot {
            prior_records: vec![json!({"v": 0})],
            pointer_records: vec![json!({"v": 0}), json!({"v": 1})],
            idempotency: HashMap::new(),
        };
        let result = port
            .register_pool_writeback(ns, &read_write, "mem://a", &snapshot, Some(ns))
            .await;
        assert!(
            result.is_err(),
            "a stale read-write commit must be rejected"
        );

        let persisted = port
            .list_data_pools(ns, Some("memory_pool"), Some(ns))
            .await
            .expect("list pools");
        let (schema, _) = persisted
            .into_iter()
            .find(|(schema, _)| schema.pool_id == "race")
            .expect("pool row");
        assert_eq!(
            schema.access_mode,
            DataPoolAccessMode::ReadOnly,
            "the stale commit must not restore the read-write schema"
        );
    }

    /// Review 0fce913e#r4650457715: a pool archived after hydration must not
    /// be revived by a write-back commit.
    #[tokio::test]
    async fn write_back_rejects_a_pool_that_became_retired() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_retired";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "retired_pool",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Retirement pool"
                    },
                    "records": {"mem://items": [{"v": 1}]}
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_retired",
                        "connector_id": "memory_pool",
                        "pool_id": "retired_pool",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_retired",
            "ptr_retired",
            "retired_pool",
            false,
        )
        .await;

        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_retired", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel1 hydrates");

        // Archive the pool row between hydration and persistence.
        let row_id = format!("__data_pool__:{}:memory_pool:retired_pool", ns);
        let (vector, mut payload) = store_impl
            .get(ns, &row_id)
            .await
            .expect("read pool row")
            .expect("pool row exists");
        if let Some(obj) = payload.metadata.as_object_mut() {
            obj.insert("archived".to_string(), json!(true));
        }
        store_impl
            .upsert(ns, &row_id, vector, payload)
            .await
            .expect("archive pool row");

        let result = kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_retired",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_retired",
                        "idempotency_key": "idem-retired"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            result.is_err(),
            "a write-back must not revive an archived pool: {result:?}"
        );

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        let resolved = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_retired", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            resolved.is_err(),
            "the archived pool must stay unavailable: {resolved:?}"
        );
    }

    /// Review 0fce913e#r4650457715 (commit-time form): a write-back that
    /// lands after the pool row was archived must be rejected, not revive it.
    #[tokio::test]
    async fn write_back_rejects_a_retired_pool_at_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_port_retired";
        store.init(ns).await.expect("init ns");
        let port = LadybugMemoryPort::new(store.clone());

        let schema = DataPoolSchema {
            connector_id: "memory_pool".to_string(),
            pool_id: "retired_at_commit".to_string(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 25,
            max_slice_bytes: 2048,
            description: "retire race".to_string(),
        };
        let mut records = HashMap::new();
        records.insert("mem://a".to_string(), vec![json!({"v": 0})]);
        port.register_data_pool(ns, &schema, Some(&records), Some(ns))
            .await
            .expect("register pool");

        let row_id = format!("__data_pool__:{}:memory_pool:retired_at_commit", ns);
        let (vector, mut payload) = store_impl
            .get(ns, &row_id)
            .await
            .expect("read pool row")
            .expect("pool row exists");
        if let Some(obj) = payload.metadata.as_object_mut() {
            obj.insert("archived".to_string(), json!(true));
        }
        store_impl
            .upsert(ns, &row_id, vector, payload)
            .await
            .expect("archive pool row");

        let snapshot = crate::connectors::WriteBackSnapshot {
            prior_records: vec![json!({"v": 0})],
            pointer_records: vec![json!({"v": 0}), json!({"v": 1})],
            idempotency: HashMap::new(),
        };
        let result = port
            .register_pool_writeback(ns, &schema, "mem://a", &snapshot, Some(ns))
            .await;
        assert!(
            result.is_err(),
            "a commit against an archived pool must be rejected: {result:?}"
        );
    }

    /// A pool id such as `sales/eu` is not a DR-2 bare id, so every
    /// persistence path must address the same hashed row instead of minting an
    /// invalid composite.
    #[tokio::test]
    async fn slash_pool_id_persists_one_valid_stable_storage_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_slash";
        store.init(ns).await.expect("init ns");
        let port = LadybugMemoryPort::new(store.clone());

        let schema = DataPoolSchema {
            connector_id: "memory_pool".to_string(),
            pool_id: "sales/eu".to_string(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 25,
            max_slice_bytes: 2048,
            description: "EU sales".to_string(),
        };
        let expected_id = crate::domain::generated_id(
            &format!("__data_pool__:{ns}:memory_pool:sales/eu"),
            &["data_pool", ns, "memory_pool", "sales/eu"],
        );

        let mut records = HashMap::new();
        records.insert("mem://sales".to_string(), vec![json!({"v": 0})]);
        port.register_data_pool(ns, &schema, Some(&records), Some(ns))
            .await
            .expect("register pool");

        // A schema-only update must land on the same row and retain records.
        port.register_data_pool(ns, &schema, None, Some(ns))
            .await
            .expect("update pool schema");

        let snapshot = crate::connectors::WriteBackSnapshot {
            prior_records: vec![json!({"v": 0})],
            pointer_records: vec![json!({"v": 0}), json!({"v": 1})],
            idempotency: HashMap::new(),
        };
        port.register_pool_writeback(ns, &schema, "mem://sales", &snapshot, Some(ns))
            .await
            .expect("write back pool");

        let receipt = ExternalEffectReceipt {
            pointer_id: "ptr_sales".to_string(),
            connector_id: "memory_pool".to_string(),
            pool_id: "sales/eu".to_string(),
            operation: "append".to_string(),
            idempotency_key: "idem-sales-eu".to_string(),
            applied: true,
            prior_source_sha256: "prior".to_string(),
            prior_source_sha256_legacy: String::new(),
            new_source_sha256: "new".to_string(),
            details: "applied".to_string(),
        };
        port.register_pool_effect_receipt(ns, &schema, "dedup-sales-eu", &receipt, Some(ns))
            .await
            .expect("persist effect receipt");
        let loaded = port
            .pool_effect_receipt(ns, &schema, "dedup-sales-eu")
            .await
            .expect("read effect receipt")
            .expect("effect receipt exists");
        assert_eq!(loaded.idempotency_key, "idem-sales-eu");

        let rows = store_impl
            .list(ns, None, Some("data_pointer"))
            .await
            .expect("list pool rows");
        let pool_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.payload.metadata.get("pool_schema").is_some())
            .collect();
        assert_eq!(pool_rows.len(), 1, "all pool paths must share one row");
        let row_id = pool_rows[0].id.clone();
        assert_eq!(row_id, expected_id);
        assert!(crate::domain::validate_id(&row_id).is_ok(), "{row_id}");
        assert!(row_id.chars().count() <= crate::domain::MAX_ID_CHARS);
        assert!(row_id.starts_with(crate::domain::GENERATED_ID_PREFIX));

        let (schema_loaded, records_loaded) = port
            .list_data_pools(ns, Some("memory_pool"), Some(ns))
            .await
            .expect("list pools")
            .into_iter()
            .find(|(schema, _)| schema.pool_id == "sales/eu")
            .expect("pool visible");
        assert_eq!(schema_loaded.connector_id, "memory_pool");
        let stored = records_loaded
            .expect("records retained across update and write-back")
            .get("mem://sales")
            .cloned()
            .expect("pointer records retained");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[1], json!({"v": 1}));
    }

    /// A store written before the hashed fallback holds the pool under the raw
    /// composite, which DR-2 refuses. That row cannot be re-keyed (the engine
    /// refuses a primary-key SET), so every pool path must resolve it and
    /// update it where it sits, carrying its records and effect receipts
    /// forward. A schema-only registration must not orphan those receipts and
    /// later write-backs/receipts must land on the same single row: no
    /// duplicate identity, no lost idempotency, no effect replay.
    #[tokio::test]
    async fn legacy_slash_pool_row_is_updated_in_place_with_records_and_receipts() {
        async fn seed_legacy_row(
            store: &LadybugStore,
            namespace: &str,
            id: &str,
            payload: &MemoryPayload,
        ) {
            let query = format!(
                "CREATE (:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '', location: '{}', location_lines: '', metadata: '{}'}})",
                crate::store::ladybug::escape_ladybug_string(id),
                crate::store::ladybug::escape_ladybug_string(namespace),
                crate::store::ladybug::escape_ladybug_string(&payload.content),
                crate::store::ladybug::escape_ladybug_string(&payload.user_id),
                crate::store::ladybug::escape_ladybug_string(&payload.memory_type),
                crate::store::ladybug::escape_ladybug_string(&payload.location),
                crate::store::ladybug::escape_ladybug_string(&payload.metadata.to_string()),
            );
            store
                .with_conn(move |conn| {
                    conn.query(&query)?;
                    Ok(())
                })
                .await
                .expect("seed the legacy pool row");
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_legacy";
        store.init(ns).await.expect("init ns");

        let schema = DataPoolSchema {
            connector_id: "memory_pool".to_string(),
            pool_id: "sales/eu".to_string(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 25,
            max_slice_bytes: 2048,
            description: "EU sales".to_string(),
        };
        let legacy_id = format!("__data_pool__:{ns}:memory_pool:sales/eu");
        let expected_id =
            crate::domain::generated_id(&legacy_id, &["data_pool", ns, "memory_pool", "sales/eu"]);
        assert_ne!(legacy_id, expected_id);
        assert!(crate::domain::validate_id(&legacy_id).is_err());
        assert!(crate::domain::validate_id(&expected_id).is_ok());

        let legacy_receipt = |key: &str| ExternalEffectReceipt {
            pointer_id: "ptr_sales".to_string(),
            connector_id: "memory_pool".to_string(),
            pool_id: "sales/eu".to_string(),
            operation: "append".to_string(),
            idempotency_key: key.to_string(),
            applied: true,
            prior_source_sha256: "prior".to_string(),
            prior_source_sha256_legacy: String::new(),
            new_source_sha256: "new".to_string(),
            details: "applied".to_string(),
        };
        let seeded_receipt = legacy_receipt("idem-legacy");
        let legacy_payload = MemoryPayload {
            content: format!("data pool memory_pool:sales/eu ({})", schema.description),
            user_id: ns.to_string(),
            memory_type: "data_pointer".to_string(),
            agent_name: None,
            location: "memory_pool:sales/eu".to_string(),
            location_lines: String::new(),
            metadata: json!({
                "eligibility": "private",
                "pool_schema": serde_json::to_value(&schema).expect("schema json"),
                "pool_records": {"mem://sales": [{"v": 0}]},
                "pool_idempotency": {"dedup-legacy": seeded_receipt},
                "source": {
                    "kind": "data_connector_pool",
                    "ref": "memory_pool:sales/eu"
                }
            }),
        };
        seed_legacy_row(store_impl.as_ref(), ns, &legacy_id, &legacy_payload).await;

        // A fresh port stands in for a fresh kernel: nothing about the legacy
        // identity may survive in process memory.
        let port = LadybugMemoryPort::new(store.clone());
        port.register_data_pool(ns, &schema, None, Some(ns))
            .await
            .expect("schema-only registration resolves the legacy row");

        let pool_rows = |rows: Vec<crate::traits::SearchResult>| {
            rows.into_iter()
                .filter(|row| row.payload.metadata.get("pool_schema").is_some())
                .collect::<Vec<_>>()
        };
        let rows = pool_rows(
            store_impl
                .list(ns, None, Some("data_pointer"))
                .await
                .expect("list pool rows"),
        );
        assert_eq!(rows.len(), 1, "registration must not add a second row");
        assert_eq!(
            rows[0].id, legacy_id,
            "the pre-existing row keeps the identity it was stored under"
        );
        assert!(
            store_impl
                .get(ns, &expected_id)
                .await
                .expect("read hashed id")
                .is_none(),
            "no hashed duplicate may be minted for an existing legacy row"
        );
        assert!(
            store_impl
                .get(ns, &legacy_id)
                .await
                .expect("read legacy id")
                .is_some(),
            "the legacy row must be updated in place, not shadowed"
        );

        // The schema-only pass must have retained the records and receipts
        // that were bound to the legacy row.
        let (_, records_after_register) = port
            .list_data_pools(ns, Some("memory_pool"), Some(ns))
            .await
            .expect("list pools")
            .into_iter()
            .find(|(schema, _)| schema.pool_id == "sales/eu")
            .expect("pool visible under its logical id");
        let retained = records_after_register
            .expect("records retained across the in-place update")
            .get("mem://sales")
            .cloned()
            .expect("legacy pointer records retained");
        assert_eq!(retained, vec![json!({"v": 0})]);
        let idempotency = port
            .pool_idempotency(ns, &schema)
            .await
            .expect("read idempotency after the in-place update");
        assert_eq!(
            idempotency
                .get("dedup-legacy")
                .map(|r| r.idempotency_key.as_str()),
            Some("idem-legacy"),
            "the legacy row must keep the effect receipt that prevents replay"
        );

        // A second fresh port proves the resolution is durable, then every
        // later path must keep addressing the same single legacy row.
        let fresh = LadybugMemoryPort::new(store.clone());
        let snapshot = crate::connectors::WriteBackSnapshot {
            prior_records: vec![json!({"v": 0})],
            pointer_records: vec![json!({"v": 0}), json!({"v": 1})],
            idempotency: HashMap::from([(
                "dedup-writeback".to_string(),
                legacy_receipt("idem-writeback"),
            )]),
        };
        fresh
            .register_pool_writeback(ns, &schema, "mem://sales", &snapshot, Some(ns))
            .await
            .expect("write back the legacy pool row");
        fresh
            .register_pool_effect_receipt(
                ns,
                &schema,
                "dedup-effect",
                &legacy_receipt("idem-effect"),
                Some(ns),
            )
            .await
            .expect("persist an effect receipt on the legacy pool row");

        let rows = pool_rows(
            store_impl
                .list(ns, None, Some("data_pointer"))
                .await
                .expect("list pool rows"),
        );
        assert_eq!(rows.len(), 1, "write-back must land on the same single row");
        assert_eq!(rows[0].id, legacy_id);

        let (_, records_after_writeback) = fresh
            .list_data_pools(ns, Some("memory_pool"), Some(ns))
            .await
            .expect("list pools")
            .into_iter()
            .find(|(schema, _)| schema.pool_id == "sales/eu")
            .expect("pool visible after write-back");
        let written = records_after_writeback
            .expect("records after write-back")
            .get("mem://sales")
            .cloned()
            .expect("write-back pointer retained");
        assert_eq!(written, vec![json!({"v": 0}), json!({"v": 1})]);
        let idempotency = fresh
            .pool_idempotency(ns, &schema)
            .await
            .expect("read idempotency after write-back");
        for (dedup_key, idem) in [
            ("dedup-legacy", "idem-legacy"),
            ("dedup-writeback", "idem-writeback"),
            ("dedup-effect", "idem-effect"),
        ] {
            assert_eq!(
                idempotency
                    .get(dedup_key)
                    .map(|r| r.idempotency_key.as_str()),
                Some(idem),
                "receipt {dedup_key} must survive on the one legacy row"
            );
        }
        assert_eq!(
            fresh
                .pool_effect_receipt(ns, &schema, "dedup-effect")
                .await
                .expect("read effect receipt")
                .expect("effect receipt exists")
                .idempotency_key,
            "idem-effect"
        );
    }

    /// Build a pool schema for the dual-state fixtures.
    fn dual_state_schema(
        pool_id: &str,
        access_mode: DataPoolAccessMode,
        description: &str,
    ) -> DataPoolSchema {
        DataPoolSchema {
            connector_id: "memory_pool".to_string(),
            pool_id: pool_id.to_string(),
            access_mode,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 25,
            max_slice_bytes: 2048,
            description: description.to_string(),
        }
    }

    /// A pool registry payload carrying the given records.
    fn dual_state_row(
        schema: &DataPoolSchema,
        user_id: &str,
        records: serde_json::Value,
        retired: bool,
    ) -> MemoryPayload {
        let mut metadata = json!({
            "eligibility": "private",
            "pool_schema": serde_json::to_value(schema).expect("schema json"),
            "pool_records": records,
            "source": {
                "kind": "data_connector_pool",
                "ref": format!("{}:{}", schema.connector_id, schema.pool_id)
            }
        });
        if retired {
            metadata["retired"] = json!(true);
        }
        MemoryPayload {
            content: format!(
                "data pool {}:{} ({})",
                schema.connector_id, schema.pool_id, schema.description
            ),
            user_id: user_id.to_string(),
            memory_type: "data_pointer".to_string(),
            agent_name: None,
            location: format!("{}:{}", schema.connector_id, schema.pool_id),
            location_lines: String::new(),
            metadata,
        }
    }

    /// Seed one registry row under an exact physical id, so a test can build
    /// the half-migrated states a store written by an earlier release leaves.
    async fn seed_dual_state_row(
        store: &LadybugStore,
        namespace: &str,
        id: &str,
        payload: &MemoryPayload,
    ) {
        let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '', location: '{}', location_lines: '', metadata: '{}'}})",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            crate::store::ladybug::escape_ladybug_string(&payload.content),
            crate::store::ladybug::escape_ladybug_string(&payload.user_id),
            crate::store::ladybug::escape_ladybug_string(&payload.memory_type),
            crate::store::ladybug::escape_ladybug_string(&payload.location),
            crate::store::ladybug::escape_ladybug_string(&payload.metadata.to_string()),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("seed the pool registry row");
    }

    /// P1 dual state: a half-migrated store holds both the hashed row and the
    /// row an earlier release wrote under the raw composite. One row speaks for
    /// the pool — the hashed one, exactly as `resolve_data_pool_row` resolves
    /// the pair — for listing and for connector hydration.
    #[tokio::test]
    async fn dual_pool_state_lists_and_hydrates_only_the_hashed_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_dual_active";
        store.init(ns).await.expect("init ns");

        let legacy_id = format!("__data_pool__:{ns}:memory_pool:sales/eu");
        let hashed_id =
            crate::domain::generated_id(&legacy_id, &["data_pool", ns, "memory_pool", "sales/eu"]);
        assert_ne!(legacy_id, hashed_id);
        assert!(crate::domain::validate_id(&legacy_id).is_err());
        assert!(crate::domain::validate_id(&hashed_id).is_ok());

        let hashed_schema = dual_state_schema(
            "sales/eu",
            DataPoolAccessMode::ReadWrite,
            "hashed generation",
        );
        let legacy_schema = dual_state_schema(
            "sales/eu",
            DataPoolAccessMode::ReadOnly,
            "legacy generation",
        );
        seed_dual_state_row(
            &store_impl,
            ns,
            &hashed_id,
            &dual_state_row(
                &hashed_schema,
                ns,
                json!({"mem://sales": [{"v": 1}]}),
                false,
            ),
        )
        .await;
        seed_dual_state_row(
            &store_impl,
            ns,
            &legacy_id,
            &dual_state_row(
                &legacy_schema,
                ns,
                json!({"mem://sales": [{"v": 0}]}),
                false,
            ),
        )
        .await;

        let port = LadybugMemoryPort::new(store.clone());
        let listed = port
            .list_data_pools(ns, Some("memory_pool"), Some(ns))
            .await
            .expect("list pools");
        assert_eq!(
            listed.len(),
            1,
            "a dual-state store must list one row per pool: {listed:?}"
        );
        assert_eq!(listed[0].0.description, "hashed generation");
        assert_eq!(listed[0].0.access_mode, DataPoolAccessMode::ReadWrite);
        let records = listed[0].1.as_ref().expect("hashed records");
        assert_eq!(
            records.get("mem://sales"),
            Some(&vec![json!({"v": 1})]),
            "the listed records must come from the hashed row"
        );

        // Hydration reads that same list, so a fresh kernel seeds the connector
        // from the hashed row only.
        let kernel = AgentKernel::new(
            store.clone(),
            Arc::new(ThalamicBus::new(64)),
            dir.path().to_path_buf(),
        );
        let now = now_epoch();
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_sales_dual",
                        "connector_id": "memory_pool",
                        "pool_id": "sales/eu",
                        "pointer_uri": "mem://sales",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        let slice = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_sales_dual", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("resolve the hydrated slice");
        let rows = slice
            .get("records")
            .and_then(|v| v.as_array())
            .cloned()
            .expect("slice records");
        assert_eq!(
            rows,
            vec![json!({"v": 1})],
            "hydration must seed the connector from the hashed row"
        );
    }

    /// P1 dual state: a retired hashed row is authoritative even when an active
    /// legacy row still exists. The pool must not appear as active, and write
    /// paths must keep refusing it rather than falling through to the shadow.
    #[tokio::test]
    async fn retired_hashed_pool_hides_an_active_legacy_shadow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_dual_retired";
        store.init(ns).await.expect("init ns");

        let legacy_id = format!("__data_pool__:{ns}:memory_pool:sales/eu");
        let hashed_id =
            crate::domain::generated_id(&legacy_id, &["data_pool", ns, "memory_pool", "sales/eu"]);
        let hashed_schema = dual_state_schema(
            "sales/eu",
            DataPoolAccessMode::ReadWrite,
            "retired hashed generation",
        );
        let legacy_schema = dual_state_schema(
            "sales/eu",
            DataPoolAccessMode::ReadWrite,
            "active legacy generation",
        );
        seed_dual_state_row(
            &store_impl,
            ns,
            &hashed_id,
            &dual_state_row(&hashed_schema, ns, json!({"mem://sales": [{"v": 1}]}), true),
        )
        .await;
        seed_dual_state_row(
            &store_impl,
            ns,
            &legacy_id,
            &dual_state_row(
                &legacy_schema,
                ns,
                json!({"mem://sales": [{"v": 0}]}),
                false,
            ),
        )
        .await;

        let port = LadybugMemoryPort::new(store.clone());
        let listed = port
            .list_data_pools(ns, Some("memory_pool"), Some(ns))
            .await
            .expect("list pools");
        assert!(
            listed.is_empty(),
            "a retired hashed row must hide the active legacy shadow: {listed:?}"
        );

        let snapshot = crate::connectors::WriteBackSnapshot {
            prior_records: vec![json!({"v": 0})],
            pointer_records: vec![json!({"v": 0}), json!({"v": 1})],
            idempotency: HashMap::new(),
        };
        let error = port
            .register_pool_writeback(ns, &legacy_schema, "mem://sales", &snapshot, Some(ns))
            .await
            .expect_err("the retired hashed row must still gate the write-back");
        assert!(
            format!("{error}").contains("retired"),
            "the refusal must name retirement, not the shadow: {error}"
        );
        assert!(
            port.pool_idempotency(ns, &legacy_schema)
                .await
                .expect("read idempotency")
                .is_empty(),
            "the retired hashed row owns the receipts, so nothing may be read back"
        );
    }

    /// P1 dual state: ReBAC is decided on the authoritative row. A caller who
    /// cannot read the hashed row must not see a readable legacy shadow.
    #[tokio::test]
    async fn rebac_denied_hashed_pool_does_not_expose_a_readable_legacy_shadow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_dual_rebac";
        store.init(ns).await.expect("init ns");

        let legacy_id = format!("__data_pool__:{ns}:memory_pool:sales/eu");
        let hashed_id =
            crate::domain::generated_id(&legacy_id, &["data_pool", ns, "memory_pool", "sales/eu"]);
        let hashed_schema = dual_state_schema(
            "sales/eu",
            DataPoolAccessMode::ReadWrite,
            "hashed generation",
        );
        let legacy_schema = dual_state_schema(
            "sales/eu",
            DataPoolAccessMode::ReadWrite,
            "legacy generation",
        );
        // An empty ACL reads as "any authenticated principal may view", so the
        // denial has to be spelled out: only alice may read the hashed row.
        let mut hashed_row = dual_state_row(
            &hashed_schema,
            "alice",
            json!({"mem://sales": [{"v": 1}]}),
            false,
        );
        hashed_row.metadata["visible_to"] = json!(["alice"]);
        seed_dual_state_row(&store_impl, ns, &hashed_id, &hashed_row).await;
        seed_dual_state_row(
            &store_impl,
            ns,
            &legacy_id,
            &dual_state_row(
                &legacy_schema,
                "bob",
                json!({"mem://sales": [{"v": 0}]}),
                false,
            ),
        )
        .await;

        let port = LadybugMemoryPort::new(store.clone());
        let denied = port
            .list_data_pools(ns, Some("memory_pool"), Some("bob"))
            .await
            .expect("list pools as bob");
        assert!(
            denied.is_empty(),
            "a denied hashed row must not expose the readable legacy shadow: {denied:?}"
        );

        let owner = port
            .list_data_pools(ns, Some("memory_pool"), Some("alice"))
            .await
            .expect("list pools as alice");
        assert_eq!(owner.len(), 1, "the hashed row's owner still sees the pool");
        assert_eq!(owner[0].0.description, "hashed generation");
        assert_eq!(
            owner[0].1.as_ref().expect("records").get("mem://sales"),
            Some(&vec![json!({"v": 1})])
        );
    }

    /// Review 700fdbe0#r4650486569: a persistence conflict must restore the
    /// connector's pre-effect state so the rejected mutation cannot leak from
    /// a reused kernel.
    #[tokio::test]
    async fn rejected_write_back_restores_connector_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_pool_rollback";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "rollback_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Rollback pool"
                    },
                    "records": {"mem://a": [{"v": 0}]}
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_rollback",
                        "connector_id": "memory_pool",
                        "pool_id": "rollback_mem",
                        "pointer_uri": "mem://a",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_r1",
            "ptr_rollback",
            "rollback_mem",
            false,
        )
        .await;
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_r2",
            "ptr_rollback",
            "rollback_mem",
            false,
        )
        .await;

        let kernel2 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_rollback", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel2 hydrates before the first write");

        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_rollback",
                        "operation": "append",
                        "payload": {"k1": 1},
                        "action_receipt_id": "rcpt_r1",
                        "idempotency_key": "idem-r1"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("kernel1 write persists");
        let conflict = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_rollback",
                        "operation": "append",
                        "payload": {"k2": 1},
                        "action_receipt_id": "rcpt_r2",
                        "idempotency_key": "idem-r2"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            conflict.is_err(),
            "the stale write must conflict: {conflict:?}"
        );

        // The rejected mutation and its receipt must be gone from the reused
        // kernel; a resolve shows the pre-effect state, not the leaked append.
        let resolved = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {"pointer_id": "ptr_rollback", "offset": 0, "limit": 10, "max_bytes": 1024},
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("resolve after rejected write-back");
        let records = resolved["records"].as_array().unwrap();
        assert_eq!(
            records.len(),
            1,
            "the rejected append must be rolled back: {resolved}"
        );
        assert_eq!(records[0], json!({"v": 0}));

        // Retrying the same key must not replay a rejected receipt.
        let retry = kernel2
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_rollback",
                        "operation": "append",
                        "payload": {"k2": 1},
                        "action_receipt_id": "rcpt_r2",
                        "idempotency_key": "idem-r2"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await;
        assert!(
            retry.is_err(),
            "a rejected receipt must not replay as success: {retry:?}"
        );
    }

    #[tokio::test]
    async fn describe_pool_with_hydration_fails_closed_when_idempotency_hydration_errors() {
        struct FailHydrateConnector {
            pools: std::sync::Mutex<HashMap<String, DataPoolSchema>>,
        }
        #[async_trait]
        impl DataConnector for FailHydrateConnector {
            fn connector_id(&self) -> &str {
                "fail_hydrate"
            }
            fn supports_pool_registration(&self) -> bool {
                true
            }
            async fn describe_pool(&self, pool_id: &str) -> Result<DataPoolSchema> {
                self.pools
                    .lock()
                    .unwrap()
                    .get(pool_id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("pool '{pool_id}' not found"))
            }
            async fn register_pool(&self, schema: DataPoolSchema) -> Result<DataPoolSchema> {
                self.pools
                    .lock()
                    .unwrap()
                    .insert(schema.pool_id.clone(), schema.clone());
                Ok(schema)
            }
            async fn resolve_slice(
                &self,
                _pool_id: &str,
                _pointer_uri: &str,
                _offset: u32,
                _limit: u32,
                _max_bytes: u32,
            ) -> Result<DataSlicePayload> {
                anyhow::bail!("unexpected resolve_slice")
            }
            async fn apply_external_effect(
                &self,
                _pool_id: &str,
                _pointer_uri: &str,
                _req: &ExternalEffectRequest,
            ) -> Result<ExternalEffectReceipt> {
                anyhow::bail!("unexpected apply_external_effect")
            }
            async fn hydrate_idempotency(
                &self,
                _pool_id: &str,
                _receipts: &HashMap<String, ExternalEffectReceipt>,
            ) -> Result<()> {
                anyhow::bail!("hydration failed")
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let ns = "hydrate_err_ns";
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        store.init(ns).await.expect("init");
        let schema = DataPoolSchema {
            connector_id: "memory_pool".to_string(),
            pool_id: "p_hydr".to_string(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 10,
            max_slice_bytes: 4096,
            description: "hydration test".to_string(),
        };
        let bus = Arc::new(ThalamicBus::new(16));
        let kernel1 = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": schema,
                    "records": { "items": [{ "v": 1 }] }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_hydr",
                        "connector_id": "memory_pool",
                        "pool_id": "p_hydr",
                        "pointer_uri": "items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": 1000,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        // Seed an active action receipt and apply once so pool_idempotency is non-empty.
        seed_receipt(&store_impl, ns, "rcpt_h1", "ptr_hydr", "p_hydr", false).await;
        kernel1
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_hydr",
                        "operation": "append",
                        "payload": { "v": 2 },
                        "action_receipt_id": "rcpt_h1",
                        "idempotency_key": "idem-h1"
                    },
                    "now_secs": 1000
                }),
                Some(ns),
            )
            .await
            .expect("initial apply");

        let persisted = kernel1
            .memory
            .list_data_pools(ns, Some("memory_pool"), None)
            .await
            .expect("list pools");
        let receipts = kernel1
            .memory
            .pool_idempotency(ns, &persisted[0].0)
            .await
            .expect("receipts");
        assert!(
            !receipts.is_empty(),
            "test setup must persist at least one idempotency receipt"
        );
        let reg = DataConnectorRegistry::new();
        reg.register(Arc::new(FailHydrateConnector {
            pools: std::sync::Mutex::new(HashMap::new()),
        }))
        .unwrap();
        let fail_conn = reg.get("fail_hydrate").unwrap();
        let mut kernel2 = AgentKernel::new(store.clone(), bus, dir.path().to_path_buf());
        kernel2.connectors = Arc::new(reg);
        let mut fail_pool = persisted[0].0.clone();
        fail_pool.connector_id = "fail_hydrate".to_string();
        let mut fail_records = HashMap::new();
        fail_records.insert("items".to_string(), vec![json!({ "v": 1 })]);
        kernel2
            .memory
            .register_data_pool(ns, &fail_pool, Some(&fail_records), Some(ns))
            .await
            .expect("register fail_hydrate pool");
        let first_receipt = receipts.values().next().unwrap().clone();
        let first_key = receipts.keys().next().unwrap().clone();
        kernel2
            .memory
            .register_pool_effect_receipt(ns, &fail_pool, &first_key, &first_receipt, Some(ns))
            .await
            .expect("persist receipt for fail_hydrate");

        let err = kernel2
            .describe_pool_with_hydration(ns, &fail_conn, &fail_pool.pool_id)
            .await
            .expect_err("hydration failure must propagate");
        assert!(
            err.to_string().contains("hydration failed"),
            "unexpected error: {err}"
        );
        let key = (
            ns.to_string(),
            fail_pool.connector_id.clone(),
            fail_pool.pool_id.clone(),
        );
        assert!(
            !kernel2.hydrated_pools.lock().unwrap().contains(&key),
            "pool must not be marked hydrated after hydrate_idempotency failure"
        );
    }

    /// Pre-#351 digest encoding: SHA-256 over the plain concatenation of
    /// each record's serialized JSON, with no per-record length prefix.
    fn legacy_source_digest(records: &[serde_json::Value]) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        for record in records {
            hasher.update(serde_json::to_vec(record).expect("serialize record"));
        }
        hex::encode(hasher.finalize())
    }

    /// F6: the real in-memory connector through the real kernel must report
    /// the legacy prior digest of the PRE-mutation records; before the fix
    /// the receipt hashed the post-effect state, so a legacy-digest CAS
    /// expectation was denied by the write-back post-gate.
    #[tokio::test]
    async fn real_inmemory_legacy_digest_cas_write_back_via_kernel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_legacy_cas_inmem";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();
        let legacy_digest = legacy_source_digest(&[json!({"v": 1})]);

        let kernel = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "legacy_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Legacy CAS write-back"
                    },
                    "records": { "mem://items": [{"v": 1}] }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_legacy_mem",
                        "connector_id": "memory_pool",
                        "pool_id": "legacy_mem",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_legacy_mem",
            "ptr_legacy_mem",
            "legacy_mem",
            false,
        )
        .await;

        let receipt = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_legacy_mem",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_legacy_mem",
                        "expected_source_sha256": legacy_digest,
                        "idempotency_key": "idem-legacy-mem"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("legacy digest of the prior records must pass the CAS post-gate");
        assert_eq!(receipt["applied"], true);
        assert_eq!(
            receipt["prior_source_sha256_legacy"],
            json!(legacy_digest),
            "the legacy prior digest must describe the pre-mutation records"
        );

        let slice = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {
                        "pointer_id": "ptr_legacy_mem",
                        "offset": 0,
                        "limit": 10,
                        "max_bytes": 1024
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("resolve after write-back");
        assert_eq!(
            slice["records"],
            json!([{"v": 1}, {"v": 2}]),
            "the append must be visible after the write-back: {slice}"
        );
    }

    /// F6 companion: a CAS expectation matching neither encoding of the
    /// prior records must fail at the connector's CAS check with the pool
    /// left unmutated.
    #[tokio::test]
    async fn real_inmemory_legacy_digest_cas_mismatch_leaves_pool_unmutated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_mismatch_cas_inmem";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();
        // Digest of records this pool never held: matches no encoding of [v:1].
        let wrong_digest = legacy_source_digest(&[json!({"v": 9})]);

        let kernel = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "memory_pool",
                        "pool_id": "mismatch_mem",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Legacy CAS mismatch"
                    },
                    "records": { "mem://items": [{"v": 1}] }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_mismatch_mem",
                        "connector_id": "memory_pool",
                        "pool_id": "mismatch_mem",
                        "pointer_uri": "mem://items",
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_mismatch_mem",
            "ptr_mismatch_mem",
            "mismatch_mem",
            false,
        )
        .await;

        let err = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_mismatch_mem",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_mismatch_mem",
                        "expected_source_sha256": wrong_digest,
                        "idempotency_key": "idem-mismatch-mem"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect_err("mismatched CAS expectation must fail");
        assert!(
            err.to_string().contains("CAS conflict"),
            "unexpected error: {err}"
        );

        let slice = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "resolve_pointer",
                    "req": {
                        "pointer_id": "ptr_mismatch_mem",
                        "offset": 0,
                        "limit": 10,
                        "max_bytes": 1024
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("resolve after the denied effect");
        assert_eq!(
            slice["records"],
            json!([{"v": 1}]),
            "the pool must stay unmutated: {slice}"
        );
    }

    /// F6 on the file-backed connector: the legacy prior digest is captured
    /// from the pre-mutation on-disk records, and the accepted append is
    /// durable on disk.
    #[tokio::test]
    async fn real_jsonfile_legacy_digest_cas_write_back_via_kernel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_legacy_cas_json";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let file_name = "legacy_items.json";
        let file_path = dir.path().join(file_name);
        std::fs::write(
            &file_path,
            serde_json::to_string_pretty(&vec![json!({"v": 1})]).expect("seed file"),
        )
        .expect("seed file");
        let legacy_digest = legacy_source_digest(&[json!({"v": 1})]);

        let kernel = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "json_file",
                        "pool_id": "legacy_json",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Legacy CAS json write-back"
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_legacy_json",
                        "connector_id": "json_file",
                        "pool_id": "legacy_json",
                        "pointer_uri": file_name,
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_legacy_json",
            "ptr_legacy_json",
            "legacy_json",
            false,
        )
        .await;

        let receipt = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_legacy_json",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_legacy_json",
                        "expected_source_sha256": legacy_digest,
                        "idempotency_key": "idem-legacy-json"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect("legacy digest of the prior records must pass the CAS post-gate");
        assert_eq!(receipt["applied"], true);
        assert_eq!(
            receipt["prior_source_sha256_legacy"],
            json!(legacy_digest),
            "the legacy prior digest must describe the pre-mutation records"
        );

        let on_disk: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&file_path).expect("read file"))
                .expect("parse on-disk records");
        assert_eq!(
            on_disk,
            vec![json!({"v": 1}), json!({"v": 2})],
            "the append must be durable on disk"
        );
    }

    /// F6 companion: a mismatched expectation must leave the file-backed
    /// pool's on-disk records untouched.
    #[tokio::test]
    async fn real_jsonfile_legacy_digest_cas_mismatch_leaves_file_unmutated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store init"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        let ns = "ns_mismatch_cas_json";
        store.init(ns).await.expect("init ns");
        let bus = Arc::new(ThalamicBus::new(64));
        let now = now_epoch();

        let file_name = "mismatch_items.json";
        let file_path = dir.path().join(file_name);
        std::fs::write(
            &file_path,
            serde_json::to_string_pretty(&vec![json!({"v": 1})]).expect("seed file"),
        )
        .expect("seed file");
        let wrong_digest = legacy_source_digest(&[json!({"v": 9})]);

        let kernel = AgentKernel::new(store.clone(), bus.clone(), dir.path().to_path_buf());
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pool",
                    "schema": {
                        "connector_id": "json_file",
                        "pool_id": "mismatch_json",
                        "access_mode": "read_write",
                        "entity_types": ["item"],
                        "max_slice_rows": 25,
                        "max_slice_bytes": 2048,
                        "description": "Legacy CAS json mismatch"
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pool");
        kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "register_pointer",
                    "record": {
                        "pointer_id": "ptr_mismatch_json",
                        "connector_id": "json_file",
                        "pool_id": "mismatch_json",
                        "pointer_uri": file_name,
                        "entity_type": "item",
                        "expected_source_sha256": null,
                        "captured_at_secs": now,
                        "max_staleness_secs": 3600
                    }
                }),
                Some(ns),
            )
            .await
            .expect("register pointer");
        seed_receipt(
            &store_impl,
            ns,
            "rcpt_mismatch_json",
            "ptr_mismatch_json",
            "mismatch_json",
            false,
        )
        .await;

        let err = kernel
            .execute_connector_command(
                ns,
                &json!({
                    "operation": "apply_effect",
                    "req": {
                        "pointer_id": "ptr_mismatch_json",
                        "operation": "append",
                        "payload": {"v": 2},
                        "action_receipt_id": "rcpt_mismatch_json",
                        "expected_source_sha256": wrong_digest,
                        "idempotency_key": "idem-mismatch-json"
                    },
                    "now_secs": now
                }),
                Some(ns),
            )
            .await
            .expect_err("mismatched CAS expectation must fail");
        assert!(
            err.to_string().contains("CAS conflict"),
            "unexpected error: {err}"
        );

        let on_disk: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&file_path).expect("read file"))
                .expect("parse on-disk records");
        assert_eq!(
            on_disk,
            vec![json!({"v": 1})],
            "the on-disk records must stay unmutated"
        );
    }

    /// M4: one broken persisted pool must not fail hydration of a healthy
    /// sibling; the broken pool itself still surfaces its own error, and a
    /// failed claim is rolled back instead of lingering as hydrated.
    #[tokio::test]
    async fn describe_pool_with_hydration_skips_unrelated_broken_pool() {
        struct FailRegisterConnector {
            pools: std::sync::Mutex<HashMap<String, DataPoolSchema>>,
        }
        #[async_trait]
        impl DataConnector for FailRegisterConnector {
            fn connector_id(&self) -> &str {
                "fail_reg"
            }
            fn supports_pool_registration(&self) -> bool {
                true
            }
            async fn describe_pool(&self, pool_id: &str) -> Result<DataPoolSchema> {
                self.pools
                    .lock()
                    .unwrap()
                    .get(pool_id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("pool '{pool_id}' not found"))
            }
            async fn register_pool(&self, schema: DataPoolSchema) -> Result<DataPoolSchema> {
                if schema.pool_id.contains("broken_pool") {
                    anyhow::bail!("register failed for {}", schema.pool_id);
                }
                self.pools
                    .lock()
                    .unwrap()
                    .insert(schema.pool_id.clone(), schema.clone());
                Ok(schema)
            }
            async fn resolve_slice(
                &self,
                _pool_id: &str,
                _pointer_uri: &str,
                _offset: u32,
                _limit: u32,
                _max_bytes: u32,
            ) -> Result<DataSlicePayload> {
                anyhow::bail!("unexpected resolve_slice")
            }
            async fn apply_external_effect(
                &self,
                _pool_id: &str,
                _pointer_uri: &str,
                _req: &ExternalEffectRequest,
            ) -> Result<ExternalEffectReceipt> {
                anyhow::bail!("unexpected apply_external_effect")
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let ns = "ns_skip_broken";
        let store_impl =
            Arc::new(LadybugStore::for_testing(dir.path().join("db"), 4).expect("store"));
        let store: Arc<dyn VectorStore> = store_impl.clone();
        store.init(ns).await.expect("init");
        let bus = Arc::new(ThalamicBus::new(16));
        let reg = DataConnectorRegistry::new();
        reg.register(Arc::new(FailRegisterConnector {
            pools: std::sync::Mutex::new(HashMap::new()),
        }))
        .unwrap();
        let fail_conn = reg.get("fail_reg").unwrap();
        let mut kernel = AgentKernel::new(store.clone(), bus, dir.path().to_path_buf());
        kernel.connectors = Arc::new(reg);

        let healthy_pool = DataPoolSchema {
            connector_id: "fail_reg".to_string(),
            pool_id: "healthy_pool".to_string(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec!["item".to_string()],
            max_slice_rows: 10,
            max_slice_bytes: 4096,
            description: "healthy".to_string(),
        };
        let broken_pool = DataPoolSchema {
            pool_id: "broken_pool".to_string(),
            description: "broken".to_string(),
            ..healthy_pool.clone()
        };
        let mut healthy_records = HashMap::new();
        healthy_records.insert("items".to_string(), vec![json!({"v": 1})]);
        kernel
            .memory
            .register_data_pool(ns, &healthy_pool, Some(&healthy_records), Some(ns))
            .await
            .expect("persist healthy pool");
        kernel
            .memory
            .register_data_pool(ns, &broken_pool, None, Some(ns))
            .await
            .expect("persist broken pool");

        // The healthy pool hydrates even though its broken sibling fails.
        let (matched_schema, matched_id) = kernel
            .describe_pool_with_hydration(ns, &fail_conn, "healthy_pool")
            .await
            .expect("healthy pool must hydrate despite the broken sibling");
        assert_eq!(matched_schema.pool_id, "healthy_pool");
        assert_eq!(
            matched_id,
            AgentKernel::scoped_connector_pool_id(ns, "healthy_pool")
        );

        // The broken pool surfaces its own error instead of being skipped.
        let err = kernel
            .describe_pool_with_hydration(ns, &fail_conn, "broken_pool")
            .await
            .expect_err("the requested broken pool must report its error");
        assert!(
            err.to_string().contains("register failed for"),
            "unexpected error: {err}"
        );

        // The failed claim must not linger as hydrated.
        let healthy_key = (
            ns.to_string(),
            "fail_reg".to_string(),
            "healthy_pool".to_string(),
        );
        let broken_key = (
            ns.to_string(),
            "fail_reg".to_string(),
            "broken_pool".to_string(),
        );
        let hydrated = kernel.hydrated_pools.lock().unwrap();
        assert!(
            hydrated.contains(&healthy_key),
            "the healthy pool stays claimed"
        );
        assert!(
            !hydrated.contains(&broken_key),
            "the broken pool claim must be rolled back"
        );
    }
}
