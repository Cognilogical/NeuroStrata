use crate::digital_twin::{TwinAttrValue, TwinDelta, TwinWarning};
use crate::formal_kernel::{
    evaluate_scenario_commit, resolve_scenario_row, ScenarioCommitDecision, ScenarioRowVisibility,
};
use crate::rdf::action::{
    is_active_payload, render_template_string, render_template_value, ActionEffectTemplate,
    ActionError, ActionSecurityContext, ActionSubmissionFailure, ActionTypeDefinition,
    SubmissionCriterion,
};
use crate::rdf::shacl::ShaclViolation;
use crate::traits::MemoryPayload;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const MAX_SCENARIOS_PER_NAMESPACE: usize = 16;
pub const MAX_STAGED_ROWS_PER_SCENARIO: usize = 256;
pub const DEFAULT_SCENARIO_TTL_SECS: i64 = 1800;
const ABSENT_FINGERPRINT: &str = "__ABSENT__";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedEdge {
    pub source: String,
    pub relation: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioState {
    pub scenario_id: String,
    pub namespace: String,
    pub title: String,
    pub owner_principal: String,
    pub created_at: i64,
    pub expires_at: i64,
    /// Monotonic revision, bumped by every published stage. A stage only
    /// publishes at the revision it read, and a commit only removes the
    /// scenario at the revision it read.
    #[serde(default)]
    pub revision: u64,
    /// Set when a stage landed while a commit of this scenario was running.
    /// The overlay is kept but its next commit is refused: its staged rows
    /// were computed against a live state the commit has since changed.
    #[serde(default)]
    pub commit_conflict: bool,
    pub base_fingerprints: BTreeMap<String, String>,
    pub staged_upserts: BTreeMap<String, MemoryPayload>,
    pub staged_retirements: BTreeSet<String>,
    pub staged_edges: Vec<StagedEdge>,
    pub applied_actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioSummary {
    pub scenario_id: String,
    pub namespace: String,
    pub title: String,
    pub owner_principal: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub staged_upsert_count: usize,
    pub staged_retirement_count: usize,
    pub staged_edge_count: usize,
    pub applied_actions: Vec<String>,
}

impl From<&ScenarioState> for ScenarioSummary {
    fn from(s: &ScenarioState) -> Self {
        Self {
            scenario_id: s.scenario_id.clone(),
            namespace: s.namespace.clone(),
            title: s.title.clone(),
            owner_principal: s.owner_principal.clone(),
            created_at: s.created_at,
            expires_at: s.expires_at,
            staged_upsert_count: s.staged_upserts.len(),
            staged_retirement_count: s.staged_retirements.len(),
            staged_edge_count: s.staged_edges.len(),
            applied_actions: s.applied_actions.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioDiffReport {
    pub scenario_id: String,
    pub compared_against: String,
    pub added_ids: Vec<String>,
    pub retired_ids: Vec<String>,
    pub twin_deltas: BTreeMap<String, Vec<TwinDelta>>,
    pub added_edges: Vec<StagedEdge>,
    pub shacl_violations: Vec<ShaclViolation>,
    pub twin_warnings: BTreeMap<String, Vec<TwinWarning>>,
    pub base_conflicts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioStageOutcome {
    pub scenario_id: String,
    pub staged_row_id: String,
    #[serde(default)]
    pub retired_row_ids: Vec<String>,
    #[serde(default)]
    pub twin_deltas: Vec<TwinDelta>,
    #[serde(default)]
    pub shacl_violations: Vec<ShaclViolation>,
    #[serde(default)]
    pub twin_warnings: Vec<TwinWarning>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioSparqlOutcome {
    pub scenario_id: String,
    pub namespace: String,
    pub format: String,
    pub results: String,
    pub solution_count: usize,
    pub truncated: bool,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ScenarioCommitOutcome {
    Committed {
        scenario_id: String,
        committed_upserts: Vec<String>,
        committed_retirements: Vec<String>,
        committed_edges: usize,
        /// True when a stage landed during the commit: the writes landed but
        /// the scenario was kept, and its next commit is refused as a
        /// conflict.
        #[serde(default)]
        scenario_kept: bool,
    },
    Rejected {
        scenario_id: String,
        decision: String,
        base_conflicts: Vec<String>,
        shacl_violations: Vec<ShaclViolation>,
        message: String,
    },
}

/// How a finished commit left its scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenarioCommitFinish {
    /// Removed at the revision the commit read.
    Removed,
    /// Kept because a stage landed meanwhile; marked so its next commit is
    /// refused as a conflict.
    KeptForConflict,
    /// Already gone (expired or dropped).
    Gone,
}

#[derive(Debug)]
pub struct ScenarioRegistry {
    by_namespace: arc_swap::ArcSwap<BTreeMap<String, BTreeMap<String, Arc<ScenarioState>>>>,
    write_guard: std::sync::Mutex<()>,
}

impl Default for ScenarioRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ScenarioRegistry {
    pub fn new() -> Self {
        Self {
            by_namespace: arc_swap::ArcSwap::from_pointee(BTreeMap::new()),
            write_guard: std::sync::Mutex::new(()),
        }
    }

    pub fn evict_expired(&self, namespace: &str, now_ts: i64) {
        let snap = self.by_namespace.load();
        let needs_eviction = snap
            .get(namespace)
            .map(|ns_map| ns_map.values().any(|s| now_ts >= s.expires_at))
            .unwrap_or(false);
        if !needs_eviction {
            return;
        }
        let _guard = self.write_guard.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.by_namespace.load();
        let mut next = (**cur).clone();
        if let Some(ns_map) = next.get_mut(namespace) {
            ns_map.retain(|_, s| now_ts < s.expires_at);
        }
        self.by_namespace.store(Arc::new(next));
    }

    pub fn get(
        &self,
        namespace: &str,
        scenario_id: &str,
        now_ts: i64,
    ) -> Result<Arc<ScenarioState>, String> {
        self.evict_expired(namespace, now_ts);
        let snap = self.by_namespace.load();
        snap.get(namespace)
            .and_then(|m| m.get(scenario_id))
            .cloned()
            .ok_or_else(|| {
                format!("scenario '{scenario_id}' not found or expired in namespace '{namespace}'")
            })
    }

    pub fn list(&self, namespace: &str, now_ts: i64) -> Vec<ScenarioSummary> {
        self.evict_expired(namespace, now_ts);
        let snap = self.by_namespace.load();
        snap.get(namespace)
            .map(|m| m.values().map(|s| ScenarioSummary::from(&**s)).collect())
            .unwrap_or_default()
    }

    pub fn insert_new(&self, state: ScenarioState, now_ts: i64) -> Result<ScenarioSummary, String> {
        self.evict_expired(&state.namespace, now_ts);
        let _guard = self.write_guard.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.by_namespace.load();
        let mut next = (**cur).clone();
        let ns_map = next.entry(state.namespace.clone()).or_default();
        if ns_map.contains_key(&state.scenario_id) {
            return Err(format!(
                "active scenario '{}' already exists in namespace '{}'",
                state.scenario_id, state.namespace
            ));
        }
        if ns_map.len() >= MAX_SCENARIOS_PER_NAMESPACE {
            return Err(format!(
                "namespace '{}' reached maximum active scenarios ({MAX_SCENARIOS_PER_NAMESPACE})",
                state.namespace
            ));
        }
        let summary = ScenarioSummary::from(&state);
        ns_map.insert(state.scenario_id.clone(), Arc::new(state));
        self.by_namespace.store(Arc::new(next));
        Ok(summary)
    }

    /// Unconditional overlay mutation, kept for tests that inject rows as a
    /// daemon from before revision CAS could have staged them. Production
    /// staging goes through [`Self::update_if_revision`].
    #[cfg(test)]
    pub fn update<F, R>(
        &self,
        namespace: &str,
        scenario_id: &str,
        now_ts: i64,
        f: F,
    ) -> Result<R, String>
    where
        F: FnOnce(&mut ScenarioState) -> Result<R, String>,
    {
        self.evict_expired(namespace, now_ts);
        let _guard = self.write_guard.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.by_namespace.load();
        let mut next = (**cur).clone();
        let ns_map = next.get_mut(namespace).ok_or_else(|| {
            format!("scenario '{scenario_id}' not found or expired in namespace '{namespace}'")
        })?;
        let arc_state = ns_map.get_mut(scenario_id).ok_or_else(|| {
            format!("scenario '{scenario_id}' not found or expired in namespace '{namespace}'")
        })?;
        let mut cloned = (**arc_state).clone();
        let res = f(&mut cloned)?;
        *arc_state = Arc::new(cloned);
        self.by_namespace.store(Arc::new(next));
        Ok(res)
    }

    pub fn remove(&self, namespace: &str, scenario_id: &str) -> bool {
        let _guard = self.write_guard.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.by_namespace.load();
        let mut next = (**cur).clone();
        let removed = next
            .get_mut(namespace)
            .and_then(|m| m.remove(scenario_id))
            .is_some();
        if removed {
            self.by_namespace.store(Arc::new(next));
        }
        removed
    }

    /// Compare-and-swap publish for a stage: applies `f` and bumps the
    /// revision only when the scenario still sits at `expected_revision`.
    /// A stage that read an older revision is refused and changes nothing,
    /// so two stages that read the same revision cannot both publish.
    ///
    /// `f` runs under the registry write guard and must stay synchronous and
    /// in-memory; the caller does every store or SPARQL read before calling.
    pub fn update_if_revision<F, R>(
        &self,
        namespace: &str,
        scenario_id: &str,
        now_ts: i64,
        expected_revision: u64,
        f: F,
    ) -> Result<R, String>
    where
        F: FnOnce(&mut ScenarioState) -> Result<R, String>,
    {
        self.evict_expired(namespace, now_ts);
        let _guard = self.write_guard.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.by_namespace.load();
        let mut next = (**cur).clone();
        let ns_map = next.get_mut(namespace).ok_or_else(|| {
            format!("scenario '{scenario_id}' not found or expired in namespace '{namespace}'")
        })?;
        let arc_state = ns_map.get_mut(scenario_id).ok_or_else(|| {
            format!("scenario '{scenario_id}' not found or expired in namespace '{namespace}'")
        })?;
        let mut cloned = (**arc_state).clone();
        if cloned.revision != expected_revision {
            return Err(format!(
                "scenario '{scenario_id}' changed concurrently (expected revision {expected_revision}, found {}); the stage was refused",
                cloned.revision
            ));
        }
        let res = f(&mut cloned)?;
        cloned.revision = cloned.revision.wrapping_add(1);
        *arc_state = Arc::new(cloned);
        self.by_namespace.store(Arc::new(next));
        Ok(res)
    }

    /// Finishes a commit that has already written its batch: removes the
    /// scenario when it still sits at `expected_revision`, otherwise keeps it
    /// and marks it so its next commit is refused as a conflict. Both the
    /// check and the mutation run under one write guard, so a stage cannot
    /// slip between them.
    pub fn finish_commit(
        &self,
        namespace: &str,
        scenario_id: &str,
        expected_revision: u64,
    ) -> ScenarioCommitFinish {
        let _guard = self.write_guard.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.by_namespace.load();
        let mut next = (**cur).clone();
        let Some(ns_map) = next.get_mut(namespace) else {
            return ScenarioCommitFinish::Gone;
        };
        let Some(revision) = ns_map.get(scenario_id).map(|state| state.revision) else {
            return ScenarioCommitFinish::Gone;
        };
        if revision == expected_revision {
            ns_map.remove(scenario_id);
            self.by_namespace.store(Arc::new(next));
            return ScenarioCommitFinish::Removed;
        }
        let state = ns_map
            .get_mut(scenario_id)
            .expect("the scenario was read above under the same guard");
        let mut kept = (**state).clone();
        kept.commit_conflict = true;
        *state = Arc::new(kept);
        self.by_namespace.store(Arc::new(next));
        ScenarioCommitFinish::KeptForConflict
    }
}

#[cfg(test)]
mod stage_gate {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use tokio::sync::Barrier;

    struct Gate {
        scenario_id: String,
        barrier: Arc<Barrier>,
        remaining: AtomicUsize,
    }

    fn cell() -> &'static Mutex<Option<Gate>> {
        static CELL: OnceLock<Mutex<Option<Gate>>> = OnceLock::new();
        CELL.get_or_init(|| Mutex::new(None))
    }

    /// Makes the next `parties` stages of `scenario_id` block after reading the
    /// scenario, so a test can force them onto the same revision.
    pub fn arm(scenario_id: &str, parties: usize) {
        *cell().lock().expect("gate lock") = Some(Gate {
            scenario_id: scenario_id.to_string(),
            barrier: Arc::new(Barrier::new(parties)),
            remaining: AtomicUsize::new(parties),
        });
    }

    pub fn disarm() {
        *cell().lock().expect("gate lock") = None;
    }

    pub async fn wait_after_read(scenario_id: &str) {
        let barrier = {
            let guard = cell().lock().expect("gate lock");
            match guard.as_ref() {
                Some(gate)
                    if gate.scenario_id == scenario_id
                        && gate.remaining.load(Ordering::SeqCst) > 0 =>
                {
                    gate.remaining.fetch_sub(1, Ordering::SeqCst);
                    Some(gate.barrier.clone())
                }
                _ => None,
            }
        };
        if let Some(barrier) = barrier {
            barrier.wait().await;
        }
    }
}

fn canonicalize_json_value(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(map) => {
            let mut sorted: BTreeMap<String, serde_json::Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.clone(), canonicalize_json_value(val));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, val) in sorted {
                out.insert(k, val);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(canonicalize_json_value).collect())
        }
        other => other.clone(),
    }
}

pub fn sha256_fingerprint(payload: &MemoryPayload) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(payload.memory_type.as_bytes());
    hasher.update(b"\0");
    hasher.update(payload.user_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(payload.content.as_bytes());
    hasher.update(b"\0");
    hasher.update(payload.location.as_bytes());
    hasher.update(b"\0");
    hasher.update(payload.location_lines.as_bytes());
    hasher.update(b"\0");
    let canonical_meta = canonicalize_json_value(&payload.metadata);
    let meta_str = serde_json::to_string(&canonical_meta).unwrap_or_default();
    hasher.update(meta_str.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn fingerprint_digest_u64(fingerprint: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(fingerprint.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

/// Row-level content fingerprint for a stored payload, independent of
/// active/retired status. Used by CAS verification for inactive stored rows so a
/// concurrent in-place update is still detected.
///
/// Scenario staging API refactor (#799 follow-up): this stored-row fingerprint
/// and the staged memory/twin stage structs (`ScenarioMemoryStage`,
/// `ScenarioTwinStage`) expose the row/stage shape action-batch CAS needs to
/// verify inactive stored rows without collapsing them to the absent sentinel.
pub(crate) fn fingerprint_stored_row(payload: &MemoryPayload) -> u64 {
    fingerprint_digest_u64(&sha256_fingerprint(payload))
}

/// Row-level content fingerprint for the transactional
/// `ExpectedHead::RowFingerprint` CAS arm. Absent (or retired) rows collapse to
/// the sentinel fingerprint so staged scenarios can expect either state.
pub(crate) fn fingerprint_live_row(live: Option<&MemoryPayload>, now_ts: i64) -> u64 {
    let fingerprint = match live {
        Some(p) if is_active_payload(p, now_ts) => sha256_fingerprint(p),
        _ => ABSENT_FINGERPRINT.to_string(),
    };
    fingerprint_digest_u64(&fingerprint)
}

pub async fn current_live_fingerprint(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    row_id: &str,
    now_ts: i64,
) -> Result<String, String> {
    use crate::traits::VectorStore;
    match store
        .get(namespace, row_id)
        .await
        .map_err(|e| format!("failed to read live row '{row_id}': {e}"))?
    {
        Some((_vec, payload)) if is_active_payload(&payload, now_ts) => {
            Ok(sha256_fingerprint(&payload))
        }
        _ => Ok(ABSENT_FINGERPRINT.to_string()),
    }
}

pub fn extract_twin_id_for_row(row_id: &str, payload: &MemoryPayload) -> String {
    payload
        .metadata
        .get("twin")
        .and_then(|t| t.get("id"))
        .or_else(|| {
            payload
                .metadata
                .get("digital_twin")
                .and_then(|t| t.get("twin_id").or_else(|| t.get("id")))
        })
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(row_id)
        .to_string()
}

pub fn extract_twin_variables_map(payload: &MemoryPayload) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    let vars_val = payload
        .metadata
        .get("twin")
        .and_then(|t| t.get("variables"))
        .or_else(|| {
            payload
                .metadata
                .get("digital_twin")
                .and_then(|t| t.get("variables").or_else(|| t.get("properties")))
        });
    if let Some(obj) = vars_val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(f) = v.as_f64().filter(|f| f.is_finite()) {
                out.insert(k.clone(), f);
            }
        }
    }
    out
}

/// Merge live namespace rows with a `ScenarioState` using the Lean-verified
/// `resolve_scenario_row` Copy-on-Write visibility kernel.
pub async fn collect_merged_scenario_rows_and_edges(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario: &ScenarioState,
    now_ts: i64,
) -> Result<
    (
        Vec<(String, MemoryPayload)>,
        Vec<(String, String, String, f64)>,
    ),
    String,
> {
    use crate::traits::VectorStore;
    let live_records = store
        .list(namespace, None, None)
        .await
        .map_err(|e| format!("failed to list memories for scenario projection: {e}"))?;

    let mut live_by_id: BTreeMap<String, MemoryPayload> = BTreeMap::new();
    for rec in live_records {
        if is_active_payload(&rec.payload, now_ts) {
            live_by_id.insert(rec.id, rec.payload);
        }
    }

    let mut all_candidate_ids: BTreeSet<String> = live_by_id.keys().cloned().collect();
    for id in scenario.staged_upserts.keys() {
        all_candidate_ids.insert(id.clone());
    }
    for id in &scenario.staged_retirements {
        all_candidate_ids.insert(id.clone());
    }

    let mut merged_rows: Vec<(String, MemoryPayload)> = Vec::new();
    let mut visible_ids: BTreeSet<String> = BTreeSet::new();
    for id in all_candidate_ids {
        let live_present = live_by_id.contains_key(&id);
        let staged_retired = scenario.staged_retirements.contains(&id);
        let staged_upsert = scenario.staged_upserts.contains_key(&id);
        match resolve_scenario_row(live_present, staged_retired, staged_upsert) {
            ScenarioRowVisibility::VisibleStaged => {
                if let Some(payload) = scenario.staged_upserts.get(&id) {
                    if is_active_payload(payload, now_ts) {
                        visible_ids.insert(id.clone());
                        merged_rows.push((id, payload.clone()));
                    }
                }
            }
            ScenarioRowVisibility::VisibleLive => {
                if let Some(payload) = live_by_id.get(&id) {
                    visible_ids.insert(id.clone());
                    merged_rows.push((id, payload.clone()));
                }
            }
            ScenarioRowVisibility::HiddenRetired | ScenarioRowVisibility::Absent => {}
        }
    }

    let mut merged_edges: Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)> = store
        .list_edges(namespace)
        .await
        .map_err(|e| format!("failed to list edges in '{namespace}': {e}"))?
        .into_iter()
        .filter(|(s, _r, t, _prov)| {
            !scenario.staged_retirements.contains(s) && !scenario.staged_retirements.contains(t)
        })
        .collect();

    for edge in &scenario.staged_edges {
        let exists = merged_edges
            .iter()
            .any(|(s, r, t, _)| s == &edge.source && r == &edge.relation && t == &edge.target);
        if !exists {
            merged_edges.push((
                edge.source.clone(),
                edge.relation.clone(),
                edge.target.clone(),
                None,
            ));
        }
    }

    let weighted_edges: Vec<(String, String, String, f64)> = merged_edges
        .into_iter()
        .map(|(s, r, t, _)| (s, r, t, 1.0))
        .collect();

    Ok((merged_rows, weighted_edges))
}

fn evaluate_staged_warnings(
    scenario: &ScenarioState,
    merged_rows: &[(String, MemoryPayload)],
    merged_edges: &[(String, String, String, f64)],
) -> (Vec<ShaclViolation>, BTreeMap<String, Vec<TwinWarning>>) {
    let mut shacl_violations = Vec::new();
    let mut twin_warnings: BTreeMap<String, Vec<TwinWarning>> = BTreeMap::new();
    let twin_schemas = crate::digital_twin::collect_twin_schemas_from_rows(merged_rows);
    let prov_edges: Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)> =
        merged_edges
            .iter()
            .map(|(s, r, t, _w)| (s.clone(), r.clone(), t.clone(), None))
            .collect();

    for (row_id, payload) in &scenario.staged_upserts {
        let v = crate::rdf::shacl::validate_memory(payload);
        for item in v {
            shacl_violations.push(ShaclViolation {
                field: format!("{row_id}:{}", item.field),
                why: item.why,
            });
        }

        if payload.memory_type == "digital_twin" {
            let schema_id = payload
                .metadata
                .get("twin")
                .and_then(|t| t.get("schema_id"))
                .or_else(|| {
                    payload
                        .metadata
                        .get("digital_twin")
                        .and_then(|t| t.get("schema_id"))
                })
                .or_else(|| payload.metadata.get("schema_id"))
                .and_then(|v| v.as_str());
            if let Some(sid) = schema_id {
                if let Some(schema) = twin_schemas.get(sid) {
                    let eff =
                        crate::digital_twin::resolve_effective_twin_schema(schema, &twin_schemas);
                    let vars = extract_twin_variables_map(payload);
                    let mut warnings = crate::digital_twin::validate_state(&vars, Some(&eff));
                    let attrs: BTreeMap<String, TwinAttrValue> = payload
                        .metadata
                        .get("twin")
                        .and_then(|t| t.get("attributes"))
                        .or_else(|| {
                            payload
                                .metadata
                                .get("digital_twin")
                                .and_then(|t| t.get("attributes"))
                        })
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    warnings.extend(crate::digital_twin::validate_attributes(&attrs, Some(&eff)));
                    let twin_id = extract_twin_id_for_row(row_id, payload);
                    warnings.extend(crate::digital_twin::validate_link_constraints(
                        row_id,
                        &twin_id,
                        payload,
                        &eff,
                        merged_rows,
                        &prov_edges,
                        &twin_schemas,
                    ));
                    if !warnings.is_empty() {
                        twin_warnings.entry(twin_id).or_default().extend(warnings);
                    }
                }
            }
        }
    }

    (shacl_violations, twin_warnings)
}

pub fn create_scenario(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario_id: Option<String>,
    title: Option<String>,
    ttl_secs: Option<i64>,
    security: &ActionSecurityContext,
) -> Result<ScenarioSummary, String> {
    if namespace.trim().is_empty() {
        return Err("namespace must be non-empty".to_string());
    }
    let now_ts = chrono::Utc::now().timestamp();
    let scen_id = scenario_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            format!("scen-{}", &raw[..12])
        });
    let scen_title = title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| scen_id.clone());
    let ttl = ttl_secs
        .unwrap_or(DEFAULT_SCENARIO_TTL_SECS)
        .clamp(1, 86_400);
    let owner = security.effective_principal();

    let state = ScenarioState {
        scenario_id: scen_id,
        namespace: namespace.to_string(),
        title: scen_title,
        owner_principal: owner,
        created_at: now_ts,
        expires_at: now_ts.saturating_add(ttl),
        revision: 0,
        commit_conflict: false,
        base_fingerprints: BTreeMap::new(),
        staged_upserts: BTreeMap::new(),
        staged_retirements: BTreeSet::new(),
        staged_edges: Vec::new(),
        applied_actions: Vec::new(),
    };

    store.scenarios().insert_new(state, now_ts)
}

