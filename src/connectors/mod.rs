use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataPoolAccessMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataPoolSchema {
    pub connector_id: String,
    pub pool_id: String,
    pub access_mode: DataPoolAccessMode,
    pub entity_types: Vec<String>,
    pub max_slice_rows: u32,
    pub max_slice_bytes: u32,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataPointerRecord {
    pub pointer_id: String,
    pub connector_id: String,
    pub pool_id: String,
    pub pointer_uri: String,
    pub entity_type: String,
    pub expected_source_sha256: Option<String>,
    pub captured_at_secs: u64,
    pub max_staleness_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSliceRequest {
    pub pointer_id: String,
    pub offset: u32,
    pub limit: u32,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSlicePayload {
    pub pointer_id: String,
    pub connector_id: String,
    pub pool_id: String,
    pub pointer_uri: String,
    pub records: Vec<Value>,
    pub payload_bytes: u32,
    pub source_sha256: String,
    pub slice_sha256: String,
    pub observed_at_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalEffectRequest {
    pub pointer_id: String,
    pub operation: String,
    pub payload: Value,
    pub action_receipt_id: String,
    pub expected_source_sha256: Option<String>,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalEffectReceipt {
    pub pointer_id: String,
    pub connector_id: String,
    pub pool_id: String,
    pub operation: String,
    pub idempotency_key: String,
    pub applied: bool,
    pub prior_source_sha256: String,
    /// Legacy-encoded digest of the same prior records. Populated so a
    /// pointer captured before the #351 encoding change still passes the
    /// kernel's write-back CAS check (review 4670091380). Old receipts
    /// deserialize with an empty string via `#[serde(default)]`.
    #[serde(default)]
    pub prior_source_sha256_legacy: String,
    pub new_source_sha256: String,
    pub details: String,
}

/// Post-effect state the kernel persists for a connector whose records are
/// not already durable. `prior_records` is the pointer's state before this
/// effect; the persistence layer compares it with the stored row so a
/// concurrent same-pointer write is a conflict instead of a lost update.
#[derive(Debug, Clone)]
pub struct WriteBackSnapshot {
    pub prior_records: Vec<Value>,
    pub pointer_records: Vec<Value>,
    /// The receipt produced by the written pointer's latest effect, keyed by
    /// the connector's idempotency key.
    pub idempotency: HashMap<String, ExternalEffectReceipt>,
}

#[async_trait]
pub trait DataConnector: Send + Sync {
    fn connector_id(&self) -> &str;
    /// Whether this connector accepts dynamic `register_pool` calls during kernel hydration.
    /// Fixed-schema connectors return `false` so hydration reuses their existing `pool_id`.
    fn supports_pool_registration(&self) -> bool {
        false
    }
    async fn describe_pool(&self, pool_id: &str) -> Result<DataPoolSchema>;
    async fn register_pool(&self, schema: DataPoolSchema) -> Result<DataPoolSchema> {
        let _ = schema;
        Err(anyhow!(
            "connector '{}' does not support pool registration",
            self.connector_id()
        ))
    }
    async fn seed_records(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        records: Vec<Value>,
    ) -> Result<()> {
        let _ = (pool_id, pointer_uri, records);
        Ok(())
    }
    async fn resolve_slice(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        offset: u32,
        limit: u32,
        max_bytes: u32,
    ) -> Result<DataSlicePayload>;
    async fn apply_external_effect(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        req: &ExternalEffectRequest,
    ) -> Result<ExternalEffectReceipt>;

    /// Full record snapshot for connectors whose records are not otherwise
    /// durable. `None` means the connector already persists its own state
    /// (for example a file-backed connector) and needs no write-through.
    ///
    /// The snapshot is per written pointer plus the receipts to retain, so
    /// concurrent kernels writing different pointers do not overwrite each
    /// other's records.
    async fn snapshot_write_back(
        &self,
        pool_id: &str,
        pointer_uri: &str,
    ) -> Result<Option<WriteBackSnapshot>> {
        let _ = (pool_id, pointer_uri);
        Ok(None)
    }

    /// Restore persisted idempotency receipts during pool hydration.
    async fn hydrate_idempotency(
        &self,
        pool_id: &str,
        receipts: &HashMap<String, ExternalEffectReceipt>,
    ) -> Result<()> {
        let _ = (pool_id, receipts);
        Ok(())
    }

    /// Roll back an in-memory effect whose persistence was rejected, so a
    /// reused kernel does not expose an uncommitted mutation or replay its
    /// receipt.
    async fn rollback_write_back(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        prior_records: &[Value],
        idempotency: &HashMap<String, ExternalEffectReceipt>,
    ) -> Result<()> {
        let _ = (pool_id, pointer_uri, prior_records, idempotency);
        Ok(())
    }
}

pub struct DataConnectorRegistry {
    connectors: RwLock<HashMap<String, Arc<dyn DataConnector>>>,
}

impl DataConnectorRegistry {
    pub fn new() -> Self {
        DataConnectorRegistry {
            connectors: RwLock::new(HashMap::new()),
        }
    }

    fn default_pool_schemas(connector_id: &str) -> [DataPoolSchema; 2] {
        [
            DataPoolSchema {
                connector_id: connector_id.to_string(),
                pool_id: "default".to_string(),
                access_mode: DataPoolAccessMode::ReadWrite,
                entity_types: vec!["json_record".to_string()],
                max_slice_rows: 1000,
                max_slice_bytes: 1_048_576,
                description: "Default read-write data pool".to_string(),
            },
            DataPoolSchema {
                connector_id: connector_id.to_string(),
                pool_id: "readonly".to_string(),
                access_mode: DataPoolAccessMode::ReadOnly,
                entity_types: vec!["json_record".to_string()],
                max_slice_rows: 1000,
                max_slice_bytes: 1_048_576,
                description: "Default read-only data pool".to_string(),
            },
        ]
    }

    fn load_configured_pool_schemas(workspace_root: &Path) -> Vec<DataPoolSchema> {
        let config_path = workspace_root
            .join(".NeuroStrata")
            .join("connector_pools.json");
        let Ok(raw) = std::fs::read_to_string(&config_path) else {
            return Vec::new();
        };
        if let Ok(schemas) = serde_json::from_str::<Vec<DataPoolSchema>>(&raw) {
            return schemas;
        }
        if let Ok(wrapper) = serde_json::from_str::<Value>(&raw) {
            if let Some(arr) = wrapper.get("pools") {
                if let Ok(schemas) = serde_json::from_value::<Vec<DataPoolSchema>>(arr.clone()) {
                    return schemas;
                }
            }
        }
        Vec::new()
    }

    pub fn new_with_defaults(workspace_root: PathBuf) -> Self {
        let reg = DataConnectorRegistry::new();
        let inmem = Arc::new(InMemoryPoolConnector::new());
        let json = Arc::new(JsonFilePoolConnector::new(workspace_root.clone()));
        for schema in Self::default_pool_schemas(inmem.connector_id()) {
            inmem.upsert_pool(schema);
        }
        for schema in Self::default_pool_schemas(json.connector_id()) {
            json.register_pool(schema);
        }
        for schema in Self::load_configured_pool_schemas(&workspace_root) {
            if schema.connector_id == inmem.connector_id() {
                inmem.upsert_pool(schema);
            } else if schema.connector_id == json.connector_id() {
                json.register_pool(schema);
            }
        }
        reg.register(inmem).expect("register in-memory connector");
        reg.register(json).expect("register json-file connector");
        reg
    }

    pub fn register(&self, connector: Arc<dyn DataConnector>) -> Result<()> {
        let id = connector.connector_id().to_string();
        let mut connectors = self.connectors.write().unwrap();
        if connectors.contains_key(&id) {
            return Err(anyhow!("connector_id '{}' already registered", id));
        }
        connectors.insert(id, connector);
        Ok(())
    }

    pub fn get(&self, connector_id: &str) -> Option<Arc<dyn DataConnector>> {
        let connectors = self.connectors.read().unwrap();
        connectors.get(connector_id).cloned()
    }

    pub fn list_connector_ids(&self) -> Vec<String> {
        let connectors = self.connectors.read().unwrap();
        let mut ids: Vec<String> = connectors.keys().cloned().collect();
        ids.sort();
        ids
    }
}

impl Default for DataConnectorRegistry {
    fn default() -> Self {
        DataConnectorRegistry::new()
    }
}

struct InMemoryPoolEntry {
    schema: DataPoolSchema,
    records: HashMap<String, Vec<Value>>,
    idempotency: HashMap<String, ExternalEffectReceipt>,
    /// Pointer records before the most recent effect, used by the kernel to
    /// detect a concurrent same-pointer write at persistence time.
    prior_records: HashMap<String, Vec<Value>>,
    /// Idempotency key produced by the pointer's most recent effect. Only
    /// that receipt is snapshotted for persistence, so a receipt from a
    /// rejected write is never made durable by a later write elsewhere.
    last_receipt_keys: HashMap<String, String>,
}

pub struct InMemoryPoolConnector {
    id: String,
    pools: RwLock<HashMap<String, InMemoryPoolEntry>>,
}

impl InMemoryPoolConnector {
    pub fn new() -> Self {
        InMemoryPoolConnector {
            id: "memory_pool".to_string(),
            pools: RwLock::new(HashMap::new()),
        }
    }

    pub fn upsert_pool(&self, schema: DataPoolSchema) {
        let mut pools = self.pools.write().unwrap();
        let pool_id = schema.pool_id.clone();
        if let Some(entry) = pools.get_mut(&pool_id) {
            entry.schema = schema;
        } else {
            pools.insert(
                pool_id,
                InMemoryPoolEntry {
                    schema,
                    records: HashMap::new(),
                    idempotency: HashMap::new(),
                    prior_records: HashMap::new(),
                    last_receipt_keys: HashMap::new(),
                },
            );
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn seed_records(&self, pool_id: &str, pointer_uri: &str, records: Vec<Value>) {
        let mut pools = self.pools.write().unwrap();
        let pool = pools
            .get_mut(pool_id)
            .expect("pool must be created via upsert_pool before seeding");
        pool.records.insert(pointer_uri.to_string(), records);
    }

    fn compute_source_sha256(records: &[Value]) -> String {
        hash_records_sha256(records)
    }

    fn compute_slice_sha256(records: &[Value]) -> String {
        hash_records_sha256(records)
    }
}

/// Hash a record set with an unambiguous per-record length prefix.
///
/// Concatenating per-record JSON let `[1,23]` and `[12,3]` feed the hasher
/// the same `123` byte stream (issue #351). Prefixing each record with its
/// byte length makes the encoding injective, so a boundary-shifted change
/// can no longer pass a source-digest compare-and-swap check.
fn hash_records_sha256(records: &[Value]) -> String {
    let mut hasher = Sha256::new();
    for record in records {
        let bytes = serde_json::to_vec(record).expect("serialize record");
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    hex::encode(hasher.finalize())
}

/// Digest encoding used before the issue #351 fix: plain concatenation of
/// each record's serialized JSON. Kept only to recognize expectations that
/// were persisted before the length-prefixed encoding shipped.
fn hash_records_sha256_legacy(records: &[Value]) -> String {
    let mut hasher = Sha256::new();
    for record in records {
        hasher.update(serde_json::to_vec(record).expect("serialize record"));
    }
    hex::encode(hasher.finalize())
}

/// True when `expected` matches the current encoding or a digest persisted
/// before the #351 encoding change (Codex review 4670091380).
///
/// Any raw string compare against a persisted source digest must go through
/// this helper, or write-back CAS rejects every pointer captured with the
/// legacy encoding until its expectation is recaptured.
pub fn source_digest_matches(expected: &str, records: &[Value]) -> bool {
    expected == hash_records_sha256(records) || expected == hash_records_sha256_legacy(records)
}

/// Durable retry key for one logical effect, mirroring the kernel's
/// `AgentKernel::effect_dedup_key` (#350): the action receipt, pointer URI, and
/// idempotency key together name one effect, so the receipt is part of the key.
/// A retry under a new receipt names a new effect, not a replay of the first
/// effect's receipt (#399).
fn effect_dedup_key(req: &ExternalEffectRequest, pointer_uri: &str) -> String {
    serde_json::json!([req.action_receipt_id, pointer_uri, req.idempotency_key]).to_string()
}

impl Default for InMemoryPoolConnector {
    fn default() -> Self {
        InMemoryPoolConnector::new()
    }
}

#[async_trait]
impl DataConnector for InMemoryPoolConnector {
    fn connector_id(&self) -> &str {
        &self.id
    }

    fn supports_pool_registration(&self) -> bool {
        true
    }

    async fn describe_pool(&self, pool_id: &str) -> Result<DataPoolSchema> {
        let pools = self.pools.read().unwrap();
        match pools.get(pool_id) {
            Some(entry) => Ok(entry.schema.clone()),
            None => Err(anyhow!("pool '{}' not found", pool_id)),
        }
    }

    async fn register_pool(&self, mut schema: DataPoolSchema) -> Result<DataPoolSchema> {
        if schema.pool_id.trim().is_empty() {
            return Err(anyhow!("pool_id must not be empty"));
        }
        if schema.connector_id.trim().is_empty() {
            schema.connector_id = self.connector_id().to_string();
        } else if schema.connector_id != self.connector_id() {
            return Err(anyhow!(
                "schema connector_id '{}' does not match '{}'",
                schema.connector_id,
                self.connector_id()
            ));
        }
        self.upsert_pool(schema.clone());
        Ok(schema)
    }

    async fn seed_records(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        records: Vec<Value>,
    ) -> Result<()> {
        let mut pools = self.pools.write().unwrap();
        let pool = pools
            .get_mut(pool_id)
            .ok_or_else(|| anyhow!("pool '{}' not found", pool_id))?;
        pool.records.insert(pointer_uri.to_string(), records);
        Ok(())
    }

    async fn resolve_slice(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        offset: u32,
        limit: u32,
        max_bytes: u32,
    ) -> Result<DataSlicePayload> {
        let pools = self.pools.read().unwrap();
        let pool = pools
            .get(pool_id)
            .ok_or_else(|| anyhow!("pool '{}' not found", pool_id))?;
        let all_records = pool.records.get(pointer_uri).ok_or_else(|| {
            anyhow!(
                "pointer_uri '{}' not found in pool '{}'",
                pointer_uri,
                pool_id
            )
        })?;
        let source_sha = InMemoryPoolConnector::compute_source_sha256(all_records);
        let start = offset as usize;
        let end = (offset + limit) as usize;
        let slice = if start >= all_records.len() {
            Vec::new()
        } else {
            all_records[start..std::cmp::min(end, all_records.len())].to_vec()
        };
        let slice_sha = InMemoryPoolConnector::compute_slice_sha256(&slice);
        let payload_bytes_usize = serde_json::to_vec(&slice)
            .map_err(|e| anyhow!("failed to serialize slice: {e}"))?
            .len();
        let payload_bytes = u32::try_from(payload_bytes_usize).map_err(|_| {
            anyhow!(
                "slice payload size {} exceeds u32::MAX",
                payload_bytes_usize
            )
        })?;
        if payload_bytes > max_bytes {
            return Err(anyhow!(
                "slice payload size {} exceeds requested max_bytes {}",
                payload_bytes,
                max_bytes
            ));
        }
        Ok(DataSlicePayload {
            pointer_id: pointer_uri.to_string(),
            connector_id: self.connector_id().to_string(),
            pool_id: pool_id.to_string(),
            pointer_uri: pointer_uri.to_string(),
            records: slice,
            payload_bytes,
            source_sha256: source_sha,
            slice_sha256: slice_sha,
            observed_at_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        })
    }

    async fn apply_external_effect(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        req: &ExternalEffectRequest,
    ) -> Result<ExternalEffectReceipt> {
        let mut pools = self.pools.write().unwrap();
        let pool = pools
            .get_mut(pool_id)
            .ok_or_else(|| anyhow!("pool '{}' not found", pool_id))?;
        let idempotency_key = effect_dedup_key(req, pointer_uri);
        if pool.schema.access_mode == DataPoolAccessMode::ReadOnly {
            return Err(anyhow!("pool '{}' is read-only", pool_id));
        }
        if let Some(receipt) = pool.idempotency.get(&idempotency_key).cloned() {
            // A replay changes nothing; record the current state as "prior"
            // so persistence does not report a self-conflict.
            let current = pool.records.get(pointer_uri).cloned().unwrap_or_default();
            pool.prior_records.insert(pointer_uri.to_string(), current);
            pool.last_receipt_keys
                .insert(pointer_uri.to_string(), idempotency_key.clone());
            return Ok(receipt);
        }
        let all_records = pool.records.get_mut(pointer_uri).ok_or_else(|| {
            anyhow!(
                "pointer_uri '{}' not found in pool '{}'",
                pointer_uri,
                pool_id
            )
        })?;
        let prior_records = all_records.clone();
        let current_source_sha = InMemoryPoolConnector::compute_source_sha256(all_records);
        // F6: capture the legacy digest of the same pre-mutation records the
        // current-encoding digest describes; hashing after the append would
        // report the post-effect state as "prior".
        let prior_source_sha256_legacy = hash_records_sha256_legacy(all_records.as_slice());
        if let Some(expected) = &req.expected_source_sha256 {
            if !source_digest_matches(expected, all_records.as_slice()) {
                return Err(anyhow!(
                    "CAS conflict: expected source sha256 {}, got {}",
                    expected,
                    current_source_sha
                ));
            }
        }
        let operation = req.operation.to_lowercase();
        match operation.as_str() {
            "append" => {
                if let Some(arr) = req.payload.as_array() {
                    all_records.extend(arr.clone());
                } else {
                    all_records.push(req.payload.clone());
                }
            }
            "replace" => {
                if let Some(arr) = req.payload.as_array() {
                    *all_records = arr.clone();
                } else {
                    *all_records = vec![req.payload.clone()];
                }
            }
            _ => {
                return Err(anyhow!("unsupported operation '{}'", req.operation));
            }
        }
        let new_source_sha = InMemoryPoolConnector::compute_source_sha256(all_records);
        pool.prior_records
            .insert(pointer_uri.to_string(), prior_records);
        pool.last_receipt_keys
            .insert(pointer_uri.to_string(), idempotency_key.clone());
        let receipt = ExternalEffectReceipt {
            pointer_id: pointer_uri.to_string(),
            connector_id: self.connector_id().to_string(),
            pool_id: pool_id.to_string(),
            operation: req.operation.clone(),
            idempotency_key: req.idempotency_key.clone(),
            applied: true,
            prior_source_sha256: current_source_sha,
            prior_source_sha256_legacy,
            new_source_sha256: new_source_sha,
            details: format!("{} applied", req.operation),
        };
        pool.idempotency.insert(idempotency_key, receipt.clone());
        Ok(receipt)
    }

    /// #331: records live only in this connector's map. Return the written
    /// pointer's post-effect records plus the receipts to retain; the kernel
    /// merges them into the persisted pool state.
    async fn snapshot_write_back(
        &self,
        pool_id: &str,
        pointer_uri: &str,
    ) -> Result<Option<WriteBackSnapshot>> {
        let pools = self.pools.read().unwrap();
        let Some(entry) = pools.get(pool_id) else {
            return Ok(None);
        };
        let pointer_records = entry.records.get(pointer_uri).cloned().unwrap_or_default();
        let prior_records = entry
            .prior_records
            .get(pointer_uri)
            .cloned()
            .unwrap_or_else(|| pointer_records.clone());
        // Review 490f0340#r4650391609: snapshot only the receipt produced by
        // this pointer's latest effect. A receipt whose persistence was
        // rejected stays out of later snapshots (and therefore out of the
        // durable row).
        let mut idempotency = HashMap::new();
        if let Some(key) = entry.last_receipt_keys.get(pointer_uri) {
            if let Some(receipt) = entry.idempotency.get(key) {
                idempotency.insert(key.clone(), receipt.clone());
            }
        }
        Ok(Some(WriteBackSnapshot {
            prior_records,
            pointer_records,
            idempotency,
        }))
    }

    async fn hydrate_idempotency(
        &self,
        pool_id: &str,
        receipts: &HashMap<String, ExternalEffectReceipt>,
    ) -> Result<()> {
        if let Some(entry) = self.pools.write().unwrap().get_mut(pool_id) {
            entry
                .idempotency
                .extend(receipts.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        Ok(())
    }

    /// Review 700fdbe0#r4650486569: a rejected persistence restores the
    /// pointer's pre-effect records and drops the uncommitted receipt. A
    /// replay (records already equal to prior) is left untouched.
    async fn rollback_write_back(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        prior_records: &[Value],
        idempotency: &HashMap<String, ExternalEffectReceipt>,
    ) -> Result<()> {
        let mut pools = self.pools.write().unwrap();
        let Some(entry) = pools.get_mut(pool_id) else {
            return Ok(());
        };
        let changed = entry
            .records
            .get(pointer_uri)
            .map(|records| records.as_slice())
            != Some(prior_records);
        if !changed {
            return Ok(());
        }
        entry
            .records
            .insert(pointer_uri.to_string(), prior_records.to_vec());
        for key in idempotency.keys() {
            entry.idempotency.remove(key);
        }
        entry.prior_records.remove(pointer_uri);
        entry.last_receipt_keys.remove(pointer_uri);
        Ok(())
    }
}

pub struct JsonFilePoolConnector {
    id: String,
    workspace_root: PathBuf,
    pools: RwLock<HashMap<String, DataPoolSchema>>,
    idempotency: RwLock<HashMap<String, ExternalEffectReceipt>>,
}

impl JsonFilePoolConnector {
    pub fn new(workspace_root: PathBuf) -> Self {
        JsonFilePoolConnector {
            id: "json_file".to_string(),
            workspace_root,
            pools: RwLock::new(HashMap::new()),
            idempotency: RwLock::new(HashMap::new()),
        }
    }

    pub fn register_pool(&self, schema: DataPoolSchema) {
        self.pools
            .write()
            .unwrap()
            .insert(schema.pool_id.clone(), schema);
    }

    fn resolve_path(&self, pointer_uri: &str) -> Result<PathBuf> {
        if pointer_uri.is_empty() {
            return Err(anyhow!("pointer_uri must not be empty"));
        }
        let p = PathBuf::from(pointer_uri);
        for comp in p.components() {
            match comp {
                std::path::Component::Normal(_) | std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    return Err(anyhow!(
                        "pointer_uri '{}' must not contain '..'",
                        pointer_uri
                    ));
                }
                std::path::Component::RootDir => {
                    return Err(anyhow!(
                        "pointer_uri '{}' must be relative to workspace root",
                        pointer_uri
                    ));
                }
                std::path::Component::Prefix(_) => {
                    return Err(anyhow!(
                        "pointer_uri '{}' must not contain a prefix component",
                        pointer_uri
                    ));
                }
            }
        }
        let abs = if p.is_absolute() {
            p
        } else {
            self.workspace_root.join(&p)
        };
        let root_canonical = self
            .workspace_root
            .canonicalize()
            .unwrap_or_else(|_| self.workspace_root.clone());
        let canonical = match abs.canonicalize() {
            Ok(c) => c,
            Err(_) => {
                // If pointer does not exist yet (e.g. for append), resolve the parent and join file name
                let parent = abs.parent().unwrap_or_else(|| Path::new("."));
                let file_name = abs
                    .file_name()
                    .ok_or_else(|| anyhow!("invalid pointer path '{}'", pointer_uri))?;
                let parent_canonical = parent
                    .canonicalize()
                    .unwrap_or_else(|_| parent.to_path_buf());
                parent_canonical.join(file_name)
            }
        };
        if !canonical.starts_with(&root_canonical) {
            return Err(anyhow!(
                "pointer_uri '{}' resolves to path '{}' outside workspace root '{}'",
                pointer_uri,
                canonical.display(),
                root_canonical.display()
            ));
        }
        Ok(canonical)
    }

    fn read_json_file(path: &Path) -> Result<Vec<Value>> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("failed to read {}: {}", path.display(), e))?;
        // Try to parse as JSON array or JSONL
        if let Ok(parsed) = serde_json::from_str::<Vec<Value>>(&content) {
            return Ok(parsed);
        }
        // Fallback: JSONL
        let mut records = Vec::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(line).map_err(|e| {
                anyhow!("invalid JSON line in {}: {} -> {}", path.display(), line, e)
            })?;
            records.push(value);
        }
        if records.is_empty() {
            return Err(anyhow!(
                "file {} is empty or not valid JSON/JSONL",
                path.display()
            ));
        }
        Ok(records)
    }

    fn write_json_file(path: &Path, records: &[Value]) -> Result<()> {
        let content = serde_json::to_string_pretty(records)
            .map_err(|e| anyhow!("failed to serialize records: {}", e))?;
        std::fs::write(path, content)
            .map_err(|e| anyhow!("failed to write {}: {}", path.display(), e))?;
        Ok(())
    }
}

impl Default for JsonFilePoolConnector {
    fn default() -> Self {
        JsonFilePoolConnector::new(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }
}

#[async_trait]
impl DataConnector for JsonFilePoolConnector {
    fn connector_id(&self) -> &str {
        &self.id
    }

    fn supports_pool_registration(&self) -> bool {
        true
    }

    async fn describe_pool(&self, pool_id: &str) -> Result<DataPoolSchema> {
        let pools = self.pools.read().unwrap();
        match pools.get(pool_id) {
            Some(schema) => Ok(schema.clone()),
            None => Err(anyhow!("pool '{}' not found", pool_id)),
        }
    }

    async fn register_pool(&self, mut schema: DataPoolSchema) -> Result<DataPoolSchema> {
        if schema.pool_id.trim().is_empty() {
            return Err(anyhow!("pool_id must not be empty"));
        }
        if schema.connector_id.trim().is_empty() {
            schema.connector_id = self.connector_id().to_string();
        } else if schema.connector_id != self.connector_id() {
            return Err(anyhow!(
                "schema connector_id '{}' does not match '{}'",
                schema.connector_id,
                self.connector_id()
            ));
        }
        JsonFilePoolConnector::register_pool(self, schema.clone());
        Ok(schema)
    }

    async fn resolve_slice(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        offset: u32,
        limit: u32,
        max_bytes: u32,
    ) -> Result<DataSlicePayload> {
        if !self.pools.read().unwrap().contains_key(pool_id) {
            return Err(anyhow!("pool '{}' not found", pool_id));
        }
        let path = self.resolve_path(pointer_uri)?;
        let all_records = JsonFilePoolConnector::read_json_file(&path)?;
        let source_sha = JsonFilePoolConnector::compute_sha(&all_records);
        let start = offset as usize;
        let end = (offset + limit) as usize;
        let slice = if start >= all_records.len() {
            Vec::new()
        } else {
            all_records[start..std::cmp::min(end, all_records.len())].to_vec()
        };
        let slice_sha = JsonFilePoolConnector::compute_sha(&slice);
        let payload_bytes_usize = serde_json::to_vec(&slice)
            .map_err(|e| anyhow!("failed to serialize slice: {e}"))?
            .len();
        let payload_bytes = u32::try_from(payload_bytes_usize).map_err(|_| {
            anyhow!(
                "slice payload size {} exceeds u32::MAX",
                payload_bytes_usize
            )
        })?;
        if payload_bytes > max_bytes {
            return Err(anyhow!(
                "slice payload size {} exceeds requested max_bytes {}",
                payload_bytes,
                max_bytes
            ));
        }
        Ok(DataSlicePayload {
            pointer_id: pointer_uri.to_string(),
            connector_id: self.connector_id().to_string(),
            pool_id: pool_id.to_string(),
            pointer_uri: pointer_uri.to_string(),
            records: slice,
            payload_bytes,
            source_sha256: source_sha,
            slice_sha256: slice_sha,
            observed_at_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        })
    }

    async fn apply_external_effect(
        &self,
        pool_id: &str,
        pointer_uri: &str,
        req: &ExternalEffectRequest,
    ) -> Result<ExternalEffectReceipt> {
        let idempotency_key = format!("{}::{}", pool_id, effect_dedup_key(req, pointer_uri));
        let mut idem = self.idempotency.write().unwrap();
        let schema = {
            let pools = self.pools.read().unwrap();
            pools
                .get(pool_id)
                .cloned()
                .ok_or_else(|| anyhow!("pool '{}' not found", pool_id))?
        };
        if schema.access_mode == DataPoolAccessMode::ReadOnly {
            return Err(anyhow!("pool '{}' is read-only", pool_id));
        }
        if let Some(receipt) = idem.get(&idempotency_key) {
            return Ok(receipt.clone());
        }
        let path = self.resolve_path(pointer_uri)?;
        let mut all_records = JsonFilePoolConnector::read_json_file(&path)?;
        let current_source_sha = JsonFilePoolConnector::compute_sha(&all_records);
        // F6: capture the legacy digest of the same pre-mutation records the
        // current-encoding digest describes, before any write reaches disk.
        let prior_source_sha256_legacy = hash_records_sha256_legacy(&all_records);
        if let Some(expected) = &req.expected_source_sha256 {
            if !source_digest_matches(expected, all_records.as_slice()) {
                return Err(anyhow!(
                    "CAS conflict: expected source sha256 {}, got {}",
                    expected,
                    current_source_sha
                ));
            }
        }
        let operation = req.operation.to_lowercase();
        match operation.as_str() {
            "append" => {
                if let Some(arr) = req.payload.as_array() {
                    all_records.extend(arr.clone());
                } else {
                    all_records.push(req.payload.clone());
                }
            }
            "replace" => {
                if let Some(arr) = req.payload.as_array() {
                    all_records = arr.clone();
                } else {
                    all_records = vec![req.payload.clone()];
                }
            }
            _ => {
                return Err(anyhow!("unsupported operation '{}'", req.operation));
            }
        }
        let new_source_sha = JsonFilePoolConnector::compute_sha(&all_records);
        // Write back
        JsonFilePoolConnector::write_json_file(&path, &all_records)?;
        let receipt = ExternalEffectReceipt {
            pointer_id: pointer_uri.to_string(),
            connector_id: self.connector_id().to_string(),
            pool_id: pool_id.to_string(),
            operation: req.operation.clone(),
            idempotency_key: req.idempotency_key.clone(),
            applied: true,
            prior_source_sha256: current_source_sha,
            prior_source_sha256_legacy,
            new_source_sha256: new_source_sha,
            details: format!("{} applied to {}", req.operation, path.display()),
        };
        idem.insert(idempotency_key, receipt.clone());
        Ok(receipt)
    }

    async fn hydrate_idempotency(
        &self,
        pool_id: &str,
        receipts: &HashMap<String, ExternalEffectReceipt>,
    ) -> Result<()> {
        let mut idem = self.idempotency.write().unwrap();
        for (key, receipt) in receipts {
            // Receipts arrive keyed by the kernel's durable dedup key; re-key
            // through the same pool-scoped derivation the apply path uses so a
            // hydrated retry resolves identically (#399).
            idem.insert(format!("{}::{}", pool_id, key), receipt.clone());
        }
        Ok(())
    }
}

impl JsonFilePoolConnector {
    fn compute_sha(records: &[Value]) -> String {
        hash_records_sha256(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::runtime::Runtime;

    fn rt() -> Runtime {
        Runtime::new().unwrap()
    }

    /// Issue #351: boundary-free concatenation made `[1,23]` and `[12,3]`
    /// hash identically. Every digest helper must separate records.
    #[test]
    fn connector_digests_are_boundary_aware() {
        let a = vec![json!(1), json!(23)];
        let b = vec![json!(12), json!(3)];
        let c = vec![json!(1), json!(24)];
        assert_eq!(
            InMemoryPoolConnector::compute_source_sha256(&a),
            InMemoryPoolConnector::compute_slice_sha256(&a),
            "both in-memory helpers must share one encoding"
        );
        assert_ne!(
            InMemoryPoolConnector::compute_source_sha256(&a),
            InMemoryPoolConnector::compute_source_sha256(&b),
            "[1,23] and [12,3] must not collide"
        );
        assert_ne!(
            InMemoryPoolConnector::compute_slice_sha256(&a),
            InMemoryPoolConnector::compute_slice_sha256(&b),
            "slice digest must not collide either"
        );
        assert_ne!(
            JsonFilePoolConnector::compute_sha(&a),
            JsonFilePoolConnector::compute_sha(&b),
            "file connector digest must not collide"
        );
        assert_ne!(
            InMemoryPoolConnector::compute_source_sha256(&a),
            InMemoryPoolConnector::compute_source_sha256(&c),
            "hasher must stay content-sensitive (control)"
        );
        let s1 = vec![json!("1"), json!("23")];
        let s2 = vec![json!("12"), json!("3")];
        assert_ne!(
            InMemoryPoolConnector::compute_source_sha256(&s1),
            InMemoryPoolConnector::compute_source_sha256(&s2),
            "string records must remain distinct too"
        );
    }

    /// Codex review 4670091380: digests persisted before the v2 encoding
    /// must still satisfy write-back CAS until they are recaptured.
    #[test]
    fn connector_cas_accepts_legacy_and_v2_digests() {
        let records = vec![json!(1), json!(23)];
        let v2 = InMemoryPoolConnector::compute_source_sha256(&records);
        let legacy = hash_records_sha256_legacy(&records);
        assert_ne!(v2, legacy, "encodings must remain distinct");
        assert!(source_digest_matches(&v2, &records));
        assert!(source_digest_matches(&legacy, &records));
        // The legacy concatenation is exactly the collision #351 fixed:
        // `[1,23]` and `[12,3]` both serialize to "123". It stays accepted
        // only for already-persisted expectations, never produced anew.
        assert!(source_digest_matches(&legacy, &[json!(12), json!(3)]));
        assert!(!source_digest_matches(&v2, &[json!(12), json!(3)]));
        assert!(!source_digest_matches(&legacy, &[json!(1), json!(24)]));
        assert!(!source_digest_matches("deadbeef", &records));
    }

    #[test]
    fn test_duplicate_connector_rejection() {
        let reg = DataConnectorRegistry::new();
        let c1: Arc<dyn DataConnector> = Arc::new(InMemoryPoolConnector::new());
        let c2: Arc<dyn DataConnector> = Arc::new(InMemoryPoolConnector::new());
        reg.register(c1).unwrap();
        let err = reg.register(c2).unwrap_err();
        assert!(err.to_string().contains("already registered"));
    }

    #[test]
    fn test_inmemory_describe_pool() {
        let c = InMemoryPoolConnector::new();
        c.upsert_pool(DataPoolSchema {
            connector_id: "memory_pool".into(),
            pool_id: "test_pool".into(),
            access_mode: DataPoolAccessMode::ReadOnly,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        let rt = rt();
        let schema = rt.block_on(c.describe_pool("test_pool")).unwrap();
        assert_eq!(schema.pool_id, "test_pool");
        let err = rt.block_on(c.describe_pool("missing")).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn test_inmemory_resolve_slice_and_hash() {
        let c = InMemoryPoolConnector::new();
        c.upsert_pool(DataPoolSchema {
            connector_id: "memory_pool".into(),
            pool_id: "p".into(),
            access_mode: DataPoolAccessMode::ReadOnly,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        c.seed_records("p", "uri", vec![json!(1), json!(2), json!(3)]);
        let rt = rt();
        let payload = rt
            .block_on(c.resolve_slice("p", "uri", 1, 1, 1024))
            .unwrap();
        assert_eq!(payload.records.len(), 1);
        assert_eq!(payload.records[0], json!(2));
        // source hash = hash of full vec, slice hash = hash of slice
        let full = vec![json!(1), json!(2), json!(3)];
        let expected_source = InMemoryPoolConnector::compute_source_sha256(&full);
        let expected_slice = InMemoryPoolConnector::compute_slice_sha256(&[json!(2)]);
        assert_eq!(payload.source_sha256, expected_source);
        assert_eq!(payload.slice_sha256, expected_slice);
        let slice_bytes = serde_json::to_vec(&payload.records).unwrap().len() as u32;
        assert_eq!(payload.payload_bytes, slice_bytes);
    }

    #[test]
    fn test_inmemory_apply_effect_append_and_cas_and_idempotency() {
        let c = InMemoryPoolConnector::new();
        c.upsert_pool(DataPoolSchema {
            connector_id: "memory_pool".into(),
            pool_id: "p".into(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        c.seed_records("p", "uri", vec![json!(1)]);
        let rt = rt();
        let req = ExternalEffectRequest {
            pointer_id: "uri".into(),
            operation: "append".into(),
            payload: json!(2),
            action_receipt_id: "act".into(),
            expected_source_sha256: None,
            idempotency_key: "key1".into(),
        };
        let receipt = rt
            .block_on(c.apply_external_effect("p", "uri", &req))
            .unwrap();
        assert!(receipt.applied);
        // prior and new should differ after append
        assert_ne!(receipt.prior_source_sha256, receipt.new_source_sha256);
        // Replay idempotency
        let receipt2 = rt
            .block_on(c.apply_external_effect("p", "uri", &req))
            .unwrap();
        assert_eq!(receipt2.new_source_sha256, receipt.new_source_sha256);
        // CAS conflict
        let bad_req = ExternalEffectRequest {
            pointer_id: "uri".into(),
            operation: "replace".into(),
            payload: json!(3),
            action_receipt_id: "act2".into(),
            expected_source_sha256: Some("0000".into()),
            idempotency_key: "key2".into(),
        };
        let err = rt
            .block_on(c.apply_external_effect("p", "uri", &bad_req))
            .unwrap_err();
        assert!(err.to_string().contains("CAS conflict"));
    }

    /// #399: the durable retry key must include the action receipt, so a retry
    /// under a new receipt applies a new effect instead of replaying the first
    /// effect's receipt.
    #[test]
    fn test_inmemory_apply_effect_retry_key_includes_action_receipt_id() {
        let c = InMemoryPoolConnector::new();
        c.upsert_pool(DataPoolSchema {
            connector_id: "memory_pool".into(),
            pool_id: "p".into(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        c.seed_records("p", "uri", vec![json!(1)]);
        let rt = rt();

        let first_req = ExternalEffectRequest {
            pointer_id: "uri".into(),
            operation: "append".into(),
            payload: json!({"v": 2}),
            action_receipt_id: "rcpt_a".into(),
            expected_source_sha256: None,
            idempotency_key: "key1".into(),
        };
        let first = rt
            .block_on(c.apply_external_effect("p", "uri", &first_req))
            .unwrap();
        assert!(first.applied);

        // Same pointer + idempotency key under a different action receipt is a
        // new effect, not a replay of the first effect's receipt.
        let second_req = ExternalEffectRequest {
            pointer_id: "uri".into(),
            operation: "append".into(),
            payload: json!({"v": 3}),
            action_receipt_id: "rcpt_b".into(),
            expected_source_sha256: None,
            idempotency_key: "key1".into(),
        };
        let second = rt
            .block_on(c.apply_external_effect("p", "uri", &second_req))
            .unwrap();
        assert!(
            second.applied,
            "a new action receipt must not replay the first effect"
        );
        let resolved = rt
            .block_on(c.resolve_slice("p", "uri", 0, 10, 1024))
            .unwrap();
        assert_eq!(resolved.records.len(), 3);

        // Replaying the same receipt + idempotency key stays idempotent.
        let replay = rt
            .block_on(c.apply_external_effect("p", "uri", &second_req))
            .unwrap();
        assert_eq!(replay.new_source_sha256, second.new_source_sha256);
        let resolved = rt
            .block_on(c.resolve_slice("p", "uri", 0, 10, 1024))
            .unwrap();
        assert_eq!(resolved.records.len(), 3);

        // Hydration under the durable dedup key replays the persisted receipt.
        let mut hydrated = HashMap::new();
        hydrated.insert(effect_dedup_key(&second_req, "uri"), second.clone());
        let c2 = InMemoryPoolConnector::new();
        c2.upsert_pool(DataPoolSchema {
            connector_id: "memory_pool".into(),
            pool_id: "p".into(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        c2.seed_records("p", "uri", vec![json!(1)]);
        rt.block_on(c2.hydrate_idempotency("p", &hydrated)).unwrap();
        let replay_hydrated = rt
            .block_on(c2.apply_external_effect("p", "uri", &second_req))
            .unwrap();
        assert_eq!(
            replay_hydrated.new_source_sha256, second.new_source_sha256,
            "hydrated receipt must replay without re-applying"
        );
        let resolved = rt
            .block_on(c2.resolve_slice("p", "uri", 0, 10, 1024))
            .unwrap();
        assert_eq!(
            resolved.records.len(),
            1,
            "hydrated receipt must replay without re-applying"
        );
    }

    #[test]
    fn test_inmemory_read_only_rejection() {
        let c = InMemoryPoolConnector::new();
        c.upsert_pool(DataPoolSchema {
            connector_id: "memory_pool".into(),
            pool_id: "ro".into(),
            access_mode: DataPoolAccessMode::ReadOnly,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        c.seed_records("ro", "uri", vec![json!(1)]);
        let rt = rt();
        let req = ExternalEffectRequest {
            pointer_id: "uri".into(),
            operation: "append".into(),
            payload: json!(2),
            action_receipt_id: "act".into(),
            expected_source_sha256: None,
            idempotency_key: "key1".into(),
        };
        let err = rt
            .block_on(c.apply_external_effect("ro", "uri", &req))
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));
    }

    #[test]
    fn test_json_file_connector() {
        let dir = std::env::temp_dir();
        let root = dir.join("ns_json_test");
        std::fs::create_dir_all(&root).unwrap();
        let file_path = root.join("data.json");
        let data = vec![json!({"a":1}), json!({"b":2})];
        std::fs::write(&file_path, serde_json::to_string_pretty(&data).unwrap()).unwrap();
        let c = JsonFilePoolConnector::new(root.clone());
        c.register_pool(DataPoolSchema {
            connector_id: "json_file".into(),
            pool_id: "jp".into(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        let rt = rt();
        let payload = rt
            .block_on(c.resolve_slice("jp", "data.json", 0, 10, 1024))
            .unwrap();
        assert_eq!(payload.records.len(), 2);
        assert_eq!(payload.source_sha256, payload.slice_sha256);
        // Path traversal
        let err = rt
            .block_on(c.resolve_slice("jp", "../outside.json", 0, 10, 1024))
            .unwrap_err();
        assert!(err.to_string().contains("must not contain '..'"));
        // Write-back
        let req = ExternalEffectRequest {
            pointer_id: "data.json".into(),
            operation: "append".into(),
            payload: json!({"c":3}),
            action_receipt_id: "act".into(),
            expected_source_sha256: None,
            idempotency_key: "k1".into(),
        };
        let receipt = rt
            .block_on(c.apply_external_effect("jp", "data.json", &req))
            .unwrap();
        assert!(receipt.applied);
        // Check file
        let new_content = std::fs::read_to_string(&file_path).unwrap();
        let parsed: Vec<Value> = serde_json::from_str(&new_content).unwrap();
        assert_eq!(parsed.len(), 3);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_json_file_connector_path_traversal_rejection() {
        let dir = std::env::temp_dir();
        let root = dir.join("ns_json_traversal");
        std::fs::create_dir_all(&root).unwrap();
        let file_path = root.join("data.json");
        let data = vec![json!({"a":1})];
        std::fs::write(&file_path, serde_json::to_string_pretty(&data).unwrap()).unwrap();
        let c = JsonFilePoolConnector::new(root.clone());
        c.register_pool(DataPoolSchema {
            connector_id: "json_file".into(),
            pool_id: "jp".into(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        let rt = rt();
        let err = rt
            .block_on(c.resolve_slice("jp", "nonexistent_dir/../../outside.json", 0, 10, 1024))
            .unwrap_err();
        assert!(err.to_string().contains("must not contain '..'"));
        let err = rt
            .block_on(c.resolve_slice("jp", "/etc/passwd", 0, 10, 1024))
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("must be relative to workspace root"));
        let req = ExternalEffectRequest {
            pointer_id: "../outside.json".into(),
            operation: "append".into(),
            payload: json!(2),
            action_receipt_id: "act".into(),
            expected_source_sha256: None,
            idempotency_key: "k1".into(),
        };
        let err = rt
            .block_on(c.apply_external_effect("jp", "../outside.json", &req))
            .unwrap_err();
        assert!(err.to_string().contains("must not contain '..'"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_new_with_defaults_preseeds_default_and_configured_pools() {
        let dir = tempfile::tempdir().unwrap();
        let ns_dir = dir.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        std::fs::write(
            ns_dir.join("connector_pools.json"),
            serde_json::to_string_pretty(&json!({
                "pools": [
                    {
                        "connector_id": "json_file",
                        "pool_id": "custom_json",
                        "access_mode": "read_write",
                        "entity_types": ["record"],
                        "max_slice_rows": 50,
                        "max_slice_bytes": 4096,
                        "description": "Custom JSON file pool"
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("items.json"),
            serde_json::to_string_pretty(&json!([{"k": 1}, {"k": 2}])).unwrap(),
        )
        .unwrap();

        let reg = DataConnectorRegistry::new_with_defaults(dir.path().to_path_buf());
        let rt = rt();
        let json_conn = reg.get("json_file").unwrap();
        let default_schema = rt.block_on(json_conn.describe_pool("default")).unwrap();
        assert_eq!(default_schema.access_mode, DataPoolAccessMode::ReadWrite);
        let ro_schema = rt.block_on(json_conn.describe_pool("readonly")).unwrap();
        assert_eq!(ro_schema.access_mode, DataPoolAccessMode::ReadOnly);
        let custom_schema = rt.block_on(json_conn.describe_pool("custom_json")).unwrap();
        assert_eq!(custom_schema.max_slice_rows, 50);

        let slice = rt
            .block_on(json_conn.resolve_slice("default", "items.json", 0, 10, 1024))
            .unwrap();
        assert_eq!(slice.records.len(), 2);

        let mem_conn = reg.get("memory_pool").unwrap();
        let mem_default = rt.block_on(mem_conn.describe_pool("default")).unwrap();
        assert_eq!(mem_default.access_mode, DataPoolAccessMode::ReadWrite);
    }

    #[test]
    fn test_inmemory_resolve_slice_rejects_payload_exceeding_max_bytes() {
        let rt = rt();
        let c = InMemoryPoolConnector::new();
        c.upsert_pool(DataPoolSchema {
            connector_id: "memory_pool".into(),
            pool_id: "p".into(),
            access_mode: DataPoolAccessMode::ReadWrite,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        c.seed_records(
            "p",
            "uri",
            vec![json!({"data": "abcdefghijklmnopqrstuvwxyz"})],
        );
        let err = rt
            .block_on(c.resolve_slice("p", "uri", 0, 1, 8))
            .expect_err("payload exceeding max_bytes must fail");
        assert!(
            err.to_string().contains("exceeds requested max_bytes"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_json_file_resolve_slice_rejects_payload_exceeding_max_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("items.json"),
            serde_json::to_string(&json!([{"data": "abcdefghijklmnopqrstuvwxyz"}])).unwrap(),
        )
        .unwrap();
        let rt = rt();
        let c = JsonFilePoolConnector::new(dir.path().to_path_buf());
        c.register_pool(DataPoolSchema {
            connector_id: "json_file".into(),
            pool_id: "jp".into(),
            access_mode: DataPoolAccessMode::ReadOnly,
            entity_types: vec![],
            max_slice_rows: 10,
            max_slice_bytes: 1024,
            description: "test".into(),
        });
        let err = rt
            .block_on(c.resolve_slice("jp", "items.json", 0, 1, 8))
            .expect_err("payload exceeding max_bytes must fail");
        assert!(
            err.to_string().contains("exceeds requested max_bytes"),
            "unexpected error: {err}"
        );
    }
}