/// Arguments of one `stage_scenario_memory` call, grouped so the staging API
/// stays readable. Crate-internal: every call site lives in this binary and was
/// updated with the grouping, so there is no external compatibility surface.
pub struct ScenarioMemoryStage<'a> {
    pub namespace: &'a str,
    pub scenario_id: &'a str,
    pub memory_id: Option<String>,
    pub memory_type: &'a str,
    pub content: &'a str,
    pub metadata: serde_json::Value,
    pub retire_id: Option<String>,
    pub edges: Vec<StagedEdge>,
}

pub async fn stage_scenario_memory(
    store: &crate::store::ladybug::LadybugStore,
    security: &ActionSecurityContext,
    stage: ScenarioMemoryStage<'_>,
) -> Result<ScenarioStageOutcome, String> {
    let ScenarioMemoryStage {
        namespace,
        scenario_id,
        memory_id,
        memory_type,
        content,
        metadata,
        retire_id,
        edges,
    } = stage;
    let now_ts = chrono::Utc::now().timestamp();
    let target_id = memory_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            format!("scen-mem-{}", &raw[..12])
        });

    let current_state = store.scenarios().get(namespace, scenario_id, now_ts)?;
    let read_revision = current_state.revision;
    if !current_state.staged_upserts.contains_key(&target_id)
        && current_state.staged_upserts.len() >= MAX_STAGED_ROWS_PER_SCENARIO
    {
        return Err(format!(
            "scenario '{scenario_id}' reached maximum staged rows ({MAX_STAGED_ROWS_PER_SCENARIO})"
        ));
    }

    let mut new_fps: BTreeMap<String, String> = BTreeMap::new();
    if !current_state.base_fingerprints.contains_key(&target_id) {
        let fp = current_live_fingerprint(store, namespace, &target_id, now_ts).await?;
        new_fps.insert(target_id.clone(), fp);
    }
    if let Some(ref rid) = retire_id {
        if !current_state.base_fingerprints.contains_key(rid) {
            let fp = current_live_fingerprint(store, namespace, rid, now_ts).await?;
            new_fps.insert(rid.clone(), fp);
        }
    }

    let mut meta_obj = if metadata.is_object() {
        metadata
    } else {
        serde_json::json!({})
    };
    if let Some(obj) = meta_obj.as_object_mut() {
        obj.entry("valid_from")
            .or_insert_with(|| serde_json::json!(now_ts));
        if let Some(ref rid) = retire_id {
            obj.insert("supersedes".to_string(), serde_json::json!(rid));
        }
    }

    let payload = MemoryPayload {
        content: content.to_string(),
        user_id: security.effective_principal(),
        memory_type: memory_type.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: meta_obj,
    };

    let mut proposed = vec![(target_id.clone(), Some(payload.clone()))];
    if let Some(ref rid) = retire_id {
        if rid != &target_id {
            proposed.push((rid.clone(), None));
        }
    }
    refuse_task_rows(store, namespace, proposed, ScenarioStep::Stage).await?;

    let mut retired_row_ids = Vec::new();
    let updated_state = store.scenarios().update_if_revision(
        namespace,
        scenario_id,
        now_ts,
        read_revision,
        |scen| {
            for (k, v) in new_fps {
                scen.base_fingerprints.entry(k).or_insert(v);
            }
            if let Some(ref rid) = retire_id {
                scen.staged_retirements.insert(rid.clone());
                if rid != &target_id {
                    scen.staged_upserts.remove(rid);
                }
                retired_row_ids.push(rid.clone());
            }
            scen.staged_upserts.insert(target_id.clone(), payload);
            for edge in edges {
                if !scen.staged_edges.contains(&edge) {
                    scen.staged_edges.push(edge);
                }
            }
            Ok(scen.clone())
        },
    )?;

    let (merged_rows, merged_edges) =
        collect_merged_scenario_rows_and_edges(store, namespace, &updated_state, now_ts).await?;
    let (shacl_violations, twin_warnings_map) =
        evaluate_staged_warnings(&updated_state, &merged_rows, &merged_edges);
    let twin_warnings = twin_warnings_map.into_values().flatten().collect();

    Ok(ScenarioStageOutcome {
        scenario_id: scenario_id.to_string(),
        staged_row_id: target_id,
        retired_row_ids,
        twin_deltas: Vec::new(),
        shacl_violations,
        twin_warnings,
    })
}

async fn resolve_scenario_or_live_twin_row(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario: &ScenarioState,
    twin_id: &str,
    now_ts: i64,
) -> Result<Option<(String, MemoryPayload, bool)>, String> {
    // 1. Check staged_upserts first
    if let Some(p) = scenario.staged_upserts.get(twin_id) {
        return Ok(Some((twin_id.to_string(), p.clone(), false)));
    }
    for (row_id, p) in &scenario.staged_upserts {
        if p.memory_type == "digital_twin" && extract_twin_id_for_row(row_id, p) == twin_id {
            return Ok(Some((row_id.clone(), p.clone(), false)));
        }
    }

    // 2. Check live store (unless staged_retirements masks it)
    use crate::traits::VectorStore;
    if !scenario.staged_retirements.contains(twin_id) {
        if let Some((_vec, p)) = store
            .get(namespace, twin_id)
            .await
            .map_err(|e| format!("failed to read twin '{twin_id}': {e}"))?
        {
            if is_active_payload(&p, now_ts) {
                return Ok(Some((twin_id.to_string(), p, true)));
            }
        }
    }

    let rows = store
        .list(namespace, None, Some("digital_twin"))
        .await
        .map_err(|e| format!("failed to list twins in '{namespace}': {e}"))?;
    let mut best: Option<(u64, String, MemoryPayload)> = None;
    for r in rows {
        if scenario.staged_retirements.contains(&r.id) || !is_active_payload(&r.payload, now_ts) {
            continue;
        }
        if extract_twin_id_for_row(&r.id, &r.payload) == twin_id {
            let ver = r
                .payload
                .metadata
                .get("twin")
                .and_then(|t| t.get("version"))
                .or_else(|| {
                    r.payload
                        .metadata
                        .get("digital_twin")
                        .and_then(|t| t.get("version"))
                })
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let replace = match &best {
                None => true,
                Some((best_ver, best_id, _)) => {
                    ver > *best_ver || (ver == *best_ver && r.id > *best_id)
                }
            };
            if replace {
                best = Some((ver, r.id, r.payload));
            }
        }
    }
    Ok(best.map(|(_ver, id, payload)| (id, payload, true)))
}

/// Arguments of one `stage_scenario_twin` call, grouped for the same reason as
/// [`ScenarioMemoryStage`].
pub struct ScenarioTwinStage<'a> {
    pub namespace: &'a str,
    pub scenario_id: &'a str,
    pub twin_id: &'a str,
    pub variables: BTreeMap<String, f64>,
    pub attributes: Option<BTreeMap<String, TwinAttrValue>>,
    pub merge: bool,
    pub schema_id: Option<String>,
    pub source: Option<String>,
}

pub async fn stage_scenario_twin(
    store: &crate::store::ladybug::LadybugStore,
    security: &ActionSecurityContext,
    stage: ScenarioTwinStage<'_>,
) -> Result<ScenarioStageOutcome, String> {
    let ScenarioTwinStage {
        namespace,
        scenario_id,
        twin_id,
        variables,
        attributes,
        merge,
        schema_id,
        source,
    } = stage;
    if twin_id.trim().is_empty() {
        return Err("twin_id must be non-empty".to_string());
    }
    for (k, v) in &variables {
        if !v.is_finite() {
            return Err(format!("non-finite variable '{k}': {v}"));
        }
    }

    let now_ts = chrono::Utc::now().timestamp();
    let current_state = store.scenarios().get(namespace, scenario_id, now_ts)?;
    let read_revision = current_state.revision;
    #[cfg(test)]
    stage_gate::wait_after_read(scenario_id).await;

    let existing =
        resolve_scenario_or_live_twin_row(store, namespace, &current_state, twin_id, now_ts)
            .await?;

    let (target_row_id, base_payload, from_live) = match existing {
        Some((row_id, payload, from_live)) => (row_id, payload, from_live),
        None => {
            let init_meta = serde_json::json!({
                "twin": {
                    "id": twin_id,
                    "version": 0,
                    "variables": {},
                    "last_updated": now_ts,
                },
                "digital_twin": {
                    "twin_id": twin_id,
                    "version": 0,
                    "variables": {},
                    "properties": {},
                    "updated_at": now_ts,
                }
            });
            let init_payload = MemoryPayload {
                content: format!("Digital twin {twin_id}"),
                user_id: security.effective_principal(),
                memory_type: "digital_twin".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: init_meta,
            };
            (twin_id.to_string(), init_payload, false)
        }
    };

    if !current_state.staged_upserts.contains_key(&target_row_id)
        && current_state.staged_upserts.len() >= MAX_STAGED_ROWS_PER_SCENARIO
    {
        return Err(format!(
            "scenario '{scenario_id}' reached maximum staged rows ({MAX_STAGED_ROWS_PER_SCENARIO})"
        ));
    }

    let live_fp = if !current_state.base_fingerprints.contains_key(&target_row_id) {
        if from_live {
            Some(sha256_fingerprint(&base_payload))
        } else {
            Some(current_live_fingerprint(store, namespace, &target_row_id, now_ts).await?)
        }
    } else {
        None
    };

    let (_resolved_twin_id, _before_ver, _after_ver, mut next_payload, deltas) =
        crate::digital_twin::stage_twin_mutation(
            &target_row_id,
            &base_payload,
            &variables,
            merge,
            source.as_deref().or(Some("scenario")),
            now_ts,
        )
        .map_err(|e| e.to_string())?;

    if let Some(ref sid) = schema_id {
        if let Some(meta_obj) = next_payload.metadata.as_object_mut() {
            if let Some(t) = meta_obj.get_mut("twin").and_then(|v| v.as_object_mut()) {
                t.insert("schema_id".to_string(), serde_json::json!(sid));
            }
            if let Some(dt) = meta_obj
                .get_mut("digital_twin")
                .and_then(|v| v.as_object_mut())
            {
                dt.insert("schema_id".to_string(), serde_json::json!(sid));
            }
        }
    }
    if let Some(ref attrs) = attributes {
        let attrs_json = serde_json::to_value(attrs).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(meta_obj) = next_payload.metadata.as_object_mut() {
            if let Some(t) = meta_obj.get_mut("twin").and_then(|v| v.as_object_mut()) {
                t.insert("attributes".to_string(), attrs_json.clone());
            }
            if let Some(dt) = meta_obj
                .get_mut("digital_twin")
                .and_then(|v| v.as_object_mut())
            {
                dt.insert("attributes".to_string(), attrs_json);
            }
        }
    }

    refuse_task_rows(
        store,
        namespace,
        vec![(target_row_id.clone(), Some(next_payload.clone()))],
        ScenarioStep::Stage,
    )
    .await?;

    let updated_state = store.scenarios().update_if_revision(
        namespace,
        scenario_id,
        now_ts,
        read_revision,
        |scen| {
            if let Some(fp) = live_fp {
                scen.base_fingerprints
                    .entry(target_row_id.clone())
                    .or_insert(fp);
            }
            scen.staged_upserts
                .insert(target_row_id.clone(), next_payload);
            Ok(scen.clone())
        },
    )?;

    let (merged_rows, merged_edges) =
        collect_merged_scenario_rows_and_edges(store, namespace, &updated_state, now_ts).await?;
    let (shacl_violations, mut twin_warnings_map) =
        evaluate_staged_warnings(&updated_state, &merged_rows, &merged_edges);
    let twin_warnings = twin_warnings_map
        .remove(twin_id)
        .or_else(|| twin_warnings_map.remove(&target_row_id))
        .unwrap_or_default();

    Ok(ScenarioStageOutcome {
        scenario_id: scenario_id.to_string(),
        staged_row_id: target_row_id,
        retired_row_ids: Vec::new(),
        twin_deltas: deltas,
        shacl_violations,
        twin_warnings,
    })
}

async fn resolve_scenario_or_live_row(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario: &ScenarioState,
    raw_id: &str,
    is_twin_lookup: bool,
    now_ts: i64,
) -> Result<Option<(String, MemoryPayload, bool)>, String> {
    if is_twin_lookup {
        if let Some(found) =
            resolve_scenario_or_live_twin_row(store, namespace, scenario, raw_id, now_ts).await?
        {
            return Ok(Some(found));
        }
    }
    if let Some(p) = scenario.staged_upserts.get(raw_id) {
        return Ok(Some((raw_id.to_string(), p.clone(), false)));
    }
    if scenario.staged_retirements.contains(raw_id) {
        return Ok(None);
    }
    use crate::traits::VectorStore;
    if let Some((_vec, p)) = store
        .get(namespace, raw_id)
        .await
        .map_err(|e| format!("failed to read row '{raw_id}': {e}"))?
    {
        if is_active_payload(&p, now_ts) {
            return Ok(Some((raw_id.to_string(), p, true)));
        }
    }
    Ok(None)
}

/// Apply a kinetic `ActionType` inside a scenario overlay without mutating live LadybugDB.
pub async fn apply_action_in_scenario(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario_id: &str,
    action_slug: &str,
    params: BTreeMap<String, serde_json::Value>,
    security: &ActionSecurityContext,
) -> Result<ScenarioStageOutcome, ActionError> {
    let now_ts = chrono::Utc::now().timestamp();
    let scenario = store
        .scenarios()
        .get(namespace, scenario_id, now_ts)
        .map_err(ActionError::Storage)?;
    let read_revision = scenario.revision;

    let mut ont = store.get_ontology(namespace);
    if !ont.action_types.contains_key(action_slug) {
        store.refresh_ontology(namespace).await;
        ont = store.get_ontology(namespace);
    }
    let definition: ActionTypeDefinition = if let Some(def) = ont.action_types.get(action_slug) {
        def.clone()
    } else {
        // Also check staged action_type rows inside the scenario
        let staged_def = scenario
            .staged_upserts
            .values()
            .filter(|p| p.memory_type == "action_type")
            .find_map(|p| {
                ActionTypeDefinition::from_payload(p)
                    .ok()
                    .filter(|d| d.slug == action_slug)
            });
        staged_def.ok_or_else(|| ActionError::UnknownActionType {
            namespace: namespace.to_string(),
            slug: action_slug.to_string(),
        })?
    };

    let def_violations = definition.validate_definition();
    if !def_violations.is_empty() {
        return Err(ActionError::InvalidDefinition(def_violations));
    }

    let mut submission_failures = Vec::new();
    let effective_principal = security.effective_principal();
    if effective_principal.trim().is_empty() {
        submission_failures.push(ActionSubmissionFailure {
            code: "unauthorized_principal".to_string(),
            target: "principal".to_string(),
            message: "authenticated principal is required".to_string(),
        });
    }

    for key in params.keys() {
        if !definition.parameters.contains_key(key) {
            submission_failures.push(ActionSubmissionFailure {
                code: "unknown_parameter".to_string(),
                target: key.clone(),
                message: format!("unknown parameter '{key}'"),
            });
        }
    }

    let mut bound_params: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let mut rdf_bindings: Vec<(oxrdf::Variable, oxrdf::Term)> = Vec::new();
    let mut targets: BTreeMap<String, (String, MemoryPayload)> = BTreeMap::new();
    let mut touched_live_fps: BTreeMap<String, String> = BTreeMap::new();

    for (name, spec) in &definition.parameters {
        let Some(raw_val) = params.get(name) else {
            if spec.required {
                submission_failures.push(ActionSubmissionFailure {
                    code: "missing_parameter".to_string(),
                    target: name.clone(),
                    message: format!("missing required parameter '{name}'"),
                });
            }
            continue;
        };
        if raw_val.is_null() {
            if spec.required {
                submission_failures.push(ActionSubmissionFailure {
                    code: "missing_parameter".to_string(),
                    target: name.clone(),
                    message: format!("missing required parameter '{name}'"),
                });
            }
            continue;
        }

        match spec.param_type.as_str() {
            "f64" => match raw_val.as_f64().filter(|v| v.is_finite()) {
                Some(f) => {
                    if spec.min.is_some_and(|lo| f < lo) || spec.max.is_some_and(|hi| f > hi) {
                        submission_failures.push(ActionSubmissionFailure {
                            code: "out_of_bounds".to_string(),
                            target: name.clone(),
                            message: format!("parameter '{name}' is out of bounds"),
                        });
                        continue;
                    }
                    bound_params.insert(name.clone(), serde_json::json!(f));
                    if let Ok(var) = oxrdf::Variable::new(name.as_str()) {
                        rdf_bindings.push((var, oxrdf::Term::Literal(oxrdf::Literal::from(f))));
                    }
                }
                None => submission_failures.push(ActionSubmissionFailure {
                    code: "invalid_parameter_type".to_string(),
                    target: name.clone(),
                    message: format!("parameter '{name}' must be a finite f64"),
                }),
            },
            "i64" => match raw_val.as_i64() {
                Some(i) => {
                    if spec.min.is_some_and(|lo| (i as f64) < lo)
                        || spec.max.is_some_and(|hi| (i as f64) > hi)
                    {
                        submission_failures.push(ActionSubmissionFailure {
                            code: "out_of_bounds".to_string(),
                            target: name.clone(),
                            message: format!("parameter '{name}' is out of bounds"),
                        });
                        continue;
                    }
                    bound_params.insert(name.clone(), serde_json::json!(i));
                    if let Ok(var) = oxrdf::Variable::new(name.as_str()) {
                        rdf_bindings.push((var, oxrdf::Term::Literal(oxrdf::Literal::from(i))));
                    }
                }
                None => submission_failures.push(ActionSubmissionFailure {
                    code: "invalid_parameter_type".to_string(),
                    target: name.clone(),
                    message: format!("parameter '{name}' must be an i64"),
                }),
            },
            "string" => match raw_val.as_str() {
                Some(s) => {
                    if let Some(allowed) = &spec.in_values {
                        if !allowed.iter().any(|a| a == s) {
                            submission_failures.push(ActionSubmissionFailure {
                                code: "invalid_enum_value".to_string(),
                                target: name.clone(),
                                message: format!(
                                    "parameter '{name}' is not in allowed enum values"
                                ),
                            });
                            continue;
                        }
                    }
                    bound_params.insert(name.clone(), serde_json::Value::String(s.to_string()));
                    if let Ok(var) = oxrdf::Variable::new(name.as_str()) {
                        rdf_bindings.push((
                            var,
                            oxrdf::Term::Literal(oxrdf::Literal::new_simple_literal(s.to_string())),
                        ));
                    }
                }
                None => submission_failures.push(ActionSubmissionFailure {
                    code: "invalid_parameter_type".to_string(),
                    target: name.clone(),
                    message: format!("parameter '{name}' must be a string"),
                }),
            },
            "bool" => match raw_val.as_bool() {
                Some(b) => {
                    bound_params.insert(name.clone(), serde_json::Value::Bool(b));
                    if let Ok(var) = oxrdf::Variable::new(name.as_str()) {
                        rdf_bindings.push((var, oxrdf::Term::Literal(oxrdf::Literal::from(b))));
                    }
                }
                None => submission_failures.push(ActionSubmissionFailure {
                    code: "invalid_parameter_type".to_string(),
                    target: name.clone(),
                    message: format!("parameter '{name}' must be a bool"),
                }),
            },
            "memory_id" | "twin_id" => match raw_val.as_str().filter(|s| !s.trim().is_empty()) {
                Some(raw_id) => {
                    let is_twin_lookup = spec.param_type == "twin_id"
                        || spec.target_memory_type.as_deref() == Some("digital_twin");
                    let Some((row_id, row_payload, from_live)) = resolve_scenario_or_live_row(
                        store,
                        namespace,
                        &scenario,
                        raw_id,
                        is_twin_lookup,
                        now_ts,
                    )
                    .await
                    .map_err(ActionError::Storage)?
                    else {
                        submission_failures.push(ActionSubmissionFailure {
                            code: "target_not_found".to_string(),
                            target: name.clone(),
                            message: format!("target '{raw_id}' not found in scenario or live"),
                        });
                        continue;
                    };

                    if from_live && !scenario.base_fingerprints.contains_key(&row_id) {
                        touched_live_fps.insert(row_id.clone(), sha256_fingerprint(&row_payload));
                    }

                    if !crate::rebac::can_execute_action_on_row(
                        &effective_principal,
                        &row_payload.user_id,
                        &definition.required_role,
                        &row_payload.metadata,
                    ) {
                        submission_failures.push(ActionSubmissionFailure {
                            code: "rebac_denied".to_string(),
                            target: name.clone(),
                            message: format!(
                                "principal lacks required role '{}' for '{name}'",
                                definition.required_role
                            ),
                        });
                    }

                    bound_params
                        .insert(name.clone(), serde_json::Value::String(raw_id.to_string()));
                    if let Ok(var) = oxrdf::Variable::new(name.as_str()) {
                        let iri = crate::rdf::namespace::memory_iri(&row_id, None);
                        if let Ok(nn) = oxrdf::NamedNode::new(iri) {
                            rdf_bindings.push((var, oxrdf::Term::NamedNode(nn)));
                        }
                    }
                    targets.insert(name.clone(), (row_id, row_payload));
                }
                None => submission_failures.push(ActionSubmissionFailure {
                    code: "invalid_parameter_type".to_string(),
                    target: name.clone(),
                    message: format!("parameter '{name}' must be a non-empty ID string"),
                }),
            },
            _ => submission_failures.push(ActionSubmissionFailure {
                code: "invalid_parameter_type".to_string(),
                target: name.clone(),
                message: format!("unsupported parameter type for '{name}'"),
            }),
        }
    }

    for (idx, criterion) in definition.submission_criteria.iter().enumerate() {
        let target_label = format!("submission_criteria[{idx}]");
        match criterion {
            SubmissionCriterion::SparqlAsk {
                query,
                failure_message,
            } => {
                match crate::rdf::sparql::execute_scenario_action_ask(
                    store,
                    namespace,
                    scenario_id,
                    query,
                    &rdf_bindings,
                    crate::rdf::sparql::SparqlConfig::default(),
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => submission_failures.push(ActionSubmissionFailure {
                        code: "sparql_ask_failed".to_string(),
                        target: target_label,
                        message: failure_message.clone(),
                    }),
                    Err(e) => submission_failures.push(ActionSubmissionFailure {
                        code: "sparql_ask_error".to_string(),
                        target: target_label,
                        message: e,
                    }),
                }
            }
            SubmissionCriterion::TwinVarPrecondition {
                twin_param,
                variable,
                min,
                max,
            } => {
                let Some((_id, payload)) = targets.get(twin_param) else {
                    submission_failures.push(ActionSubmissionFailure {
                        code: "twin_precondition_failed".to_string(),
                        target: target_label,
                        message: format!("twin parameter '{twin_param}' was not resolved"),
                    });
                    continue;
                };
                let vars = extract_twin_variables_map(payload);
                let Some(&val) = vars.get(variable) else {
                    submission_failures.push(ActionSubmissionFailure {
                        code: "twin_precondition_failed".to_string(),
                        target: target_label,
                        message: format!("twin variable '{variable}' is missing"),
                    });
                    continue;
                };
                if min.is_some_and(|lo| val < lo) || max.is_some_and(|hi| val > hi) {
                    submission_failures.push(ActionSubmissionFailure {
                        code: "twin_precondition_failed".to_string(),
                        target: target_label,
                        message: format!(
                            "twin variable '{variable}' is out of precondition bounds"
                        ),
                    });
                }
            }
        }
    }

    if !submission_failures.is_empty() {
        return Err(ActionError::SubmissionRejected(submission_failures));
    }

    let mut staged_upserts_patch: BTreeMap<String, MemoryPayload> = BTreeMap::new();
    let mut staged_retirements_patch: BTreeSet<String> = BTreeSet::new();
    let mut staged_edges_patch: Vec<StagedEdge> = Vec::new();
    let mut all_twin_deltas: Vec<TwinDelta> = Vec::new();
    let mut last_staged_id = String::new();

    for (effect_idx, effect) in definition.effects.iter().enumerate() {
        let effect_target = format!("effects[{effect_idx}]");
        match effect {
            ActionEffectTemplate::SetTwinState {
                twin_param,
                merge,
                variables_from_params,
            } => {
                let Some((row_id, before_payload)) = targets.get(twin_param).cloned() else {
                    return Err(ActionError::SubmissionRejected(vec![
                        ActionSubmissionFailure {
                            code: "target_not_found".to_string(),
                            target: effect_target,
                            message: format!("unresolved twin parameter '{twin_param}'"),
                        },
                    ]));
                };
                let mut new_vars = BTreeMap::new();
                for (var_name, param_name) in variables_from_params {
                    let f = bound_params
                        .get(param_name)
                        .and_then(|v| v.as_f64())
                        .filter(|v| v.is_finite())
                        .ok_or_else(|| {
                            ActionError::SubmissionRejected(vec![ActionSubmissionFailure {
                                code: "non_finite_number".to_string(),
                                target: effect_target.clone(),
                                message: format!("parameter '{param_name}' must be finite f64"),
                            }])
                        })?;
                    new_vars.insert(var_name.clone(), f);
                }
                let source_tag = format!("scenario_action:{}", definition.slug);
                let (_tid, _bver, _aver, next_payload, deltas) =
                    crate::digital_twin::stage_twin_mutation(
                        &row_id,
                        &before_payload,
                        &new_vars,
                        *merge,
                        Some(&source_tag),
                        now_ts,
                    )
                    .map_err(|e| {
                        ActionError::SubmissionRejected(vec![ActionSubmissionFailure {
                            code: "twin_mutation_invalid".to_string(),
                            target: effect_target.clone(),
                            message: e.to_string(),
                        }])
                    })?;
                all_twin_deltas.extend(deltas);
                staged_upserts_patch.insert(row_id.clone(), next_payload.clone());
                targets.insert(twin_param.clone(), (row_id.clone(), next_payload));
                last_staged_id = row_id;
            }
            ActionEffectTemplate::SupersedeMemory {
                target_param,
                new_content_template,
                metadata_patch,
            } => {
                let Some((before_id, before_payload)) = targets.get(target_param).cloned() else {
                    return Err(ActionError::SubmissionRejected(vec![
                        ActionSubmissionFailure {
                            code: "target_not_found".to_string(),
                            target: effect_target,
                            message: format!("unresolved parameter '{target_param}'"),
                        },
                    ]));
                };
                let new_content = render_template_string(new_content_template, &bound_params)
                    .map_err(|f| ActionError::SubmissionRejected(vec![f]))?;
                let patch_val = render_template_value(metadata_patch, &bound_params)
                    .map_err(|f| ActionError::SubmissionRejected(vec![f]))?;
                let after_id = format!(
                    "scen-sup-{}",
                    &crate::rdf::action::deterministic_upsert_id(
                        namespace,
                        &definition.slug,
                        &bound_params,
                        effect_idx
                    )[11..]
                );
                let mut after_payload = before_payload.clone();
                after_payload.content = new_content;
                if !after_payload.metadata.is_object() {
                    after_payload.metadata = serde_json::json!({});
                }
                if let Some(meta) = after_payload.metadata.as_object_mut() {
                    if let Some(patch_obj) = patch_val.as_object() {
                        for (k, v) in patch_obj {
                            meta.insert(k.clone(), v.clone());
                        }
                    }
                    meta.remove("valid_to");
                    meta.remove("superseded_by");
                    meta.insert("valid_from".to_string(), serde_json::json!(now_ts));
                    meta.insert("supersedes".to_string(), serde_json::json!(before_id));
                }
                staged_retirements_patch.insert(before_id);
                staged_upserts_patch.insert(after_id.clone(), after_payload.clone());
                targets.insert(target_param.clone(), (after_id.clone(), after_payload));
                last_staged_id = after_id;
            }
            ActionEffectTemplate::UpsertMemory {
                memory_type,
                content_template,
                metadata_template,
            } => {
                let content = render_template_string(content_template, &bound_params)
                    .map_err(|f| ActionError::SubmissionRejected(vec![f]))?;
                let mut metadata = render_template_value(metadata_template, &bound_params)
                    .map_err(|f| ActionError::SubmissionRejected(vec![f]))?;
                if !metadata.is_object() {
                    metadata = serde_json::json!({});
                }
                if let Some(meta_obj) = metadata.as_object_mut() {
                    meta_obj
                        .entry("valid_from")
                        .or_insert_with(|| serde_json::json!(now_ts));
                }
                let upsert_id = crate::rdf::action::deterministic_upsert_id(
                    namespace,
                    &definition.slug,
                    &bound_params,
                    effect_idx,
                );
                let payload = MemoryPayload {
                    content,
                    user_id: effective_principal.clone(),
                    memory_type: memory_type.clone(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                };
                staged_upserts_patch.insert(upsert_id.clone(), payload);
                last_staged_id = upsert_id;
            }
            ActionEffectTemplate::LinkEdge {
                source_param,
                relation,
                target_param,
            } => {
                let Some((src_id, _)) = targets.get(source_param) else {
                    return Err(ActionError::SubmissionRejected(vec![
                        ActionSubmissionFailure {
                            code: "target_not_found".to_string(),
                            target: effect_target,
                            message: format!("unresolved source '{source_param}'"),
                        },
                    ]));
                };
                let Some((dst_id, _)) = targets.get(target_param) else {
                    return Err(ActionError::SubmissionRejected(vec![
                        ActionSubmissionFailure {
                            code: "target_not_found".to_string(),
                            target: effect_target,
                            message: format!("unresolved target '{target_param}'"),
                        },
                    ]));
                };
                staged_edges_patch.push(StagedEdge {
                    source: src_id.clone(),
                    relation: relation.clone(),
                    target: dst_id.clone(),
                });
            }
            ActionEffectTemplate::TransitionTask { target_param, .. } => {
                let task_id = targets
                    .get(target_param)
                    .map_or(target_param.as_str(), |(id, _)| id.as_str());
                return Err(ActionError::SubmissionRejected(vec![
                    ActionSubmissionFailure {
                        code: "scenario_task_change".to_string(),
                        target: effect_target,
                        message: scenario_task_error(
                            ScenarioStep::Stage,
                            "it would change a task",
                            task_id,
                        ),
                    },
                ]));
            }
        }
    }

    // The whole proposed change is checked before any of it is published.
    let proposed: Vec<(String, Option<MemoryPayload>)> = staged_upserts_patch
        .iter()
        .map(|(id, p)| (id.clone(), Some(p.clone())))
        .chain(
            staged_retirements_patch
                .iter()
                .filter(|id| !staged_upserts_patch.contains_key(*id))
                .map(|id| (id.clone(), None)),
        )
        .collect();
    refuse_task_rows(store, namespace, proposed, ScenarioStep::Stage)
        .await
        .map_err(|why| {
            ActionError::SubmissionRejected(vec![ActionSubmissionFailure {
                code: "scenario_task_change".to_string(),
                target: "effects".to_string(),
                message: why,
            }])
        })?;

    // Every row the action writes gets a base fingerprint, a brand-new row
    // included (the absent sentinel), so commit CAS refuses when a live edit
    // lands after staging instead of overwriting it.
    let mut action_base_fps = touched_live_fps;
    for uid in staged_upserts_patch
        .keys()
        .chain(staged_retirements_patch.iter())
    {
        if scenario.base_fingerprints.contains_key(uid) || action_base_fps.contains_key(uid) {
            continue;
        }
        let fp = current_live_fingerprint(store, namespace, uid, now_ts)
            .await
            .map_err(ActionError::Storage)?;
        action_base_fps.insert(uid.clone(), fp);
    }

    let retired_row_ids: Vec<String> = staged_retirements_patch.iter().cloned().collect();
    let updated_state = store
        .scenarios()
        .update_if_revision(namespace, scenario_id, now_ts, read_revision, |scen| {
            for (k, v) in action_base_fps {
                scen.base_fingerprints.entry(k).or_insert(v);
            }
            for rid in staged_retirements_patch {
                scen.staged_retirements.insert(rid.clone());
                scen.staged_upserts.remove(&rid);
            }
            for (uid, payload) in staged_upserts_patch {
                scen.staged_upserts.insert(uid, payload);
            }
            for edge in staged_edges_patch {
                if !scen.staged_edges.contains(&edge) {
                    scen.staged_edges.push(edge);
                }
            }
            scen.applied_actions.push(definition.slug.clone());
            Ok(scen.clone())
        })
        .map_err(ActionError::Storage)?;

    let (merged_rows, merged_edges) =
        collect_merged_scenario_rows_and_edges(store, namespace, &updated_state, now_ts)
            .await
            .map_err(ActionError::Storage)?;
    let (shacl_violations, twin_warnings_map) =
        evaluate_staged_warnings(&updated_state, &merged_rows, &merged_edges);
    let twin_warnings = twin_warnings_map.into_values().flatten().collect();

    Ok(ScenarioStageOutcome {
        scenario_id: scenario_id.to_string(),
        staged_row_id: last_staged_id,
        retired_row_ids,
        twin_deltas: all_twin_deltas,
        shacl_violations,
        twin_warnings,
    })
}

pub async fn evaluate_scenario_sparql(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario_id: &str,
    query_str: &str,
    format_str: Option<&str>,
) -> Result<ScenarioSparqlOutcome, String> {
    let fmt_label = format_str.unwrap_or("json").to_ascii_lowercase();
    let fmt = match fmt_label.as_str() {
        "xml" => sparesults::QueryResultsFormat::Xml,
        "csv" => sparesults::QueryResultsFormat::Csv,
        "tsv" => sparesults::QueryResultsFormat::Tsv,
        _ => sparesults::QueryResultsFormat::Json,
    };
    let (results, solution_count, truncated, timed_out) =
        crate::rdf::sparql::execute_scenario_sparql_query_with_config(
            store,
            namespace,
            scenario_id,
            query_str,
            fmt,
            crate::rdf::sparql::SparqlConfig::default(),
        )
        .await?;

    Ok(ScenarioSparqlOutcome {
        scenario_id: scenario_id.to_string(),
        namespace: namespace.to_string(),
        format: fmt_label,
        results,
        solution_count,
        truncated,
        timed_out,
    })
}

async fn detect_base_conflicts(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario: &ScenarioState,
    now_ts: i64,
) -> Result<Vec<String>, String> {
    let mut conflicts = Vec::new();
    for (row_id, expected_fp) in &scenario.base_fingerprints {
        let actual_fp = current_live_fingerprint(store, namespace, row_id, now_ts).await?;
        if &actual_fp != expected_fp {
            conflicts.push(row_id.clone());
        }
    }
    conflicts.sort();
    Ok(conflicts)
}

fn collect_twins_by_id(
    rows: &[(String, MemoryPayload)],
) -> BTreeMap<String, BTreeMap<String, f64>> {
    let mut out: BTreeMap<String, (u64, BTreeMap<String, f64>)> = BTreeMap::new();
    for (row_id, payload) in rows {
        if payload.memory_type != "digital_twin" {
            continue;
        }
        let tid = extract_twin_id_for_row(row_id, payload);
        let ver = payload
            .metadata
            .get("twin")
            .and_then(|t| t.get("version"))
            .or_else(|| {
                payload
                    .metadata
                    .get("digital_twin")
                    .and_then(|t| t.get("version"))
            })
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let vars = extract_twin_variables_map(payload);
        let replace = match out.get(&tid) {
            None => true,
            Some((prev_ver, _)) => ver >= *prev_ver,
        };
        if replace {
            out.insert(tid, (ver, vars));
        }
    }
    out.into_iter().map(|(k, (_v, vars))| (k, vars)).collect()
}

pub async fn diff_scenario(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario_id: &str,
    compare_to_scenario_id: Option<&str>,
) -> Result<ScenarioDiffReport, String> {
    use crate::traits::VectorStore;
    let now_ts = chrono::Utc::now().timestamp();
    let scenario = store.scenarios().get(namespace, scenario_id, now_ts)?;
    let (scen_rows, scen_edges) =
        collect_merged_scenario_rows_and_edges(store, namespace, &scenario, now_ts).await?;
    let (shacl_violations, twin_warnings) =
        evaluate_staged_warnings(&scenario, &scen_rows, &scen_edges);
    let base_conflicts = detect_base_conflicts(store, namespace, &scenario, now_ts).await?;

    let (compared_against, base_rows, added_ids, retired_ids, added_edges) =
        if let Some(other_id) = compare_to_scenario_id.filter(|s| !s.trim().is_empty()) {
            let other = store.scenarios().get(namespace, other_id, now_ts)?;
            let (other_rows, _other_edges) =
                collect_merged_scenario_rows_and_edges(store, namespace, &other, now_ts).await?;
            let other_map: BTreeMap<String, String> = other_rows
                .iter()
                .map(|(id, p)| (id.clone(), sha256_fingerprint(p)))
                .collect();
            let scen_map: BTreeMap<String, String> = scen_rows
                .iter()
                .map(|(id, p)| (id.clone(), sha256_fingerprint(p)))
                .collect();

            let mut added: Vec<String> = scen_map
                .iter()
                .filter(|(id, fp)| other_map.get(*id) != Some(*fp))
                .map(|(id, _)| id.clone())
                .collect();
            added.sort();

            let mut retired: Vec<String> = other_map
                .keys()
                .filter(|id| !scen_map.contains_key(*id))
                .cloned()
                .collect();
            retired.sort();

            let edge_diff: Vec<StagedEdge> = scenario
                .staged_edges
                .iter()
                .filter(|e| !other.staged_edges.contains(e))
                .cloned()
                .collect();

            (other_id.to_string(), other_rows, added, retired, edge_diff)
        } else {
            let live_records = store
                .list(namespace, None, None)
                .await
                .map_err(|e| format!("failed to list live rows: {e}"))?;
            let live_rows: Vec<(String, MemoryPayload)> = live_records
                .into_iter()
                .filter(|r| is_active_payload(&r.payload, now_ts))
                .map(|r| (r.id, r.payload))
                .collect();
            let mut added: Vec<String> = scenario.staged_upserts.keys().cloned().collect();
            added.sort();
            let mut retired: Vec<String> = scenario
                .staged_retirements
                .iter()
                .filter(|id| !scenario.staged_upserts.contains_key(*id))
                .cloned()
                .collect();
            retired.sort();
            (
                "live".to_string(),
                live_rows,
                added,
                retired,
                scenario.staged_edges.clone(),
            )
        };

    let base_twins = collect_twins_by_id(&base_rows);
    let scen_twins = collect_twins_by_id(&scen_rows);
    let mut all_twin_ids: BTreeSet<String> = base_twins.keys().cloned().collect();
    for k in scen_twins.keys() {
        all_twin_ids.insert(k.clone());
    }

    let mut twin_deltas: BTreeMap<String, Vec<TwinDelta>> = BTreeMap::new();
    for tid in all_twin_ids {
        let old_vars = base_twins.get(&tid);
        let new_vars = scen_twins.get(&tid);
        let mut var_names: BTreeSet<String> = BTreeSet::new();
        if let Some(m) = old_vars {
            var_names.extend(m.keys().cloned());
        }
        if let Some(m) = new_vars {
            var_names.extend(m.keys().cloned());
        }
        let mut deltas_for_twin = Vec::new();
        for name in var_names {
            let old = old_vars.and_then(|m| m.get(&name).copied());
            let new = new_vars.and_then(|m| m.get(&name).copied());
            if old != new {
                deltas_for_twin.push(TwinDelta { name, old, new });
            }
        }
        if !deltas_for_twin.is_empty() {
            twin_deltas.insert(tid, deltas_for_twin);
        }
    }

    Ok(ScenarioDiffReport {
        scenario_id: scenario_id.to_string(),
        compared_against,
        added_ids,
        retired_ids,
        twin_deltas,
        added_edges,
        shacl_violations,
        twin_warnings,
        base_conflicts,
    })
}

/// Why a scenario may not stage `staged` over this row id (or retire it,
/// when `staged` is `None`), given `stored`, the row stored under the id
/// whether active or not; `None` when it may. A scenario never touches
/// tasks, which change only through the task tools and an action's task
/// step, nor action receipts, which only actions write.
fn scenario_task_refusal(
    stored: Option<&MemoryPayload>,
    staged: Option<&MemoryPayload>,
) -> Option<&'static str> {
    match (stored.map(|s| s.memory_type.as_str()), staged) {
        (Some("task"), None) => Some("it would retire a task"),
        (Some("task"), Some(_)) => Some("it would change a task"),
        (_, Some(s)) if s.memory_type == "task" => Some("it would create a task"),
        // Receipts are written by actions only; undo trusts them.
        (Some("action_receipt"), _) => Some("it would change an action receipt"),
        (_, Some(s)) if s.memory_type == "action_receipt" => {
            Some("it would write an action receipt")
        }
        _ => None,
    }
}

/// When a scenario row check runs: as a change is staged, or as the whole
/// overlay is committed.
#[derive(Clone, Copy)]
enum ScenarioStep {
    Stage,
    Commit,
}

impl ScenarioStep {
    fn verb(self) -> &'static str {
        match self {
            ScenarioStep::Stage => "stage",
            ScenarioStep::Commit => "commit",
        }
    }
}

/// Refuses a scenario change that would touch a task or an action receipt
/// (see [`scenario_task_refusal`]). `rows` pairs each row id with the payload
/// staged under it, `None` for a retirement. Staging runs it before anything
/// is staged; commit runs it again over the whole overlay before any write,
/// so a row that became a task after staging is refused too. The check
/// reads only stored rows and the given payloads, never writes, so a refusal
/// leaves the overlay and the store exactly as they were.
async fn refuse_task_rows(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    rows: Vec<(String, Option<MemoryPayload>)>,
    step: ScenarioStep,
) -> Result<(), String> {
    use crate::traits::VectorStore;
    let verb = step.verb();
    for (uid, staged) in rows {
        let stored = store
            .get(namespace, &uid)
            .await
            .map_err(|e| format!("failed to read row '{uid}' before scenario {verb}: {e}"))?
            .map(|(_vec, row)| row);
        if let Some(why) = scenario_task_refusal(stored.as_ref(), staged.as_ref()) {
            return Err(scenario_task_error(step, why, &uid));
        }
    }
    Ok(())
}

fn scenario_task_error(step: ScenarioStep, why: &str, uid: &str) -> String {
    format!(
        "a scenario cannot {} changes to tasks or action receipts: {why} ({uid}). Change tasks with the task tools",
        step.verb()
    )
}

pub async fn commit_scenario(
    store: &crate::store::ladybug::LadybugStore,
    embedder: &dyn crate::traits::Embedder,
    namespace: &str,
    scenario_id: &str,
    enforce_shacl_on_commit: bool,
    security: &ActionSecurityContext,
) -> Result<ScenarioCommitOutcome, String> {
    use crate::traits::VectorStore;
    let now_ts = chrono::Utc::now().timestamp();
    let scenario = store.scenarios().get(namespace, scenario_id, now_ts)?;
    let read_revision = scenario.revision;
    let expired = now_ts >= scenario.expires_at;

    if scenario.commit_conflict {
        return Ok(ScenarioCommitOutcome::Rejected {
            scenario_id: scenario_id.to_string(),
            decision: ScenarioCommitDecision::RejectedBaseConflict
                .as_tag()
                .to_string(),
            base_conflicts: Vec::new(),
            shacl_violations: Vec::new(),
            message: format!(
                "scenario '{scenario_id}' was staged during an earlier commit; its staged rows may no longer match live state, so drop it and stage again"
            ),
        });
    }

    // Staging refuses task and receipt rows, but the commit checks the whole
    // overlay again before any write: a row may have become a task since it
    // was staged.
    let overlay_rows = scenario
        .staged_upserts
        .iter()
        .map(|(uid, payload)| (uid.clone(), Some(payload.clone())))
        .chain(
            scenario
                .staged_retirements
                .iter()
                .filter(|rid| !scenario.staged_upserts.contains_key(*rid))
                .map(|rid| (rid.clone(), None)),
        )
        .collect();
    refuse_task_rows(store, namespace, overlay_rows, ScenarioStep::Commit).await?;

    let base_conflicts = detect_base_conflicts(store, namespace, &scenario, now_ts).await?;
    let all_base_fingerprints_match = base_conflicts.is_empty();

    let effective_principal = security.effective_principal();
    let mut rebac_authorized = !effective_principal.trim().is_empty();
    if rebac_authorized && security.authenticated_principal != "admin" {
        for row_id in scenario.base_fingerprints.keys() {
            if let Some((_vec, live_payload)) = store
                .get(namespace, row_id)
                .await
                .map_err(|e| format!("failed to read live row '{row_id}' for ReBAC check: {e}"))?
            {
                if is_active_payload(&live_payload, now_ts)
                    && !crate::rebac::can_execute_action_on_row(
                        &effective_principal,
                        &live_payload.user_id,
                        "editor",
                        &live_payload.metadata,
                    )
                {
                    rebac_authorized = false;
                    break;
                }
            }
        }
    }

    let (merged_rows, merged_edges) =
        collect_merged_scenario_rows_and_edges(store, namespace, &scenario, now_ts).await?;
    let (shacl_violations, _twin_warnings) =
        evaluate_staged_warnings(&scenario, &merged_rows, &merged_edges);

    let decision = evaluate_scenario_commit(
        expired,
        all_base_fingerprints_match,
        rebac_authorized,
        enforce_shacl_on_commit,
        shacl_violations.len() as u32,
    );

    if decision != ScenarioCommitDecision::CommitAllowed {
        let message = match decision {
            ScenarioCommitDecision::RejectedExpired => {
                format!("scenario '{scenario_id}' has expired")
            }
            ScenarioCommitDecision::RejectedBaseConflict => format!(
                "scenario '{scenario_id}' has {} base CAS conflict(s): {:?}",
                base_conflicts.len(),
                base_conflicts
            ),
            ScenarioCommitDecision::RejectedUnauthorized => format!(
                "principal '{effective_principal}' is not authorized to commit scenario '{scenario_id}'"
            ),
            ScenarioCommitDecision::RejectedShaclViolations => format!(
                "scenario '{scenario_id}' failed SHACL commit gate with {} violation(s)",
                shacl_violations.len()
            ),
            ScenarioCommitDecision::CommitAllowed => String::new(),
        };
        return Ok(ScenarioCommitOutcome::Rejected {
            scenario_id: scenario_id.to_string(),
            decision: decision.as_tag().to_string(),
            base_conflicts,
            shacl_violations,
            message,
        });
    }

    let mut writes: Vec<crate::rdf::action::StagedMemoryWrite> = Vec::new();
    let mut committed_retirements = Vec::new();
    for rid in &scenario.staged_retirements {
        if scenario.staged_upserts.contains_key(rid) {
            continue;
        }
        if let Some((vec, mut live_payload)) = store
            .get(namespace, rid)
            .await
            .map_err(|e| format!("failed to read row '{rid}' during scenario commit: {e}"))?
        {
            if is_active_payload(&live_payload, now_ts) {
                if !live_payload.metadata.is_object() {
                    live_payload.metadata = serde_json::json!({});
                }
                if let Some(meta) = live_payload.metadata.as_object_mut() {
                    meta.insert("valid_to".to_string(), serde_json::json!(now_ts));
                }
                writes.push(crate::rdf::action::StagedMemoryWrite {
                    id: rid.clone(),
                    vector: vec,
                    payload: live_payload,
                });
                committed_retirements.push(rid.clone());
            }
        }
    }

    let mut committed_upserts = Vec::new();
    let mut refresh_ontology_needed = false;
    for (uid, payload) in &scenario.staged_upserts {
        if matches!(
            payload.memory_type.as_str(),
            "action_type" | "digital_twin_schema" | "ontology" | "concept" | "thesis"
        ) {
            refresh_ontology_needed = true;
        }
        let vec = embedder
            .embed(&payload.content)
            .await
            .unwrap_or_else(|_| vec![0.0; embedder.dimensions()]);
        writes.push(crate::rdf::action::StagedMemoryWrite {
            id: uid.clone(),
            vector: vec,
            payload: payload.clone(),
        });
        committed_upserts.push(uid.clone());
    }

    let mut edge_deltas: Vec<crate::rdf::action::EdgeDelta> = Vec::new();
    for edge in &scenario.staged_edges {
        edge_deltas.push(crate::rdf::action::EdgeDelta {
            source: edge.source.clone(),
            relation: edge.relation.clone(),
            target: edge.target.clone(),
            existed_before: false,
            op: crate::rdf::action::EdgeMutationOp::EnsurePresent,
        });
    }
    let committed_edges = edge_deltas.len();

    store
        .init(namespace)
        .await
        .map_err(|e| format!("failed to init store for scenario commit '{scenario_id}': {e}"))?;

    let expected_heads: Vec<crate::rdf::action::ExpectedHead> = scenario
        .base_fingerprints
        .iter()
        .map(
            |(row_id, expected_fp)| crate::rdf::action::ExpectedHead::RowFingerprint {
                row_id: row_id.clone(),
                expected_fingerprint: fingerprint_digest_u64(expected_fp),
            },
        )
        .collect();

    let commit_outcome = store
        .commit_action_batch(
            namespace,
            crate::rdf::action::ActionWriteSet {
                expected_heads,
                writes,
                edge_deltas,
            },
        )
        .await;

    if let Err(crate::rdf::action::ActionError::ConflictWithNewerVersion { receipt_id, .. }) =
        commit_outcome
    {
        let mut base_conflicts = detect_base_conflicts(store, namespace, &scenario, now_ts)
            .await
            .unwrap_or_default();
        if base_conflicts.is_empty() {
            base_conflicts.push(receipt_id.clone());
        }
        return Ok(ScenarioCommitOutcome::Rejected {
            scenario_id: scenario_id.to_string(),
            decision: ScenarioCommitDecision::RejectedBaseConflict
                .as_tag()
                .to_string(),
            base_conflicts,
            shacl_violations,
            message: format!(
                "scenario '{scenario_id}' aborted on transactional CAS conflict for '{receipt_id}'"
            ),
        });
    }
    if let Err(e) = commit_outcome {
        return Err(format!("failed to commit scenario '{scenario_id}': {e:?}"));
    }

    if refresh_ontology_needed {
        store.refresh_ontology(namespace).await;
    }

    // Remove the scenario only at the revision this commit read: a stage that
    // landed meanwhile keeps it, and its next commit is refused as a conflict.
    let scenario_kept = store
        .scenarios()
        .finish_commit(namespace, scenario_id, read_revision)
        == ScenarioCommitFinish::KeptForConflict;

    Ok(ScenarioCommitOutcome::Committed {
        scenario_id: scenario_id.to_string(),
        committed_upserts,
        committed_retirements,
        committed_edges,
        scenario_kept,
    })
}

pub fn drop_scenario(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario_id: &str,
) -> bool {
    store.scenarios().remove(namespace, scenario_id)
}

// ---------------------------------------------------------------------------
// Capability B — shared zero-mutation ontology plan (spec §3.2)
// ---------------------------------------------------------------------------

/// Build the ReBAC-filtered, read-only planner inputs from the active namespace
/// or a named scenario overlay, then run the zero-mutation plan. This is the
/// single implementation shared by MCP, HTTP and CLI surfaces and by the
/// `OntologyPort`. It only reads the store; it never stages, commits or writes.
pub async fn plan_ontology_diff(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    request: &crate::rdf::ontology::OntologyPlanRequest,
    principal: Option<&str>,
) -> Result<crate::rdf::ontology::OntologyPlanReport, String> {
    use crate::traits::VectorStore;

    let now_ts = chrono::Utc::now().timestamp();
    let (rows, edges) = match request.scenario_id.as_deref() {
        Some(sid) if !sid.trim().is_empty() => {
            let scenario = store.scenarios().get(namespace, sid, now_ts)?;
            let (scenario_rows, scenario_edges) =
                collect_merged_scenario_rows_and_edges(store, namespace, &scenario, now_ts).await?;
            let edges = scenario_edges
                .into_iter()
                .map(|(from, rel, to, _weight)| (from, rel, to, None))
                .collect();
            (scenario_rows, edges)
        }
        _ => {
            let live = store
                .list(namespace, None, None)
                .await
                .map_err(|e| format!("failed to list namespace RDF: {e}"))?;
            let rows = live
                .into_iter()
                .filter(|r| is_active_payload(&r.payload, now_ts))
                .map(|r| (r.id, r.payload))
                .collect();
            let edges = store
                .list_edges(namespace)
                .await
                .map_err(|e| format!("failed to list namespace edges: {e}"))?;
            (rows, edges)
        }
    };

    // ReBAC read visibility: an absent principal sees nothing (fail closed).
    let visible_rows: Vec<(String, MemoryPayload)> = rows
        .into_iter()
        .filter(|(_, payload)| match principal {
            None => false,
            Some(p) => crate::rebac::can_read_memory(p, &payload.user_id, &payload.metadata),
        })
        .collect();

    let visible_id_set: std::collections::BTreeSet<String> =
        visible_rows.iter().map(|(id, _)| id.clone()).collect();
    let visible_memory_ids: Vec<String> = visible_id_set.iter().cloned().collect();

    // An edge quad names both endpoints, so an edge with a ReBAC-hidden endpoint
    // would project a hidden memory IRI into the ontology pre-image. The closure
    // would then derive entailments through that edge and disclose the hidden row.
    // Filter the merged edge list against the same visible set used for nodes;
    // this covers both live edges and scenario-staged edges.
    let edges: Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)> = edges
        .into_iter()
        .filter(|(source, _relation, target, _prov)| {
            visible_id_set.contains(source) && visible_id_set.contains(target)
        })
        .collect();

    let visible_file_paths: Vec<String> = visible_rows
        .iter()
        .filter(|(_, p)| !p.location.trim().is_empty())
        .map(|(_, p)| p.location.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let visible_action_asks: Vec<(String, Vec<String>)> = visible_rows
        .iter()
        .filter(|(_, p)| p.memory_type == "action_type")
        .filter_map(|(_, p)| ActionTypeDefinition::from_payload(p).ok())
        .filter_map(|def| {
            let asks: Vec<String> = def
                .submission_criteria
                .iter()
                .filter_map(|c| match c {
                    SubmissionCriterion::SparqlAsk { query, .. } => Some(query.clone()),
                    _ => None,
                })
                .collect();
            (!asks.is_empty()).then_some((def.slug, asks))
        })
        .collect();

    let quads = crate::rdf::projection::rows_to_quads(
        &visible_rows,
        namespace,
        crate::rdf::types::Tier::Domain,
        0,
        &edges,
    );
    let base_turtle = crate::rdf::ontology::projected_quads_to_turtle(&quads)
        .map_err(|e| format!("ontology plan projection failed: {e}"))?;
    let ontology = store.get_ontology(namespace);
    let input = crate::rdf::ontology::OntologyPlanInput {
        base_turtle,
        shapes_turtle: ontology.shapes_ttl.clone(),
        visible_memory_ids,
        visible_file_paths,
        visible_action_asks,
    };

    ontology
        .plan_mutation_diff(request, &input)
        .map_err(|e| format!("ontology plan failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ladybug::LadybugStore;
    use crate::traits::{Embedder, VectorStore};
    use async_trait::async_trait;

    struct DummyEmbedder(usize);

    #[async_trait]
    impl Embedder for DummyEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.1; self.0])
        }
        fn dimensions(&self) -> usize {
            self.0
        }
    }

    fn admin_sec() -> ActionSecurityContext {
        ActionSecurityContext {
            session_id: None,
            authenticated_principal: "admin".to_string(),
            requested_principal: Some("bosun".to_string()),
        }
    }

    #[tokio::test]
    async fn scenario_overlay_isolates_live_sparql_diffs_and_enforces_cas_on_commit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::new(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "scen-test";
        store.init(ns).await.expect("init");
        let sec = admin_sec();

        // Seed a live digital twin schema and a live digital twin (temperature = 72.0)
        let schema_payload = MemoryPayload {
            content: "ThermalPump schema".to_string(),
            user_id: "bosun".to_string(),
            memory_type: "digital_twin_schema".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "twin_schema": {
                    "schema_id": "ThermalPump",
                    "variables": {
                        "temperature": { "min": 0.0, "max": 120.0, "unit": "C" }
                    }
                }
            }),
        };
        store
            .upsert(ns, "schema-thermal-pump", vec![0.1; 4], schema_payload)
            .await
            .expect("seed schema");

        let twin_payload = MemoryPayload {
            content: "Pump-1 twin".to_string(),
            user_id: "bosun".to_string(),
            memory_type: "digital_twin".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "twin": {
                    "id": "pump-1",
                    "schema_id": "ThermalPump",
                    "version": 1,
                    "variables": { "temperature": 72.0 },
                    "last_updated": 1000
                },
                "digital_twin": {
                    "twin_id": "pump-1",
                    "schema_id": "ThermalPump",
                    "version": 1,
                    "variables": { "temperature": 72.0 },
                    "properties": { "temperature": 72.0 },
                    "updated_at": 1000
                }
            }),
        };
        store
            .upsert(ns, "pump-1", vec![0.1; 4], twin_payload)
            .await
            .expect("seed twin");

        // 1. Create scenario and stage twin temperature = 180.0 (out of bounds -> warn-first!) + new rule
        let summary = create_scenario(
            &store,
            ns,
            Some("scen-overheat".to_string()),
            Some("Overheat Failover Simulation".to_string()),
            Some(1800),
            &sec,
        )
        .expect("create scenario");
        assert_eq!(summary.scenario_id, "scen-overheat");

        let mut new_vars = BTreeMap::new();
        new_vars.insert("temperature".to_string(), 180.0);
        let stage_twin_out = stage_scenario_twin(
            &store,
            &sec,
            ScenarioTwinStage {
                namespace: ns,
                scenario_id: "scen-overheat",
                twin_id: "pump-1",
                variables: new_vars,
                attributes: None,
                merge: true,
                schema_id: None,
                source: None,
            },
        )
        .await
        .expect("stage twin warn-first");
        assert_eq!(stage_twin_out.twin_deltas.len(), 1);
        assert_eq!(stage_twin_out.twin_deltas[0].old, Some(72.0));
        assert_eq!(stage_twin_out.twin_deltas[0].new, Some(180.0));
        // Warn-first: 180.0 > max 120.0 produces OutOfBounds TwinWarning without failing
        assert_eq!(stage_twin_out.twin_warnings.len(), 1);

        let _stage_rule_out = stage_scenario_memory(
            &store,
            &sec,
            ScenarioMemoryStage {
                namespace: ns,
                scenario_id: "scen-overheat",
                memory_id: Some("rule-emergency-cutoff".to_string()),
                memory_type: "rule",
                content: "Emergency cutoff engages when pump temperature exceeds 150C.",
                metadata: serde_json::json!({ "domain": "thermal" }),
                retire_id: None,
                edges: vec![StagedEdge {
                    source: "rule-emergency-cutoff".to_string(),
                    relation: "GOVERNS".to_string(),
                    target: "pump-1".to_string(),
                }],
            },
        )
        .await
        .expect("stage rule");

        // Live store is untouched (still 72.0, and rule-emergency-cutoff is absent in live)
        let (_v, live_pump) = store
            .get(ns, "pump-1")
            .await
            .expect("get")
            .expect("live pump");
        assert_eq!(
            extract_twin_variables_map(&live_pump).get("temperature"),
            Some(&72.0)
        );
        assert!(store
            .get(ns, "rule-emergency-cutoff")
            .await
            .expect("get")
            .is_none());

        // 2. SPARQL query on scenario sees 180.0 and staged rule, while live SPARQL sees 72.0
        let ask_180 = "ASK { ?s <urn:neurostrata:ns#twinVar_temperature> ?t . FILTER(?t > 150.0) }";
        let scen_sparql =
            evaluate_scenario_sparql(&store, ns, "scen-overheat", ask_180, Some("json"))
                .await
                .expect("scen sparql");
        assert!(
            scen_sparql.results.contains("true"),
            "scenario SPARQL should see temperature 180.0: {}",
            scen_sparql.results
        );

        let (live_sparql, _, _, _) = crate::rdf::sparql::execute_sparql_query_with_config(
            &store,
            ns,
            ask_180,
            sparesults::QueryResultsFormat::Json,
            false,
            false,
            crate::rdf::sparql::SparqlConfig::default(),
        )
        .await
        .expect("live sparql");
        assert!(
            live_sparql.contains("false"),
            "live SPARQL must still see 72.0: {}",
            live_sparql
        );

        // 3. Diff report returns exact TwinDelta, added_ids, added_edges, and twin_warnings
        let diff = diff_scenario(&store, ns, "scen-overheat", None)
            .await
            .expect("diff");
        assert_eq!(diff.compared_against, "live");
        assert!(diff
            .added_ids
            .contains(&"rule-emergency-cutoff".to_string()));
        assert!(diff.added_ids.contains(&"pump-1".to_string()));
        let pump_deltas = diff.twin_deltas.get("pump-1").expect("pump-1 delta");
        assert_eq!(pump_deltas.len(), 1);
        assert_eq!(pump_deltas[0].old, Some(72.0));
        assert_eq!(pump_deltas[0].new, Some(180.0));
        assert_eq!(diff.added_edges.len(), 1);
        assert!(diff.base_conflicts.is_empty());

        // 4. Concurrent modification of pump-1 in live triggers CAS BaseConflict on commit
        let mut concurrent_vars = BTreeMap::new();
        concurrent_vars.insert("temperature".to_string(), 85.0);
        let (_, _, _, concurrent_payload, _) = crate::digital_twin::stage_twin_mutation(
            "pump-1",
            &live_pump,
            &concurrent_vars,
            true,
            Some("live_sensor"),
            1005,
        )
        .expect("stage_twin_mutation");
        store
            .upsert(ns, "pump-1", vec![0.1; 4], concurrent_payload)
            .await
            .expect("concurrent live update");

        let conflict_commit = commit_scenario(&store, &embedder, ns, "scen-overheat", true, &sec)
            .await
            .expect("commit outcome");
        match conflict_commit {
            ScenarioCommitOutcome::Rejected {
                decision,
                base_conflicts,
                ..
            } => {
                assert_eq!(decision, "REJECTED_BASE_CONFLICT");
                assert_eq!(base_conflicts, vec!["pump-1".to_string()]);
            }
            other => panic!("expected RejectBaseConflict, got {other:?}"),
        }

        // 5. Create a clean scenario on top of current live state (85.0 -> 110.0) and commit it
        create_scenario(
            &store,
            ns,
            Some("scen-nominal".to_string()),
            Some("Nominal Adjustment".to_string()),
            Some(1800),
            &sec,
        )
        .expect("create scen-nominal");
        let mut nominal_vars = BTreeMap::new();
        nominal_vars.insert("temperature".to_string(), 110.0);
        stage_scenario_twin(
            &store,
            &sec,
            ScenarioTwinStage {
                namespace: ns,
                scenario_id: "scen-nominal",
                twin_id: "pump-1",
                variables: nominal_vars,
                attributes: None,
                merge: true,
                schema_id: None,
                source: None,
            },
        )
        .await
        .expect("stage nominal twin");

        let ok_commit = commit_scenario(&store, &embedder, ns, "scen-nominal", true, &sec)
            .await
            .expect("commit nominal");
        match ok_commit {
            ScenarioCommitOutcome::Committed {
                committed_upserts, ..
            } => {
                assert_eq!(committed_upserts, vec!["pump-1".to_string()]);
            }
            other => panic!("expected Committed, got {other:?}"),
        }

        // Verify live store now has temperature = 110.0 and scen-nominal is removed
        let (_v, committed_pump) = store
            .get(ns, "pump-1")
            .await
            .expect("get")
            .expect("committed pump");
        assert_eq!(
            extract_twin_variables_map(&committed_pump).get("temperature"),
            Some(&110.0)
        );
        assert!(store.scenarios().get(ns, "scen-nominal", 2000).is_err());
    }

    #[tokio::test]
    async fn commit_scenario_rejects_live_mutation_via_transactional_expected_heads() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::new(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "scen-cas-tx";
        store.init(ns).await.expect("init");
        let sec = admin_sec();

        let schema_payload = MemoryPayload {
            content: "ThermalPump schema".to_string(),
            user_id: "bosun".to_string(),
            memory_type: "digital_twin_schema".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "twin_schema": {
                    "schema_id": "ThermalPump",
                    "variables": {
                        "temperature": { "min": 0.0, "max": 120.0, "unit": "C" }
                    }
                }
            }),
        };
        store
            .upsert(ns, "schema-thermal-pump", vec![0.1; 4], schema_payload)
            .await
            .expect("seed schema");

        let twin_payload = MemoryPayload {
            content: "Pump-1 twin".to_string(),
            user_id: "bosun".to_string(),
            memory_type: "digital_twin".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "twin": {
                    "id": "pump-1",
                    "schema_id": "ThermalPump",
                    "version": 1,
                    "variables": { "temperature": 72.0 },
                    "last_updated": 1000
                },
                "digital_twin": {
                    "twin_id": "pump-1",
                    "schema_id": "ThermalPump",
                    "version": 1,
                    "variables": { "temperature": 72.0 },
                    "properties": { "temperature": 72.0 },
                    "updated_at": 1000
                }
            }),
        };
        store
            .upsert(ns, "pump-1", vec![0.1; 4], twin_payload)
            .await
            .expect("seed twin");

        let summary = create_scenario(
            &store,
            ns,
            Some("scen-cas-tx".to_string()),
            Some("CAS Tx".to_string()),
            Some(1800),
            &sec,
        )
        .expect("create scenario");
        assert_eq!(summary.scenario_id, "scen-cas-tx");

        let mut new_vars = BTreeMap::new();
        new_vars.insert("temperature".to_string(), 180.0);
        let stage_twin_out = stage_scenario_twin(
            &store,
            &sec,
            ScenarioTwinStage {
                namespace: ns,
                scenario_id: "scen-cas-tx",
                twin_id: "pump-1",
                variables: new_vars,
                attributes: None,
                merge: true,
                schema_id: None,
                source: None,
            },
        )
        .await
        .expect("stage twin warn-first");
        assert_eq!(stage_twin_out.twin_deltas.len(), 1);

        let bad_head_commit = store
            .commit_action_batch(
                ns,
                crate::rdf::action::ActionWriteSet {
                    expected_heads: vec![crate::rdf::action::ExpectedHead::RowFingerprint {
                        row_id: "pump-1".to_string(),
                        expected_fingerprint: 4242,
                    }],
                    writes: Vec::new(),
                    edge_deltas: Vec::new(),
                },
            )
            .await;
        assert!(
            matches!(bad_head_commit, Err(ActionError::ConflictWithNewerVersion { .. })),
            "expected ConflictWithNewerVersion on mismatched RowFingerprint head, got {bad_head_commit:?}"
        );

        let (_v, live_pump) = store
            .get(ns, "pump-1")
            .await
            .expect("get")
            .expect("live pump");

        let mut concurrent_vars = BTreeMap::new();
        concurrent_vars.insert("temperature".to_string(), 85.0);
        let (_, _, _, concurrent_payload, _) = crate::digital_twin::stage_twin_mutation(
            "pump-1",
            &live_pump,
            &concurrent_vars,
            true,
            Some("live_sensor"),
            1005,
        )
        .expect("stage_twin_mutation");
        store
            .upsert(ns, "pump-1", vec![0.1; 4], concurrent_payload)
            .await
            .expect("concurrent live update");

        let conflict_commit = commit_scenario(&store, &embedder, ns, "scen-cas-tx", true, &sec)
            .await
            .expect("commit outcome");
        match conflict_commit {
            ScenarioCommitOutcome::Rejected {
                decision,
                base_conflicts,
                ..
            } => {
                assert_eq!(decision, "REJECTED_BASE_CONFLICT");
                assert_eq!(base_conflicts, vec!["pump-1".to_string()]);
            }
            other => panic!("expected RejectBaseConflict, got {other:?}"),
        }

        assert!(store.scenarios().get(ns, "scen-cas-tx", 2000).is_ok());
    }

    #[tokio::test]
    async fn plan_ontology_diff_is_zero_mutation_on_empty_namespace() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::new(tmp.path().join("db"), 4).expect("store");
        let ns = "plan-test";
        store.init(ns).await.expect("init");
        let req = crate::rdf::ontology::OntologyPlanRequest {
            namespace: ns.to_string(),
            scenario_id: None,
            add_turtle: None,
            retract_triples: Vec::new(),
            candidate_shacl_turtle: None,
        };
        let report = plan_ontology_diff(&store, ns, &req, Some("bosun"))
            .await
            .expect("plan succeeds on empty namespace");
        assert_eq!(report.namespace, ns);
        assert!(report.added_entailments.is_empty());
        assert!(report.removed_entailments.is_empty());
        assert!(report.validation_conforms);
        assert!(report.new_shacl_violations.is_empty());
        assert!(report.impacted_memories.is_empty());
        assert!(report.impacted_files.is_empty());
        assert!(report.impacted_action_slugs.is_empty());
        assert!(report.schema_ddl_diff.is_empty());
        // Dry run creates no scenario overlay and mutates no live rows.
        assert!(store
            .scenarios()
            .list(ns, chrono::Utc::now().timestamp())
            .is_empty());
    }

    #[tokio::test]
    async fn plan_ontology_diff_excludes_private_edges_from_entailments() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::new(tmp.path().join("db"), 4).expect("store");
        let ns = "rebac-plan-test";
        store.init(ns).await.expect("init");

        let visible_row = |owner: &str, governs: Option<&str>| MemoryPayload {
            content: format!("visible rule {owner}"),
            user_id: owner.to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: {
                let mut m = serde_json::json!({ "visible_to": [owner] });
                if let Some(target) = governs {
                    m["governs"] = serde_json::json!([target]);
                }
                m
            },
        };

        // Seed in dependency order so GOVERNS edges materialize on write.
        store
            .upsert(ns, "vis-c", vec![0.1; 4], visible_row("alice", None))
            .await
            .expect("seed vis-c");
        store
            .upsert(
                ns,
                "vis-b",
                vec![0.1; 4],
                visible_row("alice", Some("vis-c")),
            )
            .await
            .expect("seed vis-b");
        store
            .upsert(
                ns,
                "vis-a",
                vec![0.1; 4],
                visible_row("alice", Some("vis-b")),
            )
            .await
            .expect("seed vis-a");
        // Private row (owner bob) governs a visible row; alice cannot read it.
        let private = MemoryPayload {
            content: "private rule".to_string(),
            user_id: "bob".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "visible_to": ["bob"],
                "governs": ["vis-a"],
            }),
        };
        store
            .upsert(ns, "priv", vec![0.1; 4], private)
            .await
            .expect("seed priv");

        let edges = store.list_edges(ns).await.expect("list edges");
        assert!(edges
            .iter()
            .any(|(s, r, t, _)| s == "priv" && r == "GOVERNS" && t == "vis-a"));
        assert!(edges
            .iter()
            .any(|(s, r, t, _)| s == "vis-a" && r == "GOVERNS" && t == "vis-b"));

        let request = crate::rdf::ontology::OntologyPlanRequest {
            namespace: ns.to_string(),
            scenario_id: None,
            add_turtle: Some(
                concat!(
                    "<urn:neurostrata:ns#governs> ",
                    "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> ",
                    "<http://www.w3.org/2002/07/owl#TransitiveProperty> ."
                )
                .to_string(),
            ),
            retract_triples: Vec::new(),
            candidate_shacl_turtle: None,
        };

        let report = plan_ontology_diff(&store, ns, &request, Some("alice"))
            .await
            .expect("plan succeeds");

        let conclusions: Vec<&str> = report
            .added_entailments
            .iter()
            .map(|s| s.conclusion.as_str())
            .collect();

        // No entailment may mention the ReBAC-hidden memory IRI, including
        // derivations that hop through its governance edge.
        assert!(
            !conclusions
                .iter()
                .any(|c| c.contains("urn:neurostrata:memory:priv")),
            "private row leaked via edge-derived entailment: {conclusions:?}"
        );
        // The authorized two-hop entailment must still be reported.
        assert!(
            conclusions.iter().any(|c| {
                c.contains("urn:neurostrata:memory:vis-a")
                    && c.contains("urn:neurostrata:memory:vis-c")
            }),
            "authorized transitive entailment missing: {conclusions:?}"
        );
    }

    fn test_payload(id: &str, content: &str) -> MemoryPayload {
        MemoryPayload {
            content: content.to_string(),
            user_id: "bosun".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({ "id": id }),
        }
    }

    fn test_scenario_state(namespace: &str, scenario_id: &str) -> ScenarioState {
        ScenarioState {
            scenario_id: scenario_id.to_string(),
            namespace: namespace.to_string(),
            title: scenario_id.to_string(),
            owner_principal: "bosun".to_string(),
            created_at: 0,
            expires_at: i64::MAX,
            revision: 0,
            commit_conflict: false,
            base_fingerprints: BTreeMap::new(),
            staged_upserts: BTreeMap::new(),
            staged_retirements: BTreeSet::new(),
            staged_edges: Vec::new(),
            applied_actions: Vec::new(),
        }
    }

    #[test]
    fn registry_revision_cas_refuses_a_second_publish_at_the_same_revision() {
        let registry = ScenarioRegistry::new();
        registry
            .insert_new(test_scenario_state("ns-cas", "scen-cas"), 0)
            .expect("insert scenario");
        let snapshot = registry.get("ns-cas", "scen-cas", 0).expect("read");

        registry
            .update_if_revision("ns-cas", "scen-cas", 0, snapshot.revision, |scen| {
                scen.staged_upserts
                    .insert("first".to_string(), test_payload("first", "first"));
                Ok(())
            })
            .expect("the first publish at the read revision succeeds");

        let err = registry
            .update_if_revision("ns-cas", "scen-cas", 0, snapshot.revision, |scen| {
                scen.staged_upserts
                    .insert("second".to_string(), test_payload("second", "second"));
                Ok(())
            })
            .expect_err("the second publish at the same revision must be refused");
        assert!(err.contains("changed concurrently"), "{err}");

        let after = registry.get("ns-cas", "scen-cas", 0).expect("read after");
        assert_eq!(after.revision, snapshot.revision + 1);
        assert!(after.staged_upserts.contains_key("first"));
        assert!(
            !after.staged_upserts.contains_key("second"),
            "a refused publish changes nothing"
        );
    }

    struct StagingEmbedder<'a> {
        store: &'a LadybugStore,
        security: &'a ActionSecurityContext,
        namespace: &'a str,
        scenario_id: &'a str,
        fired: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Embedder for StagingEmbedder<'_> {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            if !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                stage_scenario_memory(
                    self.store,
                    self.security,
                    ScenarioMemoryStage {
                        namespace: self.namespace,
                        scenario_id: self.scenario_id,
                        memory_id: Some("late-row".to_string()),
                        memory_type: "rule",
                        content: "staged while the commit ran",
                        metadata: serde_json::json!({}),
                        retire_id: None,
                        edges: Vec::new(),
                    },
                )
                .await
                .expect("stage during commit");
            }
            Ok(vec![0.1; 4])
        }

        fn dimensions(&self) -> usize {
            4
        }
    }

    #[tokio::test]
    async fn stage_during_commit_is_kept_and_the_next_commit_conflicts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::new(tmp.path().join("db"), 4).expect("store");
        let ns = "scen-commit-race";
        store.init(ns).await.expect("init");
        let sec = admin_sec();
        create_scenario(
            &store,
            ns,
            Some("scen-race".to_string()),
            Some("Commit race".to_string()),
            Some(1800),
            &sec,
        )
        .expect("create scenario");
        stage_scenario_memory(
            &store,
            &sec,
            ScenarioMemoryStage {
                namespace: ns,
                scenario_id: "scen-race",
                memory_id: Some("commit-row".to_string()),
                memory_type: "rule",
                content: "committed by the racing commit",
                metadata: serde_json::json!({}),
                retire_id: None,
                edges: Vec::new(),
            },
        )
        .await
        .expect("stage commit row");

        let embedder = StagingEmbedder {
            store: &store,
            security: &sec,
            namespace: ns,
            scenario_id: "scen-race",
            fired: std::sync::atomic::AtomicBool::new(false),
        };
        let outcome = commit_scenario(&store, &embedder, ns, "scen-race", false, &sec)
            .await
            .expect("commit outcome");
        match outcome {
            ScenarioCommitOutcome::Committed {
                committed_upserts,
                scenario_kept,
                ..
            } => {
                assert!(
                    scenario_kept,
                    "the commit must keep a scenario staged during it"
                );
                assert_eq!(committed_upserts, vec!["commit-row".to_string()]);
            }
            other => panic!("expected Committed, got {other:?}"),
        }

        let now_ts = chrono::Utc::now().timestamp();
        let kept = store
            .scenarios()
            .get(ns, "scen-race", now_ts)
            .expect("scenario is kept");
        assert!(
            kept.staged_upserts.contains_key("late-row"),
            "the stage made during the commit is not lost"
        );
        assert!(store
            .get(ns, "commit-row")
            .await
            .expect("read committed row")
            .is_some());

        let next = commit_scenario(&store, &DummyEmbedder(4), ns, "scen-race", false, &sec)
            .await
            .expect("next commit outcome");
        match next {
            ScenarioCommitOutcome::Rejected {
                decision, message, ..
            } => {
                assert_eq!(decision, "REJECTED_BASE_CONFLICT");
                assert!(message.contains("staged during"), "{message}");
            }
            other => panic!("expected Rejected conflict, got {other:?}"),
        }
        assert!(store.scenarios().get(ns, "scen-race", now_ts).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_twin_stages_at_one_revision_are_serialized() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::new(tmp.path().join("db"), 4).expect("store");
        let ns = "scen-stage-race";
        store.init(ns).await.expect("init");
        let sec = admin_sec();
        let twin_payload = MemoryPayload {
            content: "Pump-1 twin".to_string(),
            user_id: "bosun".to_string(),
            memory_type: "digital_twin".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "twin": {
                    "id": "pump-1",
                    "version": 1,
                    "variables": { "temperature": 72.0 },
                    "last_updated": 1000
                }
            }),
        };
        store
            .upsert(ns, "pump-1", vec![0.1; 4], twin_payload)
            .await
            .expect("seed twin");
        create_scenario(
            &store,
            ns,
            Some("scen-race".to_string()),
            Some("Stage race".to_string()),
            Some(1800),
            &sec,
        )
        .expect("create scenario");

        let stage = |variables: BTreeMap<String, f64>| {
            let store = &store;
            let sec = &sec;
            async move {
                stage_scenario_twin(
                    store,
                    sec,
                    ScenarioTwinStage {
                        namespace: "scen-stage-race",
                        scenario_id: "scen-race",
                        twin_id: "pump-1",
                        variables,
                        attributes: None,
                        merge: true,
                        schema_id: None,
                        source: None,
                    },
                )
                .await
            }
        };
        let mut a_vars = BTreeMap::new();
        a_vars.insert("temperature".to_string(), 90.0);
        let mut b_vars = BTreeMap::new();
        b_vars.insert("pressure".to_string(), 5.0);

        stage_gate::arm("scen-race", 2);
        let (a, b) = tokio::join!(stage(a_vars), stage(b_vars));
        stage_gate::disarm();

        assert_ne!(a.is_ok(), b.is_ok(), "exactly one stage publishes");
        let a_ok = a.is_ok();
        let loser = if a_ok { b } else { a };
        let loser_err = loser.expect_err("the loser is refused");
        assert!(loser_err.contains("changed concurrently"), "{loser_err}");

        let now_ts = chrono::Utc::now().timestamp();
        let state = store
            .scenarios()
            .get(ns, "scen-race", now_ts)
            .expect("scenario");
        assert_eq!(state.revision, 1);
        let vars = extract_twin_variables_map(&state.staged_upserts["pump-1"]);
        if a_ok {
            assert_eq!(vars.get("temperature"), Some(&90.0));
            assert!(
                !vars.contains_key("pressure"),
                "the refused stage must not overwrite the merged variables: {vars:?}"
            );
        } else {
            assert_eq!(vars.get("temperature"), Some(&72.0));
            assert_eq!(vars.get("pressure"), Some(&5.0));
        }
    }

    #[tokio::test]
    async fn action_upsert_of_a_new_row_records_an_absent_base_fingerprint() {
        use crate::rdf::action::ActionParamSpec;

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::new(tmp.path().join("db"), 4).expect("store");
        let ns = "scen-action-base";
        store.init(ns).await.expect("init");
        let sec = admin_sec();
        create_scenario(
            &store,
            ns,
            Some("scen-action".to_string()),
            Some("Action base".to_string()),
            Some(1800),
            &sec,
        )
        .expect("create scenario");

        let definition = ActionTypeDefinition {
            slug: "seed-plant".to_string(),
            title: "Seed Plant".to_string(),
            description: "Seeds a plant fact".to_string(),
            required_role: "editor".to_string(),
            parameters: BTreeMap::from([(
                "amount".to_string(),
                ActionParamSpec {
                    param_type: "f64".to_string(),
                    required: true,
                    target_memory_type: None,
                    target_schema_id: None,
                    min: None,
                    max: None,
                    in_values: None,
                },
            )]),
            submission_criteria: Vec::new(),
            effects: vec![ActionEffectTemplate::UpsertMemory {
                memory_type: "fact".to_string(),
                content_template: "seeded {{amount}}".to_string(),
                metadata_template: serde_json::json!({ "domain": "garden" }),
            }],
        };
        stage_scenario_memory(
            &store,
            &sec,
            ScenarioMemoryStage {
                namespace: ns,
                scenario_id: "scen-action",
                memory_id: Some("action-seed-plant".to_string()),
                memory_type: "action_type",
                content: "Seed plant action",
                metadata: serde_json::json!({ "action_type": definition }),
                retire_id: None,
                edges: Vec::new(),
            },
        )
        .await
        .expect("stage action type");

        let params = BTreeMap::from([("amount".to_string(), serde_json::json!(3.0))]);
        apply_action_in_scenario(&store, ns, "scen-action", "seed-plant", params, &sec)
            .await
            .expect("apply action in scenario");

        let now_ts = chrono::Utc::now().timestamp();
        let state = store
            .scenarios()
            .get(ns, "scen-action", now_ts)
            .expect("scenario");
        let upsert_id = state
            .staged_upserts
            .keys()
            .find(|k| k.as_str() != "action-seed-plant")
            .cloned()
            .expect("the action staged a new row");
        assert_eq!(
            state.base_fingerprints.get(&upsert_id),
            Some(&ABSENT_FINGERPRINT.to_string()),
            "a new row written by an action gets the absent base fingerprint"
        );
        assert_eq!(
            state.staged_upserts[&upsert_id].content, "seeded 3",
            "the staged value is kept in the overlay"
        );

        // A live edit to the row after staging must not be overwritten.
        store
            .upsert(
                ns,
                &upsert_id,
                vec![0.1; 4],
                test_payload(&upsert_id, "live edit after staging"),
            )
            .await
            .expect("live edit after staging");

        let outcome = commit_scenario(&store, &DummyEmbedder(4), ns, "scen-action", false, &sec)
            .await
            .expect("commit outcome");
        match outcome {
            ScenarioCommitOutcome::Rejected {
                decision,
                base_conflicts,
                ..
            } => {
                assert_eq!(decision, "REJECTED_BASE_CONFLICT");
                assert!(base_conflicts.contains(&upsert_id), "{base_conflicts:?}");
            }
            other => panic!("expected base conflict, got {other:?}"),
        }
        let (_v, live) = store
            .get(ns, &upsert_id)
            .await
            .expect("read live row")
            .expect("live row survives");
        assert_eq!(
            live.content, "live edit after staging",
            "the commit must not write over the live edit"
        );
    }

    #[tokio::test]
    async fn test_scenario_projection_fails_when_list_edges_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::ladybug::LadybugStore::for_testing(tmp.path().join("db"), 4)
            .expect("store");
        let ns = "scen-edges-fail";
        store.init(ns).await.unwrap();
        let now_ts = chrono::Utc::now().timestamp();
        let sec = admin_sec();
        create_scenario(
            &store,
            ns,
            Some("s-edge-fail".to_string()),
            Some("edge fail".to_string()),
            None,
            &sec,
        )
        .expect("create scenario");
        let scenario = store
            .scenarios()
            .get(ns, "s-edge-fail", now_ts)
            .expect("scenario");

        store
            .with_conn(|conn| {
                conn.query("DROP TABLE RELATES_TO;")?;
                Ok(())
            })
            .await
            .expect("drop RELATES_TO");

        let err = collect_merged_scenario_rows_and_edges(&store, ns, &scenario, now_ts)
            .await
            .expect_err("scenario projection must fail when list_edges fails");
        assert!(
            err.to_lowercase().contains("edge"),
            "error must name the edge read failure, got: {err}"
        );
    }
}
