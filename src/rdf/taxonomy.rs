//! Subject-Matter Domain Expertise, W3C SKOS Concept Taxonomy & Epistemic Briefing Engine (`neurostrata-f0bn`).
//!
//! Implements the 7 operations of `neurostrata_taxonomy`:
//! 1. `set_thesis` — singleton Project Thesis with atomic CAS (`commit_action_batch`) and bitemporal supersession.
//! 2. `upsert_concept` — unique-slug W3C SKOS concept with DAG cycle verification, transitive SKOS S27 + contrast
//!    disjointness verification, interface/action_type referential integrity checks, and atomic CAS + edge writes.
//! 3. `tree` — principal-filtered, deterministic, cycle-guarded hierarchical SKOS concept forest.
//! 4. `briefing` — principal-filtered Ontology-Augmented Subject-Matter Briefing with Forward-Expand / Backward-Prune
//!    multi-hop neighborhood subgraph.
//! 5. `compare` — principal-filtered Multi-Perspective Comparative Matrix across evaluation axes, LCA shared ancestors,
//!    and 2-hop contrast/related paths.
//! 6. `gaps` — principal-filtered Epistemic Coverage & Ontology Validation Report (`epistemic_coverage_bps`,
//!    `unmapped_domains`, `dangling_concept_refs`, `shallow_concepts`, `anti_patterns`).
//! 7. `advise` — principal-filtered SME Opportunity & Frontier Advisor joining external research/comparables with
//!    canonical project ontology entities, ranked by `formal_kernel::compute_frontier_leverage_bps`.

// Ordered containers, not the nondeterministic `HashSet`/`HashMap` the
// determinism census looks for: a grep hit on `BTreeSet` here is a false
// friend (#746 M3).
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::domain;
use crate::formal_kernel::{
    classify_epistemic_status, compute_epistemic_coverage_bps, compute_frontier_leverage_bps,
    realization_status_gap_bps, validate_skos_disjointness, validate_taxonomy_dag, EpistemicStatus,
};
use crate::rdf::action::{
    is_active_payload, ActionError, ActionSecurityContext, ActionWriteSet, EdgeDelta,
    EdgeMutationOp, ExpectedHead, StagedMemoryWrite,
};
use crate::store::ladybug::LadybugStore;
use crate::traits::{Embedder, MemoryPayload, SearchResult, VectorStore};

fn default_realization_status() -> String {
    "unknown".to_string()
}

/// Project Thesis (`memory_type = "thesis"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThesisSpec {
    pub primary_domain: String,
    pub mission: String,
    pub direction: String,
    pub core_pillars: Vec<String>,
    #[serde(default)]
    pub adjacent_domains: Vec<String>,
    #[serde(default)]
    pub evaluation_axes: Vec<String>,
    #[serde(default)]
    pub non_goals: Vec<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
}

impl ThesisSpec {
    pub fn from_payload(payload: &MemoryPayload) -> Option<Self> {
        let obj = payload.metadata.get("thesis")?;
        serde_json::from_value(obj.clone()).ok()
    }
}

/// Structured provenance for a comparable library, standard, or exemplar system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparableImplementation {
    pub name: String,
    /// `"library" | "standard" | "reference_system"`
    pub kind: String,
    /// Non-empty SPDX license identifier (e.g. `"MIT"`, `"Apache-2.0"`, `"proprietary-reference"`).
    pub license: String,
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// Stored specification of a W3C SKOS domain concept (`memory_type = "concept"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConceptSpec {
    pub slug: String,
    pub pref_label: String,
    pub definition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub broader: Vec<String>,
    #[serde(default)]
    pub related_concepts: Vec<String>,
    #[serde(default)]
    pub contrasts_with: Vec<String>,
    #[serde(default)]
    pub tradeoffs: Vec<String>,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub comparable_implementations: Vec<ComparableImplementation>,
    #[serde(default = "default_realization_status")]
    pub realization_status: String,
    #[serde(default)]
    pub current_limitations: Vec<String>,
    #[serde(default)]
    pub frontier_opportunities: Vec<String>,
    #[serde(default)]
    pub implemented_interfaces: Vec<String>,
    #[serde(default)]
    pub linked_action_types: Vec<String>,
    #[serde(default)]
    pub evaluation_scores: BTreeMap<String, u32>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concept_iri: Option<String>,
    /// Explicit negative scope boundary (spec §4.2.3). Backward-compatible:
    /// absent on every pre-C concept row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_definition: Option<Value>,
    /// Governed deprecation annotation `{status, superseded_by, reason,
    /// effective_at}`. Backward-compatible: absent on older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation: Option<Value>,
    /// Deterministic banner derived from `deprecation` at read time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation_banner: Option<String>,
}

impl ConceptSpec {
    pub fn from_payload(payload: &MemoryPayload) -> Option<Self> {
        let obj = payload.metadata.get("concept")?;
        let mut spec: Self = serde_json::from_value(obj.clone()).ok()?;
        if spec.not_definition.is_none() {
            spec.not_definition = obj.get("not_definition").filter(|v| !v.is_null()).cloned();
        }
        if spec.deprecation.is_none() {
            spec.deprecation = obj.get("deprecation").filter(|v| v.is_object()).cloned();
        }
        spec.deprecation_banner = spec
            .deprecation
            .as_ref()
            .and_then(crate::rdf::provenance::deprecation_banner);
        if spec.aliases.is_empty() {
            spec.aliases = extract_string_vec_from_meta(obj, "alt_labels");
        }
        if spec.related_concepts.is_empty() {
            spec.related_concepts = extract_string_vec_from_meta(obj, "related");
        }
        spec.slug = domain::normalize_domain_slug(&spec.slug)?;
        if let Some(d) = &spec.domain {
            spec.domain = domain::normalize_domain_slug(d);
        }
        spec.broader = normalize_slug_vec(&spec.broader);
        spec.related_concepts = normalize_slug_vec(&spec.related_concepts);
        spec.contrasts_with = normalize_slug_vec(&spec.contrasts_with);
        Some(spec)
    }
}

/// Read-time hydrated concept with derived `narrower`, symmetrized associative/contrast links,
/// and dynamically computed `epistemic_status` and `frontier_leverage_bps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydratedConcept {
    pub id: String,
    pub slug: String,
    pub pref_label: String,
    pub definition: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    pub aliases: Vec<String>,
    pub broader: Vec<String>,
    pub narrower: Vec<String>,
    pub related_concepts: Vec<String>,
    pub contrasts_with: Vec<String>,
    pub tradeoffs: Vec<String>,
    pub references: Vec<String>,
    pub comparable_implementations: Vec<ComparableImplementation>,
    pub realization_status: String,
    pub current_limitations: Vec<String>,
    pub frontier_opportunities: Vec<String>,
    pub implemented_interfaces: Vec<String>,
    pub linked_action_types: Vec<String>,
    pub evaluation_scores: BTreeMap<String, u32>,
    pub evidence_refs: Vec<String>,
    pub governs: Vec<String>,
    pub locations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concept_iri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_definition: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation_banner: Option<String>,
    pub epistemic_status: String,
    pub epistemic_weight_bps: u32,
    pub descendant_count: usize,
    pub grounding_count: usize,
    pub verified_grounding_ids: Vec<String>,
    pub axis_alignment_bps: u32,
    pub frontier_leverage_bps: u32,
    #[serde(skip)]
    pub is_public: bool,
}

/// Hierarchical node returned by `neurostrata_taxonomy(operation: "tree")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaxonomyTreeNode {
    pub slug: String,
    pub pref_label: String,
    pub definition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    pub epistemic_status: String,
    pub epistemic_weight_bps: u32,
    pub realization_status: String,
    pub frontier_leverage_bps: u32,
    pub descendant_count: usize,
    pub grounding_count: usize,
    pub aliases: Vec<String>,
    pub broader: Vec<String>,
    pub narrower: Vec<String>,
    pub related_concepts: Vec<String>,
    pub contrasts_with: Vec<String>,
    pub children: Vec<TaxonomyTreeNode>,
}

/// Deterministic ontology design lint emitted by `gaps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OntologyAntiPattern {
    pub kind: String,
    pub target: String,
    pub message: String,
}

/// Canonical project entities grounded to a subject-matter recommendation in `advise`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalGroundingSummary {
    pub implemented_interfaces: Vec<String>,
    pub linked_action_types: Vec<String>,
    pub governing_rule_and_fact_ids: Vec<String>,
    pub governing_summaries: Vec<String>,
    pub locations: Vec<String>,
    pub open_task_ids: Vec<String>,
}

/// Thesis alignment breakdown for an `ExpertRecommendation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThesisAlignmentSummary {
    pub axis_alignment_bps: u32,
    pub axis_scores: BTreeMap<String, u32>,
    /// `"not_assessed" | "potential_overlap"` (never claims unproven `"zero_conflict"`).
    pub non_goal_assessment: String,
    pub overlapping_non_goals: Vec<String>,
}

/// Ranked SME improvement recommendation returned by `advise`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpertRecommendation {
    pub rank: usize,
    pub concept_slug: String,
    pub pref_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_pillar: Option<String>,
    pub epistemic_status: String,
    pub realization_status: String,
    pub leverage_score_bps: u32,
    pub canonical_grounding: CanonicalGroundingSummary,
    pub current_state_and_limitations: Vec<String>,
    pub frontier_recommendations: Vec<String>,
    pub references_and_comparables: Value,
    pub thesis_alignment: ThesisAlignmentSummary,
}

/// Public-safe external research prompt returned by `advise`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchPrompt {
    pub target_slug_or_domain: String,
    pub reason: String,
    pub suggested_query: String,
    pub public_safe: bool,
}

/// Unified request payload for `neurostrata_taxonomy` (MCP, HTTP Daemon, and CLI).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaxonomyRequest {
    #[serde(default, alias = "action")]
    pub operation: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub principal: Option<String>,

    // set_thesis fields
    #[serde(default)]
    pub primary_domain: Option<String>,
    #[serde(default)]
    pub mission: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub core_pillars: Option<Vec<String>>,
    #[serde(default)]
    pub adjacent_domains: Option<Vec<String>>,
    #[serde(default)]
    pub evaluation_axes: Option<Vec<String>>,
    #[serde(default)]
    pub non_goals: Option<Vec<String>>,
    #[serde(default)]
    pub open_questions: Option<Vec<String>>,

    // upsert_concept fields
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub pref_label: Option<String>,
    #[serde(default)]
    pub definition: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, alias = "alt_labels")]
    pub aliases: Option<Vec<String>>,
    #[serde(default)]
    pub broader: Option<Vec<String>>,
    #[serde(default, alias = "related")]
    pub related_concepts: Option<Vec<String>>,
    #[serde(default)]
    pub contrasts_with: Option<Vec<String>>,
    #[serde(default)]
    pub tradeoffs: Option<Vec<String>>,
    #[serde(default)]
    pub references: Option<Vec<String>>,
    #[serde(default)]
    pub comparable_implementations: Option<Vec<ComparableImplementation>>,
    #[serde(default)]
    pub realization_status: Option<String>,
    #[serde(default)]
    pub current_limitations: Option<Vec<String>>,
    #[serde(default)]
    pub frontier_opportunities: Option<Vec<String>>,
    #[serde(default)]
    pub implemented_interfaces: Option<Vec<String>>,
    #[serde(default)]
    pub linked_action_types: Option<Vec<String>>,
    #[serde(default)]
    pub evaluation_scores: Option<BTreeMap<String, u32>>,
    #[serde(default)]
    pub evidence_refs: Option<Vec<String>>,
    #[serde(default)]
    pub concept_iri: Option<String>,
    /// Capability C: structured negative boundary and deprecation annotation.
    #[serde(default)]
    pub not_definition: Option<Value>,
    #[serde(default)]
    pub deprecation: Option<Value>,
    #[serde(default)]
    pub governs: Option<Vec<String>>,
    #[serde(default)]
    pub related_to: Option<Vec<String>>,
    #[serde(default)]
    pub extracted_from: Option<Vec<String>>,
    #[serde(default)]
    pub locations: Option<Vec<Value>>,
    #[serde(default)]
    pub eligibility: Option<String>,
    #[serde(default)]
    pub access_policy: Option<Value>,
    #[serde(default)]
    pub visible_to: Option<Value>,

    // tree / briefing / compare / advise query parameters
    #[serde(default)]
    pub root_slug: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub max_hops: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub slugs: Option<Vec<String>>,
    #[serde(default)]
    pub axes: Option<Vec<String>>,
    #[serde(default)]
    pub top_k: Option<usize>,
}

/// Keys accepted by `TaxonomyRequest`, for unknown-field visibility (#334/C3).
/// Derived from a default serialization so new struct fields are picked up
/// automatically, plus the serde aliases that are accepted but not emitted.
pub fn unknown_taxonomy_request_fields(value: &Value) -> Vec<String> {
    let mut known: BTreeSet<String> = BTreeSet::new();
    if let Ok(Value::Object(defaults)) = serde_json::to_value(TaxonomyRequest::default()) {
        known.extend(defaults.keys().cloned());
    }
    for alias in ["action", "alt_labels", "related"] {
        known.insert(alias.to_string());
    }
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    let mut unknown: Vec<String> = obj
        .keys()
        .filter(|key| !known.contains(*key))
        .cloned()
        .collect();
    unknown.sort();
    unknown
}

/// Typed response wrapper for `neurostrata_taxonomy`.
pub type TaxonomyResponse = Value;

/// Why a taxonomy operation failed, split by whether a write landed.
///
/// A retry layer must not treat these alike: `NotCommitted` is safe to retry
/// once the cause is fixed, while `Committed` means the mutation already
/// succeeded and a retry would write a second version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaxonomyError {
    /// Nothing was written: validation, authorization, CAS, or storage
    /// refused the batch before it committed.
    NotCommitted(String),
    /// The mutation committed, but its reply could not be hydrated. The write
    /// is durable; report it as such instead of as a plain failure.
    Committed {
        /// Taxonomy operation that committed (`upsert_concept`).
        operation: &'static str,
        /// Row id of the committed row.
        row_id: String,
        /// Concept slug, when the operation addresses one.
        slug: Option<String>,
        /// Why the post-commit reply could not be built.
        detail: String,
    },
}

impl TaxonomyError {
    /// Whether a write already landed and must not be retried blindly.
    pub fn is_committed(&self) -> bool {
        matches!(self, Self::Committed { .. })
    }

    /// The committed row id, when a write landed.
    pub fn committed_row_id(&self) -> Option<&str> {
        match self {
            Self::Committed { row_id, .. } => Some(row_id),
            Self::NotCommitted(_) => None,
        }
    }
}

impl std::fmt::Display for TaxonomyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCommitted(message) => f.write_str(message),
            Self::Committed {
                operation,
                row_id,
                slug,
                detail,
            } => {
                write!(f, "{operation} committed (row_id={row_id}")?;
                if let Some(slug) = slug {
                    write!(f, ", slug={slug}")?;
                }
                write!(
                    f,
                    ") but its reply could not be hydrated: {detail}; the write already succeeded - do not retry blindly"
                )
            }
        }
    }
}

impl std::error::Error for TaxonomyError {}

impl From<String> for TaxonomyError {
    fn from(message: String) -> Self {
        Self::NotCommitted(message)
    }
}

impl From<&str> for TaxonomyError {
    fn from(message: &str) -> Self {
        Self::NotCommitted(message.to_string())
    }
}

/// Hard caps for `compare`: caller-controlled collections must not drive
/// pairwise/ancestor work without a bound (#334/C1).
pub const MAX_COMPARE_SLUGS: usize = 64;
pub const MAX_COMPARE_AXES: usize = 32;
/// Tree query controls (#334/C2).
pub const MAX_TREE_HOPS: usize = 4;
pub const MAX_TREE_ROOTS: usize = 50;

fn normalize_slug_vec(raw: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for item in raw {
        if let Some(s) = domain::normalize_domain_slug(item) {
            set.insert(s);
        }
    }
    set.into_iter().collect()
}

fn validate_strict_slug_vec(raw: &[String], field_name: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in raw {
        let norm = domain::normalize_domain_slug(item).ok_or_else(|| {
            format!("invalid slug '{item}' in '{field_name}': must normalize to lowercase-kebab")
        })?;
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    Ok(out)
}

pub fn is_public_access_policy(metadata: &Value) -> bool {
    if crate::rebac::is_restricted(metadata) {
        return false;
    }
    let Some(ap) = metadata.get("access_policy") else {
        return true;
    };
    if ap.is_null() {
        return true;
    }
    match ap.as_object() {
        Some(obj) if obj.is_empty() => true,
        Some(obj) => {
            obj.get("public").and_then(|v| v.as_bool()) == Some(true)
                && obj
                    .get("allowed_users")
                    .and_then(|v| v.as_array())
                    .map(|a| a.is_empty())
                    .unwrap_or(true)
                && obj
                    .get("allowed_roles")
                    .and_then(|v| v.as_array())
                    .map(|a| a.is_empty())
                    .unwrap_or(true)
        }
        None => false,
    }
}

fn apply_access_controls_to_metadata(
    meta: &mut Value,
    principal: &str,
    access_policy: Option<&Value>,
    visible_to: Option<&Value>,
) {
    if let Some(vt) = visible_to {
        if !vt.is_null() {
            meta["visible_to"] = vt.clone();
        }
    }
    if let Some(ap) = access_policy {
        if !ap.is_null() {
            meta["access_policy"] = ap.clone();
            if meta.get("visible_to").is_none() {
                let dummy = json!({ "access_policy": ap });
                if !is_public_access_policy(&dummy) {
                    let mut users: Vec<Value> = ap
                        .get("allowed_users")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    if users.is_empty() && !principal.trim().is_empty() {
                        users.push(json!(principal));
                    }
                    meta["visible_to"] = Value::Array(users);
                }
            }
        }
    }
}

fn is_active_non_conflicting(payload: &MemoryPayload, now_ts: i64) -> bool {
    is_active_payload(payload, now_ts)
        && !crate::synaptic_mesh::conflict::is_conflicting_metadata(&payload.metadata)
}

fn resolve_eligibility(
    requested: Option<&str>,
    access_policy: Option<&Value>,
    visible_to: Option<&Value>,
) -> Result<String, String> {
    let has_non_public_policy = access_policy.is_some_and(|ap| {
        if ap.is_null() {
            false
        } else {
            let dummy = json!({ "access_policy": ap });
            !is_public_access_policy(&dummy)
        }
    }) || visible_to.is_some_and(|vt| {
        if vt.is_null() {
            false
        } else {
            let dummy = json!({ "visible_to": vt });
            crate::rebac::is_restricted(&dummy)
        }
    });
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("private") => Ok("private".to_string()),
        Some("shareable") => {
            if has_non_public_policy {
                Err(
                    "eligibility 'shareable' is forbidden when a non-public access_policy or restricted visible_to is set"
                        .to_string(),
                )
            } else {
                Ok("shareable".to_string())
            }
        }
        Some(other) => Err(format!(
            "invalid eligibility '{other}': must be 'private' or 'shareable'"
        )),
    }
}

fn extract_string_vec_from_meta(meta: &Value, key: &str) -> Vec<String> {
    meta.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn extract_locations_from_payload(payload: &MemoryPayload) -> Vec<String> {
    let mut locs = BTreeSet::new();
    if !payload.location.trim().is_empty() {
        locs.insert(payload.location.trim().to_string());
    }
    if let Some(arr) = payload.metadata.get("locations").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    locs.insert(s.trim().to_string());
                }
            } else if let Some(path) = item.get("path").and_then(|v| v.as_str()) {
                if !path.trim().is_empty() {
                    locs.insert(path.trim().to_string());
                }
            }
        }
    }
    locs.into_iter().collect()
}

fn collect_active_interface_names(active_rows: &[(String, MemoryPayload)]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (_id, pl) in active_rows {
        if pl.memory_type == "interface_def" {
            if let Some(name) = pl
                .metadata
                .get("interface_def")
                .and_then(|i| i.get("name").or_else(|| i.get("interface_slug")))
                .and_then(|v| v.as_str())
            {
                out.insert(name.trim().to_string());
            }
        }
        if pl.memory_type == "digital_twin_schema" {
            if let Some(ts) = pl.metadata.get("twin_schema") {
                let is_iface = ts
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .is_some_and(|k| k == "interface");
                if is_iface {
                    if let Some(s) = ts.get("interface_slug").and_then(|v| v.as_str()) {
                        out.insert(s.trim().to_string());
                    }
                    if let Some(s) = ts.get("schema_id").and_then(|v| v.as_str()) {
                        out.insert(s.trim().to_string());
                    }
                }
            }
        }
    }
    out
}

fn collect_active_action_slugs(active_rows: &[(String, MemoryPayload)]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (_id, pl) in active_rows {
        if pl.memory_type == "action_type" {
            if let Some(slug) = pl
                .metadata
                .get("action_type")
                .and_then(|a| a.get("slug"))
                .and_then(|v| v.as_str())
            {
                out.insert(slug.trim().to_string());
            }
        }
    }
    out
}

/// Validates that the candidate concept forest (all active concepts with `candidate` inserted)
/// satisfies `validate_taxonomy_dag` and `validate_skos_disjointness`.
pub(crate) fn validate_concept_forest(
    concepts_by_slug: &BTreeMap<String, ConceptSpec>,
) -> Result<(), String> {
    let mut slug_to_num: BTreeMap<String, u32> = BTreeMap::new();
    let mut next_id: u32 = 1;
    let mut intern = |s: &str| -> u32 {
        if let Some(&id) = slug_to_num.get(s) {
            id
        } else {
            let id = next_id;
            next_id += 1;
            slug_to_num.insert(s.to_string(), id);
            id
        }
    };

    let mut broader_edges: Vec<(u32, u32)> = Vec::new();
    let mut related_edges: Vec<(u32, u32)> = Vec::new();
    let mut contrast_edges: Vec<(u32, u32)> = Vec::new();

    for (slug, spec) in concepts_by_slug {
        let u = intern(slug);
        for parent in &spec.broader {
            let v = intern(parent);
            broader_edges.push((u, v));
        }
        for rel in &spec.related_concepts {
            let v = intern(rel);
            related_edges.push((u, v));
        }
        for con in &spec.contrasts_with {
            let v = intern(con);
            contrast_edges.push((u, v));
        }
    }

    if !validate_taxonomy_dag(&broader_edges) {
        return Err(
            "taxonomy DAG cycle detected in SKOS 'broader' hierarchy (self-loop or directed cycle)"
                .to_string(),
        );
    }

    if !validate_skos_disjointness(&broader_edges, &related_edges, &contrast_edges) {
        return Err(
            "SKOS S27 / contrast disjointness violation: 'related_concepts' and 'contrasts_with' must be disjoint from transitive 'broader' hierarchy"
                .to_string(),
        );
    }

    Ok(())
}

/// Internal principal-filtered snapshot of a namespace's thesis, hydrated concepts, and active rows.
pub struct PrincipalTaxonomyView {
    #[allow(dead_code)]
    pub thesis_id: Option<String>,
    pub thesis: Option<ThesisSpec>,
    pub thesis_is_public: bool,
    pub concepts: BTreeMap<String, HydratedConcept>,
    pub all_active_concept_slugs: BTreeSet<String>,
    pub restricted_concept_slugs: BTreeSet<String>,
    pub raw_visible_concept_specs: BTreeMap<String, ConceptSpec>,
    pub visible_rows: Vec<(String, MemoryPayload)>,
}

pub fn build_principal_taxonomy_view(
    active_rows: &[(String, MemoryPayload)],
    active_edges: &[(String, String, String, Option<crate::rdf::EdgeProvenance>)],
    principal: &str,
) -> PrincipalTaxonomyView {
    let mut visible_rows: Vec<(String, MemoryPayload)> = Vec::new();
    let mut all_active_concept_slugs: BTreeSet<String> = BTreeSet::new();
    let mut restricted_concept_slugs: BTreeSet<String> = BTreeSet::new();

    // Track latest active concept row per slug across all active rows first to know which slugs are restricted.
    let mut all_concepts_latest: BTreeMap<String, (i64, String, MemoryPayload)> = BTreeMap::new();
    for (id, payload) in active_rows {
        if payload.memory_type == "concept" {
            if let Some(spec) = ConceptSpec::from_payload(payload) {
                let vf = payload
                    .metadata
                    .get("valid_from")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let replace = all_concepts_latest
                    .get(&spec.slug)
                    .is_none_or(|(old_vf, old_id, _)| (vf, id) >= (*old_vf, old_id));
                if replace {
                    all_concepts_latest
                        .insert(spec.slug.clone(), (vf, id.clone(), payload.clone()));
                }
            }
        }
        if crate::rebac::can_read_memory(principal, &payload.user_id, &payload.metadata) {
            visible_rows.push((id.clone(), payload.clone()));
        }
    }

    for (slug, (_vf, _id, payload)) in &all_concepts_latest {
        all_active_concept_slugs.insert(slug.clone());
        if !crate::rebac::can_read_memory(principal, &payload.user_id, &payload.metadata) {
            restricted_concept_slugs.insert(slug.clone());
        }
    }

    // Resolve latest active visible thesis
    let mut latest_thesis: Option<(i64, String, ThesisSpec, bool)> = None;
    for (id, payload) in &visible_rows {
        if payload.memory_type == "thesis" {
            if let Some(t) = ThesisSpec::from_payload(payload) {
                let vf = payload
                    .metadata
                    .get("valid_from")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let is_pub = is_public_access_policy(&payload.metadata);
                if latest_thesis
                    .as_ref()
                    .is_none_or(|(old_vf, old_id, _, _)| (vf, id) >= (*old_vf, old_id))
                {
                    latest_thesis = Some((vf, id.clone(), t, is_pub));
                }
            }
        }
    }

    let (thesis_id, thesis, thesis_is_public) = match latest_thesis {
        Some((_vf, id, t, is_pub)) => (Some(id), Some(t), is_pub),
        None => (None, None, true),
    };

    // Resolve latest active visible concept per slug
    let mut visible_concepts_raw: BTreeMap<String, (i64, String, MemoryPayload, ConceptSpec)> =
        BTreeMap::new();
    for (id, payload) in &visible_rows {
        if payload.memory_type == "concept" {
            if let Some(spec) = ConceptSpec::from_payload(payload) {
                let vf = payload
                    .metadata
                    .get("valid_from")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let replace = visible_concepts_raw
                    .get(&spec.slug)
                    .is_none_or(|(old_vf, old_id, _, _)| (vf, id) >= (*old_vf, old_id));
                if replace {
                    visible_concepts_raw
                        .insert(spec.slug.clone(), (vf, id.clone(), payload.clone(), spec));
                }
            }
        }
    }

    let mut raw_visible_concept_specs: BTreeMap<String, ConceptSpec> = BTreeMap::new();
    for (slug, (_vf, _id, _pl, spec)) in &visible_concepts_raw {
        raw_visible_concept_specs.insert(slug.clone(), spec.clone());
    }

    // Cycle-guarded broader and derived narrower across visible concepts (stripping restricted concept targets)
    let mut slug_to_num: BTreeMap<String, u32> = BTreeMap::new();
    let mut next_id: u32 = 1;
    let mut intern = |s: &str| -> u32 {
        if let Some(&id) = slug_to_num.get(s) {
            id
        } else {
            let id = next_id;
            next_id += 1;
            slug_to_num.insert(s.to_string(), id);
            id
        }
    };

    let mut accepted_broader_pairs: Vec<(u32, u32)> = Vec::new();
    let mut clean_broader_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut derived_narrower_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for (slug, (_vf, _id, _pl, spec)) in &visible_concepts_raw {
        let u = intern(slug);
        let mut parents = Vec::new();
        for p in &spec.broader {
            if restricted_concept_slugs.contains(p) {
                continue;
            }
            let v = intern(p);
            let mut candidate = accepted_broader_pairs.clone();
            candidate.push((u, v));
            if validate_taxonomy_dag(&candidate) {
                accepted_broader_pairs = candidate;
                parents.push(p.clone());
                if visible_concepts_raw.contains_key(p) {
                    derived_narrower_map
                        .entry(p.clone())
                        .or_default()
                        .insert(slug.clone());
                }
            }
        }
        clean_broader_map.insert(slug.clone(), parents);
    }

    // Symmetrized related_concepts and contrasts_with (stripping restricted concept targets and S27 violations)
    let mut sym_related: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut sym_contrasts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for (slug, (_vf, _id, _pl, spec)) in &visible_concepts_raw {
        let u = intern(slug);
        for r in &spec.related_concepts {
            if restricted_concept_slugs.contains(r) {
                continue;
            }
            let v = intern(r);
            if validate_skos_disjointness(&accepted_broader_pairs, &[(u, v)], &[]) {
                sym_related
                    .entry(slug.clone())
                    .or_default()
                    .insert(r.clone());
                if visible_concepts_raw.contains_key(r) {
                    sym_related
                        .entry(r.clone())
                        .or_default()
                        .insert(slug.clone());
                }
            }
        }
        for c in &spec.contrasts_with {
            if restricted_concept_slugs.contains(c) {
                continue;
            }
            let v = intern(c);
            if validate_skos_disjointness(&accepted_broader_pairs, &[], &[(u, v)]) {
                sym_contrasts
                    .entry(slug.clone())
                    .or_default()
                    .insert(c.clone());
                if visible_concepts_raw.contains_key(c) {
                    sym_contrasts
                        .entry(c.clone())
                        .or_default()
                        .insert(slug.clone());
                }
            }
        }
    }

    // Active visible rule/fact/procedure rows for dynamic epistemic grounding
    let visible_normative_rows: BTreeMap<String, &MemoryPayload> = visible_rows
        .iter()
        .filter(|(_id, pl)| matches!(pl.memory_type.as_str(), "rule" | "fact" | "procedure"))
        .map(|(id, pl)| (id.clone(), pl))
        .collect();

    let active_interfaces = collect_active_interface_names(&visible_rows);
    let active_actions = collect_active_action_slugs(&visible_rows);

    let mut hydrated_concepts: BTreeMap<String, HydratedConcept> = BTreeMap::new();

    for (slug, (_vf, row_id, payload, spec)) in &visible_concepts_raw {
        let broader = clean_broader_map.get(slug).cloned().unwrap_or_default();
        let narrower: Vec<String> = derived_narrower_map
            .get(slug)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let related_concepts: Vec<String> = sym_related
            .get(slug)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let contrasts_with: Vec<String> = sym_contrasts
            .get(slug)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();

        // Compute transitive descendant_count (cycle-guarded BFS over derived_narrower_map)
        let mut descendants = BTreeSet::new();
        let mut queue: VecDeque<String> = narrower.iter().cloned().collect();
        while let Some(child) = queue.pop_front() {
            if descendants.insert(child.clone()) {
                if let Some(grandchildren) = derived_narrower_map.get(&child) {
                    for gc in grandchildren {
                        if !descendants.contains(gc) {
                            queue.push_back(gc.clone());
                        }
                    }
                }
            }
        }
        let descendant_count = descendants.len();

        let governs = extract_string_vec_from_meta(&payload.metadata, "governs");
        let locations = extract_locations_from_payload(payload);

        // Find active visible rule/fact/procedure rows that ground this concept
        let mut verified_grounding_ids: BTreeSet<String> = BTreeSet::new();
        for ev_ref in &spec.evidence_refs {
            if visible_normative_rows.contains_key(ev_ref) {
                verified_grounding_ids.insert(ev_ref.clone());
            }
        }
        for gov_ref in &governs {
            if visible_normative_rows.contains_key(gov_ref) {
                verified_grounding_ids.insert(gov_ref.clone());
            }
        }
        for (src, rel, dst, _prov) in active_edges {
            if matches!(
                rel.as_str(),
                "GOVERNS" | "RELATES_TO" | "DEPENDS_ON" | "EXTRACTED_FROM"
            ) {
                if src == row_id && visible_normative_rows.contains_key(dst) {
                    verified_grounding_ids.insert(dst.clone());
                } else if dst == row_id && visible_normative_rows.contains_key(src) {
                    verified_grounding_ids.insert(src.clone());
                }
            }
        }
        for (norm_id, norm_pl) in &visible_normative_rows {
            let linked_by_meta = norm_pl
                .metadata
                .get("concept_slug")
                .and_then(|v| v.as_str())
                .and_then(domain::normalize_domain_slug)
                .is_some_and(|s| &s == slug)
                || norm_pl
                    .metadata
                    .get("concepts")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str())
                            .filter_map(domain::normalize_domain_slug)
                            .any(|s| &s == slug)
                    })
                || norm_pl
                    .metadata
                    .get("related_to")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str())
                            .any(|s| s == row_id || s == slug)
                    });
            if linked_by_meta {
                verified_grounding_ids.insert(norm_id.clone());
            }
        }

        let valid_iface_count = spec
            .implemented_interfaces
            .iter()
            .filter(|i| active_interfaces.contains(*i))
            .count();
        let valid_action_count = spec
            .linked_action_types
            .iter()
            .filter(|a| active_actions.contains(*a))
            .count();

        let grounding_count =
            verified_grounding_ids.len() + valid_iface_count + valid_action_count + locations.len();

        let is_core_pillar_root = thesis.as_ref().is_some_and(|t| {
            t.core_pillars.contains(slug)
                || spec
                    .domain
                    .as_ref()
                    .is_some_and(|d| t.core_pillars.contains(d))
        });

        let has_definition = !spec.definition.trim().is_empty();
        let has_taxonomy_link = !broader.is_empty()
            || !narrower.is_empty()
            || !related_concepts.is_empty()
            || is_core_pillar_root
            || spec.domain.as_ref().is_some_and(|d| !d.trim().is_empty());
        let has_synthesis = !spec.tradeoffs.is_empty()
            && (!contrasts_with.is_empty()
                || !spec.references.is_empty()
                || !spec.comparable_implementations.is_empty());
        let has_empirical_grounding = has_synthesis && !verified_grounding_ids.is_empty();

        let ep_status: EpistemicStatus = classify_epistemic_status(
            has_definition,
            has_taxonomy_link,
            has_synthesis,
            has_empirical_grounding,
        );

        let axis_alignment_bps =
            compute_axis_alignment_bps(&spec.evaluation_scores, thesis.as_ref());
        let realization_gap_bps = realization_status_gap_bps(&spec.realization_status);
        let has_frontier_or_limitation =
            !spec.frontier_opportunities.is_empty() || !spec.current_limitations.is_empty();
        let has_references_or_comparables =
            !spec.references.is_empty() || !spec.comparable_implementations.is_empty();

        let frontier_leverage_bps = compute_frontier_leverage_bps(
            axis_alignment_bps,
            realization_gap_bps,
            grounding_count as u32,
            has_frontier_or_limitation,
            has_references_or_comparables,
        );

        let is_public = is_public_access_policy(&payload.metadata);

        hydrated_concepts.insert(
            slug.clone(),
            HydratedConcept {
                id: row_id.clone(),
                slug: slug.clone(),
                pref_label: spec.pref_label.clone(),
                definition: spec.definition.clone(),
                content: payload.content.clone(),
                domain: spec.domain.clone(),
                aliases: spec.aliases.clone(),
                broader,
                narrower,
                related_concepts,
                contrasts_with,
                tradeoffs: spec.tradeoffs.clone(),
                references: spec.references.clone(),
                comparable_implementations: spec.comparable_implementations.clone(),
                realization_status: spec.realization_status.clone(),
                current_limitations: spec.current_limitations.clone(),
                frontier_opportunities: spec.frontier_opportunities.clone(),
                implemented_interfaces: spec.implemented_interfaces.clone(),
                linked_action_types: spec.linked_action_types.clone(),
                evaluation_scores: spec.evaluation_scores.clone(),
                evidence_refs: spec.evidence_refs.clone(),
                governs,
                locations,
                concept_iri: spec.concept_iri.clone(),
                not_definition: spec.not_definition.clone(),
                deprecation: spec.deprecation.clone(),
                deprecation_banner: spec.deprecation_banner.clone(),
                epistemic_status: ep_status.as_str().to_string(),
                epistemic_weight_bps: ep_status.weight_bps(),
                descendant_count,
                grounding_count,
                verified_grounding_ids: verified_grounding_ids.into_iter().collect(),
                axis_alignment_bps,
                frontier_leverage_bps,
                is_public,
            },
        );
    }

    PrincipalTaxonomyView {
        thesis_id,
        thesis,
        thesis_is_public,
        concepts: hydrated_concepts,
        all_active_concept_slugs,
        restricted_concept_slugs,
        raw_visible_concept_specs,
        visible_rows,
    }
}

fn compute_axis_alignment_bps(scores: &BTreeMap<String, u32>, thesis: Option<&ThesisSpec>) -> u32 {
    if scores.is_empty() {
        return 5000;
    }
    if let Some(t) = thesis {
        if !t.evaluation_axes.is_empty() {
            let mut sum: u64 = 0;
            let mut count: u64 = 0;
            for axis in &t.evaluation_axes {
                if let Some(&sc) = scores.get(axis) {
                    sum += (sc.min(10000)) as u64;
                    count += 1;
                }
            }
            if let Some(avg) = sum.checked_div(count) {
                return (avg as u32).min(10000);
            }
        }
    }
    let sum: u64 = scores.values().map(|&v| (v.min(10000)) as u64).sum();
    ((sum / (scores.len() as u64)) as u32).min(10000)
}

#[cfg(test)]
#[derive(Default, Clone, Copy)]
struct TestTaxonomyProbeState {
    fail_probe_list: bool,
    probe_typed_lists: usize,
    full_reads: usize,
}

#[cfg(test)]
fn test_taxonomy_probe_map() -> &'static std::sync::Mutex<BTreeMap<String, TestTaxonomyProbeState>>
{
    static MAP: std::sync::OnceLock<std::sync::Mutex<BTreeMap<String, TestTaxonomyProbeState>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

#[cfg(test)]
fn set_test_probe_fail_for_namespace(namespace: &str, fail: bool) {
    let mut map = test_taxonomy_probe_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(namespace.to_string())
        .or_default()
        .fail_probe_list = fail;
}

#[cfg(test)]
fn reset_test_taxonomy_read_counters(namespace: &str) {
    let mut map = test_taxonomy_probe_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(namespace.to_string()).or_default();
    entry.probe_typed_lists = 0;
    entry.full_reads = 0;
}

#[cfg(test)]
fn test_probe_typed_list_count(namespace: &str) -> usize {
    test_taxonomy_probe_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(namespace)
        .map_or(0, |s| s.probe_typed_lists)
}

#[cfg(test)]
fn test_full_taxonomy_read_count(namespace: &str) -> usize {
    test_taxonomy_probe_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(namespace)
        .map_or(0, |s| s.full_reads)
}

async fn list_taxonomy_rows_by_type(
    store: &LadybugStore,
    namespace: &str,
    memory_type: &str,
) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
    #[cfg(test)]
    {
        let should_fail = {
            let mut map = test_taxonomy_probe_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(namespace.to_string()).or_default();
            entry.probe_typed_lists += 1;
            entry.fail_probe_list
        };
        if should_fail {
            anyhow::bail!("injected taxonomy probe list failure for '{namespace}' ({memory_type})");
        }
    }
    store.list(namespace, None, Some(memory_type)).await
}

async fn load_active_rows(
    store: &LadybugStore,
    namespace: &str,
    now_ts: i64,
) -> Result<Vec<(String, MemoryPayload)>, String> {
    let records = store
        .list(namespace, None, None)
        .await
        .map_err(|e| format!("failed to list namespace '{namespace}': {e}"))?;
    Ok(records
        .into_iter()
        .filter(|r| is_active_non_conflicting(&r.payload, now_ts))
        .map(|r| (r.id, r.payload))
        .collect())
}

async fn load_active_rows_and_edges(
    store: &LadybugStore,
    namespace: &str,
    now_ts: i64,
) -> Result<
    (
        Vec<(String, MemoryPayload)>,
        Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)>,
    ),
    String,
> {
    #[cfg(test)]
    {
        let mut map = test_taxonomy_probe_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(namespace.to_string()).or_default().full_reads += 1;
    }
    let active_rows = load_active_rows(store, namespace, now_ts).await?;
    // Caller audit (#746 P2-1): this and the migration's incoming-edge read
    // are the only production `list_edges` readers in this module, and both
    // propagate the error. A tolerant `unwrap_or_default` here would render
    // a partial graph as "no edges", which is worse than failing.
    let active_edges = store
        .list_edges(namespace)
        .await
        .map_err(|e| format!("failed to list edges for namespace '{namespace}': {e}"))?;
    Ok((active_rows, active_edges))
}

/// Execute any of the 7 `neurostrata_taxonomy` operations (`set_thesis`, `upsert_concept`, `tree`,
/// `briefing`, `compare`, `gaps`, `advise`).
pub async fn execute_taxonomy(
    store: &LadybugStore,
    embedder: &dyn Embedder,
    req: TaxonomyRequest,
    security: &ActionSecurityContext,
) -> Result<TaxonomyResponse, TaxonomyError> {
    let namespace = req.namespace.trim().to_string();
    if namespace.is_empty() {
        return Err(TaxonomyError::NotCommitted(
            "namespace is required".to_string(),
        ));
    }
    let op = req.operation.trim().to_lowercase().replace('-', "_");
    let effective_principal = crate::rebac::resolve_principal(
        &security.authenticated_principal,
        req.principal
            .as_deref()
            .or(security.requested_principal.as_deref()),
    );

    let mut res = match op.as_str() {
        "set_thesis" => {
            execute_set_thesis(store, embedder, &namespace, &req, &effective_principal)
                .await
                .map_err(TaxonomyError::from)
        }
        "upsert_concept" => {
            execute_upsert_concept(store, embedder, &namespace, &req, &effective_principal).await
        }
        "tree" => {
            execute_tree(store, &namespace, &req, &effective_principal)
                .await
                .map_err(TaxonomyError::from)
        }
        "briefing" => {
            execute_briefing(store, embedder, &namespace, &req, &effective_principal)
                .await
                .map_err(TaxonomyError::from)
        }
        "compare" => {
            execute_compare(store, &namespace, &req, &effective_principal)
                .await
                .map_err(TaxonomyError::from)
        }
        "gaps" => {
            execute_gaps(store, &namespace, &req, &effective_principal)
                .await
                .map_err(TaxonomyError::from)
        }
        "advise" => {
            execute_advise(store, &namespace, &req, &effective_principal)
                .await
                .map_err(TaxonomyError::from)
        }
        other => Err(TaxonomyError::NotCommitted(format!(
            "unknown taxonomy operation '{other}': expected set_thesis|upsert_concept|tree|briefing|compare|gaps|advise"
        ))),
    }?;
    if let Some(obj) = res.as_object_mut() {
        obj.insert("ok".to_string(), json!(true));
    }
    Ok(res)
}

/// Encode a namespace into an injective, IRI-safe taxonomy ID token so
/// distinct namespaces never collide in LadybugStore's global row ID space
/// (including when one namespace is `a-b` with slug `c` and another is `a`
/// with slug `b-c`).
///
/// The escape delimiter is `.XX.` rather than the earlier `-XX-`. A pre-PR
/// token only ever contained `[A-Za-z0-9_-]` (dots were escaped, hyphens were
/// kept or escaped), so a dot marks a token this encoding minted and cannot
/// alias a row an older binary wrote. Literal dots escape as `.2e.`, and the
/// second hyphen of `--` escapes as `.2d.` so the row-id `--` delimiter can
/// never be forged by a namespace. Ordinary single hyphens and alphanumerics
/// keep the spelling earlier releases wrote.
pub fn taxonomy_namespace_token(namespace: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(namespace.len());
    let bytes = namespace.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' => out.push(b as char),
            b'-' if i > 0 && bytes[i - 1] == b'-' => {
                // Escape the second hyphen of `--`: a literal `--` in a token
                // would otherwise be indistinguishable from the version
                // delimiter and could split a row id in the wrong place.
                out.push_str(".2d.");
            }
            b'-' => out.push('-'),
            _ => {
                let _ = write!(&mut out, ".{:02x}.", b);
            }
        }
    }
    // Generated ids must stay under DR-2's 128-character bare-id cap even for
    // a 64-character namespace and a 64-character concept slug. A namespace
    // long enough to threaten that is represented by its SHA-256 digest; the
    // collision probability is negligible and the token remains bounded.
    if out.len() > 48 {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(namespace.as_bytes());
        format!("h{}", hex::encode(digest))
    } else {
        out
    }
}

/// Clamp a generated row id to DR-2's 128-character bare-id cap. Only the
/// overflow path is content-addressed; ordinary ids keep their readable
/// spelling. Generated taxonomy row ids are bare (they carry no `::`), so the
/// cap applies to them in full.
fn bounded_taxonomy_id(kind: &str, base: &str, version: u64) -> String {
    let raw = format!("{base}-v{version}");
    if raw.len() <= crate::domain::MAX_ID_CHARS {
        return raw;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(base.as_bytes());
    format!("{kind}-h{}-v{version}", &hex::encode(digest)[..64])
}

/// Derive the next version from an existing row's id so an upgrade keeps
/// addressing the row an earlier binary wrote, whatever escape spelling that
/// binary used for the namespace token. Mixed-version upserts then converge
/// on one id for a slug instead of publishing two active versions.
///
/// Callers only reach this for ids that already validate under DR-2. A
/// pre-DR-2 `~xx` row cannot keep its spelling in a valid successor, so its
/// caller starts the successor at the canonical id and retires the old row by
/// its original address instead.
fn versioned_row_id_from_existing(existing: &str, version: u64, kind: &str) -> String {
    let base = existing
        .rfind("-v")
        .filter(|at| {
            let suffix = &existing[at + 2..];
            !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit())
        })
        .map(|at| &existing[..at])
        .unwrap_or(existing);
    bounded_taxonomy_id(kind, base, version)
}

/// Deterministic, namespace-qualified row ID for a thesis version.
pub fn thesis_row_id(namespace: &str, version: u64) -> String {
    // The extra trailing hyphen is part of the historical spelling: the
    // version suffix is `--v<n>` for theses and `-v<n>` for concepts.
    let base = format!("thesis-{}-", taxonomy_namespace_token(namespace));
    bounded_taxonomy_id("thesis", &base, version)
}

/// Escape a literal slug that would otherwise be indistinguishable from the
/// content-addressed fallback. The hash spelling is exactly `h` + 32 lowercase
/// hex; a literal slug with that shape is prefixed with `h2h-`, and a literal
/// slug already starting with `h2h-` escapes that marker as `h2h-2d-`. The
/// encoding is injective, so a hashed id can never alias a literal slug.
fn encode_concept_slug(slug: &str) -> String {
    if let Some(rest) = slug.strip_prefix("h2h-") {
        return format!("h2h-2d-{rest}");
    }
    let bytes = slug.as_bytes();
    if bytes.len() == 33
        && bytes[0] == b'h'
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return format!("h2h-{slug}");
    }
    slug.to_string()
}

/// Deterministic, namespace-qualified row ID for a SKOS concept version.
pub fn concept_row_id(namespace: &str, slug: &str, version: u64) -> String {
    let token = taxonomy_namespace_token(namespace);
    let raw = format!("concept-{token}--{}", encode_concept_slug(slug));
    let versioned = format!("{raw}-v{version}");
    if versioned.len() <= crate::domain::MAX_ID_CHARS {
        return versioned;
    }
    // Keep the row id inside DR-2's bare-id cap. The slug is content-addressed
    // only when the combined id would overflow; ordinary slugs stay readable.
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(slug.as_bytes());
    let hashed = format!("concept-{token}--h{}", &hex::encode(digest)[..32]);
    bounded_taxonomy_id("concept", &hashed, version)
}

async fn execute_set_thesis(
    store: &LadybugStore,
    embedder: &dyn Embedder,
    namespace: &str,
    req: &TaxonomyRequest,
    principal: &str,
) -> Result<Value, String> {
    let primary_domain = req
        .primary_domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "primary_domain is required for set_thesis".to_string())?
        .to_string();
    let mission = req
        .mission
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "mission is required for set_thesis".to_string())?
        .to_string();
    let direction = req
        .direction
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "direction is required for set_thesis".to_string())?
        .to_string();
    let raw_pillars = req
        .core_pillars
        .as_ref()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "core_pillars (non-empty array) is required for set_thesis".to_string())?;
    let core_pillars = validate_strict_slug_vec(raw_pillars, "core_pillars")?;
    if core_pillars.is_empty() {
        return Err("core_pillars must contain at least one valid slug".to_string());
    }
    let adjacent_domains = match &req.adjacent_domains {
        Some(v) => validate_strict_slug_vec(v, "adjacent_domains")?,
        None => Vec::new(),
    };
    let evaluation_axes = match &req.evaluation_axes {
        Some(v) => validate_strict_slug_vec(v, "evaluation_axes")?,
        None => Vec::new(),
    };
    let non_goals: Vec<String> = req
        .non_goals
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let open_questions: Vec<String> = req
        .open_questions
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let eligibility = resolve_eligibility(
        req.eligibility.as_deref(),
        req.access_policy.as_ref(),
        req.visible_to.as_ref(),
    )?;

    store
        .init(namespace)
        .await
        .map_err(|e| format!("failed to init store for '{namespace}': {e}"))?;

    // The wall clock is an input to activity checks, not a source of
    // nondeterministic persisted values: the census's `Utc::now` hit here is
    // a reviewed false friend (#746 M3).
    let now_ts = chrono::Utc::now().timestamp();
    let records = store
        .list(namespace, None, Some("thesis"))
        .await
        .map_err(|e| format!("failed to list thesis rows in '{namespace}': {e}"))?;

    let mut active_theses: Vec<(u64, i64, String, MemoryPayload)> = Vec::new();
    for r in records {
        if is_active_non_conflicting(&r.payload, now_ts) {
            let ver = r
                .payload
                .metadata
                .get("thesis_version")
                .and_then(|v| v.as_u64())
                .unwrap_or(1);
            let vf = r
                .payload
                .metadata
                .get("valid_from")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            active_theses.push((ver, vf, r.id, r.payload));
        }
    }
    active_theses.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));

    let mut expected_heads: Vec<ExpectedHead> = Vec::new();
    let mut writes: Vec<StagedMemoryWrite> = Vec::new();

    let (next_ver, superseded_id) =
        if let Some((last_ver, _vf, last_id, _last_pl)) = active_theses.last() {
            (last_ver + 1, Some(last_id.clone()))
        } else {
            (1u64, None)
        };
    let new_id = match superseded_id.as_deref() {
        // Only a DR-2-valid spelling can be versioned in place: an earlier
        // release's `~xx` escape cannot be re-spelled reliably while keeping
        // the same address, so its successor starts at the canonical id.
        Some(existing) if crate::domain::validate_id(existing).is_ok() => {
            versioned_row_id_from_existing(existing, next_ver, "thesis")
        }
        Some(_) | None => thesis_row_id(namespace, next_ver),
    };
    expected_heads.push(ExpectedHead::AbsentOrInactive {
        row_id: new_id.clone(),
    });

    for (_ver, _vf, old_id, mut old_payload) in active_theses {
        if !crate::rebac::can_execute_action_on_row(
            principal,
            &old_payload.user_id,
            "editor",
            &old_payload.metadata,
        ) {
            return Err(format!(
                "permission denied: principal '{principal}' cannot supersede existing thesis '{old_id}'"
            ));
        }
        let expected_fp = crate::rdf::scenario::fingerprint_live_row(Some(&old_payload), now_ts);
        expected_heads.push(ExpectedHead::RowFingerprint {
            row_id: old_id.clone(),
            expected_fingerprint: expected_fp,
        });
        if !old_payload.metadata.is_object() {
            old_payload.metadata = json!({});
        }
        if let Some(meta) = old_payload.metadata.as_object_mut() {
            meta.insert("superseded_by".to_string(), json!(new_id));
            meta.insert("valid_to".to_string(), json!(now_ts));
        }
        let old_vec = embedder
            .embed(&old_payload.content)
            .await
            .unwrap_or_else(|_| vec![0.0; embedder.dimensions()]);
        writes.push(StagedMemoryWrite {
            id: old_id,
            vector: old_vec,
            payload: old_payload,
        });
    }

    let thesis_spec = ThesisSpec {
        primary_domain: primary_domain.clone(),
        mission: mission.clone(),
        direction: direction.clone(),
        core_pillars: core_pillars.clone(),
        adjacent_domains: adjacent_domains.clone(),
        evaluation_axes: evaluation_axes.clone(),
        non_goals: non_goals.clone(),
        open_questions: open_questions.clone(),
    };

    let content = req
        .content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            format!(
                "Project Thesis [{primary_domain}]: {mission} | Direction: {direction} | Core Pillars: {}",
                core_pillars.join(", ")
            )
        });

    let mut meta = json!({
        "thesis": {
            "primary_domain": primary_domain,
            "mission": mission,
            "direction": direction,
            "core_pillars": core_pillars,
            "adjacent_domains": adjacent_domains,
            "evaluation_axes": evaluation_axes,
            "non_goals": non_goals,
            "open_questions": open_questions,
            "project_purpose": thesis_spec.mission,
            "domain_summary": thesis_spec.primary_domain,
            "target_outcomes": thesis_spec.core_pillars,
            "architectural_tenets": [thesis_spec.direction.clone()],
            "canonical_concepts": thesis_spec.core_pillars,
        },
        "thesis_version": next_ver,
        "eligibility": eligibility,
        "valid_from": now_ts,
        "updated_at": now_ts,
    });
    if let Some(sup_id) = &superseded_id {
        meta["supersedes"] = json!(sup_id);
    }
    apply_access_controls_to_metadata(
        &mut meta,
        principal,
        req.access_policy.as_ref(),
        req.visible_to.as_ref(),
    );

    let new_payload = MemoryPayload {
        content: content.clone(),
        user_id: principal.to_string(),
        memory_type: "thesis".to_string(),
        agent_name: Some("neurostrata_taxonomy".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: meta,
    };
    let vec = embedder
        .embed(&content)
        .await
        .unwrap_or_else(|_| vec![0.0; embedder.dimensions()]);
    writes.push(StagedMemoryWrite {
        id: new_id.clone(),
        vector: vec,
        payload: new_payload,
    });

    // Atomically register core_pillars in the namespace domain_registry row under CAS.
    // The row lock every registry-row writer takes, held from this read to the
    // commit: a cached-root write in between would otherwise fail the CAS.
    let row_guard = crate::registry::REGISTRY_ROW_LOCK.lock().await;
    let (registry_id, existing_vec, existing_payload) =
        match crate::registry::find_stored_registry_row(store, namespace).await {
            Ok(Some((id, vector, payload))) => (id, Some(vector), Some(payload)),
            Ok(None) => (crate::registry::registry_row_id(namespace), None, None),
            Err(e) => {
                let msg = crate::registry::registry_error_message(namespace, &e);
                tracing::warn!("taxonomy registry read failed: {msg}");
                return Err(msg);
            }
        };
    let reg_payload;
    let reg_vec;
    if let Some(existing) = existing_payload.as_ref() {
        expected_heads.push(ExpectedHead::RowFingerprint {
            row_id: registry_id.clone(),
            expected_fingerprint: crate::rdf::scenario::fingerprint_stored_row(existing),
        });
        reg_payload = crate::registry::build_merged_registry_payload(
            namespace,
            Some(existing),
            &core_pillars,
        );
        reg_vec = match existing_vec {
            Some(v) if !v.is_empty() => v,
            _ => embedder
                .embed(&reg_payload.content)
                .await
                .unwrap_or_else(|_| vec![0.0; embedder.dimensions()]),
        };
    } else {
        expected_heads.push(ExpectedHead::AbsentOrInactive {
            row_id: registry_id.clone(),
        });
        reg_payload =
            crate::registry::build_merged_registry_payload(namespace, None, &core_pillars);
        reg_vec = embedder
            .embed(&reg_payload.content)
            .await
            .unwrap_or_else(|_| vec![0.0; embedder.dimensions()]);
    }
    writes.push(StagedMemoryWrite {
        id: registry_id,
        vector: reg_vec,
        payload: reg_payload,
    });

    store
        .commit_action_batch(
            namespace,
            ActionWriteSet {
                expected_heads,
                writes,
                edge_deltas: Vec::new(),
            },
        )
        .await
        .map_err(|e| match e {
            ActionError::ConflictWithNewerVersion {
                receipt_id,
                superseded_by,
            } => format!("CAS conflict while setting thesis on '{receipt_id}' ({superseded_by})"),
            other => other.to_string(),
        })?;
    drop(row_guard);

    store.refresh_ontology(namespace).await;

    Ok(json!({
        "status": "ok",
        "operation": "set_thesis",
        "namespace": namespace,
        "thesis_id": new_id,
        "superseded_id": superseded_id,
        "thesis": thesis_spec,
    }))
}

async fn execute_upsert_concept(
    store: &LadybugStore,
    embedder: &dyn Embedder,
    namespace: &str,
    req: &TaxonomyRequest,
    principal: &str,
) -> Result<Value, TaxonomyError> {
    let raw_slug = req
        .slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "slug is required for upsert_concept".to_string())?;
    let slug = domain::normalize_domain_slug(raw_slug).ok_or_else(|| {
        format!("invalid concept slug '{raw_slug}': must normalize to lowercase-kebab")
    })?;
    let pref_label = req
        .pref_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "pref_label is required for upsert_concept".to_string())?
        .to_string();
    let definition = req
        .definition
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "definition is required for upsert_concept".to_string())?
        .to_string();

    let domain_slug = match req
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(d) => Some(
            domain::normalize_domain_slug(d).ok_or_else(|| format!("invalid domain slug '{d}'"))?,
        ),
        None => None,
    };

    let broader = match &req.broader {
        Some(v) => validate_strict_slug_vec(v, "broader")?,
        None => Vec::new(),
    };
    let related_concepts = match &req.related_concepts {
        Some(v) => validate_strict_slug_vec(v, "related_concepts")?,
        None => Vec::new(),
    };
    let contrasts_with = match &req.contrasts_with {
        Some(v) => validate_strict_slug_vec(v, "contrasts_with")?,
        None => Vec::new(),
    };

    let realization_status = req
        .realization_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    if !matches!(
        realization_status.as_str(),
        "unknown" | "unimplemented" | "partial" | "implemented" | "external_only"
    ) {
        return Err(TaxonomyError::NotCommitted(format!(
            "invalid realization_status '{realization_status}': expected unknown|unimplemented|partial|implemented|external_only"
        )));
    }

    let comparable_implementations = req.comparable_implementations.clone().unwrap_or_default();
    for (idx, comp) in comparable_implementations.iter().enumerate() {
        if comp.name.trim().is_empty() {
            return Err(TaxonomyError::NotCommitted(format!(
                "comparable_implementations[{idx}].name must be non-empty"
            )));
        }
        if !matches!(
            comp.kind.as_str(),
            "library" | "standard" | "reference_system"
        ) {
            return Err(TaxonomyError::NotCommitted(format!(
                "comparable_implementations[{idx}].kind '{}' must be library|standard|reference_system",
                comp.kind
            )));
        }
        if comp.license.trim().is_empty() {
            return Err(TaxonomyError::NotCommitted(format!(
                "comparable_implementations[{idx}].license (SPDX identifier) must be non-empty"
            )));
        }
        if comp.reference.trim().is_empty() {
            return Err(TaxonomyError::NotCommitted(format!(
                "comparable_implementations[{idx}].reference must be non-empty"
            )));
        }
    }

    let mut evaluation_scores = BTreeMap::new();
    if let Some(scores) = &req.evaluation_scores {
        for (axis, &val) in scores {
            let norm_axis = domain::normalize_domain_slug(axis)
                .ok_or_else(|| format!("invalid evaluation_scores axis slug '{axis}'"))?;
            if val > 10000 {
                return Err(TaxonomyError::NotCommitted(format!(
                    "evaluation_scores['{axis}'] = {val} exceeds maximum 10000 bps"
                )));
            }
            evaluation_scores.insert(norm_axis, val);
        }
    }

    let eligibility = resolve_eligibility(
        req.eligibility.as_deref(),
        req.access_policy.as_ref(),
        req.visible_to.as_ref(),
    )?;

    store
        .init(namespace)
        .await
        .map_err(|e| format!("failed to init store for '{namespace}': {e}"))?;

    let now_ts = chrono::Utc::now().timestamp();
    // Pre-write validation only needs active row payloads (interface/action
    // names), not the full edge set. Avoid the extra edge scan here.
    let active_rows = load_active_rows(store, namespace, now_ts).await?;

    let implemented_interfaces = req.implemented_interfaces.clone().unwrap_or_default();
    if !implemented_interfaces.is_empty() {
        let known_ifaces = collect_active_interface_names(&active_rows);
        for iface in &implemented_interfaces {
            if !known_ifaces.contains(iface.trim()) {
                return Err(TaxonomyError::NotCommitted(format!(
                    "referential integrity error: implemented_interface '{iface}' does not match any active interface in namespace '{namespace}'"
                )));
            }
        }
    }

    let linked_action_types = req.linked_action_types.clone().unwrap_or_default();
    if !linked_action_types.is_empty() {
        let known_actions = collect_active_action_slugs(&active_rows);
        for act in &linked_action_types {
            if !known_actions.contains(act.trim()) {
                return Err(TaxonomyError::NotCommitted(format!(
                    "referential integrity error: linked_action_type '{act}' does not match any active action_type in namespace '{namespace}'"
                )));
            }
        }
    }

    let aliases: Vec<String> = req
        .aliases
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let tradeoffs: Vec<String> = req
        .tradeoffs
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let references: Vec<String> = req
        .references
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let current_limitations: Vec<String> = req
        .current_limitations
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let frontier_opportunities: Vec<String> = req
        .frontier_opportunities
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let evidence_refs: Vec<String> = req
        .evidence_refs
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let concept_iri = req
        .concept_iri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let candidate_spec = ConceptSpec {
        slug: slug.clone(),
        pref_label: pref_label.clone(),
        definition: definition.clone(),
        domain: domain_slug.clone(),
        aliases: aliases.clone(),
        broader: broader.clone(),
        related_concepts: related_concepts.clone(),
        contrasts_with: contrasts_with.clone(),
        tradeoffs: tradeoffs.clone(),
        references: references.clone(),
        comparable_implementations: comparable_implementations.clone(),
        realization_status: realization_status.clone(),
        current_limitations: current_limitations.clone(),
        frontier_opportunities: frontier_opportunities.clone(),
        implemented_interfaces: implemented_interfaces.clone(),
        linked_action_types: linked_action_types.clone(),
        evaluation_scores: evaluation_scores.clone(),
        evidence_refs: evidence_refs.clone(),
        concept_iri: concept_iri.clone(),
        not_definition: req.not_definition.clone().filter(|v| !v.is_null()),
        deprecation: req.deprecation.clone().filter(|v| v.is_object()),
        deprecation_banner: req
            .deprecation
            .as_ref()
            .and_then(crate::rdf::provenance::deprecation_banner),
    };

    // Collect existing active concept rows in namespace and check global DAG + SKOS S27 disjointness
    let mut existing_for_slug: Vec<(u64, i64, String, MemoryPayload)> = Vec::new();
    let mut other_concept_heads: Vec<(String, u64)> = Vec::new();
    let mut candidate_forest: BTreeMap<String, ConceptSpec> = BTreeMap::new();
    for (rid, pl) in &active_rows {
        if pl.memory_type == "concept" {
            if let Some(spec) = ConceptSpec::from_payload(pl) {
                if spec.slug == slug {
                    let ver = pl
                        .metadata
                        .get("concept_version")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1);
                    let vf = pl
                        .metadata
                        .get("valid_from")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    existing_for_slug.push((ver, vf, rid.clone(), pl.clone()));
                } else {
                    let fp = crate::rdf::scenario::fingerprint_live_row(Some(pl), now_ts);
                    other_concept_heads.push((rid.clone(), fp));
                    candidate_forest.insert(spec.slug.clone(), spec);
                }
            }
        }
    }
    candidate_forest.insert(slug.clone(), candidate_spec.clone());
    validate_concept_forest(&candidate_forest)?;

    existing_for_slug.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    let (next_ver, superseded_id) =
        if let Some((last_ver, _vf, last_id, _pl)) = existing_for_slug.last() {
            (last_ver + 1, Some(last_id.clone()))
        } else {
            (1u64, None)
        };
    // Continue the existing row's id spelling so an upgrade cannot fork a
    // slug into two active concepts under old and new namespace encodings.
    let new_id = match superseded_id.as_deref() {
        // Continue the existing row's id spelling only when it is DR-2 valid.
        // A pre-DR-2 `~xx`/`~xx~` row cannot be evolved in place; its
        // successor is the canonical id, while the old row itself is still
        // retired by its original address.
        Some(existing) if crate::domain::validate_id(existing).is_ok() => {
            versioned_row_id_from_existing(existing, next_ver, "concept")
        }
        Some(_) | None => concept_row_id(namespace, &slug, next_ver),
    };

    let mut expected_heads: Vec<ExpectedHead> = vec![ExpectedHead::AbsentOrInactive {
        row_id: new_id.clone(),
    }];
    for (other_id, other_fp) in other_concept_heads {
        expected_heads.push(ExpectedHead::RowFingerprint {
            row_id: other_id,
            expected_fingerprint: other_fp,
        });
    }
    let mut writes: Vec<StagedMemoryWrite> = Vec::new();

    for (_ver, _vf, old_id, mut old_payload) in existing_for_slug {
        if !crate::rebac::can_execute_action_on_row(
            principal,
            &old_payload.user_id,
            "editor",
            &old_payload.metadata,
        ) {
            return Err(TaxonomyError::NotCommitted(format!(
                "permission denied: principal '{principal}' cannot supersede existing concept '{old_id}' ('{slug}')"
            )));
        }
        let expected_fp = crate::rdf::scenario::fingerprint_live_row(Some(&old_payload), now_ts);
        expected_heads.push(ExpectedHead::RowFingerprint {
            row_id: old_id.clone(),
            expected_fingerprint: expected_fp,
        });
        if !old_payload.metadata.is_object() {
            old_payload.metadata = json!({});
        }
        if let Some(meta) = old_payload.metadata.as_object_mut() {
            meta.insert("superseded_by".to_string(), json!(new_id));
            meta.insert("valid_to".to_string(), json!(now_ts));
        }
        let old_vec = embedder
            .embed(&old_payload.content)
            .await
            .unwrap_or_else(|_| vec![0.0; embedder.dimensions()]);
        writes.push(StagedMemoryWrite {
            id: old_id,
            vector: old_vec,
            payload: old_payload,
        });
    }

    let content = req
        .content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{pref_label} ({slug}): {definition}"));

    let governs = req.governs.clone().unwrap_or_default();
    let related_to = req.related_to.clone().unwrap_or_default();
    let extracted_from = req.extracted_from.clone().unwrap_or_default();

    let mut meta = json!({
        "concept": {
            "slug": slug,
            "pref_label": pref_label,
            "definition": definition,
            "domain": domain_slug,
            "aliases": aliases,
            "alt_labels": aliases,
            "broader": broader,
            "related_concepts": related_concepts,
            "related": related_concepts,
            "contrasts_with": contrasts_with,
            "tradeoffs": tradeoffs,
            "references": references,
            "comparable_implementations": comparable_implementations,
            "realization_status": realization_status,
            "current_limitations": current_limitations,
            "frontier_opportunities": frontier_opportunities,
            "implemented_interfaces": implemented_interfaces,
            "linked_action_types": linked_action_types,
            "evaluation_scores": evaluation_scores,
            "evidence_refs": evidence_refs,
            "concept_iri": concept_iri,
        },
        "concept_version": next_ver,
        "eligibility": eligibility,
        "valid_from": now_ts,
        "updated_at": now_ts,
    });
    if let Some(nd) = &candidate_spec.not_definition {
        meta["concept"]["not_definition"] = nd.clone();
    }
    if let Some(dep) = &candidate_spec.deprecation {
        meta["concept"]["deprecation"] = dep.clone();
    }
    if let Some(d) = &domain_slug {
        meta["domain"] = json!(d);
    }
    if let Some(iri) = &concept_iri {
        meta["concept_iri"] = json!(iri);
    }
    if !governs.is_empty() {
        meta["governs"] = json!(governs);
    }
    if !related_to.is_empty() {
        meta["related_to"] = json!(related_to);
    }
    if !extracted_from.is_empty() {
        meta["extracted_from"] = json!(extracted_from);
    }
    if let Some(locs) = &req.locations {
        if !locs.is_empty() {
            meta["locations"] = json!(locs);
        }
    }
    if let Some(sup_id) = &superseded_id {
        meta["supersedes"] = json!(sup_id);
    }
    apply_access_controls_to_metadata(
        &mut meta,
        principal,
        req.access_policy.as_ref(),
        req.visible_to.as_ref(),
    );

    let first_location = req
        .locations
        .as_ref()
        .and_then(|arr| arr.first())
        .and_then(|v| {
            v.as_str()
                .or_else(|| v.get("path").and_then(|p| p.as_str()))
        })
        .unwrap_or("")
        .to_string();

    let new_payload = MemoryPayload {
        content: content.clone(),
        user_id: principal.to_string(),
        memory_type: "concept".to_string(),
        agent_name: Some("neurostrata_taxonomy".to_string()),
        location: first_location,
        location_lines: String::new(),
        metadata: meta,
    };
    let vec = embedder
        .embed(&content)
        .await
        .unwrap_or_else(|_| vec![0.0; embedder.dimensions()]);
    writes.push(StagedMemoryWrite {
        id: new_id.clone(),
        vector: vec,
        payload: new_payload,
    });

    let active_row_ids: BTreeSet<String> = active_rows.iter().map(|(id, _)| id.clone()).collect();
    let mut edge_deltas: Vec<EdgeDelta> = Vec::new();
    for gov_target in &governs {
        if !gov_target.trim().is_empty() {
            edge_deltas.push(EdgeDelta {
                source: new_id.clone(),
                relation: "GOVERNS".to_string(),
                target: gov_target.trim().to_string(),
                existed_before: false,
                op: EdgeMutationOp::EnsurePresent,
            });
        }
    }
    for rel_target in &related_to {
        if !rel_target.trim().is_empty() {
            edge_deltas.push(EdgeDelta {
                source: new_id.clone(),
                relation: "RELATES_TO".to_string(),
                target: rel_target.trim().to_string(),
                existed_before: false,
                op: EdgeMutationOp::EnsurePresent,
            });
        }
    }
    for ext_target in &extracted_from {
        if !ext_target.trim().is_empty() {
            edge_deltas.push(EdgeDelta {
                source: new_id.clone(),
                relation: "EXTRACTED_FROM".to_string(),
                target: ext_target.trim().to_string(),
                existed_before: false,
                op: EdgeMutationOp::EnsurePresent,
            });
        }
    }
    for ev_target in &evidence_refs {
        if active_row_ids.contains(ev_target.trim()) {
            edge_deltas.push(EdgeDelta {
                source: new_id.clone(),
                relation: "RELATES_TO".to_string(),
                target: ev_target.trim().to_string(),
                existed_before: false,
                op: EdgeMutationOp::EnsurePresent,
            });
        }
    }

    store
        .commit_action_batch(
            namespace,
            ActionWriteSet {
                expected_heads,
                writes,
                edge_deltas,
            },
        )
        .await
        .map_err(|e| match e {
            ActionError::ConflictWithNewerVersion {
                receipt_id,
                superseded_by,
            } => TaxonomyError::NotCommitted(format!(
                "CAS conflict while upserting concept '{slug}' on '{receipt_id}' ({superseded_by})"
            )),
            other => TaxonomyError::NotCommitted(other.to_string()),
        })?;

    store.refresh_ontology(namespace).await;

    let (post_rows, post_edges) = load_active_rows_and_edges(store, namespace, now_ts)
        .await
        .map_err(|e| TaxonomyError::Committed {
            operation: "upsert_concept",
            row_id: new_id.clone(),
            slug: Some(slug.clone()),
            detail: format!("post-commit read failed: {e}"),
        })?;
    let view = build_principal_taxonomy_view(&post_rows, &post_edges, principal);
    let hydrated = hydrate_committed_concept(&view, &slug, principal, &new_id)?;

    Ok(json!({
        "status": "ok",
        "operation": "upsert_concept",
        "namespace": namespace,
        "concept_id": new_id,
        "superseded_id": superseded_id,
        "slug": slug,
        "epistemic_status": hydrated.epistemic_status,
        "epistemic_weight_bps": hydrated.epistemic_weight_bps,
        "frontier_leverage_bps": hydrated.frontier_leverage_bps,
        "concept": hydrated,
    }))
}

/// Hydrate the row a committed upsert just wrote.
///
/// Failing to find it in the principal's view is still a committed write: the
/// error carries the row id and says so, so it can never look like a write
/// that did not happen and is safe to retry.
fn hydrate_committed_concept(
    view: &PrincipalTaxonomyView,
    slug: &str,
    principal: &str,
    concept_id: &str,
) -> Result<HydratedConcept, TaxonomyError> {
    view.concepts
        .get(slug)
        .cloned()
        .ok_or_else(|| TaxonomyError::Committed {
            operation: "upsert_concept",
            row_id: concept_id.to_string(),
            slug: Some(slug.to_string()),
            detail: format!("the committed row is not visible to principal '{principal}'"),
        })
}

fn build_tree_node(
    slug: &str,
    concepts: &BTreeMap<String, HydratedConcept>,
    allowed_set: &BTreeSet<String>,
    visited: &mut BTreeMap<String, usize>,
    remaining_hops: Option<usize>,
) -> Option<TaxonomyTreeNode> {
    // Track the greatest remaining budget seen per node, not a boolean:
    // a DAG node first reached by a longer path must be revisited when a
    // shorter path leaves more hops for its descendants (#334/C2 follow-up).
    let budget = remaining_hops.unwrap_or(usize::MAX);
    if let Some(best) = visited.get(slug) {
        if *best >= budget {
            return None;
        }
    }
    visited.insert(slug.to_string(), budget);
    let c = concepts.get(slug)?;
    let mut children = Vec::new();
    if remaining_hops != Some(0) {
        for child_slug in &c.narrower {
            if allowed_set.contains(child_slug) {
                if let Some(child_node) = build_tree_node(
                    child_slug,
                    concepts,
                    allowed_set,
                    visited,
                    remaining_hops.map(|hops| hops.saturating_sub(1)),
                ) {
                    children.push(child_node);
                }
            }
        }
    }
    Some(TaxonomyTreeNode {
        slug: c.slug.clone(),
        pref_label: c.pref_label.clone(),
        definition: c.definition.clone(),
        domain: c.domain.clone(),
        epistemic_status: c.epistemic_status.clone(),
        epistemic_weight_bps: c.epistemic_weight_bps,
        realization_status: c.realization_status.clone(),
        frontier_leverage_bps: c.frontier_leverage_bps,
        descendant_count: c.descendant_count,
        grounding_count: c.grounding_count,
        aliases: c.aliases.clone(),
        broader: c.broader.clone(),
        narrower: c.narrower.clone(),
        related_concepts: c.related_concepts.clone(),
        contrasts_with: c.contrasts_with.clone(),
        children,
    })
}

async fn execute_tree(
    store: &LadybugStore,
    namespace: &str,
    req: &TaxonomyRequest,
    principal: &str,
) -> Result<Value, String> {
    let now_ts = chrono::Utc::now().timestamp();
    let (active_rows, active_edges) = load_active_rows_and_edges(store, namespace, now_ts).await?;
    let view = build_principal_taxonomy_view(&active_rows, &active_edges, principal);

    let domain_filter = req
        .domain
        .as_deref()
        .and_then(domain::normalize_domain_slug);
    let root_filter = req
        .root_slug
        .as_deref()
        .and_then(domain::normalize_domain_slug);

    let allowed_slugs: BTreeSet<String> = if let Some(ref dom) = domain_filter {
        let mut set = BTreeSet::new();
        for (slug, c) in &view.concepts {
            if slug == dom || c.domain.as_deref() == Some(dom.as_str()) {
                set.insert(slug.clone());
                // Include transitive narrower concepts under this domain root
                let mut q: VecDeque<String> = c.narrower.iter().cloned().collect();
                while let Some(child) = q.pop_front() {
                    if view.concepts.contains_key(&child) && set.insert(child.clone()) {
                        if let Some(cc) = view.concepts.get(&child) {
                            q.extend(cc.narrower.iter().cloned());
                        }
                    }
                }
            }
        }
        set
    } else {
        view.concepts.keys().cloned().collect()
    };

    let root_slugs: Vec<String> = if let Some(ref r_slug) = root_filter {
        if allowed_slugs.contains(r_slug) {
            vec![r_slug.clone()]
        } else {
            Vec::new()
        }
    } else {
        allowed_slugs
            .iter()
            .filter(|slug| {
                view.concepts.get(*slug).is_some_and(|c| {
                    c.broader.is_empty() || !c.broader.iter().any(|p| allowed_slugs.contains(p))
                })
            })
            .cloned()
            .collect()
    };

    let mut visited = BTreeMap::new();
    let max_hops = req.max_hops.map(|hops| hops.clamp(1, MAX_TREE_HOPS));
    let mut roots = Vec::new();
    for r_slug in root_slugs {
        if let Some(node) = build_tree_node(
            &r_slug,
            &view.concepts,
            &allowed_slugs,
            &mut visited,
            max_hops,
        ) {
            roots.push(node);
        }
    }
    if let Some(limit) = req.limit.map(|limit| limit.clamp(1, MAX_TREE_ROOTS)) {
        roots.truncate(limit);
    }

    Ok(json!({
        "status": "ok",
        "operation": "tree",
        "namespace": namespace,
        "thesis": view.thesis,
        "roots": roots,
        "total_concepts": allowed_slugs.len(),
    }))
}

fn tokenize_query(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| s.len() >= 2)
        .collect()
}

fn score_concept_match(c: &HydratedConcept, query_raw: &str, tokens: &[String]) -> u32 {
    if query_raw.trim().is_empty() && tokens.is_empty() {
        return 1;
    }
    let q_lower = query_raw.trim().to_lowercase();
    let mut score: u32 = 0;

    if c.slug == q_lower || c.pref_label.to_lowercase() == q_lower {
        score += 1000;
    }
    for alias in &c.aliases {
        if alias.to_lowercase() == q_lower {
            score += 900;
        }
    }

    let hay_slug = c.slug.to_lowercase();
    let hay_label = c.pref_label.to_lowercase();
    let hay_aliases: Vec<String> = c.aliases.iter().map(|a| a.to_lowercase()).collect();
    let hay_def = c.definition.to_lowercase();
    let hay_dom = c.domain.as_deref().unwrap_or("").to_lowercase();

    for tok in tokens {
        if hay_slug == *tok || hay_slug.split('-').any(|p| p == tok) {
            score += 200;
        } else if hay_slug.contains(tok) {
            score += 100;
        }
        if hay_label.contains(tok) {
            score += 150;
        }
        if hay_aliases.iter().any(|a| a == tok || a.contains(tok)) {
            score += 180;
        }
        if hay_dom == *tok || hay_dom.contains(tok) {
            score += 80;
        }
        if hay_def.contains(tok) {
            score += 40;
        }
    }

    score
}

async fn execute_briefing(
    store: &LadybugStore,
    embedder: &dyn Embedder,
    namespace: &str,
    req: &TaxonomyRequest,
    principal: &str,
) -> Result<Value, String> {
    let now_ts = chrono::Utc::now().timestamp();
    let (active_rows, active_edges) = load_active_rows_and_edges(store, namespace, now_ts).await?;
    let view = build_principal_taxonomy_view(&active_rows, &active_edges, principal);

    let max_hops = req.max_hops.unwrap_or(2).clamp(1, 4);
    let limit = req.limit.unwrap_or(8).clamp(1, 50);
    let domain_filter = req
        .domain
        .as_deref()
        .and_then(domain::normalize_domain_slug);
    let query_str = req
        .query
        .as_deref()
        .or(req.topic.as_deref())
        .unwrap_or("")
        .trim();
    let tokens = tokenize_query(query_str);

    // Hybrid RRF + OntologyIndex concept_aliases seed boost
    let ontology = store.get_ontology(namespace);
    let mut ontology_matched_slugs: BTreeSet<String> = BTreeSet::new();
    if !query_str.is_empty() {
        if let Some(canon) = ontology.canonical_slug(query_str) {
            ontology_matched_slugs.insert(canon);
        }
        for exp in ontology.expand_concept_query_terms(query_str) {
            if let Some(norm) = domain::normalize_domain_slug(&exp) {
                ontology_matched_slugs.insert(norm);
            }
        }
        for tok in &tokens {
            if let Some(canon) = ontology.canonical_slug(tok) {
                ontology_matched_slugs.insert(canon);
            }
        }
    }

    let mut rrf_boost_by_slug: BTreeMap<String, u32> = BTreeMap::new();
    if !query_str.is_empty() {
        if let Ok(q_vec) = embedder.embed(query_str).await {
            if let Ok(rrf_out) = store
                .search_hybrid_with_domain(crate::store::ladybug::HybridDomainSearchRequest {
                    principal,
                    namespace,
                    vector: q_vec,
                    limit: limit.saturating_mul(2).max(10),
                    include_tasks: false,
                    include_archived: false,
                    include_code_ast: false,
                    domains: &[],
                    query_text: Some(query_str),
                    exact: false,
                    search_mode: crate::traits::SearchMode::Hybrid,
                    shown: None,
                    keeps: None,
                })
                .await
            {
                for (rank_idx, hit) in rrf_out.results.iter().enumerate() {
                    let rrf_pts = (300usize.saturating_sub(rank_idx * 25)).max(25) as u32;
                    for (slug, c) in &view.concepts {
                        if c.id == hit.id || c.verified_grounding_ids.contains(&hit.id) {
                            let entry = rrf_boost_by_slug.entry(slug.clone()).or_insert(0);
                            *entry = (*entry).max(rrf_pts);
                        }
                    }
                }
            }
        }
    }

    let mut scored_seeds: Vec<(u32, u32, usize, String)> = Vec::new();
    for (slug, c) in &view.concepts {
        if let Some(ref dom) = domain_filter {
            if slug != dom && c.domain.as_deref() != Some(dom.as_str()) {
                continue;
            }
        }
        let mut match_score = score_concept_match(c, query_str, &tokens);
        if ontology_matched_slugs.contains(slug) {
            match_score += 250;
        }
        let boosted = match_score > 0 || tokens.is_empty();
        if let Some(&rrf_pts) = rrf_boost_by_slug.get(slug).filter(|_| boosted) {
            match_score += rrf_pts;
        }
        if match_score > 0 {
            scored_seeds.push((
                match_score,
                c.epistemic_weight_bps,
                c.grounding_count,
                slug.clone(),
            ));
        }
    }

    scored_seeds.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    scored_seeds.truncate(limit);

    let seed_slugs: BTreeSet<String> = scored_seeds.into_iter().map(|(_, _, _, s)| s).collect();
    let matched_concepts: Vec<HydratedConcept> = seed_slugs
        .iter()
        .filter_map(|s| view.concepts.get(s).cloned())
        .collect();

    // Forward-Expand (BFS 1..=max_hops across broader, narrower, related_concepts, contrasts_with)
    let mut hop_by_slug: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    for s in &seed_slugs {
        hop_by_slug.insert(s.clone(), 0);
        queue.push_back((s.clone(), 0));
    }

    while let Some((curr_slug, curr_hop)) = queue.pop_front() {
        if curr_hop >= max_hops {
            continue;
        }
        let Some(curr_c) = view.concepts.get(&curr_slug) else {
            continue;
        };
        let neighbors = curr_c
            .broader
            .iter()
            .chain(curr_c.narrower.iter())
            .chain(curr_c.related_concepts.iter())
            .chain(curr_c.contrasts_with.iter());
        for nb in neighbors {
            if view.concepts.contains_key(nb) && !hop_by_slug.contains_key(nb) {
                hop_by_slug.insert(nb.clone(), curr_hop + 1);
                queue.push_back((nb.clone(), curr_hop + 1));
            }
        }
    }

    // Build undirected adjacency within the expanded subgraph to identify outer-hop leaf nodes
    let mut subgraph_neighbors: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for slug in hop_by_slug.keys() {
        if let Some(c) = view.concepts.get(slug) {
            for nb in c
                .broader
                .iter()
                .chain(c.narrower.iter())
                .chain(c.related_concepts.iter())
                .chain(c.contrasts_with.iter())
            {
                if hop_by_slug.contains_key(nb) && nb != slug {
                    subgraph_neighbors
                        .entry(slug.clone())
                        .or_default()
                        .insert(nb.clone());
                    subgraph_neighbors
                        .entry(nb.clone())
                        .or_default()
                        .insert(slug.clone());
                }
            }
        }
    }

    // Backward-Prune: remove outer-hop (`hop == max_hops`) non-seed nodes that have degree <= 1
    // in the expanded subgraph (do not bridge two seed/inner nodes) AND have zero active governing
    // rule/fact rows (`verified_grounding_ids.is_empty()`).
    let mut pruned_outer_slugs: BTreeSet<String> = BTreeSet::new();
    for (slug, &hop) in &hop_by_slug {
        if hop == max_hops && !seed_slugs.contains(slug) {
            let deg = subgraph_neighbors.get(slug).map_or(0, |s| s.len());
            let has_active_grounding = view
                .concepts
                .get(slug)
                .is_some_and(|c| !c.verified_grounding_ids.is_empty());
            if deg <= 1 && !has_active_grounding {
                pruned_outer_slugs.insert(slug.clone());
            }
        }
    }

    let retained_slugs: BTreeSet<String> = hop_by_slug
        .keys()
        .filter(|s| !pruned_outer_slugs.contains(*s))
        .cloned()
        .collect();

    let mut subgraph_nodes: Vec<Value> = Vec::new();
    let mut subgraph_edges: Vec<Value> = Vec::new();
    for slug in &retained_slugs {
        if let Some(c) = view.concepts.get(slug) {
            let hop = hop_by_slug.get(slug).copied().unwrap_or(0);
            subgraph_nodes.push(json!({
                "slug": c.slug,
                "pref_label": c.pref_label,
                "hop": hop,
                "is_seed": seed_slugs.contains(slug),
                "epistemic_status": c.epistemic_status,
                "realization_status": c.realization_status,
                "grounding_count": c.grounding_count,
            }));
            for p in &c.broader {
                if retained_slugs.contains(p) {
                    subgraph_edges.push(json!({
                        "source": c.slug,
                        "relation": "skos:broader",
                        "target": p,
                    }));
                }
            }
            for r in &c.related_concepts {
                if retained_slugs.contains(r) && c.slug < *r {
                    subgraph_edges.push(json!({
                        "source": c.slug,
                        "relation": "skos:related",
                        "target": r,
                    }));
                }
            }
            for cw in &c.contrasts_with {
                if retained_slugs.contains(cw) && c.slug < *cw {
                    subgraph_edges.push(json!({
                        "source": c.slug,
                        "relation": "ns:contrastsWith",
                        "target": cw,
                    }));
                }
            }
        }
    }

    // Collect principal-visible linked normative rows (rules, facts, procedures)
    let mut linked_ids: BTreeSet<String> = BTreeSet::new();
    for slug in &retained_slugs {
        if let Some(c) = view.concepts.get(slug) {
            for gid in &c.verified_grounding_ids {
                linked_ids.insert(gid.clone());
            }
        }
    }
    let visible_by_id: BTreeMap<String, &MemoryPayload> = view
        .visible_rows
        .iter()
        .map(|(id, pl)| (id.clone(), pl))
        .collect();
    let mut linked_knowledge: Vec<Value> = Vec::new();
    for lid in linked_ids {
        if let Some(pl) = visible_by_id.get(&lid) {
            linked_knowledge.push(json!({
                "id": lid,
                "memory_type": pl.memory_type,
                "content": pl.content,
                "location": pl.location,
            }));
        }
    }

    let mut epistemic_gaps: Vec<Value> = Vec::new();
    for slug in &retained_slugs {
        if let Some(c) = view.concepts.get(slug) {
            if matches!(c.epistemic_status.as_str(), "seed" | "defined")
                || matches!(c.realization_status.as_str(), "unimplemented" | "partial")
            {
                epistemic_gaps.push(json!({
                    "slug": c.slug,
                    "epistemic_status": c.epistemic_status,
                    "realization_status": c.realization_status,
                    "current_limitations": c.current_limitations,
                }));
            }
        }
    }

    Ok(json!({
        "status": "ok",
        "operation": "briefing",
        "namespace": namespace,
        "thesis": view.thesis,
        "matched_concepts": matched_concepts,
        "neighborhood_subgraph": {
            "max_hops": max_hops,
            "nodes": subgraph_nodes,
            "edges": subgraph_edges,
            "pruned_outer_leaf_slugs": pruned_outer_slugs.into_iter().collect::<Vec<_>>(),
        },
        "linked_knowledge": linked_knowledge,
        "epistemic_gaps": epistemic_gaps,
    }))
}

fn transitive_ancestors_of(
    slug: &str,
    concepts: &BTreeMap<String, HydratedConcept>,
) -> BTreeSet<String> {
    let mut ancestors = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    if let Some(c) = concepts.get(slug) {
        queue.extend(c.broader.iter().cloned());
    }
    while let Some(p) = queue.pop_front() {
        if ancestors.insert(p.clone()) {
            if let Some(pc) = concepts.get(&p) {
                for gp in &pc.broader {
                    if !ancestors.contains(gp) {
                        queue.push_back(gp.clone());
                    }
                }
            }
        }
    }
    ancestors
}

async fn execute_compare(
    store: &LadybugStore,
    namespace: &str,
    req: &TaxonomyRequest,
    principal: &str,
) -> Result<Value, String> {
    let raw_slugs = req
        .slugs
        .as_ref()
        .ok_or_else(|| "slugs (array of >= 2 concept slugs) is required for compare".to_string())?;
    let slugs = validate_strict_slug_vec(raw_slugs, "slugs")?;
    if slugs.len() < 2 {
        return Err("compare requires at least 2 distinct concept slugs".to_string());
    }
    if slugs.len() > MAX_COMPARE_SLUGS {
        return Err(format!(
            "compare supports at most {MAX_COMPARE_SLUGS} concept slugs (got {})",
            slugs.len()
        ));
    }

    let now_ts = chrono::Utc::now().timestamp();
    let (active_rows, active_edges) = load_active_rows_and_edges(store, namespace, now_ts).await?;
    let view = build_principal_taxonomy_view(&active_rows, &active_edges, principal);

    let mut compared_concepts: Vec<HydratedConcept> = Vec::new();
    for s in &slugs {
        let Some(c) = view.concepts.get(s) else {
            return Err(format!(
                "concept '{s}' not found or access denied for principal '{principal}'"
            ));
        };
        compared_concepts.push(c.clone());
    }

    // Shared ancestors (intersection of transitive broader ancestors)
    let mut shared_ancestors_set: Option<BTreeSet<String>> = None;
    for s in &slugs {
        let anc = transitive_ancestors_of(s, &view.concepts);
        shared_ancestors_set = Some(match shared_ancestors_set {
            None => anc,
            Some(prev) => prev.intersection(&anc).cloned().collect(),
        });
    }
    let shared_ancestors: Vec<String> = shared_ancestors_set
        .unwrap_or_default()
        .into_iter()
        .collect();

    // Direct contrasts and 1..=2 hop bridging relations
    let mut direct_contrasts: Vec<Value> = Vec::new();
    let mut bridging_relations: Vec<Value> = Vec::new();
    for i in 0..compared_concepts.len() {
        for j in (i + 1)..compared_concepts.len() {
            let a = &compared_concepts[i];
            let b = &compared_concepts[j];
            if a.contrasts_with.contains(&b.slug) || b.contrasts_with.contains(&a.slug) {
                direct_contrasts.push(json!({
                    "concept_a": a.slug,
                    "concept_b": b.slug,
                    "relation": "ns:contrastsWith",
                }));
            }
            if a.related_concepts.contains(&b.slug) || b.related_concepts.contains(&a.slug) {
                bridging_relations.push(json!({
                    "concept_a": a.slug,
                    "concept_b": b.slug,
                    "hops": 1,
                    "relation": "skos:related",
                }));
            }
            // 2-hop intermediate concept bridges
            let a_neighbors: BTreeSet<&String> = a
                .related_concepts
                .iter()
                .chain(a.contrasts_with.iter())
                .chain(a.broader.iter())
                .chain(a.narrower.iter())
                .collect();
            let b_neighbors: BTreeSet<&String> = b
                .related_concepts
                .iter()
                .chain(b.contrasts_with.iter())
                .chain(b.broader.iter())
                .chain(b.narrower.iter())
                .collect();
            for mid in a_neighbors.intersection(&b_neighbors) {
                if *mid != &a.slug && *mid != &b.slug && view.concepts.contains_key(*mid) {
                    bridging_relations.push(json!({
                        "concept_a": a.slug,
                        "intermediate": *mid,
                        "concept_b": b.slug,
                        "hops": 2,
                    }));
                }
            }
        }
    }

    // Determine evaluation axes
    let axes: Vec<String> = if let Some(req_axes) = &req.axes {
        validate_strict_slug_vec(req_axes, "axes")?
    } else if let Some(ref t) = view.thesis {
        if !t.evaluation_axes.is_empty() {
            t.evaluation_axes.clone()
        } else {
            let mut union_axes = BTreeSet::new();
            for c in &compared_concepts {
                union_axes.extend(c.evaluation_scores.keys().cloned());
            }
            union_axes.into_iter().collect()
        }
    } else {
        let mut union_axes = BTreeSet::new();
        for c in &compared_concepts {
            union_axes.extend(c.evaluation_scores.keys().cloned());
        }
        union_axes.into_iter().collect()
    };
    if axes.len() > MAX_COMPARE_AXES {
        return Err(format!(
            "compare supports at most {MAX_COMPARE_AXES} evaluation axes (got {})",
            axes.len()
        ));
    }

    let mut axis_matrix: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for axis in &axes {
        let mut entries = Vec::new();
        for c in &compared_concepts {
            entries.push(json!({
                "slug": c.slug,
                "pref_label": c.pref_label,
                "score_bps": c.evaluation_scores.get(axis).copied(),
                "realization_status": c.realization_status,
                "epistemic_status": c.epistemic_status,
                "grounding_count": c.grounding_count,
                "tradeoffs": c.tradeoffs,
            }));
        }
        axis_matrix.insert(axis.clone(), entries);
    }

    let mut alignment_ranking: Vec<Value> = compared_concepts
        .iter()
        .map(|c| {
            json!({
                "slug": c.slug,
                "pref_label": c.pref_label,
                "axis_alignment_bps": c.axis_alignment_bps,
                "frontier_leverage_bps": c.frontier_leverage_bps,
                "realization_status": c.realization_status,
                "epistemic_status": c.epistemic_status,
            })
        })
        .collect();
    alignment_ranking.sort_by(|a, b| {
        let sa = a["axis_alignment_bps"].as_u64().unwrap_or(0);
        let sb = b["axis_alignment_bps"].as_u64().unwrap_or(0);
        sb.cmp(&sa)
    });

    let perspectives = json!({
        "theoretical_lineage": {
            "shared_ancestors": shared_ancestors,
            "concepts": compared_concepts.iter().map(|c| json!({
                "slug": c.slug,
                "domain": c.domain,
                "broader": c.broader,
                "references": c.references,
            })).collect::<Vec<_>>(),
        },
        "operational_tradeoffs": {
            "direct_contrasts": direct_contrasts,
            "concepts": compared_concepts.iter().map(|c| json!({
                "slug": c.slug,
                "tradeoffs": c.tradeoffs,
                "current_limitations": c.current_limitations,
                "comparable_implementations": c.comparable_implementations,
            })).collect::<Vec<_>>(),
        },
        "thesis_alignment": {
            "evaluation_axes": axes,
            "ranking": alignment_ranking,
        },
    });

    Ok(json!({
        "status": "ok",
        "operation": "compare",
        "namespace": namespace,
        "concepts": compared_concepts,
        "shared_ancestors": shared_ancestors,
        "direct_contrasts": direct_contrasts,
        "bridging_relations": bridging_relations,
        "axis_matrix": axis_matrix,
        "perspectives": perspectives,
    }))
}

/// Capability C: compact, deterministic list of concepts that carry a
/// negative boundary or a deprecation annotation. Shared by `gaps`, `advise`,
/// and the snapshot taxonomy strip so those surfaces cannot drift.
fn concept_deprecation_and_boundaries(view: &PrincipalTaxonomyView) -> Vec<Value> {
    view.concepts
        .values()
        .filter(|c| c.deprecation_banner.is_some() || c.not_definition.is_some())
        .map(|c| {
            let mut item = json!({
                "slug": c.slug,
                "pref_label": c.pref_label,
            });
            if let Some(banner) = &c.deprecation_banner {
                item["deprecation_banner"] = json!(banner);
            }
            if let Some(boundary) = &c.not_definition {
                item["not_definition"] = boundary.clone();
            }
            item
        })
        .collect()
}

pub fn compute_gaps_from_view(view: &PrincipalTaxonomyView) -> Value {
    let mut n_seed: usize = 0;
    let mut n_defined: usize = 0;
    let mut n_synthesized: usize = 0;
    let mut n_verified: usize = 0;
    let mut statuses: Vec<EpistemicStatus> = Vec::new();
    let mut shallow_concepts: Vec<String> = Vec::new();

    for (slug, c) in &view.concepts {
        match c.epistemic_status.as_str() {
            "seed" => {
                n_seed += 1;
                statuses.push(EpistemicStatus::Seed);
                shallow_concepts.push(slug.clone());
            }
            "defined" => {
                n_defined += 1;
                statuses.push(EpistemicStatus::Defined);
                shallow_concepts.push(slug.clone());
            }
            "synthesized" => {
                n_synthesized += 1;
                statuses.push(EpistemicStatus::Synthesized);
            }
            "verified" => {
                n_verified += 1;
                statuses.push(EpistemicStatus::Verified);
            }
            _ => {
                n_seed += 1;
                statuses.push(EpistemicStatus::Seed);
                shallow_concepts.push(slug.clone());
            }
        }
    }

    // Collect candidate domains from visible rows + thesis.core_pillars
    let mut candidate_domains: BTreeSet<String> = BTreeSet::new();
    if let Some(ref t) = view.thesis {
        for p in &t.core_pillars {
            candidate_domains.insert(p.clone());
        }
    }
    for (_id, pl) in &view.visible_rows {
        if let Some(d) = pl.metadata.get("domain").and_then(|v| v.as_str()) {
            if let Some(norm) = domain::normalize_domain_slug(d) {
                candidate_domains.insert(norm);
            }
        } else if let Some(arr) = pl.metadata.get("domain").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str().and_then(domain::normalize_domain_slug) {
                    candidate_domains.insert(s);
                }
            }
        }
        if let Some(reg_arr) = pl
            .metadata
            .get("domain_registry")
            .and_then(|r| r.get("domains"))
            .and_then(|v| v.as_array())
        {
            for item in reg_arr {
                if let Some(s) = item.as_str().and_then(domain::normalize_domain_slug) {
                    candidate_domains.insert(s);
                }
            }
        }
    }

    let mapped_domains: BTreeSet<String> = view
        .concepts
        .values()
        .flat_map(|c| {
            let mut v = vec![c.slug.clone()];
            if let Some(ref d) = c.domain {
                v.push(d.clone());
            }
            v
        })
        .collect();

    let unmapped_domains: Vec<String> = candidate_domains
        .into_iter()
        .filter(|d| !mapped_domains.contains(d))
        .collect();

    let epistemic_coverage_bps =
        compute_epistemic_coverage_bps(&statuses, unmapped_domains.len() as u32);

    // Dangling concept refs: referenced in visible concepts' broader/related/contrasts_with
    // and not in all_active_concept_slugs (so restricted slugs are never leaked as dangling!).
    let mut dangling_set: BTreeSet<String> = BTreeSet::new();
    for spec in view.raw_visible_concept_specs.values() {
        for target in spec
            .broader
            .iter()
            .chain(spec.related_concepts.iter())
            .chain(spec.contrasts_with.iter())
        {
            if !view.all_active_concept_slugs.contains(target)
                && !view.restricted_concept_slugs.contains(target)
            {
                dangling_set.insert(target.clone());
            }
        }
    }
    let dangling_concept_refs: Vec<String> = dangling_set.into_iter().collect();

    // Anti-patterns: OrphanConcept, OverloadedUmbrella, UnanchoredPillar, SymmetricConflict
    let mut anti_patterns: Vec<OntologyAntiPattern> = Vec::new();
    let core_pillars_set: BTreeSet<String> = view
        .thesis
        .as_ref()
        .map(|t| t.core_pillars.iter().cloned().collect())
        .unwrap_or_default();

    for p in &core_pillars_set {
        if !mapped_domains.contains(p) {
            anti_patterns.push(OntologyAntiPattern {
                kind: "UnanchoredPillar".to_string(),
                target: p.clone(),
                message: format!(
                    "Core pillar '{p}' declared in Project Thesis has zero active concept rows"
                ),
            });
        }
    }

    for (slug, c) in &view.concepts {
        let is_pillar = core_pillars_set.contains(slug)
            || c.domain
                .as_ref()
                .is_some_and(|d| core_pillars_set.contains(d));
        if c.broader.is_empty()
            && c.narrower.is_empty()
            && c.related_concepts.is_empty()
            && !is_pillar
        {
            anti_patterns.push(OntologyAntiPattern {
                kind: "OrphanConcept".to_string(),
                target: slug.clone(),
                message: format!(
                    "Concept '{slug}' has no broader, narrower, or related_concepts links and is not anchored to a thesis core_pillar"
                ),
            });
        }
        if c.narrower.len() > 12 {
            anti_patterns.push(OntologyAntiPattern {
                kind: "OverloadedUmbrella".to_string(),
                target: slug.clone(),
                message: format!(
                    "Concept '{slug}' has {} direct narrower children (> 12); consider introducing intermediate sub-concepts",
                    c.narrower.len()
                ),
            });
        }
        // Check legacy raw spec for SymmetricConflict against transitive broader ancestors
        if let Some(raw_spec) = view.raw_visible_concept_specs.get(slug) {
            let anc = transitive_ancestors_of(slug, &view.concepts);
            for r in &raw_spec.related_concepts {
                if anc.contains(r) {
                    anti_patterns.push(OntologyAntiPattern {
                        kind: "SymmetricConflict".to_string(),
                        target: slug.clone(),
                        message: format!(
                            "Concept '{slug}' declares related_concept '{r}' which overlaps its transitive broader hierarchy (SKOS S27)"
                        ),
                    });
                }
            }
            for cw in &raw_spec.contrasts_with {
                if anc.contains(cw) {
                    anti_patterns.push(OntologyAntiPattern {
                        kind: "SymmetricConflict".to_string(),
                        target: slug.clone(),
                        message: format!(
                            "Concept '{slug}' declares contrasts_with '{cw}' which overlaps its transitive broader hierarchy"
                        ),
                    });
                }
            }
        }
    }

    json!({
        "status": "ok",
        "operation": "gaps",
        "thesis_present": view.thesis.is_some(),
        "epistemic_coverage_bps": epistemic_coverage_bps,
        "status_counts": {
            "seed": n_seed,
            "defined": n_defined,
            "synthesized": n_synthesized,
            "verified": n_verified,
        },
        "unmapped_domains": unmapped_domains,
        "dangling_concept_refs": dangling_concept_refs,
        "shallow_concepts": shallow_concepts,
        "anti_patterns": anti_patterns,
        // Capability C: explicit advisory surface for negative boundaries and
        // deprecations. Restricted concepts never reach `view`, so privacy is
        // unchanged. Advisory only — never a blocking gate violation.
        "deprecation_and_boundaries": concept_deprecation_and_boundaries(view),
    })
}

async fn execute_gaps(
    store: &LadybugStore,
    namespace: &str,
    _req: &TaxonomyRequest,
    principal: &str,
) -> Result<Value, String> {
    let now_ts = chrono::Utc::now().timestamp();
    let (active_rows, active_edges) = load_active_rows_and_edges(store, namespace, now_ts).await?;
    let view = build_principal_taxonomy_view(&active_rows, &active_edges, principal);
    let mut report = compute_gaps_from_view(&view);
    if let Some(obj) = report.as_object_mut() {
        obj.insert("namespace".to_string(), json!(namespace));
    }
    Ok(report)
}

fn is_generic_advisory_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "what"
            | "are"
            | "the"
            | "top"
            | "ways"
            | "way"
            | "we"
            | "could"
            | "can"
            | "should"
            | "would"
            | "improve"
            | "improving"
            | "improvement"
            | "improvements"
            | "project"
            | "system"
            | "architecture"
            | "codebase"
            | "next"
            | "recommend"
            | "recommendation"
            | "recommendations"
            | "advise"
            | "advice"
            | "how"
            | "to"
            | "best"
            | "for"
            | "in"
            | "on"
            | "of"
            | "and"
            | "or"
            | "with"
            | "this"
            | "our"
            | "most"
            | "high"
            | "impact"
            | "leverage"
            | "opportunities"
            | "opportunity"
            | "frontier"
    )
}

fn assess_non_goal_overlap(
    c: &HydratedConcept,
    thesis: Option<&ThesisSpec>,
) -> (String, Vec<String>) {
    let Some(t) = thesis else {
        return ("not_assessed".to_string(), Vec::new());
    };
    if t.non_goals.is_empty() {
        return ("not_assessed".to_string(), Vec::new());
    }

    let concept_text = format!(
        "{} {} {}",
        c.slug.replace('-', " "),
        c.pref_label.to_lowercase(),
        c.frontier_opportunities.join(" ").to_lowercase()
    );
    let concept_tokens: BTreeSet<String> = tokenize_query(&concept_text)
        .into_iter()
        .filter(|tok| tok.len() >= 4 && !is_generic_advisory_stopword(tok))
        .collect();

    let mut overlapping = Vec::new();
    for ng in &t.non_goals {
        let ng_lower = ng.to_lowercase();
        if ng_lower.contains(&c.slug) {
            overlapping.push(ng.clone());
            continue;
        }
        let ng_tokens: BTreeSet<String> = tokenize_query(&ng_lower)
            .into_iter()
            .filter(|tok| tok.len() >= 4 && !is_generic_advisory_stopword(tok))
            .collect();
        if !concept_tokens.is_disjoint(&ng_tokens) {
            overlapping.push(ng.clone());
        }
    }

    if overlapping.is_empty() {
        ("not_assessed".to_string(), Vec::new())
    } else {
        ("potential_overlap".to_string(), overlapping)
    }
}

async fn execute_advise(
    store: &LadybugStore,
    namespace: &str,
    req: &TaxonomyRequest,
    principal: &str,
) -> Result<Value, String> {
    let now_ts = chrono::Utc::now().timestamp();
    let (active_rows, active_edges) = load_active_rows_and_edges(store, namespace, now_ts).await?;
    let view = build_principal_taxonomy_view(&active_rows, &active_edges, principal);

    let top_k = req.top_k.or(req.limit).unwrap_or(5).clamp(1, 20);
    let domain_filter = req
        .domain
        .as_deref()
        .and_then(domain::normalize_domain_slug);

    let raw_query = req
        .query
        .as_deref()
        .or(req.topic.as_deref())
        .unwrap_or("")
        .trim();
    let domain_tokens: Vec<String> = tokenize_query(raw_query)
        .into_iter()
        .filter(|t| !is_generic_advisory_stopword(t) && t.chars().any(|ch| ch.is_alphabetic()))
        .collect();

    let mut candidates: Vec<&HydratedConcept> = view
        .concepts
        .values()
        .filter(|c| {
            if let Some(ref dom) = domain_filter {
                if &c.slug != dom && c.domain.as_deref() != Some(dom.as_str()) {
                    return false;
                }
            }
            true
        })
        .collect();

    if !domain_tokens.is_empty() {
        let matched_set: BTreeSet<String> = candidates
            .iter()
            .filter(|c| score_concept_match(c, "", &domain_tokens) > 0)
            .flat_map(|c| {
                let mut set = vec![c.slug.clone()];
                set.extend(c.broader.iter().cloned());
                set.extend(c.narrower.iter().cloned());
                set.extend(c.related_concepts.iter().cloned());
                set.extend(c.contrasts_with.iter().cloned());
                set
            })
            .collect();
        if !matched_set.is_empty() {
            candidates.retain(|c| matched_set.contains(&c.slug));
        }
    }

    let visible_by_id: BTreeMap<String, &MemoryPayload> = view
        .visible_rows
        .iter()
        .map(|(id, pl)| (id.clone(), pl))
        .collect();

    // Collect open/in_progress visible tasks for canonical_grounding
    let open_tasks: Vec<(String, &MemoryPayload)> = view
        .visible_rows
        .iter()
        .filter(|(_id, pl)| {
            if pl.memory_type != "task" {
                return false;
            }
            let status = pl
                .metadata
                .get("task")
                .and_then(|t| t.get("status"))
                .or_else(|| pl.metadata.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("open");
            matches!(status, "open" | "in_progress" | "blocked")
        })
        .map(|(id, pl)| (id.clone(), pl))
        .collect();

    let mut actionable: Vec<&HydratedConcept> = Vec::new();
    let mut insufficient_evidence_concepts: Vec<String> = Vec::new();

    for c in &candidates {
        if c.realization_status == "external_only" {
            continue;
        }
        let has_frontier_or_limitation =
            !c.frontier_opportunities.is_empty() || !c.current_limitations.is_empty();
        let has_citations = !c.references.is_empty() || !c.comparable_implementations.is_empty();

        if c.frontier_leverage_bps > 0 && has_frontier_or_limitation && has_citations {
            actionable.push(c);
        } else if !has_frontier_or_limitation || !has_citations {
            insufficient_evidence_concepts.push(c.slug.clone());
        }
    }
    insufficient_evidence_concepts.sort();
    insufficient_evidence_concepts.dedup();

    // Deterministic sorting: (frontier_leverage_bps DESC, grounding_count DESC, slug ASC)
    actionable.sort_by(|a, b| {
        b.frontier_leverage_bps
            .cmp(&a.frontier_leverage_bps)
            .then_with(|| b.grounding_count.cmp(&a.grounding_count))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    actionable.truncate(top_k);

    let mut recommendations: Vec<ExpertRecommendation> = Vec::new();
    for (idx, c) in actionable.into_iter().enumerate() {
        let mut gov_summaries = Vec::new();
        let mut all_locs: BTreeSet<String> = c.locations.iter().cloned().collect();
        for gid in &c.verified_grounding_ids {
            if let Some(pl) = visible_by_id.get(gid) {
                let first_line = pl.content.lines().next().unwrap_or(&pl.content).trim();
                gov_summaries.push(format!("[{}] ({}) {}", gid, pl.memory_type, first_line));
                if !pl.location.trim().is_empty() {
                    all_locs.insert(pl.location.trim().to_string());
                }
            }
        }

        let mut matching_tasks = Vec::new();
        for (tid, tpl) in &open_tasks {
            let text_lower = tpl.content.to_lowercase();
            let slug_space = c.slug.replace('-', " ");
            let label_lower = c.pref_label.to_lowercase();
            if text_lower.contains(&c.slug)
                || text_lower.contains(&slug_space)
                || text_lower.contains(&label_lower)
            {
                matching_tasks.push(tid.clone());
            }
        }
        matching_tasks.sort();

        let mut frontier_recs = c.frontier_opportunities.clone();
        for t in &c.tradeoffs {
            if !frontier_recs.contains(t) {
                frontier_recs.push(format!("Trade-off synthesis: {t}"));
            }
        }
        if !c.contrasts_with.is_empty() {
            frontier_recs.push(format!(
                "Differential contrast vs. alternatives: {}",
                c.contrasts_with.join(", ")
            ));
        }

        let (non_goal_assessment, overlapping_non_goals) =
            assess_non_goal_overlap(c, view.thesis.as_ref());

        recommendations.push(ExpertRecommendation {
            rank: idx + 1,
            concept_slug: c.slug.clone(),
            pref_label: c.pref_label.clone(),
            domain_pillar: c.domain.clone(),
            epistemic_status: c.epistemic_status.clone(),
            realization_status: c.realization_status.clone(),
            leverage_score_bps: c.frontier_leverage_bps,
            canonical_grounding: CanonicalGroundingSummary {
                implemented_interfaces: c.implemented_interfaces.clone(),
                linked_action_types: c.linked_action_types.clone(),
                governing_rule_and_fact_ids: c.verified_grounding_ids.clone(),
                governing_summaries: gov_summaries,
                locations: all_locs.into_iter().collect(),
                open_task_ids: matching_tasks,
            },
            current_state_and_limitations: c.current_limitations.clone(),
            frontier_recommendations: frontier_recs,
            references_and_comparables: json!({
                "references": c.references,
                "comparable_implementations": c.comparable_implementations,
            }),
            thesis_alignment: ThesisAlignmentSummary {
                axis_alignment_bps: c.axis_alignment_bps,
                axis_scores: c.evaluation_scores.clone(),
                non_goal_assessment,
                overlapping_non_goals,
            },
        });
    }

    // Generate external_research_agenda (strictly <= 5 items, ONLY from public-safe unrestricted concepts/pillars!)
    let mut external_research_agenda: Vec<ResearchPrompt> = Vec::new();
    let public_domain_label = if view.thesis_is_public {
        view.thesis
            .as_ref()
            .map(|t| t.primary_domain.as_str())
            .unwrap_or("software-architecture")
    } else {
        "software-architecture"
    };

    for slug in &insufficient_evidence_concepts {
        if external_research_agenda.len() >= 5 {
            break;
        }
        if let Some(c) = view.concepts.get(slug) {
            if !c.is_public {
                continue;
            }
            external_research_agenda.push(ResearchPrompt {
                target_slug_or_domain: c.slug.clone(),
                reason: format!(
                    "Concept '{}' ({}) is at epistemic_status='{}' and lacks sufficient frontier opportunities or license-verified comparable implementations",
                    c.pref_label, c.slug, c.epistemic_status
                ),
                suggested_query: format!(
                    "{} {} state of the art papers benchmarks and MIT Apache-2.0 open source libraries",
                    c.pref_label, public_domain_label
                ),
                public_safe: true,
            });
        }
    }

    if view.thesis_is_public {
        if let Some(ref t) = view.thesis {
            let mapped: BTreeSet<String> = view
                .concepts
                .values()
                .flat_map(|c| {
                    let mut v = vec![c.slug.clone()];
                    if let Some(ref d) = c.domain {
                        v.push(d.clone());
                    }
                    v
                })
                .collect();
            for pillar in &t.core_pillars {
                if external_research_agenda.len() >= 5 {
                    break;
                }
                if !mapped.contains(pillar) {
                    external_research_agenda.push(ResearchPrompt {
                        target_slug_or_domain: pillar.clone(),
                        reason: format!(
                            "Core thesis pillar '{pillar}' has no anchored SKOS concepts yet"
                        ),
                        suggested_query: format!(
                            "{} {} foundational taxonomy literature and permissively licensed implementations",
                            pillar.replace('-', " "),
                            public_domain_label
                        ),
                        public_safe: true,
                    });
                }
            }
        }
    }

    Ok(json!({
        "status": "ok",
        "operation": "advise",
        "namespace": namespace,
        "thesis": view.thesis,
        "recommendations": recommendations,
        "insufficient_evidence_concepts": insufficient_evidence_concepts,
        "external_research_agenda": external_research_agenda,
        // Capability C: the advisor must see which canonical concepts are
        // bounded or deprecated before recommending them as evidence anchors.
        "deprecation_and_boundaries": concept_deprecation_and_boundaries(&view),
    }))
}

/// Whether a taxonomy row (`"thesis"` or `"concept"`) is active, non-conflicting,
/// unrestricted (`is_public_access_policy`), and carries a valid specification
/// so it would actually appear in the auto-briefing taxonomy view.
fn is_visible_autobriefing_taxonomy_row(
    payload: &MemoryPayload,
    memory_type: &str,
    now_ts: i64,
) -> bool {
    if !is_active_non_conflicting(payload, now_ts) || !is_public_access_policy(&payload.metadata) {
        return false;
    }
    match memory_type {
        "thesis" => ThesisSpec::from_payload(payload).is_some(),
        "concept" => ConceptSpec::from_payload(payload)
            .filter(|spec| !spec.slug.trim().is_empty())
            .is_some(),
        _ => false,
    }
}

enum TaxonomyProbeOutcome {
    Empty,
    ThesisOnly(Vec<(String, MemoryPayload)>),
    NeedsFullRead,
}

/// Probe `"concept"` then `"thesis"` rows by type before running the full namespace + edge read:
/// - If any active, unrestricted concept row exists (or a typed probe fails), fall back to the
///   full read (`NeedsFullRead`) so concept hydration can inspect rules/facts/interfaces/edges.
/// - If no visible concept exists, probe `"thesis"` and reuse the visible thesis rows directly
///   (`ThesisOnly`) without listing the whole namespace or its edges.
/// - If neither has any visible row, return `Empty`.
async fn probe_autobriefing_taxonomy_rows(
    store: &LadybugStore,
    namespace: &str,
    now_ts: i64,
) -> TaxonomyProbeOutcome {
    match list_taxonomy_rows_by_type(store, namespace, "concept").await {
        Ok(rows) => {
            if rows
                .iter()
                .any(|r| is_visible_autobriefing_taxonomy_row(&r.payload, "concept", now_ts))
            {
                return TaxonomyProbeOutcome::NeedsFullRead;
            }
        }
        // Narrow read failed: conservatively fall back to the full read.
        Err(_) => return TaxonomyProbeOutcome::NeedsFullRead,
    }

    match list_taxonomy_rows_by_type(store, namespace, "thesis").await {
        Ok(rows) => {
            let visible_thesis_rows: Vec<(String, MemoryPayload)> = rows
                .into_iter()
                .filter(|r| is_visible_autobriefing_taxonomy_row(&r.payload, "thesis", now_ts))
                .map(|r| (r.id, r.payload))
                .collect();
            if visible_thesis_rows.is_empty() {
                TaxonomyProbeOutcome::Empty
            } else {
                TaxonomyProbeOutcome::ThesisOnly(visible_thesis_rows)
            }
        }
        // Narrow read failed: conservatively fall back to the full read.
        Err(_) => TaxonomyProbeOutcome::NeedsFullRead,
    }
}

/// Whether the namespace has any active, non-conflicting, unrestricted thesis or concept row
/// (or conservatively `true` when the narrow typed probe fails). Reading by type keeps
/// `get_snapshot` and every task block from listing the whole namespace (code rows included)
/// and all its edges when no visible taxonomy rows exist.
#[cfg(test)]
async fn namespace_has_taxonomy_rows(store: &LadybugStore, namespace: &str) -> bool {
    let now_ts = chrono::Utc::now().timestamp();
    !matches!(
        probe_autobriefing_taxonomy_rows(store, namespace, now_ts).await,
        TaxonomyProbeOutcome::Empty
    )
}

async fn load_autobriefing_taxonomy_view(
    store: &LadybugStore,
    namespace: &str,
) -> Option<PrincipalTaxonomyView> {
    let now_ts = chrono::Utc::now().timestamp();
    let view = match probe_autobriefing_taxonomy_rows(store, namespace, now_ts).await {
        TaxonomyProbeOutcome::Empty => return None,
        TaxonomyProbeOutcome::ThesisOnly(thesis_rows) => {
            build_principal_taxonomy_view(&thesis_rows, &[], "admin")
        }
        TaxonomyProbeOutcome::NeedsFullRead => {
            let (active_rows, active_edges) =
                match load_active_rows_and_edges(store, namespace, now_ts).await {
                    Ok(loaded) => loaded,
                    Err(e) => {
                        // Fail-soft surface, but not silent: the caller gets no
                        // taxonomy section, and the operator gets the reason.
                        tracing::warn!(
                            namespace,
                            error = %e,
                            "auto-briefing taxonomy read failed; omitting the taxonomy section"
                        );
                        return None;
                    }
                };
            let unrestricted_rows: Vec<(String, MemoryPayload)> = active_rows
                .into_iter()
                .filter(|(_id, pl)| is_public_access_policy(&pl.metadata))
                .collect();
            build_principal_taxonomy_view(&unrestricted_rows, &active_edges, "admin")
        }
    };
    if view.thesis.is_none() && view.concepts.is_empty() {
        None
    } else {
        Some(view)
    }
}

/// Render the context-budgeted `### Project Thesis & Domain Expertise:` section (`<= 800` chars)
/// for `neurostrata_get_snapshot`. Only includes unrestricted (`is_public_access_policy`) rows.
#[cfg(test)]
pub async fn render_snapshot_taxonomy_section(store: &LadybugStore, namespace: &str) -> String {
    match load_autobriefing_taxonomy_view(store, namespace).await {
        Some(view) => render_taxonomy_section_from_view(&view),
        None => String::new(),
    }
}

/// The snapshot's taxonomy section and its R5 readiness view (whether an
/// unrestricted thesis is visible, plus one `(slug, read-time
/// epistemic_status)` pair per visible concept), built from one view so the
/// readiness totals cannot diverge from the section or leak a
/// ReBAC-restricted row. The view comes from the typed probe: a namespace
/// with no visible concept is not read whole. Fail-soft: an unreadable store
/// yields an empty section and view.
pub async fn snapshot_taxonomy_section_and_readiness(
    store: &LadybugStore,
    namespace: &str,
) -> (String, bool, Vec<(String, String)>) {
    match load_autobriefing_taxonomy_view(store, namespace).await {
        Some(view) => {
            let (has_thesis, concepts) = readiness_from_view(&view);
            (
                render_taxonomy_section_from_view(&view),
                has_thesis,
                concepts,
            )
        }
        None => (String::new(), false, Vec::new()),
    }
}

fn readiness_from_view(view: &PrincipalTaxonomyView) -> (bool, Vec<(String, String)>) {
    let concepts = view
        .concepts
        .values()
        .map(|c| (c.slug.clone(), c.epistemic_status.clone()))
        .collect();
    (view.thesis.is_some(), concepts)
}

fn render_taxonomy_section_from_view(view: &PrincipalTaxonomyView) -> String {
    let statuses: Vec<EpistemicStatus> = view
        .concepts
        .values()
        .map(|c| match c.epistemic_status.as_str() {
            "defined" => EpistemicStatus::Defined,
            "synthesized" => EpistemicStatus::Synthesized,
            "verified" => EpistemicStatus::Verified,
            _ => EpistemicStatus::Seed,
        })
        .collect();
    let unmapped_pillars = view
        .thesis
        .as_ref()
        .map(|t| {
            t.core_pillars
                .iter()
                .filter(|p| {
                    !view
                        .concepts
                        .values()
                        .any(|c| &c.slug == *p || c.domain.as_deref() == Some(p.as_str()))
                })
                .count() as u32
        })
        .unwrap_or(0);
    let coverage_bps =
        crate::formal_kernel::compute_epistemic_coverage_bps(&statuses, unmapped_pillars);

    let mut lines: Vec<String> = vec!["### Project Thesis & Domain Expertise:".to_string()];
    if let Some(t) = &view.thesis {
        lines.push(format!(
            "  - Primary Domain: `{}` | Epistemic Coverage: {} bps ({} unrestricted concepts)",
            t.primary_domain,
            coverage_bps,
            view.concepts.len()
        ));
        let dir_snip: String = t.direction.replace('\n', " ").chars().take(200).collect();
        lines.push(format!("  - Direction: {}", dir_snip));
        if !t.core_pillars.is_empty() {
            lines.push(format!(
                "  - Core Pillars: {}",
                t.core_pillars
                    .iter()
                    .take(6)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    } else {
        lines.push(format!(
            "  - Epistemic Coverage: {} bps ({} unrestricted concepts)",
            coverage_bps,
            view.concepts.len()
        ));
    }

    let mut gap_items: Vec<String> = Vec::new();
    if let Some(t) = &view.thesis {
        for p in &t.core_pillars {
            let has_concept = view
                .concepts
                .values()
                .any(|c| &c.slug == p || c.domain.as_deref() == Some(p.as_str()));
            if !has_concept && gap_items.len() < 4 {
                gap_items.push(format!("unanchored_pillar:{p}"));
            }
        }
    }
    for (slug, c) in &view.concepts {
        if (c.epistemic_status == "seed" || c.epistemic_status == "defined") && gap_items.len() < 4
        {
            gap_items.push(format!("shallow:{slug}({})", c.epistemic_status));
        }
    }
    if gap_items.is_empty() {
        lines.push("  - Top Epistemic Gaps: none (all concepts synthesized/verified)".to_string());
    } else {
        lines.push(format!("  - Top Epistemic Gaps: {}", gap_items.join(", ")));
    }

    // Capability C: surface bounded/deprecated concepts in the snapshot strip.
    // The autobriefing view already excludes restricted rows, so this adds no
    // new privacy exposure. Kept compact to respect the 800-char budget.
    let annotations = concept_deprecation_and_boundaries(view);
    if !annotations.is_empty() {
        let summary: Vec<String> = annotations
            .iter()
            .take(3)
            .filter_map(|a| {
                let slug = a.get("slug")?.as_str()?;
                match a.get("deprecation_banner").and_then(Value::as_str) {
                    Some(banner) => Some(format!("{slug}({banner})")),
                    None => Some(format!("{slug}(NOT DEFINITION)")),
                }
            })
            .collect();
        if !summary.is_empty() {
            lines.push(format!(
                "  - Deprecated / Bounded Concepts: {}",
                summary.join("; ")
            ));
        }
    }

    let out = lines.join("\n");
    if out.chars().count() > 800 {
        let mut s: String = out.chars().take(797).collect();
        s.push_str("...");
        s
    } else {
        out
    }
}

/// Build context-budgeted (`<= 1200` chars) unrestricted Project Thesis and up to 3 matched
/// SKOS concepts for `build_task_graph_context` (`neurostrata_task_create` / `neurostrata_task_claim`).
pub async fn build_task_taxonomy_context(
    store: &LadybugStore,
    namespace: &str,
    task_text: &str,
) -> (Value, Value, String) {
    let Some(view) = load_autobriefing_taxonomy_view(store, namespace).await else {
        return (Value::Null, Value::Array(Vec::new()), String::new());
    };

    let thesis_json = view
        .thesis
        .as_ref()
        .and_then(|t| serde_json::to_value(t).ok())
        .unwrap_or(Value::Null);

    let tokens = tokenize_query(task_text);
    let mut ranked: Vec<(u32, u32, usize, String)> = view
        .concepts
        .iter()
        .map(|(slug, c)| {
            let score = score_concept_match(c, task_text, &tokens);
            (
                score,
                c.epistemic_weight_bps,
                c.grounding_count,
                slug.clone(),
            )
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.3.cmp(&b.3))
    });

    let has_lexical_hit = ranked.first().is_some_and(|r| r.0 > 0);
    let selected_slugs: Vec<String> = ranked
        .into_iter()
        .filter(|r| !has_lexical_hit || r.0 > 0)
        .take(3)
        .map(|r| r.3)
        .collect();

    let mut concepts_json: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = vec!["\n### Project Thesis & Domain Expertise".to_string()];
    if let Some(t) = &view.thesis {
        let mission_snip: String = t.mission.replace('\n', " ").chars().take(160).collect();
        let dir_snip: String = t.direction.replace('\n', " ").chars().take(160).collect();
        lines.push(format!(
            "- Primary Domain: `{}` | Mission: {}",
            t.primary_domain, mission_snip
        ));
        lines.push(format!("- Direction: {}", dir_snip));
    }
    for slug in &selected_slugs {
        if let Some(c) = view.concepts.get(slug) {
            if let Ok(val) = serde_json::to_value(c) {
                concepts_json.push(val);
            }
            let def_snip: String = c.definition.replace('\n', " ").chars().take(160).collect();
            lines.push(format!(
                "  - [concept:{} | {}] `{}` ({}): {}",
                c.epistemic_status, c.realization_status, c.slug, c.pref_label, def_snip
            ));
        }
    }

    let raw_section = lines.join("\n");
    let capped_section = if raw_section.chars().count() > 1200 {
        let mut s: String = raw_section.chars().take(1197).collect();
        s.push_str("...");
        s
    } else {
        raw_section
    };

    (thesis_json, Value::Array(concepts_json), capped_section)
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LegacyTaxonomyMigrationReport {
    pub namespace: String,
    pub scanned: usize,
    pub migrated: usize,
    pub skipped: usize,
    pub conflicts: usize,
    pub failed: usize,
    /// #624/#632: rows skipped because they are foreign-mesh or ReBAC-restricted
    /// sovereign rows (not auto-migrated by this operator command).
    #[serde(default)]
    pub sovereign_skipped: usize,
    /// #624/#632: legacy taxonomy IDs still present after this run (best-effort).
    /// `None` means the post-run census could not be read (F0445) — unknown,
    /// not zero.
    #[serde(default)]
    pub legacy_ids_remaining: Option<usize>,
    pub details: Vec<String>,
}

impl LegacyTaxonomyMigrationReport {
    /// F0451/F0449: record a single-line detail (control chars flattened) so
    /// raw ids/errors cannot inject terminal/log structure. Structurally
    /// quotes by flattening control chars and normalizing to a single line at
    /// push time (callers pass raw ids/errors; no other path appends details).
    fn push_detail(&mut self, detail: String) {
        let flat: String = detail
            .chars()
            .map(|c| {
                if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        self.details.push(flat);
    }

    fn record_conflict(&mut self, detail: impl Into<String>) {
        self.conflicts += 1;
        self.push_detail(detail.into());
    }

    fn record_fail(&mut self, detail: impl Into<String>) {
        self.failed += 1;
        self.push_detail(detail.into());
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LegacyTaxonomyMigrationSummary {
    pub namespaces: Vec<LegacyTaxonomyMigrationReport>,
    pub scanned: usize,
    pub migrated: usize,
    pub skipped: usize,
    pub conflicts: usize,
    pub failed: usize,
}

/// Pre-namespace thesis spelling (`thesis-v<N>`): an earlier release wrote
/// thesis rows before the namespace token became part of the id. It is
/// migratable only inside the namespace that owns the row (the caller lists by
/// namespace, and foreign mesh rows are refused before this is consulted).
fn is_pre_namespace_thesis_row_id(id: &str) -> bool {
    id.strip_prefix("thesis-v")
        .map(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
}

fn parse_legacy_thesis_version(id: &str) -> Option<u64> {
    let rest = id.strip_prefix("thesis-")?;
    let version = match rest.rsplit_once("--v") {
        Some((_token, version)) => version,
        // Pre-namespace spelling: `thesis-v<N>` (no namespace token).
        None => rest.strip_prefix('v')?,
    };
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v = version.parse::<u64>().ok()?;
    if v == 0 {
        return None;
    }
    Some(v)
}

/// A canonical concept slug is already in normalized kebab form. The legacy id
/// grammar is looser than DR-2 and `concept_row_id` embeds the slug verbatim: a
/// slug like `Core Concept` or `core~concept` would mint an address the write
/// gate refuses. Such rows are reported and left in place, never migrated into
/// a non-DR-2 canonical row id.
fn legacy_concept_slug_is_canonical(slug: &str) -> bool {
    !slug.is_empty() && domain::normalize_domain_slug(slug).as_deref() == Some(slug)
}

fn canonicalize_legacy_slug_for_id_match(slug: &str) -> Option<String> {
    let trimmed = slug.trim();
    if trimmed.is_empty() {
        return None;
    }
    domain::normalize_domain_slug(trimmed)
        .filter(|n| !n.is_empty())
        .or_else(|| legacy_concept_slug_is_canonical(trimmed).then(|| trimmed.to_string()))
}

fn parse_legacy_concept_version_and_slug(
    id: &str,
    payload: &MemoryPayload,
) -> Option<(String, u64)> {
    let rest = id.strip_prefix("concept-")?;
    let (_token, tail) = rest.rsplit_once("--")?;
    let (slug_from_id, version_s) = tail.rsplit_once("-v")?;
    if version_s.is_empty() || !version_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let version = version_s.parse::<u64>().ok()?;
    if version == 0 {
        return None;
    }
    let slug_from_id_canonical = canonicalize_legacy_slug_for_id_match(slug_from_id)?;
    // #619: canonical identity comes only from the ID segment. Metadata slugs
    // are row-controlled and may not steer migration to a different canonical
    // target, including when the ID segment is a legacy (non-DR-2) spelling.
    // A provided metadata slug is accepted only when it canonicalizes to the
    // same DR-2 slug as the ID segment; it never overrides it.
    let nested_slug = payload
        .metadata
        .get("concept")
        .and_then(|v| v.get("slug"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let top_slug = payload
        .metadata
        .get("slug")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut provided_slug: Option<String> = None;
    for provided in [nested_slug, top_slug].into_iter().flatten() {
        let provided_canonical = canonicalize_legacy_slug_for_id_match(provided)?;
        if provided_canonical != slug_from_id_canonical {
            return None;
        }
        if let Some(existing) = &provided_slug {
            if existing != &provided_canonical {
                return None;
            }
        } else {
            provided_slug = Some(provided_canonical);
        }
    }
    let slug = slug_from_id_canonical;
    if !legacy_concept_slug_is_canonical(&slug) {
        return None;
    }
    Some((slug, version))
}

/// What one migration pass knows before it writes anything: which legacy ids
/// have a canonical successor, which row is the live target of each concept
/// slug / thesis family, and every id an edge may safely name afterwards.
#[derive(Debug, Default)]
struct LegacyTaxonomyMigrationPlan {
    canonical_by_legacy: BTreeMap<String, String>,
    concept_target: BTreeMap<String, String>,
    latest_concept_version: BTreeMap<String, u64>,
    latest_thesis_version: Option<u64>,
    thesis_target: Option<String>,
    /// IDs known to exist now (used to avoid rewriting refs to non-existent rows).
    known_existing_row_ids: BTreeSet<String>,
    /// Legacy IDs that must not be migrated because they collide on canonical target.
    conflicting_legacy_ids: BTreeSet<String>,
    conflicting_canonical_ids: BTreeSet<String>,
}

impl LegacyTaxonomyMigrationPlan {
    /// Resolve one declared edge target to the row that will exist after the
    /// migration: a row id keeps its (canonicalized) spelling, a concept slug
    /// resolves to the row that stays active, and anything else is dropped so
    /// a URL, path, or dangling reference can never abort the batch.
    fn resolve_edge_target(&self, raw: &str, canonical_id: &str) -> Option<String> {
        let target = raw.trim();
        if target.is_empty() {
            return None;
        }
        if let Some(canonical) = self.canonical_by_legacy.get(target) {
            // #624: do not rewrite to a canonical row that is not known to exist.
            if self.known_existing_row_ids.contains(canonical) || canonical == canonical_id {
                return Some(canonical.clone());
            }
            return None;
        }
        if self.known_existing_row_ids.contains(target) {
            return Some(target.to_string());
        }
        if let Some(canonical) = self.concept_target.get(target) {
            // #624: a slug resolves only to a row that will exist afterwards.
            if self.known_existing_row_ids.contains(canonical) || canonical == canonical_id {
                return Some(canonical.clone());
            }
        }
        None
    }
}

/// Classify a row as foreign/restricted/sovereign from its stored metadata.
///
/// #746 F0654 threat model (owner decision 2026-12-20): the classifier is
/// deliberately metadata-shaped and fail-closed. It treats any non-object
/// metadata (unparseable stored as `Value::Null`, array, scalar) as sovereign,
/// a case-insensitive `eligibility: "private"` marker, a foreign/mesh-import
/// `mesh.origin` (`has_foreign_mesh_origin`), and any non-wildcard `visible_to`
/// ACL (`rebac::is_restricted`) as foreign/restricted. The trust boundary is
/// the stored row metadata itself: this assumes markers written by ingest,
/// mesh import, and policy code are authoritative and not forged or stripped by
/// an attacker with store write access. It does not inspect free text or
/// infer privacy from content/user_id, and it does not protect against a
/// writer who omits every marker. Adding a new origin/privacy marker elsewhere
/// requires extending this classifier; the broad reference set
/// (`existing_reference_row_ids`) and all rewrite/edge-move paths inherit its
/// completeness. Non-metadata payload fields are informational only.
fn is_foreign_or_restricted_row(payload: &MemoryPayload) -> bool {
    let metadata = &payload.metadata;
    // A row whose metadata could not be parsed (stored as `Value::Null`) or is
    // otherwise not an object cannot prove it is safe to rewrite or link; fail
    // closed like the store's own provenance check.
    if !metadata.is_object() {
        return true;
    }
    crate::store::ladybug::has_foreign_mesh_origin(metadata)
        || metadata
            .get("eligibility")
            .and_then(Value::as_str)
            .is_some_and(|value| value.eq_ignore_ascii_case("private"))
        || crate::rebac::is_restricted(metadata)
}

/// Row payloads known to this migration pass, updated after every successful
/// (or dry-run staged) batch. Seeded from the pre-run listing so CAS heads for
/// inbound edge sources are built from the current row state instead of the
/// stale snapshot, independent of processing order.
type MigrationRowState = BTreeMap<String, Option<MemoryPayload>>;

fn migration_source_head(
    target_id: &str,
    source_id: &str,
    row_state: &MigrationRowState,
    now_ts: i64,
) -> Result<ExpectedHead, String> {
    match row_state
        .get(source_id)
        .and_then(|payload| payload.as_ref())
    {
        Some(source_payload) => {
            if is_foreign_or_restricted_row(source_payload) {
                return Err(format!(
                    "conflict {target_id}: sovereign source {source_id} is foreign/restricted; refusing inbound edge move"
                ));
            }
            // A retired stored row is guarded by its stored-content
            // fingerprint: `commit_action_batch` compares inactive rows against
            // `fingerprint_stored_row`, never the absent sentinel. Using the
            // live fingerprint here would hash `ABSENT_FINGERPRINT` and every
            // later migration citing this source would conflict.
            let expected_fingerprint = if is_active_payload(source_payload, now_ts) {
                crate::rdf::scenario::fingerprint_live_row(Some(source_payload), now_ts)
            } else {
                crate::rdf::scenario::fingerprint_stored_row(source_payload)
            };
            Ok(ExpectedHead::RowFingerprint {
                row_id: source_id.to_string(),
                expected_fingerprint,
            })
        }
        None => Ok(ExpectedHead::RowFingerprint {
            row_id: source_id.to_string(),
            expected_fingerprint: crate::rdf::scenario::fingerprint_live_row(None, now_ts),
        }),
    }
}

fn build_migration_expected_heads(
    legacy_id: &str,
    legacy_fp: u64,
    canonical_head: ExpectedHead,
    edge_deltas: &[EdgeDelta],
    covered_row_ids: &[&str],
    row_state: &MigrationRowState,
    now_ts: i64,
) -> Result<Vec<ExpectedHead>, String> {
    let mut expected_heads = vec![
        ExpectedHead::RowFingerprint {
            row_id: legacy_id.to_string(),
            expected_fingerprint: legacy_fp,
        },
        canonical_head,
    ];
    push_source_cas_heads(
        &mut expected_heads,
        edge_deltas,
        legacy_id,
        covered_row_ids,
        row_state,
        now_ts,
    )?;
    push_target_presence_heads(&mut expected_heads, edge_deltas, covered_row_ids);
    Ok(expected_heads)
}

/// Append one CAS head per distinct inbound-edge source row not already
/// covered by a row head in this batch. Shared by both migration arms so their
/// coverage cannot drift apart.
fn push_source_cas_heads(
    expected_heads: &mut Vec<ExpectedHead>,
    edge_deltas: &[EdgeDelta],
    target_id: &str,
    covered_row_ids: &[&str],
    row_state: &MigrationRowState,
    now_ts: i64,
) -> Result<(), String> {
    let mut seen_sources: BTreeSet<String> = BTreeSet::new();
    for delta in edge_deltas {
        if !seen_sources.insert(delta.source.clone()) {
            continue;
        }
        if covered_row_ids.contains(&delta.source.as_str()) {
            continue;
        }
        expected_heads.push(migration_source_head(
            target_id,
            &delta.source,
            row_state,
            now_ts,
        )?);
    }
    Ok(())
}

/// Append one transactional presence head per distinct `EnsurePresent` target
/// not written by this batch, so a target deleted after plan time cannot let
/// the batch retire the legacy row while silently skipping the edge.
fn push_target_presence_heads(
    expected_heads: &mut Vec<ExpectedHead>,
    edge_deltas: &[EdgeDelta],
    covered_row_ids: &[&str],
) {
    let mut seen_targets: BTreeSet<String> = BTreeSet::new();
    for delta in edge_deltas {
        if !matches!(delta.op, EdgeMutationOp::EnsurePresent) {
            continue;
        }
        if covered_row_ids.contains(&delta.target.as_str()) {
            continue;
        }
        if seen_targets.insert(delta.target.clone()) {
            expected_heads.push(ExpectedHead::RowPresent {
                row_id: delta.target.clone(),
            });
        }
    }
}

fn edge_targets_exist(
    deltas: &[EdgeDelta],
    writes: &[StagedMemoryWrite],
    row_state: &MigrationRowState,
) -> Result<(), String> {
    let written: BTreeSet<&str> = writes.iter().map(|w| w.id.as_str()).collect();
    for delta in deltas {
        if !matches!(delta.op, EdgeMutationOp::EnsurePresent) {
            continue;
        }
        if written.contains(delta.target.as_str()) {
            continue;
        }
        match row_state.get(&delta.target) {
            Some(Some(_)) => {}
            Some(None) => {
                return Err(format!(
                    "conflict {}: edge target {} no longer exists at commit time (plan-time existence is not a commit guarantee)",
                    delta.source, delta.target
                ));
            }
            None => {
                return Err(format!(
                    "conflict {}: edge target {} is unknown at commit time (plan-time existence is not a commit guarantee)",
                    delta.source, delta.target
                ));
            }
        }
    }
    Ok(())
}

fn materialize_staged_write_payload(
    write: &StagedMemoryWrite,
    ontology: &crate::rdf::OntologyIndex,
    now_ts: i64,
) -> MemoryPayload {
    let mut payload = write.payload.clone();
    if let Some(topology) = payload.metadata.get_mut("topology") {
        crate::rdf::canonicalize_topology(topology, ontology);
    }
    if payload.metadata.is_object() {
        crate::domain::materialize_facets_bitemporal(
            &payload.memory_type,
            &mut payload.metadata,
            now_ts,
        );
    }
    payload
}

fn apply_staged_writes_to_row_state(
    row_state: &mut MigrationRowState,
    writes: &[StagedMemoryWrite],
    ontology: &crate::rdf::OntologyIndex,
    now_ts: i64,
) {
    for write in writes {
        let payload = materialize_staged_write_payload(write, ontology, now_ts);
        row_state.insert(write.id.clone(), Some(payload));
    }
}

/// Store operations used by the legacy taxonomy migration. Production goes
/// through [`LadybugStore`] via this blanket impl; tests wrap a real store to
/// inject faults at exact call sites (#746 F0438).
#[async_trait::async_trait]
trait TaxonomyMigrationStore {
    /// Named distinctly from `VectorStore::list` so the blanket impl on
    /// `LadybugStore` does not make ordinary `.list()` calls ambiguous.
    async fn list_for_migration(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>>;
    async fn get_for_migration(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>>;
    async fn list_edges_for_migration(
        &self,
        namespace: &str,
    ) -> anyhow::Result<Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)>>;
    fn get_ontology_for_migration(&self, namespace: &str) -> crate::rdf::OntologyIndex;
    fn configured_dimensions_for_migration(&self) -> usize;
    async fn commit_action_batch_for_migration(
        &self,
        namespace: &str,
        batch: ActionWriteSet,
    ) -> std::result::Result<(), ActionError>;
}

#[async_trait::async_trait]
impl TaxonomyMigrationStore for LadybugStore {
    async fn list_for_migration(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        VectorStore::list(self, namespace, user_id, memory_type).await
    }

    async fn get_for_migration(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        VectorStore::get(self, namespace, id).await
    }

    async fn list_edges_for_migration(
        &self,
        namespace: &str,
    ) -> anyhow::Result<Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)>> {
        VectorStore::list_edges(self, namespace).await
    }

    fn get_ontology_for_migration(&self, namespace: &str) -> crate::rdf::OntologyIndex {
        LadybugStore::get_ontology(self, namespace)
    }

    fn configured_dimensions_for_migration(&self) -> usize {
        LadybugStore::configured_dimensions(self)
    }

    async fn commit_action_batch_for_migration(
        &self,
        namespace: &str,
        batch: ActionWriteSet,
    ) -> std::result::Result<(), ActionError> {
        LadybugStore::commit_action_batch(self, namespace, batch).await
    }
}

async fn refresh_row_state_from_commit<S: TaxonomyMigrationStore + ?Sized>(
    store: &S,
    namespace: &str,
    row_state: &mut MigrationRowState,
    writes: &[StagedMemoryWrite],
    ontology: &crate::rdf::OntologyIndex,
    now_ts: i64,
) {
    for write in writes {
        match store.get_for_migration(namespace, &write.id).await {
            Ok(Some((_, payload))) => {
                row_state.insert(write.id.clone(), Some(payload));
            }
            Ok(None) => {
                row_state.insert(write.id.clone(), None);
            }
            Err(_) => {
                // The commit succeeded; keep the tracked state aligned with the
                // materialized payload that was persisted.
                let payload = materialize_staged_write_payload(write, ontology, now_ts);
                row_state.insert(write.id.clone(), Some(payload));
            }
        }
    }
}

fn build_canonical_payload(
    legacy_id: &str,
    legacy_payload: &MemoryPayload,
    row_version: u64,
    canonical_id: &str,
    latest: Option<(u64, &str)>,
    plan: &LegacyTaxonomyMigrationPlan,
    now_ts: i64,
) -> Result<MemoryPayload, String> {
    let mut canonical_payload = legacy_payload.clone();
    if !canonical_payload.metadata.is_object() {
        canonical_payload.metadata = json!({});
    }
    let Some(meta) = canonical_payload.metadata.as_object_mut() else {
        return Err(format!("metadata for {legacy_id} is not an object"));
    };
    meta.insert("migrated_from_legacy_id".to_string(), json!(legacy_id));
    meta.insert(
        format!("{}_version", legacy_payload.memory_type),
        json!(row_version),
    );
    // #657 P2-6: canonical payload must carry the minted DR-2 slug, not a
    // raw/unchecked legacy spelling. Re-parse at execute time so a failure is
    // reported with the row id instead of silently writing an unchained slug.
    if legacy_payload.memory_type == "concept" {
        let (slug, _) = parse_legacy_concept_version_and_slug(legacy_id, legacy_payload)
            .ok_or_else(|| {
                format!(
                    "cannot parse concept slug/version for legacy row {legacy_id} (slug must be canonical kebab and metadata must not disagree)"
                )
            })?;
        meta.insert("slug".to_string(), json!(slug.clone()));
        if let Some(concept) = meta.get_mut("concept").and_then(|v| v.as_object_mut()) {
            concept.insert("slug".to_string(), json!(slug));
        }
    }
    // Rewrite supersedes pointer only when target canonical is known existing now.
    if let Some(target) = meta
        .get("superseded_by")
        .and_then(|v| v.as_str())
        .and_then(|s| plan.canonical_by_legacy.get(s))
        .filter(|canonical| {
            plan.known_existing_row_ids.contains(*canonical) || *canonical == canonical_id
        })
        .cloned()
    {
        meta.insert("superseded_by".to_string(), json!(target));
    }
    if let Some((latest, target)) = latest {
        if row_version < latest
            && (plan.known_existing_row_ids.contains(target) || target == canonical_id)
        {
            meta.insert("superseded_by".to_string(), json!(target));
            meta.insert("valid_to".to_string(), json!(now_ts));
        }
    }
    Ok(canonical_payload)
}

/// Record one legacy row's share of the migration plan.
///
/// Active legacy rows are the only ones that actually create a canonical row,
/// so only they compete for a canonical target and advertise it as existing.
/// Inactive rows are deferred: their canonical may be created by an active
/// sibling visited later in the inventory, so deciding them during the same
/// pass would make the result depend on `store.list` order.
/// (#695 N5: single helper used by thesis + concept planner arms.)
fn note_legacy_mapping(
    plan: &mut LegacyTaxonomyMigrationPlan,
    canonical_to_legacy: &mut BTreeMap<String, BTreeSet<String>>,
    pending_inactive: &mut Vec<(String, String)>,
    legacy_id: &str,
    canonical: &str,
    active: bool,
) {
    if !active {
        pending_inactive.push((legacy_id.to_string(), canonical.to_string()));
        return;
    }
    if canonical != legacy_id {
        canonical_to_legacy
            .entry(canonical.to_string())
            .or_default()
            .insert(legacy_id.to_string());
    }
    plan.canonical_by_legacy
        .insert(legacy_id.to_string(), canonical.to_string());
    plan.known_existing_row_ids.insert(canonical.to_string());
}

fn plan_legacy_taxonomy_migration(
    rows: &[SearchResult],
    namespace: &str,
    now_ts: i64,
) -> LegacyTaxonomyMigrationPlan {
    use crate::domain::is_legacy_taxonomy_row_id;

    // #632 P2-3: existing real (non-legacy) rows that a reference may point
    // at. This set is intentionally broad: a fact or other non-taxonomy row is
    // a legitimate edge/metadata target even though it owns no canonical id.
    let existing_reference_row_ids: BTreeSet<String> = rows
        .iter()
        .filter(|row| {
            !is_foreign_or_restricted_row(&row.payload)
                && !(crate::domain::is_legacy_taxonomy_row_id(&row.id)
                    || (row.payload.memory_type == "thesis"
                        && is_pre_namespace_thesis_row_id(&row.id)))
        })
        .map(|row| row.id.clone())
        .collect();
    // #672 NF-2: the stricter set identifies real taxonomy owners. Only a live
    // thesis/concept row may own a canonical id or survive the conflict pass;
    // an inactive or wrong-type row must not be treated as migratable.
    let existing_real_row_ids: BTreeSet<String> = rows
        .iter()
        .filter(|row| {
            (row.payload.memory_type == "thesis" || row.payload.memory_type == "concept")
                && is_active_payload(&row.payload, now_ts)
                && existing_reference_row_ids.contains(&row.id)
        })
        .map(|row| row.id.clone())
        .collect();
    let mut plan = LegacyTaxonomyMigrationPlan {
        // #617/#624/P2-4: exclude foreign/restricted rows and legacy tilde IDs;
        // every other existing row is a valid reference target. Canonical
        // targets / non-legacy IDs are added as discovered.
        known_existing_row_ids: existing_reference_row_ids,
        ..Default::default()
    };
    // (version, post-migration row id) per family, active rows only: a retired
    // version must never become the target that retires a live one.
    let mut concept_candidates: BTreeMap<String, Vec<(u64, String)>> = BTreeMap::new();
    let mut thesis_candidates: Vec<(u64, String)> = Vec::new();
    let mut canonical_to_legacy: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Inactive legacy rows whose canonical may only be created by a sibling
    // later in the inventory; resolved after every active sibling is known.
    let mut pending_inactive_legacy: Vec<(String, String)> = Vec::new();

    for row in rows {
        // #617/P2-10/P2-12: sovereign rows are never planned for migration.
        if is_foreign_or_restricted_row(&row.payload) {
            continue;
        }
        let active = is_active_payload(&row.payload, now_ts);
        match row.payload.memory_type.as_str() {
            "thesis" => {
                let legacy =
                    is_legacy_taxonomy_row_id(&row.id) || is_pre_namespace_thesis_row_id(&row.id);
                if legacy {
                    let Some(version) = parse_legacy_thesis_version(&row.id) else {
                        continue;
                    };
                    let canonical = thesis_row_id(namespace, version);
                    note_legacy_mapping(
                        &mut plan,
                        &mut canonical_to_legacy,
                        &mut pending_inactive_legacy,
                        &row.id,
                        &canonical,
                        active,
                    );
                    if active {
                        thesis_candidates.push((version, canonical));
                    }
                } else if active {
                    let version = row
                        .payload
                        .metadata
                        .get("thesis_version")
                        .and_then(|v| v.as_u64())
                        .filter(|v| *v > 0)
                        .unwrap_or(0);
                    if version == 0 {
                        continue;
                    }
                    thesis_candidates.push((version, row.id.clone()));
                }
            }
            "concept" => {
                if is_legacy_taxonomy_row_id(&row.id) {
                    let Some((slug, version)) =
                        parse_legacy_concept_version_and_slug(&row.id, &row.payload)
                    else {
                        continue;
                    };
                    let canonical = concept_row_id(namespace, &slug, version);
                    note_legacy_mapping(
                        &mut plan,
                        &mut canonical_to_legacy,
                        &mut pending_inactive_legacy,
                        &row.id,
                        &canonical,
                        active,
                    );
                    if active {
                        concept_candidates
                            .entry(slug)
                            .or_default()
                            .push((version, canonical));
                    }
                } else if active {
                    if let Some(spec) = ConceptSpec::from_payload(&row.payload) {
                        let version = row
                            .payload
                            .metadata
                            .get("concept_version")
                            .and_then(|v| v.as_u64())
                            .filter(|v| *v > 0)
                            .unwrap_or(0);
                        if version == 0 {
                            continue;
                        }
                        concept_candidates
                            .entry(spec.slug)
                            .or_default()
                            .push((version, row.id.clone()));
                    }
                }
            }
            _ => {}
        }
    }

    // Active legacy rows competing for one canonical target are conflicts:
    // an inactive duplicate does not create the target, so it must not deny
    // the active sibling's migration.
    for (canonical, legacy_ids) in &canonical_to_legacy {
        if legacy_ids.len() > 1 {
            plan.conflicting_canonical_ids.insert(canonical.clone());
            for id in legacy_ids {
                plan.conflicting_legacy_ids.insert(id.clone());
                plan.canonical_by_legacy.remove(id);
            }
        }
    }

    // #632 P2-3 / #657 NF-1: a conflicted canonical is never migrated, so it
    // must not win the latest-version race nor count as an existing edge/ref
    // target. A real (non-legacy) canonical row that already exists is not
    // "created by migration" and must remain eligible as a target.
    if !plan.conflicting_canonical_ids.is_empty() {
        for candidates in concept_candidates.values_mut() {
            candidates.retain(|(_, id)| {
                !(plan.conflicting_canonical_ids.contains(id)
                    && !existing_real_row_ids.contains(id))
            });
        }
        thesis_candidates.retain(|(_, id)| {
            !(plan.conflicting_canonical_ids.contains(id) && !existing_real_row_ids.contains(id))
        });
        for canonical in &plan.conflicting_canonical_ids {
            if !existing_real_row_ids.contains(canonical) {
                plan.known_existing_row_ids.remove(canonical);
            }
        }
    }

    // Inactive legacy rows only map onto a canonical that exists after this
    // plan: one created by an active sibling (in any inventory order) or a real
    // row. A conflicted canonical is ambiguous only while no real row owns it;
    // once one does, it is that row (the prune above kept it known-existing),
    // so an inactive sibling maps onto it exactly as when no conflict exists.
    for (legacy_id, canonical) in pending_inactive_legacy {
        // Inactive legacy rows are never inserted into `canonical_to_legacy`,
        // so they cannot appear in `conflicting_legacy_ids` (only active
        // duplicates do). The only ambiguity: a conflicted canonical with no
        // real row owner.
        if plan.conflicting_canonical_ids.contains(&canonical)
            && !plan.known_existing_row_ids.contains(&canonical)
        {
            continue;
        }
        if plan.known_existing_row_ids.contains(&canonical) {
            plan.canonical_by_legacy.insert(legacy_id, canonical);
        }
    }

    for (slug, mut candidates) in concept_candidates {
        candidates.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        if let Some((version, id)) = candidates.pop() {
            plan.latest_concept_version.insert(slug.clone(), version);
            plan.concept_target.insert(slug, id);
        }
    }
    thesis_candidates.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    if let Some((version, id)) = thesis_candidates.pop() {
        plan.latest_thesis_version = Some(version);
        plan.thesis_target = Some(id);
    }
    plan
}

/// Metadata link fields are arrays, except `supersedes`, which thesis rows
/// stored as a bare string.
fn metadata_target_strings(value: &Value) -> Vec<&str> {
    match value {
        Value::String(s) => vec![s.as_str()],
        Value::Array(items) => items.iter().filter_map(|item| item.as_str()).collect(),
        _ => Vec::new(),
    }
}

/// Canonical metadata reference keys whose string values are row IDs/refs.
/// Unified source of truth (P2-3/P3-9) for edge extraction and metadata rewrite.
/// A top-level `ref` is deliberately absent (#746 F0614): `ref` names
/// provenance inside `source` objects (a connector pointer URI, certificate
/// id, owner name) and no reader treats a top-level `ref` as a row id, so
/// rewriting it would corrupt non-row references. Object-shaped row refs still
/// use `ref` through [`OBJECT_REF_POINTER_KEYS`] below, beside `memory_id`/`id`.
const METADATA_REF_FIELDS: &[&str] = &[
    "governs",
    "depends_on",
    "relates_to",
    "related_to",
    "contains",
    "bi_directional_anchors",
    "extracted_from",
    "supersedes",
    "evidence_refs",
];

const CONCEPT_METADATA_REF_FIELDS: &[&str] = &[
    "broader",
    "related_concepts",
    "related",
    "evidence_refs",
    "governs",
    "depends_on",
    "relates_to",
    "contains",
    "bi_directional_anchors",
    "extracted_from",
    "supersedes",
];

fn relation_for_metadata_ref_key(key: &str) -> &'static str {
    match key {
        "governs" => "GOVERNS",
        "depends_on" => "DEPENDS_ON",
        "extracted_from" => "EXTRACTED_FROM",
        // No SUPERSEDES/CONTAINS/BI_DIRECTIONAL_ANCHORS relationship table; keep
        // pointer in metadata and mirror as a generic link where resolvable.
        _ => "RELATES_TO",
    }
}

/// Outgoing edges the canonical successor should carry. Only targets that
/// resolve to a row that exists after this migration are emitted.
fn legacy_edge_deltas(
    payload: &MemoryPayload,
    canonical_id: &str,
    plan: &LegacyTaxonomyMigrationPlan,
) -> Vec<EdgeDelta> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut push = |raw: &str, relation: &str| {
        let Some(target) = plan.resolve_edge_target(raw, canonical_id) else {
            return;
        };
        if target == canonical_id || !seen.insert((relation.to_string(), target.clone())) {
            return;
        }
        out.push(EdgeDelta {
            source: canonical_id.to_string(),
            relation: relation.to_string(),
            target,
            existed_before: false,
            op: EdgeMutationOp::EnsurePresent,
        });
    };
    for key in METADATA_REF_FIELDS {
        let Some(value) = payload.metadata.get(*key) else {
            continue;
        };
        for target in metadata_target_strings(value) {
            push(target, relation_for_metadata_ref_key(key));
        }
    }
    if payload.memory_type == "concept" {
        if let Some(concept_meta) = payload.metadata.get("concept") {
            for key in CONCEPT_METADATA_REF_FIELDS {
                let Some(value) = concept_meta.get(*key) else {
                    continue;
                };
                for target in metadata_target_strings(value) {
                    push(target, relation_for_metadata_ref_key(key));
                }
            }
        }
    }
    out
}

/// Edges other rows already hold into a legacy id are moved with it. The
/// legacy row is retired, so an incoming link left on the tilde spelling would
/// point at history. Edge mutations are not bound to the row being written, so
/// the remove/re-add pair rides in the legacy row's migration batch.
/// #617: source rows that are foreign/restricted/sovereign are never rewritten;
/// skipped sovereign/conflicting legacy rows are also left untouched.
fn incoming_edge_deltas(
    legacy_id: &str,
    canonical_id: &str,
    incoming: &[(String, String)],
    plan: &LegacyTaxonomyMigrationPlan,
    row_by_id: &BTreeMap<String, &SearchResult>,
    now_ts: i64,
    seen: &mut BTreeSet<(String, String, String)>,
) -> Vec<EdgeDelta> {
    use crate::domain::is_legacy_taxonomy_row_id;

    let mut out = Vec::new();
    for (source, relation) in incoming {
        if source == legacy_id {
            continue;
        }
        let source_row = row_by_id.get(source);
        // Do not rewrite edges owned by a foreign/restricted source row.
        if let Some(src_row) = source_row {
            if is_foreign_or_restricted_row(&src_row.payload) {
                continue;
            }
        }
        // Do not synthesize edges for a source that is a skipped/conflicting
        // sovereign legacy row (not in migration map / not actually migrated).
        if plan.conflicting_legacy_ids.contains(source) {
            continue;
        }
        // #632 P2-2: an edge owned by a legacy row this pass skips (inactive /
        // unmapped) is history and must stay on the legacy spelling. Check the
        // source row directly: `canonical_source` falls back to `source`, so a
        // comparison against it can never detect "not scheduled".
        let source_is_legacy = is_legacy_taxonomy_row_id(source)
            || is_pre_namespace_thesis_row_id(source)
            || source_row
                .map(|r| {
                    (r.payload.memory_type == "thesis" || r.payload.memory_type == "concept")
                        && (is_legacy_taxonomy_row_id(&r.id)
                            || (r.payload.memory_type == "thesis"
                                && is_pre_namespace_thesis_row_id(&r.id)))
                })
                .unwrap_or(false);
        if source_is_legacy {
            let scheduled = plan.canonical_by_legacy.contains_key(source);
            let active = source_row
                .map(|r| is_active_payload(&r.payload, now_ts))
                .unwrap_or(false);
            if !scheduled || !active {
                continue;
            }
        }
        let canonical_source = plan
            .canonical_by_legacy
            .get(source)
            .cloned()
            .unwrap_or_else(|| source.clone());
        if !seen.insert((source.clone(), relation.clone(), legacy_id.to_string())) {
            continue;
        }
        out.push(EdgeDelta {
            source: source.clone(),
            relation: relation.clone(),
            target: legacy_id.to_string(),
            existed_before: true,
            op: EdgeMutationOp::Remove,
        });
        if canonical_source != canonical_id {
            let canonical_key = (
                canonical_source.clone(),
                relation.clone(),
                canonical_id.to_string(),
            );
            if seen.insert(canonical_key) {
                out.push(EdgeDelta {
                    source: canonical_source,
                    relation: relation.clone(),
                    target: canonical_id.to_string(),
                    existed_before: false,
                    op: EdgeMutationOp::EnsurePresent,
                });
            }
        }
    }
    out
}

fn record_legacy_skip(
    report: &mut LegacyTaxonomyMigrationReport,
    id: &str,
    reason: &str,
    sovereign: bool,
) {
    report.skipped += 1;
    if sovereign {
        report.sovereign_skipped += 1;
    }
    report.push_detail(format!("skip {id}: {reason}"));
}

/// Pointer keys used by object-shaped metadata references (`{"memory_id": ...}`,
/// `{"target": ...}`): their string values are row refs and must be rewritten too.
///
/// #746 F0615 (owner decision 2026-12-20): keeping the widened `ref` pointer
/// key is safe because the rewrite is value-gated, not key-gated. A pointer
/// value changes only when its string is an exact key in `canonical_by_legacy`
/// (a legacy row id with a known canonical mapping); colliding non-row `ref`
/// values (URIs, fragments, slugs, unrelated labels) are left untouched. The
/// key set is additionally only traversed inside known reference fields
/// (`METADATA_REF_FIELDS` / `CONCEPT_METADATA_REF_FIELDS`), and the existing
/// contract test `migrate_legacy_taxonomy_row_ids_rewrites_ref_key_and_object_refs`
/// pins `ref` as an object pointer key.
const OBJECT_REF_POINTER_KEYS: &[&str] =
    &["memory_id", "id", "ref", "target", "target_id", "anchor"];

/// Rewrite one metadata reference value. Value-gated: only a string exactly
/// equal to a mapped legacy row id changes, so non-row `ref` collisions are
/// never mis-rewritten (#746 F0615); arrays and known object pointer keys
/// recurse.
fn rewrite_ref_value(value: &mut Value, canonical_by_legacy: &BTreeMap<String, String>) -> bool {
    match value {
        Value::String(s) => {
            if let Some(canonical) = canonical_by_legacy.get(s.as_str()) {
                *s = canonical.clone();
                true
            } else {
                false
            }
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                if rewrite_ref_value(item, canonical_by_legacy) {
                    changed = true;
                }
            }
            changed
        }
        // #632 P2-4: object-shaped refs point at rows through known pointer keys;
        // rewrite those, leaving unknown keys untouched.
        Value::Object(obj) => {
            let mut changed = false;
            for key in OBJECT_REF_POINTER_KEYS {
                if let Some(v) = obj.get_mut(*key) {
                    if rewrite_ref_value(v, canonical_by_legacy) {
                        changed = true;
                    }
                }
            }
            changed
        }
        _ => false,
    }
}

fn rewrite_object_ref_keys(
    map: &mut serde_json::Map<String, Value>,
    keys: &[&str],
    canonical_by_legacy: &BTreeMap<String, String>,
) -> bool {
    let mut changed = false;
    for key in keys {
        if let Some(v) = map.get_mut(*key) {
            if rewrite_ref_value(v, canonical_by_legacy) {
                changed = true;
            }
        }
    }
    changed
}

fn rewrite_legacy_refs_in_metadata(
    payload: &mut MemoryPayload,
    canonical_by_legacy: &BTreeMap<String, String>,
) -> bool {
    let Some(metadata) = payload.metadata.as_object_mut() else {
        return false;
    };
    let mut changed = rewrite_object_ref_keys(metadata, METADATA_REF_FIELDS, canonical_by_legacy);
    if let Some(concept) = metadata.get_mut("concept").and_then(|v| v.as_object_mut()) {
        if rewrite_object_ref_keys(concept, CONCEPT_METADATA_REF_FIELDS, canonical_by_legacy) {
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod migration_commit_hook {
    use std::sync::{Condvar, Mutex, OnceLock};

    struct State {
        armed: bool,
        arrived: bool,
        released: bool,
        namespace: String,
        row_id: String,
    }

    fn slot() -> &'static (Mutex<State>, Condvar) {
        static SLOT: OnceLock<(Mutex<State>, Condvar)> = OnceLock::new();
        SLOT.get_or_init(|| {
            (
                Mutex::new(State {
                    armed: false,
                    arrived: false,
                    released: false,
                    namespace: String::new(),
                    row_id: String::new(),
                }),
                Condvar::new(),
            )
        })
    }

    fn reread_slot() -> &'static (Mutex<State>, Condvar) {
        static SLOT: OnceLock<(Mutex<State>, Condvar)> = OnceLock::new();
        SLOT.get_or_init(|| {
            (
                Mutex::new(State {
                    armed: false,
                    arrived: false,
                    released: false,
                    namespace: String::new(),
                    row_id: String::new(),
                }),
                Condvar::new(),
            )
        })
    }

    /// Arm the pre-commit pause for one legacy row id until dropped.
    pub struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            let (lock, ready) = slot();
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.armed = false;
            state.released = true;
            ready.notify_all();
        }
    }

    pub struct RereadGuard;

    impl Drop for RereadGuard {
        fn drop(&mut self) {
            let (lock, ready) = reread_slot();
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.armed = false;
            state.released = true;
            ready.notify_all();
        }
    }

    pub fn arm(namespace: &str, row_id: &str) -> Guard {
        let (lock, _ready) = slot();
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.armed = true;
        state.arrived = false;
        state.released = false;
        state.namespace = namespace.to_string();
        state.row_id = row_id.to_string();
        Guard
    }

    pub fn arm_reread(namespace: &str, row_id: &str) -> RereadGuard {
        let (lock, _ready) = reread_slot();
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.armed = true;
        state.arrived = false;
        state.released = false;
        state.namespace = namespace.to_string();
        state.row_id = row_id.to_string();
        RereadGuard
    }

    pub fn pause_if_armed(namespace: &str, row_id: &str) {
        let (lock, ready) = slot();
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !state.armed || state.namespace != namespace || state.row_id != row_id {
            return;
        }
        state.arrived = true;
        ready.notify_all();
        while !state.released {
            state = ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn pause_before_reread_if_armed(namespace: &str, row_id: &str) {
        let (lock, ready) = reread_slot();
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !state.armed || state.namespace != namespace || state.row_id != row_id {
            return;
        }
        state.arrived = true;
        ready.notify_all();
        while !state.released {
            state = ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn wait_until_arrived() {
        wait_until_arrived_slot(slot());
    }

    pub fn wait_until_reread_arrived() {
        wait_until_arrived_slot(reread_slot());
    }

    fn wait_until_arrived_slot(slot: &'static (Mutex<State>, Condvar)) {
        let (lock, ready) = slot;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !state.arrived {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "the migration commit hook was never reached"
            );
            let (next, _timeout) = ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }
}

/// Migrate legacy tilde-escaped taxonomy thesis/concept row IDs to DR-2-safe
/// canonical IDs (issue #468).
///
/// Inventory is by namespace + memory type (`thesis`/`concept`), not by ID
/// prefix scan alone. Each active legacy row is migrated transactionally with
/// CAS/fingerprint checks: the canonical successor is written and the legacy row
/// is retired atomically with `superseded_by`/`valid_to` preserved as history.
/// Legacy rows are never deleted; inactive legacy rows remain readable and are
/// reported as skipped. Idempotent: reruns skip already-migrated/inactive rows.
/// The incoming-edge census is a pre-run snapshot; expected-head CAS on moved
/// edges revalidates the touched source row's current fingerprint (including
/// rows migrated or created earlier in the same run), not whether a graph edge
/// still exists at commit time. EnsurePresent targets are also fail-closed at
/// commit time when a planned target is no longer known to exist: the plan-time
/// row-state check is backed by a transactional `ExpectedHead::RowPresent` head
/// inside the batch commit so a concurrent target deletion cannot retire the
/// legacy row while silently skipping the edge.
///
/// #746 F0618 contract (owner decision 2026-12-20): the public error surface
/// stays `Result<LegacyTaxonomyMigrationReport, String>` (callers/daemon/server
/// keep the flattened String API). Store errors retain their full anyhow cause
/// chain as text by formatting with `{e:#}`, both in the returned error and in
/// every report conflict/fail detail; callers must not expect a typed error or
/// a machine-readable `source()`.
pub async fn migrate_legacy_taxonomy_row_ids(
    store: &LadybugStore,
    namespace: &str,
    dry_run: bool,
) -> Result<LegacyTaxonomyMigrationReport, String> {
    migrate_legacy_taxonomy_row_ids_with_store(store, namespace, dry_run).await
}

async fn migrate_legacy_taxonomy_row_ids_with_store<S: TaxonomyMigrationStore + ?Sized>(
    store: &S,
    namespace: &str,
    dry_run: bool,
) -> Result<LegacyTaxonomyMigrationReport, String> {
    use crate::domain::is_legacy_taxonomy_row_id;
    use crate::rdf::scenario::fingerprint_live_row;

    // F0457: fail-closed dialects are intentional and distinct: abort (return
    // Err) only before any write when required census/input cannot be read;
    // after work begins, record per-item conflicts/failures in the report and
    // continue so callers see a complete accounting.
    let mut report = LegacyTaxonomyMigrationReport {
        namespace: namespace.to_string(),
        ..Default::default()
    };

    let rows = store
        .list_for_migration(namespace, None, None)
        .await
        .map_err(|e| format!("list rows failed: {e:#}"))?;
    let now_ts = chrono::Utc::now().timestamp();
    let plan = plan_legacy_taxonomy_migration(&rows, namespace, now_ts);

    // #617/P2-4: source payloads consulted for sovereignty/restriction and to
    // avoid synthesizing edges to skipped sovereign tilde IDs.
    let row_by_id: BTreeMap<String, &SearchResult> =
        rows.iter().map(|r| (r.id.clone(), r)).collect();
    // Only an active legacy row that is about to be retired can move an
    // incoming edge. With none, skipping the read keeps a dry run (or a
    // no-op namespace) from aborting on an unrelated edge-table failure
    // (#746 P3-13); a namespace with work still fails closed.
    let incoming_edges: BTreeMap<String, Vec<(String, String)>> =
        if plan.canonical_by_legacy.is_empty() {
            BTreeMap::new()
        } else {
            let mut map: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
            // Fail closed: retiring legacy rows without moving their incoming
            // edges silently orphans every graft the migration promised. A
            // store read failure aborts before anything is written.
            // P2-11 correction: this census is a pre-run snapshot, not commit-time
            // graph state. The expected-head CAS on a moved edge revalidates the
            // source row's fingerprint, not whether the edge still exists. Plan-time
            // existence is never a commit-time guarantee for graph edges, so
            // EnsurePresent deltas are fail-closed when a target is missing from
            // the tracked row state at commit time. Reruns skip already-retired
            // legacy rows because they are inactive.
            let edges = store
                .list_edges_for_migration(namespace)
                .await
                .map_err(|e| format!("list_edges failed: {e:#}"))?;
            for (source, relation, target, _) in edges {
                map.entry(target).or_default().push((source, relation));
            }
            map
        };

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut migrated_legacy_ids: BTreeSet<String> = BTreeSet::new();
    let mut row_state: MigrationRowState = rows
        .iter()
        .map(|row| (row.id.clone(), Some(row.payload.clone())))
        .collect();
    let ontology = store.get_ontology_for_migration(namespace);
    for row in &rows {
        if row.payload.memory_type != "thesis" && row.payload.memory_type != "concept" {
            continue;
        }
        let id = row.id.clone();
        let payload = row.payload.clone();
        if !seen.insert(id.clone()) {
            continue;
        }
        report.scanned += 1;

        // Private/restricted rows are sovereign: never rewrite without proving authority.
        if is_foreign_or_restricted_row(&payload) {
            record_legacy_skip(
                &mut report,
                &id,
                "foreign/restricted sovereign row — not auto-migrated",
                true,
            );
            continue;
        }

        let is_legacy_row = is_legacy_taxonomy_row_id(&id)
            || (payload.memory_type == "thesis" && is_pre_namespace_thesis_row_id(&id));
        if !is_legacy_row {
            report.skipped += 1;
            report.push_detail(format!("skip {id}: not a legacy taxonomy id"));
            continue;
        }

        let is_active = is_active_payload(&payload, now_ts);
        if !is_active {
            report.skipped += 1;
            report.push_detail(format!(
                "skip {id}: legacy row is inactive (retained/readable)"
            ));
            continue;
        }

        let (canonical_id, row_version, latest_version, latest_target) = match payload
            .memory_type
            .as_str()
        {
            "thesis" => {
                let Some(version) = parse_legacy_thesis_version(&id) else {
                    report.record_fail(format!("fail {id}: cannot parse thesis version"));
                    continue;
                };
                (
                    thesis_row_id(namespace, version),
                    version,
                    plan.latest_thesis_version,
                    plan.thesis_target.clone(),
                )
            }
            "concept" => {
                let Some((slug, version)) = parse_legacy_concept_version_and_slug(&id, &payload)
                else {
                    report.record_fail(format!("fail {id}: cannot parse concept slug/version (slug must be canonical kebab and metadata must not disagree)"));
                    continue;
                };
                (
                    concept_row_id(namespace, &slug, version),
                    version,
                    plan.latest_concept_version.get(&slug).copied(),
                    plan.concept_target.get(&slug).cloned(),
                )
            }
            other => {
                report.skipped += 1;
                report.push_detail(format!("skip {id}: unexpected memory_type {other}"));
                continue;
            }
        };

        if canonical_id == id {
            report.skipped += 1;
            report.push_detail(format!("skip {id}: canonical id already matches"));
            continue;
        }

        // #624/P2-5: duplicate legacy IDs competing for same canonical target are conflicts.
        if plan.conflicting_legacy_ids.contains(&id)
            || plan.conflicting_canonical_ids.contains(&canonical_id)
        {
            report.record_conflict(format!(
                "conflict {id}: duplicate legacy rows compete for canonical target {canonical_id}"
            ));
            continue;
        }

        if crate::domain::validate_id(&canonical_id).is_err() {
            report.record_fail(format!(
                "fail {id}: canonical id {canonical_id} is not DR-2 valid"
            ));
            continue;
        }

        let outgoing_deltas = legacy_edge_deltas(&payload, &canonical_id, &plan);
        let mut incoming_deltas = Vec::new();
        if let Some(incoming) = incoming_edges.get(&id) {
            let mut seen_edges: BTreeSet<(String, String, String)> = outgoing_deltas
                .iter()
                .map(|e| (e.source.clone(), e.relation.clone(), e.target.clone()))
                .collect();
            incoming_deltas = incoming_edge_deltas(
                &id,
                &canonical_id,
                incoming,
                &plan,
                &row_by_id,
                now_ts,
                &mut seen_edges,
            );
        }
        let mut edge_deltas = outgoing_deltas;
        edge_deltas.extend(incoming_deltas.iter().cloned());

        // Never create dual-active versions. If canonical already exists (active
        // or inactive), handle carefully.
        match store.get_for_migration(namespace, &canonical_id).await {
            Ok(Some((_existing_vector, existing_payload))) => {
                if is_foreign_or_restricted_row(&existing_payload)
                    || (existing_payload.memory_type != "thesis"
                        && existing_payload.memory_type != "concept")
                    || existing_payload.memory_type != payload.memory_type
                {
                    report.record_conflict(format!(
                        "conflict {id}: canonical target {canonical_id} has incompatible type/ownership; refusing migration"
                    ));
                    continue;
                }
                let existing_active = is_active_payload(&existing_payload, now_ts);
                if existing_active {
                    let legacy_fp = fingerprint_live_row(Some(&payload), now_ts);
                    let existing_fp = fingerprint_live_row(Some(&existing_payload), now_ts);
                    let mut retired = payload.clone();
                    if !retired.metadata.is_object() {
                        retired.metadata = json!({});
                    }
                    if let Some(meta) = retired.metadata.as_object_mut() {
                        meta.insert("superseded_by".to_string(), json!(canonical_id.clone()));
                        meta.insert("valid_to".to_string(), json!(now_ts));
                        meta.insert(
                            "migrated_to_canonical_id".to_string(),
                            json!(canonical_id.clone()),
                        );
                    }
                    let vector = match store.get_for_migration(namespace, &id).await {
                        Ok(Some((v, _))) if !v.is_empty() => v,
                        // #672 P3-1: the retired legacy row keeps only its own
                        // vector; a dimension-compatible zero placeholder is
                        // honest history. Copying the live canonical embedding
                        // into a retired row would fabricate provenance.
                        Ok(Some((_, _))) => {
                            vec![0.0_f32; store.configured_dimensions_for_migration()]
                        }
                        Ok(None) => {
                            report.record_conflict(format!(
                                "conflict {id}: legacy row missing before retire"
                            ));
                            continue;
                        }
                        Err(e) => {
                            report.record_fail(format!(
                                "fail {id}: get legacy for vector failed: {e:#}"
                            ));
                            continue;
                        }
                    };
                    // Do not graft outgoing deltas onto the surviving canonical row;
                    // update the canonical row under CAS. Inbound edges from other
                    // records still move off the retired tilde id onto canonical.
                    // #657 P2-7/NF-3: edge-source rows touched by incoming deltas must
                    // be CAS-guarded too, including sources migrated or created
                    // earlier in this run (tracked current payload state, not the
                    // pre-run snapshot).
                    let expected_heads = match build_migration_expected_heads(
                        &id,
                        legacy_fp,
                        ExpectedHead::RowFingerprint {
                            row_id: canonical_id.clone(),
                            expected_fingerprint: existing_fp,
                        },
                        &incoming_deltas,
                        &[id.as_str(), canonical_id.as_str()],
                        &row_state,
                        now_ts,
                    ) {
                        Ok(heads) => heads,
                        Err(detail) => {
                            report.record_conflict(detail);
                            continue;
                        }
                    };
                    let writes = vec![StagedMemoryWrite {
                        id: id.clone(),
                        vector,
                        payload: retired,
                    }];
                    if let Err(detail) = edge_targets_exist(&incoming_deltas, &writes, &row_state) {
                        report.record_conflict(detail);
                        continue;
                    }
                    let batch = ActionWriteSet {
                        expected_heads,
                        writes: writes.clone(),
                        edge_deltas: incoming_deltas,
                    };
                    if dry_run {
                        apply_staged_writes_to_row_state(
                            &mut row_state,
                            &writes,
                            &ontology,
                            now_ts,
                        );
                        report.migrated += 1;
                        migrated_legacy_ids.insert(id.clone());
                        report.push_detail(format!("dry-run {id} -> {canonical_id} (would retire legacy; canonical already active)"));
                    } else {
                        #[cfg(test)]
                        migration_commit_hook::pause_if_armed(namespace, &id);
                        match store
                            .commit_action_batch_for_migration(namespace, batch)
                            .await
                        {
                            Ok(()) => {
                                refresh_row_state_from_commit(
                                    store,
                                    namespace,
                                    &mut row_state,
                                    &writes,
                                    &ontology,
                                    now_ts,
                                )
                                .await;
                                report.migrated += 1;
                                migrated_legacy_ids.insert(id.clone());
                                report.push_detail(format!("migrated {id} -> {canonical_id} (retired legacy; canonical already active)"));
                            }
                            Err(ActionError::ConflictWithNewerVersion { .. }) => {
                                report.record_conflict(format!("conflict {id}: CAS/conflict while retiring legacy against active canonical"));
                            }
                            Err(e) => {
                                report.record_fail(format!("fail {id}: {e:#}"));
                            }
                        }
                    }
                    continue;
                } else {
                    // Canonical target exists but is inactive; do not retire the
                    // family's only active legacy row or the namespace would lose it.
                    report.record_conflict(format!("conflict {id}: canonical target {canonical_id} exists but is inactive; refusing to retire active legacy row"));
                    continue;
                }
            }
            Ok(None) => {}
            Err(e) => {
                report.record_fail(format!(
                    "fail {id}: get canonical {canonical_id} failed: {e:#}"
                ));
                continue;
            }
        }

        // Re-read legacy row for consistent CAS so the retirement write targets
        // the exact payload/version we just inspected.
        #[cfg(test)]
        migration_commit_hook::pause_before_reread_if_armed(namespace, &id);
        let (legacy_vector, legacy_payload_now) =
            match store.get_for_migration(namespace, &id).await {
                Ok(Some(vp)) => vp,
                Ok(None) => {
                    report.record_conflict(format!(
                        "conflict {id}: legacy row disappeared before migration"
                    ));
                    continue;
                }
                Err(e) => {
                    report.record_fail(format!("fail {id}: reload legacy row failed: {e:#}"));
                    continue;
                }
            };
        let restricted_now = is_foreign_or_restricted_row(&legacy_payload_now);
        if !is_active_payload(&legacy_payload_now, now_ts) || restricted_now {
            record_legacy_skip(
                &mut report,
                &id,
                "row became inactive/restricted before migration",
                restricted_now,
            );
            continue;
        }
        let legacy_fp = fingerprint_live_row(Some(&legacy_payload_now), now_ts);
        // Metadata refs rewritten after successful migrations (P2-1/P2-8).
        let canonical_payload = match build_canonical_payload(
            &id,
            &legacy_payload_now,
            row_version,
            &canonical_id,
            latest_version.zip(latest_target.as_deref()),
            &plan,
            now_ts,
        ) {
            Ok(payload) => payload,
            Err(e) => {
                report.record_conflict(format!("conflict {id}: {e:#}"));
                continue;
            }
        };

        let mut retired_payload = legacy_payload_now.clone();
        if !retired_payload.metadata.is_object() {
            retired_payload.metadata = json!({});
        }
        if let Some(meta) = retired_payload.metadata.as_object_mut() {
            meta.insert("superseded_by".to_string(), json!(canonical_id.clone()));
            meta.insert("valid_to".to_string(), json!(now_ts));
            meta.insert(
                "migrated_to_canonical_id".to_string(),
                json!(canonical_id.clone()),
            );
        }

        // P3: preserve existing vector. If empty (legacy/raw rows), use a
        // dimension-compatible placeholder because Ladybug ARRAY columns reject
        // empty lists when configured_dimensions > 0.
        let vector = if legacy_vector.is_empty() {
            vec![0.0_f32; store.configured_dimensions_for_migration()]
        } else {
            legacy_vector
        };

        // #657 P2-7/NF-3: CAS-guard source rows touched by inbound edge moves.
        let expected_heads = match build_migration_expected_heads(
            &id,
            legacy_fp,
            ExpectedHead::AbsentOrInactive {
                row_id: canonical_id.clone(),
            },
            &edge_deltas,
            &[id.as_str(), canonical_id.as_str()],
            &row_state,
            now_ts,
        ) {
            Ok(heads) => heads,
            Err(detail) => {
                report.record_conflict(detail);
                continue;
            }
        };
        let writes = vec![
            StagedMemoryWrite {
                id: canonical_id.clone(),
                vector: vector.clone(),
                payload: canonical_payload,
            },
            StagedMemoryWrite {
                id: id.clone(),
                vector,
                payload: retired_payload,
            },
        ];
        if let Err(detail) = edge_targets_exist(&edge_deltas, &writes, &row_state) {
            report.record_conflict(detail);
            continue;
        }
        let batch = ActionWriteSet {
            expected_heads,
            writes: writes.clone(),
            edge_deltas,
        };

        if dry_run {
            apply_staged_writes_to_row_state(&mut row_state, &writes, &ontology, now_ts);
            report.migrated += 1;
            migrated_legacy_ids.insert(id.clone());
            report.push_detail(format!("dry-run {id} -> {canonical_id}"));
        } else {
            #[cfg(test)]
            migration_commit_hook::pause_if_armed(namespace, &id);
            match store
                .commit_action_batch_for_migration(namespace, batch)
                .await
            {
                Ok(()) => {
                    refresh_row_state_from_commit(
                        store,
                        namespace,
                        &mut row_state,
                        &writes,
                        &ontology,
                        now_ts,
                    )
                    .await;
                    report.migrated += 1;
                    migrated_legacy_ids.insert(id.clone());
                    report.push_detail(format!("migrated {id} -> {canonical_id}"));
                }
                Err(ActionError::ConflictWithNewerVersion { .. }) => {
                    report.record_conflict(format!("conflict {id}: CAS/conflict during migration"));
                }
                Err(e) => {
                    report.record_fail(format!("fail {id}: {e:#}"));
                }
            }
        }
    }

    // P2-1/P2-8: rewrite metadata refs AFTER successful row migrations and only
    // for legacy IDs whose canonical target actually exists now.
    if !plan.canonical_by_legacy.is_empty() {
        let mut effective_map: BTreeMap<String, String> = BTreeMap::new();
        for (legacy, canonical) in &plan.canonical_by_legacy {
            // A read failure is reported and treated as "not eligible" (fail
            // closed), never silently as "row absent".
            let canonical_exists = match store.get_for_migration(namespace, canonical).await {
                Ok(r) => r.is_some(),
                Err(e) => {
                    report.record_fail(format!(
                        "fail: get canonical {canonical} for metadata ref rewrite failed: {e:#}"
                    ));
                    false
                }
            };
            let legacy_gone_or_migrated = if migrated_legacy_ids.contains(legacy) {
                true
            } else {
                match store.get_for_migration(namespace, legacy).await {
                    Ok(r) => r
                        .map(|(_, p)| !is_active_payload(&p, now_ts))
                        .unwrap_or(true),
                    Err(e) => {
                        report.record_fail(format!(
                            "fail: get legacy {legacy} for metadata ref rewrite failed: {e:#}"
                        ));
                        false
                    }
                }
            };
            if canonical_exists && legacy_gone_or_migrated {
                effective_map.insert(legacy.clone(), canonical.clone());
            }
        }

        if !effective_map.is_empty() {
            let rows_after = match store.list_for_migration(namespace, None, None).await {
                Ok(rows) => rows,
                Err(e) => {
                    report.record_fail(format!(
                        "fail: list rows for metadata ref rewrite failed: {e:#}"
                    ));
                    Vec::new()
                }
            };
            let mut seen_ref: BTreeSet<String> = BTreeSet::new();
            let mut ref_writes: Vec<StagedMemoryWrite> = Vec::new();
            let mut ref_heads: Vec<ExpectedHead> = Vec::new();
            let mut ref_changed_ids: Vec<String> = Vec::new();
            for row in &rows_after {
                if !seen_ref.insert(row.id.clone()) {
                    continue;
                }
                if !is_active_payload(&row.payload, now_ts) {
                    continue;
                }
                if is_foreign_or_restricted_row(&row.payload) {
                    continue;
                }
                let Some((vector, mut payload_now)) =
                    (match store.get_for_migration(namespace, &row.id).await {
                        Ok(v) => v,
                        Err(e) => {
                            report.record_fail(format!(
                                "fail: get row {} for metadata ref rewrite failed: {e:#}",
                                row.id
                            ));
                            continue;
                        }
                    })
                else {
                    continue;
                };
                if !is_active_payload(&payload_now, now_ts)
                    || is_foreign_or_restricted_row(&payload_now)
                {
                    continue;
                }
                let pre_fp = fingerprint_live_row(Some(&payload_now), now_ts);
                if !rewrite_legacy_refs_in_metadata(&mut payload_now, &effective_map) {
                    continue;
                }
                ref_heads.push(ExpectedHead::RowFingerprint {
                    row_id: row.id.clone(),
                    expected_fingerprint: pre_fp,
                });
                ref_writes.push(StagedMemoryWrite {
                    id: row.id.clone(),
                    // An empty ARRAY column rejects a zero-length list when
                    // dimensions are configured; raw/legacy rows have no vector.
                    vector: if vector.is_empty() {
                        vec![0.0_f32; store.configured_dimensions_for_migration()]
                    } else {
                        vector
                    },
                    payload: payload_now,
                });
                ref_changed_ids.push(row.id.clone());
                report.push_detail(format!(
                    "metadata-ref-rewrite {} (legacy refs -> canonical)",
                    row.id
                ));
            }
            if !ref_writes.is_empty() && !dry_run {
                let batch = ActionWriteSet {
                    expected_heads: ref_heads,
                    writes: ref_writes,
                    edge_deltas: vec![],
                };
                match store
                    .commit_action_batch_for_migration(namespace, batch)
                    .await
                {
                    Ok(()) => {}
                    Err(ActionError::ConflictWithNewerVersion { .. }) => {
                        report.conflicts += ref_changed_ids.len();
                        report.push_detail("conflict: metadata ref rewrite batch CAS/conflict (some refs may remain)".to_string());
                    }
                    Err(e) => {
                        report.failed += ref_changed_ids.len();
                        report
                            .push_detail(format!("fail: metadata ref rewrite batch failed: {e:#}"));
                    }
                }
            } else if !ref_writes.is_empty() && dry_run {
                report.push_detail(
                    "dry-run: would rewrite metadata refs on non-legacy rows".to_string(),
                );
            }
        }
    }

    // Legacy IDs still present after the run (best effort): presence, not
    // activity. Migrated rows are retired, never deleted, and this count is
    // how an operator sees what the census still holds. A list failure is
    // reported as failed and leaves remaining unknown (not 0) (F0445).
    match store.list_for_migration(namespace, None, None).await {
        Ok(rows_after) => {
            report.legacy_ids_remaining = Some(
                rows_after
                    .iter()
                    .filter(|r| {
                        (r.payload.memory_type == "thesis" || r.payload.memory_type == "concept")
                            && (is_legacy_taxonomy_row_id(&r.id)
                                || (r.payload.memory_type == "thesis"
                                    && is_pre_namespace_thesis_row_id(&r.id)))
                    })
                    .count(),
            );
        }
        Err(e) => {
            report.legacy_ids_remaining = None;
            report.record_fail(format!(
                "fail: list rows for legacy-id census failed (legacy_ids_remaining unknown): {e:#}"
            ));
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rdf::action::ActionSecurityContext;

    use crate::store::ladybug::LadybugStore;
    use crate::traits::{Embedder, VectorStore};
    use std::sync::Arc;

    static MIGRATION_HOOK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn test_payload_with_type(memory_type: &str, metadata: Value) -> MemoryPayload {
        MemoryPayload {
            content: "test payload".to_string(),
            user_id: "alice".to_string(),
            memory_type: memory_type.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        }
    }

    fn test_payload_with_metadata(metadata: Value) -> MemoryPayload {
        test_payload_with_type("fact", metadata)
    }

    async fn seed_raw_taxonomy_row_with_embedding(
        store: &LadybugStore,
        namespace: &str,
        id: &str,
        slug: &str,
        embedding: &[f32],
    ) {
        let metadata = json!({
            "concept": {
                "slug": slug,
                "pref_label": "Seeded Label",
                "definition": "Seeded definition"
            },
            "concept_version": 1,
            "valid_from": 0
        });
        let vector = embedding
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: 'seeded concept', user_id: 'alice', memory_type: 'concept', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [{}]}})",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            crate::store::ladybug::escape_ladybug_string(&metadata.to_string()),
            vector,
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("seed raw taxonomy row with embedding");
    }

    async fn seed_raw_row_with_metadata_text(
        store: &LadybugStore,
        namespace: &str,
        id: &str,
        memory_type: &str,
        metadata_text: &str,
    ) {
        let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: 'seeded {}', user_id: 'alice', memory_type: '{}', agent_name: '', location: '', location_lines: '', metadata: '{}'}})",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            memory_type,
            memory_type,
            crate::store::ladybug::escape_ladybug_string(metadata_text),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("seed raw row with metadata text");
    }

    async fn rewrite_stored_row_content(
        store: &LadybugStore,
        namespace: &str,
        id: &str,
        content: &str,
    ) {
        let query = format!(
            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.content = '{}'",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            crate::store::ladybug::escape_ladybug_string(content),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("rewrite stored row content");
    }

    async fn delete_raw_row(store: &LadybugStore, namespace: &str, id: &str) {
        let query = format!(
            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) DETACH DELETE m",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("delete raw row");
    }

    async fn rewrite_stored_row_metadata(
        store: &LadybugStore,
        namespace: &str,
        id: &str,
        metadata: &Value,
    ) {
        let metadata_text = metadata.to_string();
        let query = format!(
            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.metadata = '{}'",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            crate::store::ladybug::escape_ladybug_string(&metadata_text),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("rewrite stored row metadata");
    }

    #[test]
    fn edge_targets_exist_rejects_missing_ensure_present_target() {
        let make = |target: &str, op: EdgeMutationOp| EdgeDelta {
            source: "src-row".to_string(),
            relation: "RELATES_TO".to_string(),
            target: target.to_string(),
            existed_before: false,
            op,
        };
        let deltas = vec![make("gone", EdgeMutationOp::EnsurePresent)];
        let err = edge_targets_exist(&deltas, &[], &BTreeMap::new()).expect_err("missing target");
        assert!(err.contains("unknown at commit time"), "{err}");
        assert!(err.contains("gone"), "{err}");

        let mut row_state: MigrationRowState = BTreeMap::new();
        row_state.insert("gone".to_string(), None);
        let err = edge_targets_exist(&deltas, &[], &row_state).expect_err("deleted target");
        assert!(err.contains("no longer exists at commit time"), "{err}");

        // A target written in this batch is allowed even if row_state is stale.
        let writes = vec![StagedMemoryWrite {
            id: "gone".to_string(),
            vector: vec![],
            payload: test_payload_with_metadata(json!({})),
        }];
        edge_targets_exist(&deltas, &writes, &row_state).expect("batch-written target exists");

        // Remove deltas do not require the target to exist.
        let remove = vec![make("gone", EdgeMutationOp::Remove)];
        edge_targets_exist(&remove, &[], &row_state).expect("remove ignores target existence");

        // A present row is allowed.
        let mut present_state: MigrationRowState = BTreeMap::new();
        present_state.insert(
            "gone".to_string(),
            Some(test_payload_with_metadata(json!({}))),
        );
        edge_targets_exist(&deltas, &[], &present_state).expect("present target exists");
    }

    #[test]
    fn foreign_or_restricted_classifier_fails_closed_and_normalizes_private_eligibility() {
        let restricted_inputs = [
            Value::Null,
            json!("corrupt metadata"),
            json!(["not", "an", "object"]),
            json!({"eligibility": "private"}),
            json!({"eligibility": "PRIVATE"}),
            json!({"eligibility": "Private"}),
            json!({"visible_to": ["alice"]}),
            json!({"mesh": {"origin": "foreign"}}),
            json!({"mesh": {"origin": "mesh-import"}}),
        ];
        for metadata in restricted_inputs {
            assert!(
                is_foreign_or_restricted_row(&test_payload_with_metadata(metadata.clone())),
                "metadata must classify as foreign/restricted: {metadata}"
            );
        }
        let safe_inputs = [
            json!({}),
            json!({"eligibility": "shareable"}),
            json!({"visible_to": ["*"]}),
            json!({"visible_to": []}),
            json!({"mesh": {"origin": "local"}}),
        ];
        for metadata in safe_inputs {
            assert!(
                !is_foreign_or_restricted_row(&test_payload_with_metadata(metadata.clone())),
                "metadata must remain migratable: {metadata}"
            );
        }
    }

    #[test]
    fn plan_broad_reference_set_excludes_private_restricted_mesh_and_malformed_rows() {
        let now = chrono::Utc::now().timestamp();
        let row = |id: &str, metadata: Value| SearchResult {
            id: id.to_string(),
            score: 0.0,
            payload: test_payload_with_metadata(metadata),
            evidence: None,
        };
        let rows = vec![
            row("public-target", json!({"valid_from": 0})),
            row(
                "private-lower",
                json!({"eligibility": "private", "valid_from": 0}),
            ),
            row(
                "private-upper",
                json!({"eligibility": "PRIVATE", "valid_from": 0}),
            ),
            row(
                "restricted-target",
                json!({"visible_to": ["bob"], "valid_from": 0}),
            ),
            row(
                "mesh-target",
                json!({"mesh": {"origin": "foreign"}, "valid_from": 0}),
            ),
            row("corrupt-target", Value::Null),
        ];
        let plan = plan_legacy_taxonomy_migration(&rows, "team.proj", now);
        assert!(
            plan.known_existing_row_ids.contains("public-target"),
            "public row must stay in the broad reference set: {:?}",
            plan.known_existing_row_ids
        );
        for excluded in [
            "private-lower",
            "private-upper",
            "restricted-target",
            "mesh-target",
            "corrupt-target",
        ] {
            assert!(
                !plan.known_existing_row_ids.contains(excluded),
                "{excluded} must not enter the broad reference set: {:?}",
                plan.known_existing_row_ids
            );
        }
    }

    #[test]
    fn staged_dry_run_writes_update_tracked_source_heads() {
        let now = chrono::Utc::now().timestamp();
        let ontology = crate::rdf::OntologyIndex::default();
        let legacy_id = "concept-team~2eproj--core-concept-v1";
        let canonical_id = concept_row_id("team.proj", "core-concept", 1);
        let live = test_payload_with_type(
            "concept",
            json!({
                "concept": {
                    "slug": "core-concept",
                    "pref_label": "Core",
                    "definition": "d"
                },
                "concept_version": 1,
                "valid_from": 0
            }),
        );
        let canonical_payload = build_canonical_payload(
            legacy_id,
            &live,
            1,
            &canonical_id,
            None,
            &LegacyTaxonomyMigrationPlan::default(),
            now,
        )
        .expect("canonical payload");
        let mut retired = live.clone();
        if let Some(meta) = retired.metadata.as_object_mut() {
            meta.insert("superseded_by".to_string(), json!(canonical_id));
            meta.insert("valid_to".to_string(), json!(now));
        }
        let mut row_state: MigrationRowState = BTreeMap::new();
        row_state.insert(legacy_id.to_string(), Some(live));
        let writes = vec![
            StagedMemoryWrite {
                id: canonical_id.clone(),
                vector: vec![0.0_f32; 4],
                payload: canonical_payload,
            },
            StagedMemoryWrite {
                id: legacy_id.to_string(),
                vector: vec![0.0_f32; 4],
                payload: retired,
            },
        ];
        apply_staged_writes_to_row_state(&mut row_state, &writes, &ontology, now);

        let legacy_head =
            migration_source_head("target", legacy_id, &row_state, now).expect("legacy head");
        let stored_retired = row_state
            .get(legacy_id)
            .and_then(|payload| payload.as_ref())
            .expect("retired payload is tracked");
        assert_eq!(
            legacy_head,
            ExpectedHead::RowFingerprint {
                row_id: legacy_id.to_string(),
                expected_fingerprint: crate::rdf::scenario::fingerprint_stored_row(stored_retired),
            },
            "a present retired row is guarded by its stored fingerprint, not the absent sentinel"
        );
        let materialized_canonical = materialize_staged_write_payload(&writes[0], &ontology, now);
        let canonical_head = migration_source_head("target", &canonical_id, &row_state, now)
            .expect("canonical head");
        assert_eq!(
            canonical_head,
            ExpectedHead::RowFingerprint {
                row_id: canonical_id,
                expected_fingerprint: crate::rdf::scenario::fingerprint_live_row(
                    Some(&materialized_canonical),
                    now
                ),
            },
            "dry-run creation must track the materialized canonical payload"
        );
    }

    #[test]
    fn migration_source_heads_share_tracked_state_and_sovereign_reason() {
        let now = chrono::Utc::now().timestamp();
        let active = test_payload_with_metadata(json!({"valid_from": 0}));
        let inactive = test_payload_with_metadata(json!({
            "valid_from": 0,
            "superseded_by": "concept-team.2e.proj--core-concept-v2"
        }));
        let foreign = test_payload_with_metadata(json!({"mesh": {"origin": "foreign"}}));
        let private = test_payload_with_metadata(json!({"eligibility": "PRIVATE"}));
        let mut state: MigrationRowState = BTreeMap::new();
        state.insert("active-src".to_string(), Some(active.clone()));
        state.insert("inactive-src".to_string(), Some(inactive.clone()));
        state.insert("foreign-src".to_string(), Some(foreign));
        state.insert("private-src".to_string(), Some(private));
        state.insert("gone-src".to_string(), None);

        let active_head =
            migration_source_head("target-legacy", "active-src", &state, now).expect("active head");
        assert_eq!(
            active_head,
            ExpectedHead::RowFingerprint {
                row_id: "active-src".to_string(),
                expected_fingerprint: crate::rdf::scenario::fingerprint_live_row(
                    Some(&active),
                    now
                ),
            }
        );
        let inactive_head = migration_source_head("target-legacy", "inactive-src", &state, now)
            .expect("inactive source head");
        assert_eq!(
            inactive_head,
            ExpectedHead::RowFingerprint {
                row_id: "inactive-src".to_string(),
                expected_fingerprint: crate::rdf::scenario::fingerprint_stored_row(&inactive),
            },
            "a present retired row is guarded by its stored fingerprint, not the absent sentinel"
        );
        let missing_head = migration_source_head("target-legacy", "missing-src", &state, now)
            .expect("missing source head");
        assert_eq!(
            missing_head,
            ExpectedHead::RowFingerprint {
                row_id: "missing-src".to_string(),
                expected_fingerprint: crate::rdf::scenario::fingerprint_live_row(None, now),
            }
        );

        for source in ["foreign-src", "private-src"] {
            let err = migration_source_head("target-legacy", source, &state, now)
                .expect_err("sovereign source must refuse its head");
            assert_eq!(
                err,
                format!(
                    "conflict target-legacy: sovereign source {source} is foreign/restricted; refusing inbound edge move"
                )
            );
            assert!(
                !err.contains("changed"),
                "sovereign reason must not claim the source changed: {err}"
            );
        }

        let make_delta = |source: &str, relation: &str, target: &str| EdgeDelta {
            source: source.to_string(),
            relation: relation.to_string(),
            target: target.to_string(),
            existed_before: false,
            op: EdgeMutationOp::EnsurePresent,
        };
        let deltas = vec![
            make_delta("active-src", "RELATES_TO", "target-legacy"),
            make_delta("active-src", "OTHER_REL", "target-legacy"),
            make_delta("inactive-src", "RELATES_TO", "target-legacy"),
            make_delta("covered-src", "RELATES_TO", "target-legacy"),
        ];
        let mut heads = Vec::new();
        push_source_cas_heads(
            &mut heads,
            &deltas,
            "target-legacy",
            &["target-legacy", "covered-src"],
            &state,
            now,
        )
        .expect("push heads");
        assert_eq!(
            heads.len(),
            2,
            "distinct uncovered sources each get one head: {heads:?}"
        );
        assert!(heads.contains(&active_head));
        assert!(heads.contains(&inactive_head));

        let mut heads = Vec::new();
        let err = push_source_cas_heads(
            &mut heads,
            &[make_delta("foreign-src", "RELATES_TO", "target-legacy")],
            "target-legacy",
            &[],
            &state,
            now,
        )
        .expect_err("foreign delta source must refuse");
        assert_eq!(
            err,
            "conflict target-legacy: sovereign source foreign-src is foreign/restricted; refusing inbound edge move"
        );
    }

    #[test]
    fn build_canonical_payload_reports_execute_time_parse_failure() {
        let legacy_id = "concept-team~2eproj--attacker-concept-v1";
        let payload = MemoryPayload {
            content: "attacker".to_string(),
            user_id: "alice".to_string(),
            memory_type: "concept".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "concept": {
                    "slug": "victim",
                    "pref_label": "Attacker",
                    "definition": "Spoof"
                },
                "concept_version": 1,
                "valid_from": 0
            }),
        };
        let canonical_id = concept_row_id("team.proj", "attacker-concept", 1);
        let err = build_canonical_payload(
            legacy_id,
            &payload,
            1,
            &canonical_id,
            None,
            &LegacyTaxonomyMigrationPlan::default(),
            chrono::Utc::now().timestamp(),
        )
        .expect_err("execute-time slug parse failure must not silently skip the rewrite");
        assert!(
            err.contains("cannot parse concept slug/version for legacy row"),
            "{err}"
        );
        assert!(err.contains(legacy_id), "{err}");
    }

    #[tokio::test]
    async fn migrate_legacy_ids_retired_row_keeps_zero_placeholder_not_canonical_vector() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let canonical = concept_row_id(ns, "core-concept", 1);
        let legacy = "concept-team~2eproj--core-concept-v1";
        let canonical_vector = vec![0.25_f32, 0.5, 0.75, 1.0];
        seed_raw_taxonomy_row_with_embedding(
            &store,
            ns,
            &canonical,
            "core-concept",
            &canonical_vector,
        )
        .await;
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;

        let (legacy_before, _) = store.get(ns, legacy).await.unwrap().unwrap();
        assert!(
            legacy_before.is_empty(),
            "raw legacy row must start without a vector: {legacy_before:?}"
        );
        let (canonical_before, _) = store.get(ns, &canonical).await.unwrap().unwrap();
        assert_eq!(canonical_before, canonical_vector);

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let (legacy_after, old) = store.get(ns, legacy).await.unwrap().unwrap();
        assert_eq!(old.metadata["superseded_by"], canonical);
        assert_eq!(
            legacy_after,
            vec![0.0_f32; store.configured_dimensions()],
            "retired legacy row must get a zero placeholder, not inherit the canonical vector"
        );
        assert_ne!(legacy_after, canonical_vector);
        let (canonical_after, canon) = store.get(ns, &canonical).await.unwrap().unwrap();
        assert_eq!(canonical_after, canonical_vector);
        assert!(canon.metadata.get("superseded_by").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_ids_empty_legacy_vector_creates_zero_placeholder_canonical() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        let (legacy_before, _) = store.get(ns, legacy).await.unwrap().unwrap();
        assert!(legacy_before.is_empty(), "{legacy_before:?}");

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let zeros = vec![0.0_f32; store.configured_dimensions()];
        let canonical = concept_row_id(ns, "core-concept", 1);
        let (canonical_vector, canon) = store.get(ns, &canonical).await.unwrap().unwrap();
        assert_eq!(canonical_vector, zeros);
        assert_eq!(canon.metadata["migrated_from_legacy_id"], legacy);
        let (legacy_after, old) = store.get(ns, legacy).await.unwrap().unwrap();
        assert_eq!(legacy_after, zeros);
        assert_eq!(old.metadata["superseded_by"], canonical);
    }

    #[tokio::test]
    async fn migrate_legacy_ids_metadata_ref_rewrite_handles_empty_vector_row() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "rule-governs-legacy",
            "rule",
            json!({"governs": [legacy], "valid_from": 0}),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let canonical = concept_row_id(ns, "core-concept", 1);
        let (vector, rule) = store.get(ns, "rule-governs-legacy").await.unwrap().unwrap();
        assert_eq!(vector, vec![0.0_f32; store.configured_dimensions()]);
        assert_eq!(rule.metadata["governs"][0], canonical);
    }

    #[tokio::test]
    async fn migrate_legacy_ids_treats_private_eligibility_as_sovereign() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            legacy,
            "concept",
            json!({
                "concept": {
                    "slug": "core-concept",
                    "pref_label": "Core",
                    "definition": "Core definition"
                },
                "concept_version": 1,
                "valid_from": 0,
                "governs": ["private-target"]
            }),
        )
        .await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "private-target",
            "fact",
            json!({"eligibility": "private", "valid_from": 0}),
        )
        .await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "private-holder",
            "fact",
            json!({"eligibility": "PRIVATE", "governs": [legacy], "valid_from": 0}),
        )
        .await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "private-source",
            "fact",
            json!({"eligibility": "private", "valid_from": 0}),
        )
        .await;
        seed_raw_edge(&store, ns, "private-source", "RELATES_TO", legacy).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let canonical = concept_row_id(ns, "core-concept", 1);
        assert!(
            store.get(ns, &canonical).await.unwrap().is_some(),
            "legacy row itself is migratable: {:?}",
            report.details
        );
        let (_, holder) = store
            .get(ns, "private-holder")
            .await
            .unwrap()
            .expect("private holder");
        assert_eq!(
            holder.metadata["governs"][0], legacy,
            "private-holder metadata ref must stay sovereign and unrewritten"
        );
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            edges
                .iter()
                .any(|(from, rel, to, _)| from == "private-source"
                    && rel == "RELATES_TO"
                    && to == legacy),
            "private-source edge must stay on the legacy id: {edges:?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(from, _, to, _)| from == "private-source" && to == &canonical),
            "private-source edge must not move to canonical: {edges:?}"
        );
    }

    #[tokio::test]
    async fn migrate_legacy_ids_skips_corrupt_metadata_row_as_sovereign() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_row_with_metadata_text(&store, ns, legacy, "concept", "{corrupt json").await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.skipped, 1, "{:?}", report.details);
        assert_eq!(report.sovereign_skipped, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(legacy) && d.contains("foreign/restricted sovereign")),
            "corrupt metadata row must be reported as sovereign: {:?}",
            report.details
        );
        assert!(
            store
                .get(ns, &concept_row_id(ns, "core-concept", 1))
                .await
                .unwrap()
                .is_none(),
            "corrupt row must not mint a canonical successor"
        );
        let (_, corrupt) = store.get(ns, legacy).await.unwrap().expect("corrupt row");
        assert!(
            crate::rebac::is_damaged_metadata(&corrupt.metadata),
            "{:?}",
            corrupt.metadata
        );
        assert!(
            !crate::rebac::can_read_memory("bob", "owner", &corrupt.metadata),
            "damaged metadata must fail closed for non-admin principals: {:?}",
            corrupt.metadata
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn migrate_legacy_ids_cas_rejects_stale_legacy_head() {
        let _serial = MIGRATION_HOOK_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "hook.stale.one";
        store.init(ns).await.expect("init");

        let legacy = "concept-hook~2estale~2eone--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;

        let hook = migration_commit_hook::arm(ns, legacy);
        let store_for_task = Arc::clone(&store);
        let ns_owned = ns.to_string();
        let task = tokio::spawn(async move {
            migrate_legacy_taxonomy_row_ids(&store_for_task, &ns_owned, false).await
        });
        migration_commit_hook::wait_until_arrived();

        rewrite_stored_row_content(&store, ns, legacy, "concurrent legacy edit").await;
        drop(hook);

        let report = task.await.expect("join").expect("migrate");
        let canonical = concept_row_id(ns, "core-concept", 1);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(legacy) && d.contains("CAS/conflict")),
            "stale legacy head must surface a CAS conflict: {:?}",
            report.details
        );
        assert!(
            store.get(ns, &canonical).await.unwrap().is_none(),
            "conflicted migration must not create the canonical row"
        );
        let (_, old) = store.get(ns, legacy).await.unwrap().expect("legacy row");
        assert_eq!(old.content, "concurrent legacy edit");
        assert!(old.metadata.get("superseded_by").is_none());
    }

    /// #746 F0622: the re-read guard must count a row that turned
    /// foreign/restricted between plan and re-read as `sovereign_skipped`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn migrate_legacy_ids_reread_guard_counts_sovereign_transition() {
        let _serial = MIGRATION_HOOK_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "hook.sovereign.reread";
        store.init(ns).await.expect("init");

        let legacy = "concept-hook~2esovereign~2ereread--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;

        let hook = migration_commit_hook::arm_reread(ns, legacy);
        let store_for_task = Arc::clone(&store);
        let ns_owned = ns.to_string();
        let task = tokio::spawn(async move {
            migrate_legacy_taxonomy_row_ids(&store_for_task, &ns_owned, false).await
        });
        migration_commit_hook::wait_until_reread_arrived();

        // Make the row foreign/restricted after planning but before the re-read guard.
        rewrite_stored_row_metadata(
            &store,
            ns,
            legacy,
            &json!({
                "concept": {
                    "slug": "core-concept",
                    "pref_label": "Seeded Label",
                    "definition": "Seeded definition"
                },
                "concept_version": 1,
                "valid_from": 0,
                "eligibility": "private"
            }),
        )
        .await;
        drop(hook);

        let report = task.await.expect("join").expect("migrate");
        let canonical = concept_row_id(ns, "core-concept", 1);
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.sovereign_skipped, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(legacy) && d.contains("inactive/restricted before migration")),
            "re-read guard must report the sovereign transition: {:?}",
            report.details
        );
        assert!(
            store.get(ns, &canonical).await.unwrap().is_none(),
            "sovereign-transitioned row must not mint a canonical successor"
        );
        let (_, old) = store.get(ns, legacy).await.unwrap().expect("legacy row");
        assert!(
            old.metadata
                .get("eligibility")
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("private")),
            "row must remain restricted: {:?}",
            old.metadata
        );
        assert!(
            old.metadata.get("superseded_by").is_none(),
            "restricted row must not be retired: {:?}",
            old.metadata
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn migrate_legacy_ids_cas_rejects_stale_active_canonical_head() {
        let _serial = MIGRATION_HOOK_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "hook.stale.two";
        store.init(ns).await.expect("init");

        let canonical = concept_row_id(ns, "core-concept", 1);
        let legacy = "concept-hook~2estale~2etwo--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, &canonical, "concept", Some("core-concept")).await;
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;

        let hook = migration_commit_hook::arm(ns, legacy);
        let store_for_task = Arc::clone(&store);
        let ns_owned = ns.to_string();
        let task = tokio::spawn(async move {
            migrate_legacy_taxonomy_row_ids(&store_for_task, &ns_owned, false).await
        });
        migration_commit_hook::wait_until_arrived();

        rewrite_stored_row_content(&store, ns, &canonical, "concurrent canonical edit").await;
        drop(hook);

        let report = task.await.expect("join").expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(legacy) && d.contains("CAS/conflict")),
            "stale canonical head must surface a CAS conflict: {:?}",
            report.details
        );
        let (_, canonical_after) = store
            .get(ns, &canonical)
            .await
            .unwrap()
            .expect("canonical row");
        assert_eq!(canonical_after.content, "concurrent canonical edit");
        let (_, old) = store.get(ns, legacy).await.unwrap().expect("legacy row");
        assert!(old.metadata.get("superseded_by").is_none());
        assert!(old.metadata.get("valid_to").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn migrate_legacy_ids_commit_rejects_target_deleted_after_plan() {
        let _serial = MIGRATION_HOOK_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "hook.target.deleted";
        store.init(ns).await.expect("init");

        let legacy = "concept-hook~2etarget~2edeleted--core-concept-v1";
        let canonical = concept_row_id(ns, "core-concept", 1);
        let target = "fact-target-row";
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            legacy,
            "concept",
            json!({
                "concept": {
                    "slug": "core-concept",
                    "pref_label": "Seeded Label",
                    "definition": "Seeded definition"
                },
                "concept_version": 1,
                "valid_from": 0,
                "governs": [target]
            }),
        )
        .await;
        seed_raw_taxonomy_row_with_metadata(&store, ns, target, "fact", json!({ "valid_from": 0 }))
            .await;

        let hook = migration_commit_hook::arm(ns, legacy);
        let store_for_task = Arc::clone(&store);
        let ns_owned = ns.to_string();
        let task = tokio::spawn(async move {
            migrate_legacy_taxonomy_row_ids(&store_for_task, &ns_owned, false).await
        });
        migration_commit_hook::wait_until_arrived();

        // The target existed at plan time; delete it before the batch commits.
        delete_raw_row(&store, ns, target).await;
        drop(hook);

        let report = task.await.expect("join").expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(legacy) && d.contains("CAS/conflict")),
            "deleted edge target must refuse the batch as a conflict: {:?}",
            report.details
        );
        assert!(
            store.get(ns, &canonical).await.unwrap().is_none(),
            "conflicted batch must not create the canonical row"
        );
        let (_, legacy_after) = store.get(ns, legacy).await.unwrap().expect("legacy row");
        assert!(legacy_after.metadata.get("superseded_by").is_none());
        assert!(legacy_after.metadata.get("valid_to").is_none());
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            !edges
                .iter()
                .any(|(from, _, to, _)| from == &canonical && to == target),
            "aborted batch must not add an edge to a missing target: {edges:?}"
        );

        // Positive control: restoring the target lets the rerun migrate and link.
        seed_raw_taxonomy_row_with_metadata(&store, ns, target, "fact", json!({ "valid_from": 0 }))
            .await;
        let rerun = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("rerun");
        assert_eq!(rerun.failed, 0, "{:?}", rerun.details);
        assert_eq!(rerun.conflicts, 0, "{:?}", rerun.details);
        assert_eq!(rerun.migrated, 1, "{:?}", rerun.details);
        assert!(store.get(ns, &canonical).await.unwrap().is_some());
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            edges
                .iter()
                .any(|(from, rel, to, _)| from == &canonical && rel == "GOVERNS" && to == target),
            "rerun must create the governed edge: {edges:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn migrate_legacy_ids_cas_covers_canonical_source_created_earlier_in_run() {
        let _serial = MIGRATION_HOOK_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "hook.intra.one";
        store.init(ns).await.expect("init");

        let alpha_legacy = "concept-hook~2eintra~2eone--alpha-v1";
        let beta_legacy = "concept-hook~2eintra~2eone--beta-v1";
        seed_raw_taxonomy_row(&store, ns, alpha_legacy, "concept", Some("alpha")).await;
        seed_raw_taxonomy_row(&store, ns, beta_legacy, "concept", Some("beta")).await;
        let ordered: Vec<String> = store
            .list(ns, None, None)
            .await
            .expect("list")
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ordered.len(), 2, "{ordered:?}");
        let source_legacy = ordered[0].clone();
        let target_legacy = ordered[1].clone();
        let (source_slug, target_slug) = if source_legacy.contains("alpha") {
            ("alpha", "beta")
        } else {
            ("beta", "alpha")
        };
        seed_raw_edge(&store, ns, &source_legacy, "RELATES_TO", &target_legacy).await;
        let canonical_source = concept_row_id(ns, source_slug, 1);
        let canonical_target = concept_row_id(ns, target_slug, 1);

        let hook = migration_commit_hook::arm(ns, &target_legacy);
        let store_for_task = Arc::clone(&store);
        let ns_owned = ns.to_string();
        let task = tokio::spawn(async move {
            migrate_legacy_taxonomy_row_ids(&store_for_task, &ns_owned, false).await
        });
        migration_commit_hook::wait_until_arrived();

        assert!(
            store.get(ns, &canonical_source).await.unwrap().is_some(),
            "source row must migrate before the target batch pauses"
        );
        let (_, retired_source) = store
            .get(ns, &source_legacy)
            .await
            .unwrap()
            .expect("source row");
        assert_eq!(retired_source.metadata["superseded_by"], canonical_source);

        rewrite_stored_row_content(
            &store,
            ns,
            &canonical_source,
            "concurrent canonical source edit",
        )
        .await;
        drop(hook);

        let report = task.await.expect("join").expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(target_legacy.as_str()) && d.contains("CAS/conflict")),
            "stale created-canonical source head must conflict: {:?}",
            report.details
        );
        assert!(
            store.get(ns, &canonical_target).await.unwrap().is_none(),
            "conflicted target batch must not create its canonical row"
        );
        let (_, target_row) = store
            .get(ns, &target_legacy)
            .await
            .unwrap()
            .expect("target row");
        assert!(target_row.metadata.get("superseded_by").is_none());
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            edges.iter().any(|(from, rel, to, _)| from == &source_legacy
                && rel == "RELATES_TO"
                && to == &target_legacy),
            "aborted target batch must leave the legacy edge intact: {edges:?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(from, _, to, _)| from == &canonical_source && to == &canonical_target),
            "aborted target batch must not add the canonical edge: {edges:?}"
        );
        let (_, source_after) = store
            .get(ns, &canonical_source)
            .await
            .unwrap()
            .expect("canonical source");
        assert_eq!(source_after.content, "concurrent canonical source edit");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn migrate_legacy_ids_cas_covers_legacy_source_migrated_earlier_in_run() {
        let _serial = MIGRATION_HOOK_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "hook.intra.two";
        store.init(ns).await.expect("init");

        let alpha_legacy = "concept-hook~2eintra~2etwo--alpha-v1";
        let beta_legacy = "concept-hook~2eintra~2etwo--beta-v1";
        seed_raw_taxonomy_row(&store, ns, alpha_legacy, "concept", Some("alpha")).await;
        seed_raw_taxonomy_row(&store, ns, beta_legacy, "concept", Some("beta")).await;
        let ordered: Vec<String> = store
            .list(ns, None, None)
            .await
            .expect("list")
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ordered.len(), 2, "{ordered:?}");
        let source_legacy = ordered[0].clone();
        let target_legacy = ordered[1].clone();
        let (source_slug, target_slug) = if source_legacy.contains("alpha") {
            ("alpha", "beta")
        } else {
            ("beta", "alpha")
        };
        seed_raw_edge(&store, ns, &source_legacy, "RELATES_TO", &target_legacy).await;
        let canonical_source = concept_row_id(ns, source_slug, 1);
        let canonical_target = concept_row_id(ns, target_slug, 1);

        let hook = migration_commit_hook::arm(ns, &target_legacy);
        let store_for_task = Arc::clone(&store);
        let ns_owned = ns.to_string();
        let task = tokio::spawn(async move {
            migrate_legacy_taxonomy_row_ids(&store_for_task, &ns_owned, false).await
        });
        migration_commit_hook::wait_until_arrived();

        assert!(
            store.get(ns, &canonical_source).await.unwrap().is_some(),
            "source row must migrate before the target batch pauses"
        );
        let (_, retired_source) = store
            .get(ns, &source_legacy)
            .await
            .unwrap()
            .expect("source row");
        assert_eq!(retired_source.metadata["superseded_by"], canonical_source);
        assert!(retired_source.metadata.get("valid_to").is_some());

        let other_slug = format!("{source_slug}-other");
        let mut reactivated = retired_source.metadata.clone();
        if let Some(obj) = reactivated.as_object_mut() {
            obj.remove("superseded_by");
            obj.remove("valid_to");
            obj.remove("migrated_to_canonical_id");
            obj.insert("slug".to_string(), json!(other_slug));
            if let Some(concept) = obj.get_mut("concept").and_then(|v| v.as_object_mut()) {
                concept.insert("slug".to_string(), json!(other_slug));
            }
        }
        rewrite_stored_row_metadata(&store, ns, &source_legacy, &reactivated).await;
        drop(hook);

        let report = task.await.expect("join").expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(target_legacy.as_str()) && d.contains("CAS/conflict")),
            "reactivated migrated-source head must conflict: {:?}",
            report.details
        );
        assert!(
            store.get(ns, &canonical_target).await.unwrap().is_none(),
            "conflicted target batch must not create its canonical row"
        );
        let (_, target_row) = store
            .get(ns, &target_legacy)
            .await
            .unwrap()
            .expect("target row");
        assert!(target_row.metadata.get("superseded_by").is_none());
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            edges.iter().any(|(from, rel, to, _)| from == &source_legacy
                && rel == "RELATES_TO"
                && to == &target_legacy),
            "aborted target batch must leave the legacy edge intact: {edges:?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(from, _, to, _)| from == &canonical_source && to == &canonical_target),
            "aborted target batch must not add the canonical edge: {edges:?}"
        );
        let (_, source_after) = store
            .get(ns, &source_legacy)
            .await
            .unwrap()
            .expect("legacy source row");
        assert!(source_after.metadata.get("superseded_by").is_none());
        assert!(source_after.metadata.get("valid_to").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_ids_dry_run_tracks_staged_sources_without_writing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "dry.run.sources";
        store.init(ns).await.expect("init");

        let alpha_legacy = "concept-dry~2erun~2esources--alpha-v1";
        let beta_legacy = "concept-dry~2erun~2esources--beta-v1";
        seed_raw_taxonomy_row(&store, ns, alpha_legacy, "concept", Some("alpha")).await;
        seed_raw_taxonomy_row(&store, ns, beta_legacy, "concept", Some("beta")).await;
        let ordered: Vec<String> = store
            .list(ns, None, None)
            .await
            .expect("list")
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ordered.len(), 2, "{ordered:?}");
        let source_legacy = ordered[0].clone();
        let target_legacy = ordered[1].clone();
        let (source_slug, target_slug) = if source_legacy.contains("alpha") {
            ("alpha", "beta")
        } else {
            ("beta", "alpha")
        };
        seed_raw_edge(&store, ns, &source_legacy, "RELATES_TO", &target_legacy).await;
        let canonical_source = concept_row_id(ns, source_slug, 1);
        let canonical_target = concept_row_id(ns, target_slug, 1);

        let dry = migrate_legacy_taxonomy_row_ids(&store, ns, true)
            .await
            .expect("dry run");
        assert_eq!(dry.failed, 0, "{:?}", dry.details);
        assert_eq!(dry.conflicts, 0, "{:?}", dry.details);
        assert_eq!(dry.migrated, 2, "{:?}", dry.details);
        assert!(store.get(ns, &canonical_source).await.unwrap().is_none());
        assert!(store.get(ns, &canonical_target).await.unwrap().is_none());
        for legacy in [&source_legacy, &target_legacy] {
            let (_, row) = store.get(ns, legacy).await.unwrap().expect("legacy row");
            assert!(row.metadata.get("superseded_by").is_none());
        }
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(edges.iter().any(|(from, rel, to, _)| from == &source_legacy
            && rel == "RELATES_TO"
            && to == &target_legacy));
        assert!(!edges
            .iter()
            .any(|(from, _, to, _)| from == &canonical_source && to == &canonical_target));

        let real = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("real run");
        assert_eq!(real.failed, 0, "{:?}", real.details);
        assert_eq!(real.conflicts, 0, "{:?}", real.details);
        assert_eq!(real.migrated, 2, "{:?}", real.details);
        assert!(store.get(ns, &canonical_source).await.unwrap().is_some());
        assert!(store.get(ns, &canonical_target).await.unwrap().is_some());
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(edges
            .iter()
            .any(|(from, rel, to, _)| from == &canonical_source
                && rel == "RELATES_TO"
                && to == &canonical_target));
        assert!(
            !edges.iter().any(|(from, rel, to, _)| from == &source_legacy
                && rel == "RELATES_TO"
                && to == &target_legacy)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn migrate_legacy_ids_failed_commit_leaves_tracked_state_for_next_batch() {
        let _serial = MIGRATION_HOOK_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "hook.rollback.one";
        store.init(ns).await.expect("init");

        let alpha_legacy = "concept-hook~2erollback~2eone--alpha-v1";
        let beta_legacy = "concept-hook~2erollback~2eone--beta-v1";
        seed_raw_taxonomy_row(&store, ns, alpha_legacy, "concept", Some("alpha")).await;
        seed_raw_taxonomy_row(&store, ns, beta_legacy, "concept", Some("beta")).await;
        let ordered: Vec<String> = store
            .list(ns, None, None)
            .await
            .expect("list")
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ordered.len(), 2, "{ordered:?}");
        let source_legacy = ordered[0].clone();
        let target_legacy = ordered[1].clone();
        let (source_slug, target_slug) = if source_legacy.contains("alpha") {
            ("alpha", "beta")
        } else {
            ("beta", "alpha")
        };
        seed_raw_edge(&store, ns, &source_legacy, "RELATES_TO", &target_legacy).await;
        let canonical_source = concept_row_id(ns, source_slug, 1);
        let canonical_target = concept_row_id(ns, target_slug, 1);

        store.set_action_batch_fail_after_writes(Some(0));
        let hook = migration_commit_hook::arm(ns, &target_legacy);
        let store_for_task = Arc::clone(&store);
        let ns_owned = ns.to_string();
        let task = tokio::spawn(async move {
            migrate_legacy_taxonomy_row_ids(&store_for_task, &ns_owned, false).await
        });
        migration_commit_hook::wait_until_arrived();

        assert!(
            store.get(ns, &canonical_source).await.unwrap().is_none(),
            "failed first batch must roll back its canonical row"
        );
        let (_, source_during) = store.get(ns, &source_legacy).await.unwrap().unwrap();
        assert!(source_during.metadata.get("superseded_by").is_none());

        store.set_action_batch_fail_after_writes(None);
        drop(hook);

        let report = task.await.expect("join").expect("migrate");
        assert_eq!(
            report.failed, 1,
            "only the faulted first batch must fail: {:?}",
            report.details
        );
        assert_eq!(
            report.conflicts, 0,
            "next batch must not see stale pre-commit source heads: {:?}",
            report.details
        );
        assert_eq!(
            report.migrated, 1,
            "second batch must commit after the first rolled back: {:?}",
            report.details
        );
        assert!(
            report
                .details
                .iter()
                .any(|d| d.starts_with(&format!("fail {source_legacy}"))),
            "failed batch must name the source row: {:?}",
            report.details
        );
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(&format!("migrated {target_legacy} -> {canonical_target}"))),
            "successful second batch must migrate the target row: {:?}",
            report.details
        );
        assert!(store.get(ns, &canonical_source).await.unwrap().is_none());
        let (_, source_after) = store.get(ns, &source_legacy).await.unwrap().unwrap();
        assert!(source_after.metadata.get("superseded_by").is_none());
        let (_, target_after) = store.get(ns, &target_legacy).await.unwrap().unwrap();
        assert_eq!(target_after.metadata["superseded_by"], canonical_target);

        let rerun = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("rerun");
        assert_eq!(rerun.failed, 0, "{:?}", rerun.details);
        assert_eq!(rerun.conflicts, 0, "{:?}", rerun.details);
        assert_eq!(rerun.migrated, 1, "{:?}", rerun.details);
        assert!(store.get(ns, &canonical_source).await.unwrap().is_some());
    }

    struct DummyEmbedder(usize);
    #[async_trait::async_trait]
    impl Embedder for DummyEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.1; self.0])
        }
        fn dimensions(&self) -> usize {
            self.0
        }
    }

    fn sec(principal: &str) -> ActionSecurityContext {
        ActionSecurityContext {
            session_id: None,
            authenticated_principal: principal.to_string(),
            requested_principal: Some(principal.to_string()),
        }
    }

    /// Seed a row straight into the engine with a spelling the strict write
    /// gate would refuse today. Older databases hold exactly these rows.
    async fn seed_raw_taxonomy_row(
        store: &LadybugStore,
        namespace: &str,
        id: &str,
        memory_type: &str,
        slug: Option<&str>,
    ) {
        let metadata = match memory_type {
            "thesis" => json!({"thesis_version": 1, "valid_from": 0}),
            "concept" => json!({
                "concept": {
                    "slug": slug.unwrap_or("core-concept"),
                    "pref_label": "Seeded Label",
                    "definition": "Seeded definition"
                },
                "concept_version": 1,
                "valid_from": 0
            }),
            _ => json!({}),
        };
        let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: 'seeded {}', user_id: 'alice', memory_type: '{}', agent_name: '', location: '', location_lines: '', metadata: '{}'}})",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            memory_type,
            memory_type,
            crate::store::ladybug::escape_ladybug_string(&metadata.to_string()),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("seed the raw taxonomy row");
    }

    async fn seed_raw_taxonomy_row_with_metadata(
        store: &LadybugStore,
        namespace: &str,
        id: &str,
        memory_type: &str,
        metadata: serde_json::Value,
    ) {
        let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: 'seeded {}', user_id: 'alice', memory_type: '{}', agent_name: '', location: '', location_lines: '', metadata: '{}'}})",
            crate::store::ladybug::escape_ladybug_string(id),
            crate::store::ladybug::escape_ladybug_string(namespace),
            memory_type,
            memory_type,
            crate::store::ladybug::escape_ladybug_string(&metadata.to_string()),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("seed the raw taxonomy row (custom metadata)");
    }

    /// Create one graph edge directly: the raw legacy spellings the migration
    /// must repair only exist in databases written before the strict gate.
    async fn seed_raw_edge(
        store: &LadybugStore,
        namespace: &str,
        source: &str,
        relation: &str,
        target: &str,
    ) {
        let query = format!(
            "MATCH (a:Memory {{id: '{}', namespace: '{}'}}), (b:Memory {{id: '{}', namespace: '{}'}}) CREATE (a)-[:{} {{source: '{}', valid_from: 0, valid_to: 0, generation: 0, extractor: 'test', evidence_id: '{}'}}]->(b)",
            crate::store::ladybug::escape_ladybug_string(source),
            crate::store::ladybug::escape_ladybug_string(namespace),
            crate::store::ladybug::escape_ladybug_string(target),
            crate::store::ladybug::escape_ladybug_string(namespace),
            relation,
            crate::store::ladybug::escape_ladybug_string(namespace),
            crate::store::ladybug::escape_ladybug_string(source),
        );
        store
            .with_conn(move |conn| {
                conn.query(&query)?;
                Ok(())
            })
            .await
            .expect("seed the raw edge");
    }

    #[derive(Clone, Debug)]
    enum FaultGetOverride {
        Missing,
        Row(MemoryPayload),
    }

    /// Fault rules for [`FaultStore`]. Occurrences are 1-based per operation;
    /// `get` occurrences are counted per row id. List rules count successful and
    /// injected list calls alike.
    #[derive(Clone, Debug)]
    enum MigrationFaultRule {
        ListErr {
            occurrence: usize,
            outer: &'static str,
            inner: &'static str,
        },
        ListReorder {
            occurrence: usize,
            ids: Vec<String>,
        },
        ListEdgesErr {
            occurrence: usize,
            outer: &'static str,
            inner: &'static str,
        },
        GetErr {
            id: String,
            occurrence: usize,
            outer: &'static str,
            inner: &'static str,
        },
        GetOverride {
            id: String,
            occurrence: usize,
            result: FaultGetOverride,
        },
        CommitConflict {
            occurrence: usize,
        },
        CommitStorage {
            occurrence: usize,
            message: &'static str,
        },
    }

    #[derive(Default)]
    struct FaultCounts {
        list: usize,
        list_edges: usize,
        get: BTreeMap<String, usize>,
        commit_attempts: usize,
        successful_commits: usize,
    }

    struct FaultStore<'a> {
        inner: &'a LadybugStore,
        rules: Vec<MigrationFaultRule>,
        counts: std::sync::Mutex<FaultCounts>,
    }

    impl<'a> FaultStore<'a> {
        fn new(inner: &'a LadybugStore, rules: Vec<MigrationFaultRule>) -> Self {
            Self {
                inner,
                rules,
                counts: std::sync::Mutex::new(FaultCounts::default()),
            }
        }

        fn stats(&self) -> (usize, usize, usize, usize) {
            let counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
            (
                counts.list_edges,
                counts.commit_attempts,
                counts.successful_commits,
                counts.get.values().sum(),
            )
        }
    }

    fn fault_chain(outer: &'static str, inner: &'static str) -> anyhow::Error {
        anyhow::anyhow!("{inner}").context(outer.to_string())
    }

    #[async_trait::async_trait]
    impl<'a> TaxonomyMigrationStore for FaultStore<'a> {
        async fn list_for_migration(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            let occurrence = {
                let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
                counts.list += 1;
                counts.list
            };
            for rule in &self.rules {
                match rule {
                    MigrationFaultRule::ListErr {
                        occurrence: n,
                        outer,
                        inner,
                    } if *n == occurrence => return Err(fault_chain(outer, inner)),
                    _ => {}
                }
            }
            let mut rows = VectorStore::list(self.inner, namespace, user_id, memory_type).await?;
            for rule in &self.rules {
                if let MigrationFaultRule::ListReorder { occurrence: n, ids } = rule {
                    if *n == occurrence {
                        rows.sort_by_key(|row| {
                            ids.iter()
                                .position(|id| id == &row.id)
                                .unwrap_or(usize::MAX)
                        });
                    }
                }
            }
            Ok(rows)
        }

        async fn get_for_migration(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            let occurrence = {
                let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
                let count = counts.get.entry(id.to_string()).or_insert(0);
                *count += 1;
                *count
            };
            for rule in &self.rules {
                match rule {
                    MigrationFaultRule::GetErr {
                        id: target,
                        occurrence: n,
                        outer,
                        inner,
                    } if target == id && *n == occurrence => {
                        return Err(fault_chain(outer, inner));
                    }
                    MigrationFaultRule::GetOverride {
                        id: target,
                        occurrence: n,
                        result,
                    } if target == id && *n == occurrence => {
                        return Ok(match result {
                            FaultGetOverride::Missing => None,
                            FaultGetOverride::Row(payload) => {
                                Some((vec![0.0_f32; 4], payload.clone()))
                            }
                        });
                    }
                    _ => {}
                }
            }
            VectorStore::get(self.inner, namespace, id).await
        }

        async fn list_edges_for_migration(
            &self,
            namespace: &str,
        ) -> anyhow::Result<Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)>>
        {
            let occurrence = {
                let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
                counts.list_edges += 1;
                counts.list_edges
            };
            for rule in &self.rules {
                if let MigrationFaultRule::ListEdgesErr {
                    occurrence: n,
                    outer,
                    inner,
                } = rule
                {
                    if *n == occurrence {
                        return Err(fault_chain(outer, inner));
                    }
                }
            }
            VectorStore::list_edges(self.inner, namespace).await
        }

        fn get_ontology_for_migration(&self, namespace: &str) -> crate::rdf::OntologyIndex {
            self.inner.get_ontology(namespace)
        }

        fn configured_dimensions_for_migration(&self) -> usize {
            self.inner.configured_dimensions()
        }

        async fn commit_action_batch_for_migration(
            &self,
            namespace: &str,
            batch: ActionWriteSet,
        ) -> std::result::Result<(), ActionError> {
            let occurrence = {
                let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
                counts.commit_attempts += 1;
                counts.commit_attempts
            };
            for rule in &self.rules {
                match rule {
                    MigrationFaultRule::CommitConflict { occurrence: n } if *n == occurrence => {
                        return Err(ActionError::ConflictWithNewerVersion {
                            receipt_id: format!("test-receipt-{occurrence}"),
                            superseded_by: format!("test-head-{occurrence}"),
                        });
                    }
                    MigrationFaultRule::CommitStorage {
                        occurrence: n,
                        message,
                    } if *n == occurrence => {
                        return Err(ActionError::Storage((*message).to_string()));
                    }
                    _ => {}
                }
            }
            let result = LadybugStore::commit_action_batch(self.inner, namespace, batch).await;
            if result.is_ok() {
                let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
                counts.successful_commits += 1;
            }
            result
        }
    }

    fn concept_batch(_namespace: &str, id: &str, slug: &str) -> ActionWriteSet {
        let payload = MemoryPayload {
            content: format!("concept {slug}"),
            user_id: "alice".to_string(),
            memory_type: "concept".to_string(),
            agent_name: Some("test".to_string()),
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "concept": {
                    "slug": slug,
                    "pref_label": "Race Label",
                    "definition": "Race definition"
                },
                "concept_version": 1,
                "valid_from": 0
            }),
        };
        ActionWriteSet {
            expected_heads: vec![ExpectedHead::AbsentOrInactive {
                row_id: id.to_string(),
            }],
            writes: vec![StagedMemoryWrite {
                id: id.to_string(),
                vector: vec![0.1; 4],
                payload,
            }],
            edge_deltas: Vec::new(),
        }
    }

    #[tokio::test]
    async fn legacy_tilde_taxonomy_rows_upgrade_to_canonical_successors() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        seed_raw_taxonomy_row(&store, ns, "thesis-team~2eproj--v1", "thesis", None).await;
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            Some("core-concept"),
        )
        .await;

        let thesis = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Upgrade the tilde thesis".to_string()),
                direction: Some("Canonical successor".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis must retire the pre-PR tilde row");
        assert_eq!(thesis["thesis_id"], thesis_row_id(ns, 2));
        assert_eq!(thesis["thesis_id"], "thesis-team.2e.proj--v2");
        assert_eq!(thesis["superseded_id"], "thesis-team~2eproj--v1");
        assert_eq!(
            store
                .get(ns, "thesis-team~2eproj--v1")
                .await
                .unwrap()
                .unwrap()
                .1
                .metadata["superseded_by"],
            "thesis-team.2e.proj--v2"
        );

        let concept = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("core-concept".to_string()),
                pref_label: Some("Core Concept".to_string()),
                definition: Some("Canonical successor definition".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("upsert_concept must retire the pre-PR tilde row");
        assert_eq!(concept["concept_id"], concept_row_id(ns, "core-concept", 2));
        assert_eq!(
            concept["concept_id"],
            "concept-team.2e.proj--core-concept-v2"
        );
        assert_eq!(
            concept["superseded_id"],
            "concept-team~2eproj--core-concept-v1"
        );
        assert_eq!(
            store
                .get(ns, "concept-team~2eproj--core-concept-v1")
                .await
                .unwrap()
                .unwrap()
                .1
                .metadata["superseded_by"],
            "concept-team.2e.proj--core-concept-v2"
        );
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_migrates_active_rows_idempotently() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        seed_raw_taxonomy_row(&store, ns, "thesis-team~2eproj--v1", "thesis", None).await;
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            Some("core-concept"),
        )
        .await;
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team~2eproj--sibling-concept-v1",
            "concept",
            Some("sibling-concept"),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migration");
        assert_eq!(report.scanned, 3, "{:?}", report.details);
        assert_eq!(report.migrated, 3, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        // Presence, not activity (#746 P2-2): migrated rows are retired, never
        // deleted, so even a fully successful migration still counts them and
        // can never report 0. An operator reads this as "what the census
        // still holds", not "what still runs".
        assert_eq!(
            report.legacy_ids_remaining,
            Some(3),
            "successful migration still sees the retired legacy rows: {:?}",
            report.details
        );

        let thesis_id = thesis_row_id(ns, 1);
        let concept_a = concept_row_id(ns, "core-concept", 1);
        let concept_b = concept_row_id(ns, "sibling-concept", 1);

        let (_, thesis) = store.get(ns, &thesis_id).await.unwrap().unwrap();
        assert_eq!(
            thesis.metadata["migrated_from_legacy_id"],
            "thesis-team~2eproj--v1"
        );
        assert!(thesis.metadata.get("superseded_by").is_none());
        assert!(thesis.metadata.get("valid_to").is_none());

        let (_, old_thesis) = store
            .get(ns, "thesis-team~2eproj--v1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old_thesis.metadata["superseded_by"], thesis_id);
        assert_eq!(old_thesis.metadata["migrated_to_canonical_id"], thesis_id);
        assert!(old_thesis.metadata.get("valid_to").is_some());

        let (_, c1) = store.get(ns, &concept_a).await.unwrap().unwrap();
        assert_eq!(
            c1.metadata["migrated_from_legacy_id"],
            "concept-team~2eproj--core-concept-v1"
        );
        let (_, c2) = store.get(ns, &concept_b).await.unwrap().unwrap();
        assert_eq!(
            c2.metadata["migrated_from_legacy_id"],
            "concept-team~2eproj--sibling-concept-v1"
        );

        // idempotent rerun
        let report2 = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("rerun");
        assert_eq!(report2.migrated, 0, "{:?}", report2.details);
        assert_eq!(report2.conflicts, 0, "{:?}", report2.details);
        assert_eq!(report2.failed, 0, "{:?}", report2.details);
        assert_eq!(
            report2.skipped, 6,
            "three canonical rows and three retired legacy rows must be skipped: {:?}",
            report2.details
        );
        assert_eq!(
            report2.legacy_ids_remaining,
            Some(3),
            "presence is stable across a rerun: retirement never removes"
        );
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_binds_nested_concept_slug_to_id_segment() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        // #619: the ID segment is the authority for canonical identity. A nested
        // metadata slug may only refine spelling (normalize to the same DR-2
        // slug); it can never replace the identity the ID asserts.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            json!({
                "concept": {
                    "slug": "Core_Concept",
                    "pref_label": "Seeded Label",
                    "definition": "Seeded definition"
                },
                "concept_version": 1,
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.scanned, 1, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);

        let canonical_id = concept_row_id(ns, "core-concept", 1);
        assert_eq!(canonical_id, "concept-team.2e.proj--core-concept-v1");
        assert!(store.get(ns, &canonical_id).await.unwrap().is_some());
        // The metadata slug never mints a canonical under a different identity.
        assert!(store
            .get(ns, &concept_row_id(ns, "memory-architecture", 1))
            .await
            .unwrap()
            .is_none());
        let (_, old) = store
            .get(ns, "concept-team~2eproj--core-concept-v1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.metadata["superseded_by"], canonical_id);
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_handles_dotted_and_hyphen_namespaces() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "a-b.c";
        store.init(ns).await.expect("init");
        // legacy tilde-escaped namespace token for a-b.c -> a~2db~2ec
        seed_raw_taxonomy_row(&store, ns, "thesis-a~2db~2ec--v1", "thesis", None).await;
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-a~2db~2ec--core-concept-v1",
            "concept",
            Some("core-concept"),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 2, "{:?}", report.details);

        let thesis = thesis_row_id(ns, 1);
        let concept = concept_row_id(ns, "core-concept", 1);
        assert!(store.get(ns, &thesis).await.unwrap().is_some());
        assert!(store.get(ns, &concept).await.unwrap().is_some());
        let (_, old) = store
            .get(ns, "thesis-a~2db~2ec--v1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.metadata["superseded_by"], thesis);
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_dry_run_and_canonical_active_conflict() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let legacy_id = "thesis-team~2eproj--v1";
        let canonical = thesis_row_id(ns, 1);
        seed_raw_taxonomy_row(&store, ns, legacy_id, "thesis", None).await;

        let dry = migrate_legacy_taxonomy_row_ids(&store, ns, true)
            .await
            .expect("dry-run");
        assert_eq!(dry.migrated, 1, "{:?}", dry.details);
        assert_eq!(dry.failed, 0, "{:?}", dry.details);
        assert_eq!(dry.conflicts, 0, "{:?}", dry.details);
        assert!(store.get(ns, &canonical).await.unwrap().is_none());
        let (_, legacy) = store.get(ns, legacy_id).await.unwrap().unwrap();
        assert!(legacy.metadata.get("superseded_by").is_none());
        assert!(legacy.metadata.get("migrated_to_canonical_id").is_none());
        assert!(
            legacy.metadata.get("valid_to").is_none(),
            "dry-run must never write: {:?}",
            legacy.metadata
        );

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);

        let report2 = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("rerun");
        assert_eq!(report2.migrated, 0, "{:?}", report2.details);
        assert_eq!(report2.conflicts, 0, "{:?}", report2.details);

        // canonical-already-active case: retire legacy only (no dual active)
        let ns2 = "team.proj2";
        store.init(ns2).await.expect("init ns2");
        let legacy2 = "thesis-team~2eproj2--v1";
        let canonical2 = thesis_row_id(ns2, 1);
        seed_raw_taxonomy_row(&store, ns2, &canonical2, "thesis", None).await;
        seed_raw_taxonomy_row(&store, ns2, legacy2, "thesis", None).await;
        let report3 = migrate_legacy_taxonomy_row_ids(&store, ns2, false)
            .await
            .expect("migrate conflict case");
        assert_eq!(report3.failed, 0, "{:?}", report3.details);
        assert_eq!(report3.conflicts, 0, "{:?}", report3.details);
        assert_eq!(report3.migrated, 1, "{:?}", report3.details);
        let (_, canon) = store.get(ns2, &canonical2).await.unwrap().unwrap();
        assert!(canon.metadata.get("superseded_by").is_none());
        let (_, old) = store.get(ns2, legacy2).await.unwrap().unwrap();
        assert_eq!(old.metadata["superseded_by"], canonical2);
        assert_eq!(old.metadata["migrated_to_canonical_id"], canonical2);
        assert!(old.metadata.get("valid_to").is_some());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_uses_activity_predicate_not_valid_to_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        // `valid_to: 0` means "never expires" under `is_active_payload`; the old
        // valid_to-only check skipped it, stranding the tilde ID. It must migrate.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "thesis-team~2eproj--v1",
            "thesis",
            json!({"thesis_version": 1, "valid_from": 0, "valid_to": 0}),
        )
        .await;

        // A nonempty `superseded_by` marks the row inactive; the old valid_to-only
        // check migrated it, then the canonical copy dropped the marker and
        // resurrected the historical row. It must be skipped.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "thesis-team~2eproj--v2",
            "thesis",
            json!({"thesis_version": 2, "valid_from": 0, "superseded_by": "thesis-team.2e.proj--v99"}),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.skipped, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);

        let canonical = thesis_row_id(ns, 1);
        assert!(store.get(ns, &canonical).await.unwrap().is_some());
        let (_, old) = store
            .get(ns, "thesis-team~2eproj--v1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.metadata["superseded_by"], canonical);
        assert_eq!(old.metadata["migrated_to_canonical_id"], canonical);

        // The superseded-by row was left untouched: no canonical copy, no retire.
        let (_, retired) = store
            .get(ns, "thesis-team~2eproj--v2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retired.metadata["superseded_by"],
            "thesis-team.2e.proj--v99"
        );
        assert!(retired.metadata.get("migrated_to_canonical_id").is_none());
        assert!(store
            .get(ns, &thesis_row_id(ns, 2))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_skips_foreign_mesh_rows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        // A legacy tilde thesis row carrying foreign mesh provenance is not ours
        // to rewrite: migration must skip it, not retire it or copy it.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "thesis-team~2eproj--v1",
            "thesis",
            json!({"thesis_version": 1, "valid_from": 0, "mesh": {"origin": "foreign"}}),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.skipped, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        // #672 Q7: the sovereign skip must be visible in the report, not only
        // implied by the untouched row.
        assert_eq!(report.sovereign_skipped, 1, "{:?}", report.details);

        // Row untouched: still active, no canonical successor, no retire markers.
        let (_, row) = store
            .get(ns, "thesis-team~2eproj--v1")
            .await
            .unwrap()
            .unwrap();
        assert!(row.metadata.get("superseded_by").is_none());
        assert!(row.metadata.get("migrated_to_canonical_id").is_none());
        assert!(store
            .get(ns, &thesis_row_id(ns, 1))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_ids_rejects_foreign_canonical_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let legacy_id = "thesis-team~2eproj--v1";
        let canonical = thesis_row_id(ns, 1);
        // Canonical target exists but is foreign/restricted -> must refuse migration.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            &canonical,
            "thesis",
            json!({"thesis_version": 1, "valid_from": 0, "mesh": {"origin": "foreign"}}),
        )
        .await;
        seed_raw_taxonomy_row(&store, ns, legacy_id, "thesis", None).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migration must report, not abort");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("incompatible type/ownership; refusing migration")),
            "{:?}",
            report.details
        );
        // Legacy untouched (no retirement marker).
        let (_, old) = store.get(ns, legacy_id).await.unwrap().unwrap();
        assert!(old.metadata.get("superseded_by").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_ids_rejects_wrong_type_canonical_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let legacy_id = "thesis-team~2eproj--v1";
        let canonical = thesis_row_id(ns, 1);
        // Canonical target exists but is wrong memory type.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            &canonical,
            "fact",
            json!({"thesis_version": 1, "valid_from": 0}),
        )
        .await;
        seed_raw_taxonomy_row(&store, ns, legacy_id, "thesis", None).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migration must report, not abort");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("incompatible type/ownership; refusing migration")),
            "{:?}",
            report.details
        );
        let (_, old) = store.get(ns, legacy_id).await.unwrap().unwrap();
        assert!(old.metadata.get("superseded_by").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_ids_rejects_type_mismatch_canonical_target() {
        // F-P2-8 clause 3: the canonical row is a valid taxonomy type, so only
        // the legacy/canonical type equality check can refuse this migration.
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let legacy_id = "thesis-team~2eproj--v1";
        let canonical = thesis_row_id(ns, 1);
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            &canonical,
            "concept",
            json!({
                "concept": {
                    "slug": "core-concept",
                    "pref_label": "Seeded Label",
                    "definition": "Seeded definition"
                },
                "concept_version": 1,
                "valid_from": 0
            }),
        )
        .await;
        seed_raw_taxonomy_row(&store, ns, legacy_id, "thesis", None).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migration must report, not abort");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("incompatible type/ownership; refusing migration")),
            "{:?}",
            report.details
        );
        let (_, old) = store.get(ns, legacy_id).await.unwrap().unwrap();
        assert!(old.metadata.get("superseded_by").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_ids_reports_inactive_canonical_target() {
        // F-P2-8: an existing but inactive canonical row must be named as such,
        // not silently treated like an active target or an absent one.
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let legacy_id = "thesis-team~2eproj--v1";
        let canonical = thesis_row_id(ns, 1);
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            &canonical,
            "thesis",
            json!({"thesis_version": 1, "valid_from": 0, "valid_to": 1}),
        )
        .await;
        seed_raw_taxonomy_row(&store, ns, legacy_id, "thesis", None).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migration must report, not abort");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("exists but is inactive; refusing to retire active legacy row")),
            "{:?}",
            report.details
        );
        let (_, old) = store.get(ns, legacy_id).await.unwrap().unwrap();
        assert!(old.metadata.get("superseded_by").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_rejects_non_dr2_concept_slug() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            Some("Bad Slug"),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migration must report, not abort");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.failed, 1, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);

        // No non-DR-2 canonical row was minted; the legacy row is untouched.
        let concepts = store.list(ns, None, Some("concept")).await.expect("list");
        assert_eq!(concepts.len(), 1, "{concepts:?}");
        assert_eq!(concepts[0].id, "concept-team~2eproj--core-concept-v1");
        assert!(concepts[0].payload.metadata.get("superseded_by").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_migrates_pre_namespace_thesis_ids() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        // Pre-namespace spelling: no namespace token at all.
        seed_raw_taxonomy_row(&store, ns, "thesis-v1", "thesis", None).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);

        let canonical = thesis_row_id(ns, 1);
        let (_, thesis) = store.get(ns, &canonical).await.unwrap().unwrap();
        assert_eq!(thesis.metadata["migrated_from_legacy_id"], "thesis-v1");
        let (_, old) = store.get(ns, "thesis-v1").await.unwrap().unwrap();
        assert_eq!(old.metadata["superseded_by"], canonical);

        let rerun = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("rerun");
        assert_eq!(rerun.migrated, 0, "{:?}", rerun.details);
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_supersedes_older_concept_versions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        // Two live versions of one slug: only the newest may stay active.
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            Some("core-concept"),
        )
        .await;
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v2",
            "concept",
            Some("core-concept"),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 2, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);

        let v1 = concept_row_id(ns, "core-concept", 1);
        let v2 = concept_row_id(ns, "core-concept", 2);
        let (_, p1) = store.get(ns, &v1).await.unwrap().unwrap();
        assert_eq!(p1.metadata["superseded_by"], v2);
        assert!(p1.metadata["valid_to"].as_i64().unwrap() > 0);
        assert_eq!(p1.metadata["concept_version"], 1);
        let (_, p2) = store.get(ns, &v2).await.unwrap().unwrap();
        assert!(p2.metadata.get("superseded_by").is_none());
        assert_eq!(p2.metadata["concept_version"], 2);

        let now_ts = chrono::Utc::now().timestamp();
        let active: Vec<_> = store
            .list(ns, None, Some("concept"))
            .await
            .expect("list")
            .into_iter()
            .filter(|row| is_active_payload(&row.payload, now_ts))
            .collect();
        assert_eq!(active.len(), 1, "{active:?}");
        assert_eq!(active[0].id, v2);
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_preserves_skos_links_and_guards_non_row_refs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        // Already-canonical neighbours: slug targets resolve to real rows.
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team.2e.proj--parent-concept-v1",
            "concept",
            Some("parent-concept"),
        )
        .await;
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team.2e.proj--sibling-concept-v1",
            "concept",
            Some("sibling-concept"),
        )
        .await;
        // Legacy row whose SKOS/ref fields mix slugs, row ids, URLs and bare
        // paths: only resolvable row targets may reach the batch.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            json!({
                "concept": {
                    "slug": "core-concept",
                    "pref_label": "Core",
                    "definition": "Core definition",
                    "broader": ["parent-concept"],
                    "related": ["sibling-concept"],
                    "evidence_refs": ["https://example.invalid/evidence", "sibling-concept"]
                },
                "governs": ["src/rdf/taxonomy.rs"],
                "depends_on": ["not-a-row"],
                "supersedes": "thesis-v1",
                "concept_version": 1,
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);

        let core = concept_row_id(ns, "core-concept", 1);
        let parent = concept_row_id(ns, "parent-concept", 1);
        let sibling = concept_row_id(ns, "sibling-concept", 1);
        let edges = store.list_edges(ns).await.expect("edges");
        for target in [&parent, &sibling] {
            assert!(
                edges.iter().any(|(from, relation, to, _)| from == &core
                    && relation == "RELATES_TO"
                    && to == target),
                "missing RELATES_TO {core} -> {target}: {edges:?}"
            );
        }
        assert!(
            !edges
                .iter()
                .any(|(_, _, to, _)| to.contains("example.invalid") || to == "src/rdf/taxonomy.rs"),
            "non-row refs must never become endpoints: {edges:?}"
        );
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_rewrites_incoming_edges() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let source = concept_row_id(ns, "source-concept", 1);
        seed_raw_taxonomy_row(&store, ns, &source, "concept", Some("source-concept")).await;
        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        seed_raw_edge(&store, ns, &source, "RELATES_TO", legacy).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);

        // The edge another row held into the legacy id follows it to the
        // canonical spelling; nothing is left pointing at the retired row.
        let canonical = concept_row_id(ns, "core-concept", 1);
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            edges.iter().any(|(from, rel, to, _)| from == &source
                && rel == "RELATES_TO"
                && to == &canonical),
            "missing rewritten incoming edge {source} -> {canonical}: {edges:?}"
        );
        assert!(
            !edges.iter().any(|(_, _, to, _)| to == legacy),
            "incoming link still pinned to retired id: {edges:?}"
        );
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_skips_restricted_rows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "thesis-team~2eproj--v1";
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            legacy,
            "thesis",
            json!({
                "thesis_version": 1,
                "valid_from": 0,
                "visible_to": ["bob"]
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.skipped, 1, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        // #672 Q7: restricted rows count as sovereign skips.
        assert_eq!(report.sovereign_skipped, 1, "{:?}", report.details);

        // No canonical row was invented and the restricted row is untouched.
        assert!(store
            .get(ns, &thesis_row_id(ns, 1))
            .await
            .unwrap()
            .is_none());
        let (_, row) = store.get(ns, legacy).await.unwrap().unwrap();
        assert!(row.metadata.get("superseded_by").is_none());
        assert!(row.metadata.get("migrated_to_canonical_id").is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_concurrent_runs_migrate_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;

        // Two operators racing on one legacy row: the CAS on the legacy
        // fingerprint lets exactly one migration through; the loser either
        // sees the retired row and skips, or conflicts.
        let (a, b) = tokio::join!(
            migrate_legacy_taxonomy_row_ids(&store, ns, false),
            migrate_legacy_taxonomy_row_ids(&store, ns, false)
        );
        let a = a.expect("run a");
        let b = b.expect("run b");
        assert_eq!(
            a.migrated + b.migrated,
            1,
            "a={:?} b={:?}",
            a.details,
            b.details
        );
        assert_eq!(
            a.failed + b.failed,
            0,
            "a={:?} b={:?}",
            a.details,
            b.details
        );
        let (winner, loser) = if a.migrated == 1 { (&a, &b) } else { (&b, &a) };
        assert_eq!(
            (winner.migrated, winner.conflicts),
            (1, 0),
            "winner must migrate cleanly: {:?}",
            winner.details
        );
        assert_eq!(
            loser.migrated, 0,
            "loser must not migrate the row twice: {:?}",
            loser.details
        );
        match loser.conflicts {
            0 => {
                let skip_details: Vec<&String> = loser
                    .details
                    .iter()
                    .filter(|d| d.starts_with("skip "))
                    .collect();
                assert_eq!(
                    loser.skipped,
                    skip_details.len(),
                    "every skipped row must have its own detail: {:?}",
                    loser.details
                );
                assert!(
                    matches!(loser.skipped, 1 | 2),
                    "loser sees either the retired legacy row alone or also the active canonical row: {loser:?}"
                );
                if loser.skipped == 2 {
                    assert!(
                        loser
                            .details
                            .iter()
                            .any(|d| d.contains("not a legacy taxonomy id")),
                        "two skipped rows must include the canonical row: {:?}",
                        loser.details
                    );
                }
                assert!(
                    loser
                        .details
                        .iter()
                        .any(|d| d.contains("inactive") || d.contains("retired")),
                    "loser skip detail must name the retired/inactive row: {:?}",
                    loser.details
                );
            }
            1 => {
                assert!(
                    loser.details.iter().any(|d| d.contains("CAS/conflict")),
                    "CAS loser detail must name the conflict: {:?}",
                    loser.details
                );
            }
            other => panic!(
                "loser must either skip cleanly or surface exactly one CAS conflict, got {other}: {:?}",
                loser.details
            ),
        }

        let canonical = concept_row_id(ns, "core-concept", 1);
        let rows = store.list(ns, None, Some("concept")).await.expect("list");
        assert_eq!(
            rows.iter().filter(|row| row.id == canonical).count(),
            1,
            "{rows:?}"
        );
        let (_, old) = store.get(ns, legacy).await.unwrap().unwrap();
        assert_eq!(old.metadata["superseded_by"], canonical);
    }

    #[tokio::test]
    async fn new_concept_beside_a_tilde_sibling_stays_canonical() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        seed_raw_taxonomy_row(
            &store,
            ns,
            "concept-team~2eproj--legacy-slug-v1",
            "concept",
            Some("legacy-slug"),
        )
        .await;

        let fresh = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("fresh-slug".to_string()),
                pref_label: Some("Fresh".to_string()),
                definition: Some("A new concept beside a legacy row".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("a new concept must not be blocked by a tilde sibling");
        assert_eq!(fresh["concept_id"], concept_row_id(ns, "fresh-slug", 1));
        assert_eq!(fresh["concept_id"], "concept-team.2e.proj--fresh-slug-v1");
        assert!(fresh["superseded_id"].is_null());
        assert!(
            store
                .get(ns, "concept-team~2eproj--legacy-slug-v1")
                .await
                .unwrap()
                .is_some(),
            "the unrelated legacy row stays untouched"
        );
    }

    #[tokio::test]
    async fn valid_legacy_token_and_tilde_namespace_upgrade_without_collision() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let literal_ns = "team-2e-proj";
        let dotted_ns = "team.proj";
        store.init(literal_ns).await.expect("init literal");
        store.init(dotted_ns).await.expect("init dotted");
        seed_raw_taxonomy_row(
            &store,
            literal_ns,
            "thesis-team-2e-proj--v1",
            "thesis",
            None,
        )
        .await;
        seed_raw_taxonomy_row(&store, dotted_ns, "thesis-team~2eproj--v1", "thesis", None).await;

        let literal = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: literal_ns.to_string(),
                primary_domain: Some("graph-memory".to_string()),
                mission: Some("Literal namespace mission".to_string()),
                direction: Some("Literal namespace direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("literal namespace upgrade");
        assert_eq!(literal["thesis_id"], "thesis-team-2e-proj--v2");

        let dotted = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: dotted_ns.to_string(),
                primary_domain: Some("graph-memory".to_string()),
                mission: Some("Dotted namespace mission".to_string()),
                direction: Some("Dotted namespace direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("dotted namespace upgrade");
        assert_eq!(dotted["thesis_id"], "thesis-team.2e.proj--v2");
        assert_ne!(literal["thesis_id"], dotted["thesis_id"]);
        assert!(store
            .get(literal_ns, "thesis-team-2e-proj--v2")
            .await
            .unwrap()
            .is_some());
        assert!(store
            .get(dotted_ns, "thesis-team.2e.proj--v2")
            .await
            .unwrap()
            .is_some());
        // Neither upgrade touched the other namespace's row.
        assert!(store
            .get(dotted_ns, "thesis-team-2e-proj--v2")
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get(literal_ns, "thesis-team.2e.proj--v2")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn legacy_tilde_taxonomy_write_cannot_overwrite_another_namespace() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let owner = "tax-legacy-owner";
        let intruder = "tax-legacy-intruder";
        store.init(owner).await.expect("init owner");
        store.init(intruder).await.expect("init intruder");
        seed_raw_taxonomy_row(&store, owner, "thesis-team~2eproj--v1", "thesis", None).await;

        let err = store
            .commit_action_batch(
                intruder,
                ActionWriteSet {
                    expected_heads: Vec::new(),
                    writes: vec![StagedMemoryWrite {
                        id: "thesis-team~2eproj--v1".to_string(),
                        vector: vec![0.1; 4],
                        payload: MemoryPayload {
                            content: "intruder".to_string(),
                            user_id: "alice".to_string(),
                            memory_type: "thesis".to_string(),
                            agent_name: None,
                            location: String::new(),
                            location_lines: String::new(),
                            metadata: json!({"thesis_version": 1}),
                        },
                    }],
                    edge_deltas: Vec::new(),
                },
            )
            .await
            .expect_err("a legacy tilde id owned elsewhere must not be overwritten");
        assert!(
            err.to_string().contains("cross-namespace id collision"),
            "unexpected error: {err}"
        );
        assert!(
            store
                .get(owner, "thesis-team~2eproj--v1")
                .await
                .unwrap()
                .is_some(),
            "the owner's row stays intact"
        );
        assert!(store
            .get(intruder, "thesis-team~2eproj--v1")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn new_legacy_tilde_taxonomy_row_is_never_created() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "tax-no-tilde-create";
        store.init(ns).await.expect("init");
        let err = store
            .commit_action_batch(
                ns,
                ActionWriteSet {
                    expected_heads: Vec::new(),
                    writes: vec![StagedMemoryWrite {
                        id: "thesis-team~2eproj--v1".to_string(),
                        vector: vec![0.1; 4],
                        payload: MemoryPayload {
                            content: "must not exist".to_string(),
                            user_id: "alice".to_string(),
                            memory_type: "thesis".to_string(),
                            agent_name: None,
                            location: String::new(),
                            location_lines: String::new(),
                            metadata: json!({"thesis_version": 1}),
                        },
                    }],
                    edge_deltas: Vec::new(),
                },
            )
            .await
            .expect_err("a legacy tilde id must never be newly created");
        assert!(
            err.to_string().contains("refusing to create"),
            "unexpected error: {err}"
        );
        assert!(store
            .get(ns, "thesis-team~2eproj--v1")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn concurrent_distinct_ids_for_one_slug_commit_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "tax-concurrent-slug";
        store.init(ns).await.expect("init");
        let first_id = concept_row_id(ns, "race-concept", 1);
        let second_id = concept_row_id(ns, "race-concept", 2);
        assert_ne!(first_id, second_id);

        let (first, second) = tokio::join!(
            store.commit_action_batch(ns, concept_batch(ns, &first_id, "race-concept")),
            store.commit_action_batch(ns, concept_batch(ns, &second_id, "race-concept")),
        );
        let successes = [first.is_ok(), second.is_ok()]
            .into_iter()
            .filter(|ok| *ok)
            .count();
        assert_eq!(successes, 1, "exactly one batch must commit");
        let rejected = if first.is_err() {
            first.expect_err("checked")
        } else {
            second.expect_err("checked")
        };
        match rejected {
            ActionError::ConflictWithNewerVersion { superseded_by, .. } => assert!(
                superseded_by.contains("duplicate_active_concept_slug"),
                "unexpected conflict: {superseded_by}"
            ),
            other => panic!("expected a duplicate-slug conflict, got {other:?}"),
        }
        let active = store.list(ns, None, Some("concept")).await.expect("list");
        assert_eq!(active.len(), 1, "the loser must roll back completely");
    }

    #[tokio::test]
    async fn sequential_distinct_ids_for_one_slug_roll_back_duplicate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "tax-sequential-slug";
        store.init(ns).await.expect("init");
        let first_id = concept_row_id(ns, "race-concept", 1);
        let second_id = concept_row_id(ns, "race-concept", 2);

        store
            .commit_action_batch(ns, concept_batch(ns, &first_id, "race-concept"))
            .await
            .expect("first batch commits");
        let err = store
            .commit_action_batch(ns, concept_batch(ns, &second_id, "race-concept"))
            .await
            .expect_err("a second active concept with the same slug must be refused");
        match err {
            ActionError::ConflictWithNewerVersion { superseded_by, .. } => assert!(
                superseded_by.contains("duplicate_active_concept_slug"),
                "unexpected conflict: {superseded_by}"
            ),
            other => panic!("expected a duplicate-slug conflict, got {other:?}"),
        }
        assert!(
            store.get(ns, &second_id).await.unwrap().is_none(),
            "the rejected row must not have been committed"
        );
        assert!(store.get(ns, &first_id).await.unwrap().is_some());
    }

    #[test]
    fn taxonomy_tokens_are_valid_bare_ids_for_dotted_and_double_hyphen_namespaces() {
        for namespace in ["team.proj", "team--proj", "a.b-c..d"] {
            let token = taxonomy_namespace_token(namespace);
            assert!(
                !token.contains('~'),
                "the token must not use a character DR-2 rejects: {token}"
            );
            crate::domain::validate_id(&thesis_row_id(namespace, 1)).unwrap_or_else(|error| {
                panic!("namespace {namespace:?} produced an invalid thesis id: {error}")
            });
            crate::domain::validate_id(&concept_row_id(namespace, "core-concept", 1))
                .unwrap_or_else(|error| {
                    panic!("namespace {namespace:?} produced an invalid concept id: {error}")
                });
        }
        assert_ne!(
            taxonomy_namespace_token("a.b"),
            taxonomy_namespace_token("a-2e-b"),
            "a dotted namespace and a literal escape-looking namespace must not collide"
        );
        // The `.XX.` delimiter is disjoint from every pre-PR token spelling:
        // older tokens used only `[A-Za-z0-9_-]` plus `~` escapes.
        assert_eq!(taxonomy_namespace_token("team.proj"), "team.2e.proj");
        assert_eq!(taxonomy_namespace_token("team-2e-proj"), "team-2e-proj");
        assert_eq!(taxonomy_namespace_token("team--proj"), "team-.2d.proj");
        assert!(taxonomy_namespace_token("team.proj").contains('.'));
        assert_ne!(
            taxonomy_namespace_token("a.2e.b"),
            taxonomy_namespace_token("a.b"),
            "a literal `.2e.` spelling must not alias an escaped dot"
        );
        for pre_pr in ["team.proj", "team--proj", "team~proj", "a.b-c..d"] {
            assert!(
                !taxonomy_namespace_token(pre_pr).contains('~'),
                "new tokens never use the pre-PR tilde escape: {pre_pr:?}"
            );
        }
        let long_namespace = format!("{}{}", "a".repeat(63), ".");
        let long_slug = "s".repeat(64);
        for id in [
            thesis_row_id(&long_namespace, 1),
            concept_row_id(&long_namespace, &long_slug, 1),
        ] {
            assert!(
                id.len() <= 128,
                "generated taxonomy id exceeds DR-2's cap: {} chars ({id})",
                id.len()
            );
            crate::domain::validate_id(&id).unwrap_or_else(|error| {
                panic!("long taxonomy input produced an invalid id: {error}")
            });
        }
    }

    #[test]
    fn generated_concept_ids_stay_within_dr2_for_long_versions() {
        let ns = "a".repeat(64);
        let slug = "s".repeat(64);
        let id = concept_row_id(&ns, &slug, u64::MAX);
        assert!(id.len() <= crate::domain::MAX_ID_CHARS, "{}", id.len());
        crate::domain::validate_id(&id).expect("bounded concept id must be DR-2 valid");
        // Deterministic across concurrent callers of the same slug/version.
        assert_eq!(id, concept_row_id(&ns, &slug, u64::MAX));
        let thesis = thesis_row_id(&ns, u64::MAX);
        assert!(
            thesis.len() <= crate::domain::MAX_ID_CHARS,
            "{}",
            thesis.len()
        );
        crate::domain::validate_id(&thesis).expect("bounded thesis id must be DR-2 valid");
    }

    #[test]
    fn an_existing_escaped_taxonomy_id_keeps_its_spelling_on_upgrade() {
        // A row written by an earlier binary used the pre-change token for a
        // dotted namespace. The next version must stay on that row instead
        // of publishing a second active concept under a different id.
        let legacy = "concept-a-2e-b--core-concept-v1";
        assert_eq!(
            versioned_row_id_from_existing(legacy, 2, "concept"),
            "concept-a-2e-b--core-concept-v2"
        );
        let legacy_thesis = "thesis-a-2e-b--v1";
        assert_eq!(
            versioned_row_id_from_existing(legacy_thesis, 2, "thesis"),
            "thesis-a-2e-b--v2"
        );
    }

    #[tokio::test]
    async fn set_thesis_rejects_ambiguous_registry_rows_p2_5() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-ambig";
        store.init(ns).await.expect("init");
        let p = MemoryPayload {
            content: "relocated".to_string(),
            user_id: "u".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({"domain_registry": {"version": 2, "domains": ["a"]}}),
        };
        store
            .upsert(ns, "z-row", vec![0.0; 4], p.clone())
            .await
            .unwrap();
        store.upsert(ns, "a-row", vec![0.0; 4], p).await.unwrap();
        let err = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Mission".to_string()),
                direction: Some("Direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("AMBIGUOUS_REGISTRY_ROWS"), "{msg}");
        assert!(!msg.contains("z-row,a-row"), "{msg}");
    }

    #[test]
    fn hashed_concept_slugs_never_alias_literal_slugs() {
        let ns = "a".repeat(64);
        let hashed = concept_row_id(&ns, &"s".repeat(64), 1);
        let literal = concept_row_id(&ns, "h9791065143e72360c9cff795b7d2a808", 1);
        assert_ne!(hashed, literal, "literal hash-shaped slug must be escaped");
        assert!(hashed.contains("--h"), "long slug takes the hashed path");
        let escaped = encode_concept_slug("h9791065143e72360c9cff795b7d2a808");
        assert!(escaped.starts_with("h2h-"), "{escaped}");
        assert_ne!(
            escaped,
            encode_concept_slug("h2h-h9791065143e72360c9cff795b7d2a808")
        );
        for id in [hashed, literal] {
            crate::domain::validate_id(&id).expect("generated id stays valid");
        }
    }

    #[tokio::test]
    async fn set_thesis_updates_canonical_unmarked_active_registry_row_p2_5() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-registry-canon";
        store.init(ns).await.expect("init");
        let rid = crate::registry::registry_row_id(ns);
        store.upsert(ns, &rid, vec![0.0; 4], MemoryPayload {
            content: crate::registry::registry_content(ns),
            user_id: "keeper".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({"project_root": "/tmp/tax-canon","domain_registry":{"domains":["existing"]},"custom":"keep"}),
        }).await.unwrap();
        let r = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Mission".to_string()),
                direction: Some("Direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis");
        assert_eq!(r["ok"], true);
        let (_, payload) = store.get(ns, &rid).await.unwrap().expect("registry row");
        assert_eq!(payload.metadata["project_root"], json!("/tmp/tax-canon"));
        assert_eq!(payload.metadata["custom"], json!("keep"));
        let domains = crate::registry::registry_domains(&payload.metadata);
        assert!(domains.iter().any(|d| d == "existing"));
        assert!(domains.iter().any(|d| d == "graph-memory"));
    }

    #[tokio::test]
    async fn set_thesis_updates_relocated_marked_active_registry_row_p2_5() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-registry-relocated";
        store.init(ns).await.expect("init");

        let relocated_id = "relocated-reg";
        store
            .upsert(
                ns,
                relocated_id,
                vec![0.0; 4],
                MemoryPayload {
                    content: "registry".to_string(),
                    user_id: "keeper".to_string(),
                    memory_type: "domain_registry".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "project_root": "/tmp/tax-relocated",
                        "domain_registry": {"domains": ["existing"]},
                        "custom": "keep"
                    }),
                },
            )
            .await
            .unwrap();

        let r = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Mission".to_string()),
                direction: Some("Direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis on relocated active row");
        assert_eq!(r["ok"], true);

        let (_, payload) = store
            .get(ns, relocated_id)
            .await
            .unwrap()
            .expect("relocated row");
        assert_eq!(payload.user_id, "keeper");
        assert_eq!(
            payload.metadata["project_root"],
            json!("/tmp/tax-relocated")
        );
        assert_eq!(payload.metadata["custom"], json!("keep"));
        let domains = crate::registry::registry_domains(&payload.metadata);
        assert!(domains.iter().any(|d| d == "existing"));
        assert!(domains.iter().any(|d| d == "graph-memory"));
        // canonical absent row must not be created as duplicate
        assert!(store
            .get(ns, &crate::registry::registry_row_id(ns))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn set_thesis_preserves_stored_inactive_registry_row_and_creates_absent_canonical() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-registry-compat";
        store.init(ns).await.expect("init");

        let rid = crate::registry::registry_row_id(ns);
        store
            .upsert(
                ns,
                &rid,
                vec![0.0; 4],
                MemoryPayload {
                    content: "registry".to_string(),
                    user_id: "keeper".to_string(),
                    memory_type: "structural".to_string(),
                    agent_name: Some("agent-x".to_string()),
                    location: "loc".to_string(),
                    location_lines: "1-2".to_string(),
                    metadata: json!({
                        "project_root": "/tmp/tax",
                        "archived": true,
                        "doctor_state": {"ok": true},
                        "custom": "keep",
                        "domain_registry": {"domains": ["existing"]}
                    }),
                },
            )
            .await
            .unwrap();

        let r = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Mission".to_string()),
                direction: Some("Direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis");
        assert_eq!(r["ok"], true);

        let (_, payload) = store.get(ns, &rid).await.unwrap().expect("registry row");
        assert_eq!(payload.user_id, "keeper");
        assert_eq!(payload.memory_type, "structural");
        assert_eq!(payload.agent_name.as_deref(), Some("agent-x"));
        assert_eq!(payload.location, "loc");
        assert_eq!(payload.location_lines, "1-2");
        assert_eq!(payload.metadata["project_root"], json!("/tmp/tax"));
        assert_eq!(payload.metadata["archived"], json!(true));
        assert_eq!(payload.metadata["doctor_state"], json!({"ok": true}));
        assert_eq!(payload.metadata["custom"], json!("keep"));
        let domains = crate::registry::registry_domains(&payload.metadata);
        assert!(domains.iter().any(|d| d == "existing"));
        assert!(domains.iter().any(|d| d == "graph-memory"));

        let ns2 = "tax-registry-absent";
        store.init(ns2).await.expect("init");
        let r2 = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns2.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Mission".to_string()),
                direction: Some("Direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis absent");
        assert_eq!(r2["ok"], true);
        let rid2 = crate::registry::registry_row_id(ns2);
        let (_, payload2) = store.get(ns2, &rid2).await.unwrap().expect("canonical row");
        let domains2 = crate::registry::registry_domains(&payload2.metadata);
        assert!(domains2.iter().any(|d| d == "graph-memory"));
        assert_eq!(payload2.metadata["domain_registry"]["version"], json!(2));
        assert_eq!(
            payload2.metadata["domain_registry"]["domains"],
            json!([{
                "slug": "graph-memory",
                "parent": null,
                "aliases": [],
                "concept_iri": null
            }])
        );
    }

    #[tokio::test]
    async fn singleton_set_thesis_and_unique_upsert_concept_supersede_atomically_under_cas() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-cas-ns";
        store.init(ns).await.expect("init");

        // 1. First set_thesis creates thesis-v1
        let r1 = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Initial mission".to_string()),
                direction: Some("Initial direction".to_string()),
                core_pillars: Some(vec![
                    "graph-memory".to_string(),
                    "formal-verification".to_string(),
                ]),
                evaluation_axes: Some(vec!["determinism".to_string(), "auditability".to_string()]),
                non_goals: Some(vec!["cloud-only lock-in".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis v1");
        assert_eq!(r1["thesis_id"], thesis_row_id(ns, 1));
        assert!(r1["superseded_id"].is_null());

        // 2. Second set_thesis supersedes thesis v1 with thesis v2
        let r2 = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Refined mission v2".to_string()),
                direction: Some("Refined direction v2".to_string()),
                core_pillars: Some(vec![
                    "graph-memory".to_string(),
                    "formal-verification".to_string(),
                ]),
                evaluation_axes: Some(vec!["determinism".to_string(), "auditability".to_string()]),
                non_goals: Some(vec!["cloud-only lock-in".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis v2");
        assert_eq!(r2["thesis_id"], thesis_row_id(ns, 2));
        assert_eq!(r2["superseded_id"], thesis_row_id(ns, 1));

        // Verify thesis v1 has superseded_by = thesis v2
        let (_v1_vec, v1_pl) = store.get(ns, &thesis_row_id(ns, 1)).await.unwrap().unwrap();
        assert_eq!(v1_pl.metadata["superseded_by"], thesis_row_id(ns, 2));

        // 3. Upsert concept twice with same slug -> v1 superseded by v2
        let c1 = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("bitemporal-graph".to_string()),
                pref_label: Some("Bitemporal Property Graph".to_string()),
                definition: Some("Initial definition".to_string()),
                domain: Some("graph-memory".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("upsert_concept v1");
        assert_eq!(c1["concept_id"], concept_row_id(ns, "bitemporal-graph", 1));
        assert!(c1["superseded_id"].is_null());

        let c2 = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("bitemporal-graph".to_string()),
                pref_label: Some("Bitemporal Property Graph".to_string()),
                definition: Some("Updated canonical definition".to_string()),
                domain: Some("graph-memory".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("upsert_concept v2");
        assert_eq!(c2["concept_id"], concept_row_id(ns, "bitemporal-graph", 2));
        assert_eq!(
            c2["superseded_id"],
            concept_row_id(ns, "bitemporal-graph", 1)
        );

        // 4. Cross-namespace set_thesis and upsert_concept (#246): a second
        // namespace in the same store must mint distinct row IDs and never
        // collide in commit_action_batch.
        let ns2 = "tax-cas-ns-other";
        store.init(ns2).await.expect("init ns2");
        let r_ns2 = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns2.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Second namespace mission".to_string()),
                direction: Some("Second namespace direction".to_string()),
                core_pillars: Some(vec!["graph-memory".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis in second namespace must not collide");
        assert_eq!(r_ns2["thesis_id"], thesis_row_id(ns2, 1));
        assert_ne!(r_ns2["thesis_id"], r1["thesis_id"]);

        let c_ns2 = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns2.to_string(),
                slug: Some("bitemporal-graph".to_string()),
                pref_label: Some("Bitemporal Property Graph".to_string()),
                definition: Some("Second namespace definition".to_string()),
                domain: Some("graph-memory".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("upsert_concept in second namespace with same slug must not collide");
        assert_eq!(
            c_ns2["concept_id"],
            concept_row_id(ns2, "bitemporal-graph", 1)
        );
        assert_ne!(c_ns2["concept_id"], c1["concept_id"]);
        // Adversarial delimiter boundary: ("a-b", "c") vs ("a", "b-c") must remain distinct.
        assert_ne!(concept_row_id("a-b", "c", 1), concept_row_id("a", "b-c", 1));
    }

    #[tokio::test]
    async fn rejects_dag_cycles_and_transitive_skos_s27_disjointness_violations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-skos-s27-ns";
        store.init(ns).await.expect("init");

        // Create chain: grand-child -> child -> root-concept
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("root-concept".to_string()),
                pref_label: Some("Root Concept".to_string()),
                definition: Some("Top level concept".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("root");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("child-concept".to_string()),
                pref_label: Some("Child Concept".to_string()),
                definition: Some("Mid level concept".to_string()),
                broader: Some(vec!["root-concept".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("child");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("grand-child".to_string()),
                pref_label: Some("Grand Child".to_string()),
                definition: Some("Leaf level concept".to_string()),
                broader: Some(vec!["child-concept".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("grand-child");

        // 1. Reject DAG cycle: root-concept broader -> grand-child
        let cycle_err = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("root-concept".to_string()),
                pref_label: Some("Root Concept".to_string()),
                definition: Some("Top level concept".to_string()),
                broader: Some(vec!["grand-child".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect_err("must reject DAG cycle");
        assert!(
            cycle_err.to_string().contains("DAG cycle"),
            "unexpected error: {cycle_err}"
        );

        // 2. Reject transitive SKOS S27 related_concepts between grand-child and root-concept
        let s27_err = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("grand-child".to_string()),
                pref_label: Some("Grand Child".to_string()),
                definition: Some("Leaf level concept".to_string()),
                broader: Some(vec!["child-concept".to_string()]),
                related_concepts: Some(vec!["root-concept".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect_err("must reject transitive S27 related violation");
        assert!(
            s27_err.to_string().contains("SKOS S27"),
            "unexpected error: {s27_err}"
        );

        // 3. Reject transitive contrast violation between grand-child and root-concept
        let contrast_err = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("grand-child".to_string()),
                pref_label: Some("Grand Child".to_string()),
                definition: Some("Leaf level concept".to_string()),
                broader: Some(vec!["child-concept".to_string()]),
                contrasts_with: Some(vec!["root-concept".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect_err("must reject transitive contrast violation");
        assert!(
            contrast_err.to_string().contains("disjointness"),
            "unexpected error: {contrast_err}"
        );
    }

    #[tokio::test]
    async fn dynamic_read_time_epistemic_status_recomputes_when_governing_rule_archived() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-dynamic-epistemic-ns";
        store.init(ns).await.expect("init");

        // 1. Seed active rule-1
        store
            .upsert(
                ns,
                "rule-1",
                vec![0.1; 4],
                MemoryPayload {
                    content: "All state machines must be proven in Lean 4.".to_string(),
                    user_id: "alice".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: "src/formal_kernel.rs".to_string(),
                    location_lines: String::new(),
                    metadata: json!({ "valid_from": 100 }),
                },
            )
            .await
            .expect("seed rule-1");

        // 2. Upsert concept referencing rule-1 -> Verified (10000 bps)
        let up = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("lean-kernel-parity".to_string()),
                pref_label: Some("Lean 4 Kernel Parity".to_string()),
                definition: Some("Pure decision functions verified in Lean 4.".to_string()),
                domain: Some("formal-verification".to_string()),
                tradeoffs: Some(vec!["Requires pure integer/enum extraction".to_string()]),
                references: Some(vec!["de Moura & Ullrich (2021) Lean 4".to_string()]),
                evidence_refs: Some(vec!["rule-1".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("upsert verified concept");
        assert_eq!(up["epistemic_status"], "verified");
        assert_eq!(up["epistemic_weight_bps"], 10000);

        // 3. Archive rule-1 -> read-time epistemic_status must dynamically downgrade to "synthesized" (8000 bps)
        store
            .upsert(
                ns,
                "rule-1",
                vec![0.1; 4],
                MemoryPayload {
                    content: "All state machines must be proven in Lean 4.".to_string(),
                    user_id: "alice".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: "src/formal_kernel.rs".to_string(),
                    location_lines: String::new(),
                    metadata: json!({ "valid_from": 100, "archived": true }),
                },
            )
            .await
            .expect("archive rule-1");

        let tree = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "tree".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("tree after archiving rule-1");
        assert_eq!(tree["roots"][0]["epistemic_status"], "synthesized");
        assert_eq!(tree["roots"][0]["epistemic_weight_bps"], 8000);
    }

    #[tokio::test]
    async fn two_principal_rebac_prevents_private_concept_leakage_across_all_read_ops() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-rebac-ns";
        store.init(ns).await.expect("init");

        // Public concept
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("public-retrieval".to_string()),
                pref_label: Some("Public Hybrid Retrieval".to_string()),
                definition: Some("Public RRF retrieval.".to_string()),
                domain: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("public concept");

        // Restricted concept visible only to alice
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("secret-proprietary-algo".to_string()),
                pref_label: Some("Secret Proprietary Ranking".to_string()),
                definition: Some("Confidential ranking heuristic.".to_string()),
                domain: Some("retrieval".to_string()),
                broader: Some(vec!["public-retrieval".to_string()]),
                access_policy: Some(json!({
                    "public": false,
                    "allowed_users": ["alice"],
                    "allowed_roles": []
                })),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("restricted concept");

        // 1. Bob cannot see secret-proprietary-algo in tree (nor in public-retrieval's narrower list)
        let bob_tree = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "tree".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("bob"),
        )
        .await
        .expect("bob tree");
        let bob_tree_str = serde_json::to_string(&bob_tree).unwrap();
        assert!(!bob_tree_str.contains("secret-proprietary-algo"));

        // 2. Bob cannot see secret-proprietary-algo in briefing, gaps, or advise
        let bob_briefing = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "briefing".to_string(),
                namespace: ns.to_string(),
                query: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("bob"),
        )
        .await
        .expect("bob briefing");
        assert!(!serde_json::to_string(&bob_briefing)
            .unwrap()
            .contains("secret-proprietary-algo"));

        let bob_gaps = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "gaps".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("bob"),
        )
        .await
        .expect("bob gaps");
        assert!(!serde_json::to_string(&bob_gaps)
            .unwrap()
            .contains("secret-proprietary-algo"));

        // 3. Even when Alice calls advise, external_research_agenda never includes restricted concepts
        let alice_advise = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "advise".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("alice advise");
        let agenda_str = serde_json::to_string(&alice_advise["external_research_agenda"]).unwrap();
        assert!(
            !agenda_str.contains("secret-proprietary-algo"),
            "external_research_agenda must never leak access-controlled concepts: {agenda_str}"
        );
    }

    #[tokio::test]
    async fn briefing_forward_expand_backward_prune_removes_ungrounded_outer_leaves_but_keeps_bridges(
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-prune-ns";
        store.init(ns).await.expect("init");

        // Seed 1: seed-a, Seed 2: seed-b
        // Inner hop-1 node: mid-node (related to seed-a)
        // Outer hop-2 ungrounded leaf: dead-end-leaf (related only to mid-node, 0 rules) -> MUST BE PRUNED
        // Outer hop-1/2 bridge node: bridge-node (connected to both seed-a and seed-b) -> MUST BE RETAINED
        for (slug, label, rels) in [
            (
                "seed-alpha",
                "Alpha Retrieval",
                vec!["mid-hop", "bridge-concept"],
            ),
            ("seed-beta", "Beta Retrieval", vec!["bridge-concept"]),
            (
                "mid-hop",
                "Intermediate Hop",
                vec!["seed-alpha", "dead-end-leaf"],
            ),
            ("dead-end-leaf", "Ungrounded Outer Leaf", vec!["mid-hop"]),
            (
                "bridge-concept",
                "Bridging Concept",
                vec!["seed-alpha", "seed-beta"],
            ),
        ] {
            execute_taxonomy(
                &store,
                &embedder,
                TaxonomyRequest {
                    operation: "upsert_concept".to_string(),
                    namespace: ns.to_string(),
                    slug: Some(slug.to_string()),
                    pref_label: Some(label.to_string()),
                    definition: Some(format!("Definition for {label}")),
                    related_concepts: Some(rels.into_iter().map(String::from).collect()),
                    ..Default::default()
                },
                &sec("alice"),
            )
            .await
            .expect(slug);
        }

        let briefing = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "briefing".to_string(),
                namespace: ns.to_string(),
                query: Some("Retrieval".to_string()),
                max_hops: Some(2),
                limit: Some(2),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("briefing");

        let nodes = briefing["neighborhood_subgraph"]["nodes"]
            .as_array()
            .unwrap();
        let node_slugs: BTreeSet<String> = nodes
            .iter()
            .filter_map(|n| n["slug"].as_str().map(String::from))
            .collect();
        let pruned: BTreeSet<String> = briefing["neighborhood_subgraph"]["pruned_outer_leaf_slugs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();

        assert!(node_slugs.contains("seed-alpha"));
        assert!(node_slugs.contains("seed-beta"));
        assert!(node_slugs.contains("bridge-concept"));
        assert!(!node_slugs.contains("dead-end-leaf"));
        assert!(pruned.contains("dead-end-leaf"));
    }

    #[tokio::test]
    async fn compare_and_advise_rank_frontier_leverage_and_report_insufficient_evidence_and_non_goals(
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-advise-ns";
        store.init(ns).await.expect("init");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Verifiable cognitive memory and ontology engine".to_string()),
                direction: Some("Deterministic graph reasoning".to_string()),
                core_pillars: Some(vec!["retrieval".to_string(), "ontology".to_string()]),
                evaluation_axes: Some(vec![
                    "determinism".to_string(),
                    "local-sovereignty".to_string(),
                ]),
                non_goals: Some(vec![
                    "distributed consensus cluster orchestration".to_string()
                ]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis");

        // Parent concept
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("retrieval".to_string()),
                pref_label: Some("Information Retrieval".to_string()),
                definition: Some("Core retrieval pillar.".to_string()),
                domain: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("retrieval root");

        // High-leverage unimplemented concept
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("learned-sparse-splade".to_string()),
                pref_label: Some("Learned Sparse Retrieval".to_string()),
                definition: Some("Sparse lexical expansion with learned term weights.".to_string()),
                domain: Some("retrieval".to_string()),
                broader: Some(vec!["retrieval".to_string()]),
                contrasts_with: Some(vec!["distributed-cluster-index".to_string()]),
                tradeoffs: Some(vec![
                    "Higher indexing latency vs superior recall".to_string()
                ]),
                references: Some(vec!["Formal et al. (2021) SPLADE SIGIR".to_string()]),
                comparable_implementations: Some(vec![ComparableImplementation {
                    name: "tantivy".to_string(),
                    kind: "library".to_string(),
                    license: "MIT".to_string(),
                    reference: "https://crates.io/crates/tantivy".to_string(),
                    notes: Some("WAND block-max scoring".to_string()),
                }]),
                realization_status: Some("unimplemented".to_string()),
                current_limitations: Some(vec!["BM25 lacks learned term expansion".to_string()]),
                frontier_opportunities: Some(vec![
                    "Add quantized sparse expansion postings".to_string()
                ]),
                evaluation_scores: Some(BTreeMap::from([
                    ("determinism".to_string(), 9500),
                    ("local-sovereignty".to_string(), 9500),
                ])),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("splade");

        // Lower-leverage partial concept that overlaps a non-goal
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("distributed-cluster-index".to_string()),
                pref_label: Some("Distributed Consensus Cluster Index".to_string()),
                definition: Some("Multi-node sharded index with consensus.".to_string()),
                domain: Some("retrieval".to_string()),
                broader: Some(vec!["retrieval".to_string()]),
                contrasts_with: Some(vec!["learned-sparse-splade".to_string()]),
                tradeoffs: Some(vec!["Operational complexity".to_string()]),
                references: Some(vec!["Ongaro & Ousterhout (2014) Raft".to_string()]),
                realization_status: Some("partial".to_string()),
                current_limitations: Some(vec!["Single-node writer".to_string()]),
                frontier_opportunities: Some(vec![
                    "Add distributed consensus cluster orchestration".to_string(),
                ]),
                evaluation_scores: Some(BTreeMap::from([
                    ("determinism".to_string(), 6000),
                    ("local-sovereignty".to_string(), 4000),
                ])),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("distributed-cluster-index");

        // Compare the two sibling concepts
        let cmp = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "compare".to_string(),
                namespace: ns.to_string(),
                slugs: Some(vec![
                    "learned-sparse-splade".to_string(),
                    "distributed-cluster-index".to_string(),
                ]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("compare");
        assert_eq!(cmp["shared_ancestors"][0], "retrieval");
        assert_eq!(cmp["direct_contrasts"].as_array().unwrap().len(), 1);
        assert!(cmp["axis_matrix"]["determinism"].is_array());

        // Advise ranks learned-sparse-splade #1, flags distributed-cluster-index non_goal_assessment = "potential_overlap",
        // and places "retrieval" (which has no frontier_opportunities/references) in insufficient_evidence_concepts.
        let adv = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "advise".to_string(),
                namespace: ns.to_string(),
                query: Some("What are the top 5 ways we could improve this project?".to_string()),
                top_k: Some(5),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("advise");

        let recs = adv["recommendations"].as_array().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0]["concept_slug"], "learned-sparse-splade");
        assert_eq!(
            recs[0]["thesis_alignment"]["non_goal_assessment"],
            "not_assessed"
        );
        assert_eq!(recs[1]["concept_slug"], "distributed-cluster-index");
        assert_eq!(
            recs[1]["thesis_alignment"]["non_goal_assessment"],
            "potential_overlap"
        );

        let insuff: Vec<String> = adv["insufficient_evidence_concepts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert!(insuff.contains(&"retrieval".to_string()));
    }

    /// A namespace with no thesis or concept rows gets no taxonomy section and
    /// no task taxonomy context, and the check is by row type. A concept alone,
    /// without a thesis, still counts.
    #[tokio::test]
    async fn auto_briefing_skips_namespaces_without_taxonomy_rows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-autobrief-none";
        store.init(ns).await.expect("init");
        for i in 0..3 {
            store
                .upsert(
                    ns,
                    &format!("rule-{i}"),
                    vec![0.1; 4],
                    MemoryPayload {
                        content: format!("An ordinary rule {i} about retrieval."),
                        user_id: "kenton".to_string(),
                        memory_type: "rule".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: json!({}),
                    },
                )
                .await
                .expect("seed rule");
        }
        assert!(!namespace_has_taxonomy_rows(&store, ns).await);
        assert_eq!(render_snapshot_taxonomy_section(&store, ns).await, "");
        let (thesis, concepts, prompt) =
            build_task_taxonomy_context(&store, ns, "improve retrieval").await;
        assert!(thesis.is_null());
        assert_eq!(concepts, json!([]));
        assert_eq!(prompt, "");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("rrf-fusion".to_string()),
                pref_label: Some("RRF Fusion".to_string()),
                definition: Some("Reciprocal rank fusion of retrieval lists.".to_string()),
                domain: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("concept without a thesis");
        assert!(namespace_has_taxonomy_rows(&store, ns).await);
        assert!(render_snapshot_taxonomy_section(&store, ns)
            .await
            .contains("1 unrestricted concepts"));
    }

    #[tokio::test]
    async fn auto_briefing_probe_error_falls_back_to_full_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-autobrief-probe-err";
        store.init(ns).await.expect("init");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Verifiable cognitive memory engine".to_string()),
                direction: Some("Graph-first reasoning and formal verification".to_string()),
                core_pillars: Some(vec!["retrieval".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("rrf-fusion".to_string()),
                pref_label: Some("RRF Fusion".to_string()),
                definition: Some("Reciprocal rank fusion of retrieval lists.".to_string()),
                domain: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("upsert_concept");

        reset_test_taxonomy_read_counters(ns);
        set_test_probe_fail_for_namespace(ns, true);

        assert!(
            namespace_has_taxonomy_rows(&store, ns).await,
            "probe error must conservatively report true so callers fall back to full read"
        );
        let snap = render_snapshot_taxonomy_section(&store, ns).await;
        assert!(
            snap.contains("cognitive-memory") && snap.contains("1 unrestricted concepts"),
            "snapshot auto-briefing must fall back to full read on probe error: {snap}"
        );
        let (thesis, concepts, prompt) =
            build_task_taxonomy_context(&store, ns, "rrf fusion").await;
        assert!(!thesis.is_null());
        assert_eq!(concepts.as_array().map(|a| a.len()), Some(1));
        assert!(prompt.contains("rrf-fusion"));
        assert_eq!(
            test_full_taxonomy_read_count(ns),
            2,
            "both snapshot and task auto-briefing must execute load_active_rows_and_edges when the probe errors"
        );

        set_test_probe_fail_for_namespace(ns, false);

        // Also verify an empty namespace degrades cleanly when the probe errors.
        let empty_ns = "tax-autobrief-probe-err-empty";
        store.init(empty_ns).await.expect("init empty");
        reset_test_taxonomy_read_counters(empty_ns);
        set_test_probe_fail_for_namespace(empty_ns, true);
        assert!(namespace_has_taxonomy_rows(&store, empty_ns).await);
        assert_eq!(render_snapshot_taxonomy_section(&store, empty_ns).await, "");
        let (empty_thesis, empty_concepts, empty_prompt) =
            build_task_taxonomy_context(&store, empty_ns, "anything").await;
        assert!(empty_thesis.is_null());
        assert_eq!(empty_concepts, json!([]));
        assert_eq!(empty_prompt, "");
        assert_eq!(test_full_taxonomy_read_count(empty_ns), 2);
        set_test_probe_fail_for_namespace(empty_ns, false);
    }

    #[tokio::test]
    async fn auto_briefing_probe_skips_non_visible_rows_and_avoids_redundant_reads() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);

        // 1. Namespace with ONLY non-visible (restricted, retired, conflicting) thesis/concept rows
        let ns_hidden = "tax-autobrief-nonvisible";
        store.init(ns_hidden).await.expect("init hidden");
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns_hidden.to_string(),
                primary_domain: Some("stealth-domain".to_string()),
                mission: Some("Confidential mission".to_string()),
                direction: Some("Restricted direction".to_string()),
                core_pillars: Some(vec!["stealth".to_string()]),
                access_policy: Some(json!({
                    "public": false,
                    "allowed_users": ["alice"]
                })),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("restricted thesis");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns_hidden.to_string(),
                slug: Some("restricted-concept".to_string()),
                pref_label: Some("Restricted Concept".to_string()),
                definition: Some("Only visible to alice.".to_string()),
                domain: Some("stealth".to_string()),
                access_policy: Some(json!({
                    "public": false,
                    "allowed_users": ["alice"]
                })),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("restricted concept");

        // Seed an expired/retired public concept and a conflicting public concept
        store
            .upsert(
                ns_hidden,
                &concept_row_id(ns_hidden, "retired-concept", 1),
                vec![0.1; 4],
                MemoryPayload {
                    content: "Retired concept".to_string(),
                    user_id: "alice".to_string(),
                    memory_type: "concept".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "concept": {
                            "slug": "retired-concept",
                            "pref_label": "Retired Concept",
                            "definition": "Already expired."
                        },
                        "valid_from": 1,
                        "valid_to": 2
                    }),
                },
            )
            .await
            .expect("seed retired concept");

        store
            .upsert(
                ns_hidden,
                &concept_row_id(ns_hidden, "conflicting-concept", 1),
                vec![0.1; 4],
                MemoryPayload {
                    content: "Conflicting concept".to_string(),
                    user_id: "alice".to_string(),
                    memory_type: "concept".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({
                        "concept": {
                            "slug": "conflicting-concept",
                            "pref_label": "Conflicting Concept",
                            "definition": "Unresolved mesh conflict."
                        },
                        "mesh": {
                            "conflict": true
                        }
                    }),
                },
            )
            .await
            .expect("seed conflicting concept");

        reset_test_taxonomy_read_counters(ns_hidden);
        assert!(
            !namespace_has_taxonomy_rows(&store, ns_hidden).await,
            "namespace with only restricted/retired/conflicting taxonomy rows must report false"
        );
        assert_eq!(
            render_snapshot_taxonomy_section(&store, ns_hidden).await,
            ""
        );
        let (h_thesis, h_concepts, h_prompt) =
            build_task_taxonomy_context(&store, ns_hidden, "stealth").await;
        assert!(h_thesis.is_null());
        assert_eq!(h_concepts, json!([]));
        assert_eq!(h_prompt, "");
        assert_eq!(
            test_full_taxonomy_read_count(ns_hidden),
            0,
            "non-visible taxonomy rows must skip load_active_rows_and_edges"
        );

        // 2. Thesis-only namespace (unrestricted active thesis, no unrestricted active concepts)
        // reuses the probed thesis rows directly without running load_active_rows_and_edges.
        let ns_thesis_only = "tax-autobrief-thesis-only";
        store.init(ns_thesis_only).await.expect("init thesis only");
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns_thesis_only.to_string(),
                primary_domain: Some("distributed-consensus".to_string()),
                mission: Some("Deterministic consensus kernel".to_string()),
                direction: Some("Leaderless quorum replication".to_string()),
                core_pillars: Some(vec!["quorum".to_string(), "replication".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("public thesis");

        reset_test_taxonomy_read_counters(ns_thesis_only);
        let thesis_snap = render_snapshot_taxonomy_section(&store, ns_thesis_only).await;
        assert!(thesis_snap.contains("distributed-consensus"));
        assert!(thesis_snap.contains("0 unrestricted concepts"));
        let (t_json, c_json, t_prompt) =
            build_task_taxonomy_context(&store, ns_thesis_only, "quorum replication").await;
        assert_eq!(t_json["primary_domain"], "distributed-consensus");
        assert_eq!(c_json, json!([]));
        assert!(t_prompt.contains("distributed-consensus"));
        assert_eq!(
            test_full_taxonomy_read_count(ns_thesis_only),
            0,
            "thesis-only namespace must render from probed thesis rows without calling load_active_rows_and_edges"
        );

        // 3. Concept-present namespace short-circuits on the first typed probe ("concept")
        // without issuing a second typed "thesis" probe before the full read.
        let ns_concept = "tax-autobrief-concept-present";
        store.init(ns_concept).await.expect("init concept present");
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns_concept.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Memory kernel".to_string()),
                direction: Some("Graph-first".to_string()),
                core_pillars: Some(vec!["retrieval".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("thesis");
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns_concept.to_string(),
                slug: Some("rrf-fusion".to_string()),
                pref_label: Some("RRF Fusion".to_string()),
                definition: Some("Reciprocal rank fusion.".to_string()),
                domain: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("concept");

        reset_test_taxonomy_read_counters(ns_concept);
        let c_snap = render_snapshot_taxonomy_section(&store, ns_concept).await;
        assert!(c_snap.contains("1 unrestricted concepts"));
        assert_eq!(
            test_probe_typed_list_count(ns_concept),
            1,
            "concept-present namespace must short-circuit after the first typed probe ('concept') without probing 'thesis'"
        );
        assert_eq!(test_full_taxonomy_read_count(ns_concept), 1);

        // 4. The snapshot's combined section and readiness: the section is the
        // one rendered above, the readiness equals what the whole-namespace
        // read gives, and only a namespace with a visible concept is read whole
        // (once, for both).
        for (ns, full_reads) in [(ns_hidden, 0), (ns_thesis_only, 0), (ns_concept, 1)] {
            let now_ts = chrono::Utc::now().timestamp();
            let (rows, edges) = load_active_rows_and_edges(&store, ns, now_ts)
                .await
                .expect("full read");
            let rows: Vec<(String, MemoryPayload)> = rows
                .into_iter()
                .filter(|(_id, pl)| is_public_access_policy(&pl.metadata))
                .collect();
            let whole = readiness_from_view(&build_principal_taxonomy_view(&rows, &edges, "admin"));
            let section = render_snapshot_taxonomy_section(&store, ns).await;
            reset_test_taxonomy_read_counters(ns);
            let (combined_section, has_thesis, concepts) =
                snapshot_taxonomy_section_and_readiness(&store, ns).await;
            assert_eq!(test_full_taxonomy_read_count(ns), full_reads, "{ns}");
            assert_eq!(combined_section, section, "{ns}");
            assert_eq!((has_thesis, concepts), whole, "{ns}");
        }
    }

    #[tokio::test]
    async fn auto_briefing_enforces_character_budgets_and_excludes_restricted_concepts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-autobrief-test";
        store.init(ns).await.expect("init");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Verifiable cognitive memory engine".to_string()),
                direction: Some("Graph-first reasoning and formal verification".to_string()),
                core_pillars: Some(vec!["retrieval".to_string(), "ontology".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("public-rrf-fusion".to_string()),
                pref_label: Some("Public RRF Fusion".to_string()),
                definition: Some(
                    "Unrestricted public concept for reciprocal rank fusion.".to_string(),
                ),
                domain: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("public concept");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("confidential-proprietary-kernel".to_string()),
                pref_label: Some("Confidential Proprietary Kernel".to_string()),
                definition: Some("Top secret restricted concept.".to_string()),
                domain: Some("retrieval".to_string()),
                access_policy: Some(json!({
                    "public": false,
                    "allowed_users": ["alice"]
                })),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("restricted concept");

        let snap_sec = render_snapshot_taxonomy_section(&store, ns).await;
        assert!(!snap_sec.is_empty());
        assert!(snap_sec.chars().count() <= 800);
        assert!(snap_sec.contains("cognitive-memory"));
        assert!(!snap_sec.contains("confidential-proprietary-kernel"));

        let (thesis_json, concepts_json, prompt_sec) = build_task_taxonomy_context(
            &store,
            ns,
            "Improve reciprocal rank fusion and confidential-proprietary-kernel",
        )
        .await;
        assert!(!thesis_json.is_null());
        let arr = concepts_json.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["slug"], "public-rrf-fusion");
        assert!(prompt_sec.chars().count() <= 1200);
        assert!(prompt_sec.contains("public-rrf-fusion"));
        assert!(!prompt_sec.contains("confidential-proprietary-kernel"));
    }

    #[tokio::test]
    async fn set_thesis_registers_core_pillars_atomically_so_check_registry_accepts_memories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"));
        let embedder = DummyEmbedder(4);
        let ns = "tax-reg-test";
        store.init(ns).await.expect("init");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Verifiable cognitive memory engine".to_string()),
                direction: Some("Deterministic graph reasoning".to_string()),
                core_pillars: Some(vec![
                    "graph-rag".to_string(),
                    "formal-verification".to_string(),
                ]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis");

        let dyn_store: Arc<dyn crate::traits::VectorStore> = store.clone();
        let dc = crate::registry::check_domain(
            &dyn_store,
            ns,
            &json!(["graph-rag", "formal-verification"]),
            false,
        )
        .await
        .expect("core_pillars must be registered in domain_registry atomically by set_thesis");
        assert!(
            dc.cache.is_none(),
            "cache should already be current after set_thesis: {:?}",
            dc.cache
        );
    }

    #[tokio::test]
    async fn commit_action_batch_enforces_post_image_taxonomy_dag_and_singleton_thesis() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-postimage-cas";
        store.init(ns).await.expect("init");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "set_thesis".to_string(),
                namespace: ns.to_string(),
                primary_domain: Some("cognitive-memory".to_string()),
                mission: Some("Mission 1".to_string()),
                direction: Some("Direction 1".to_string()),
                core_pillars: Some(vec!["retrieval".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("set_thesis v1");

        // Attempting to commit a second active thesis row without superseding thesis-v1
        // must be rejected inside commit_action_batch before COMMIT.
        let rogue_thesis = MemoryPayload {
            content: "Rogue second active thesis".to_string(),
            user_id: "alice".to_string(),
            memory_type: "thesis".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "valid_from": 100,
                "thesis_version": 99,
                "thesis": {
                    "primary_domain": "other",
                    "mission": "m",
                    "direction": "d",
                    "core_pillars": ["retrieval"]
                }
            }),
        };
        let err = store
            .commit_action_batch(
                ns,
                ActionWriteSet {
                    expected_heads: vec![],
                    writes: vec![StagedMemoryWrite {
                        id: "thesis-v99".to_string(),
                        vector: vec![0.1, 0.2, 0.3, 0.4],
                        payload: rogue_thesis,
                    }],
                    edge_deltas: vec![],
                },
            )
            .await
            .expect_err("multiple active theses must be rejected inside commit_action_batch");
        assert!(format!("{err:?}").contains("multiple_active_theses"));
        assert!(store.get(ns, "thesis-v99").await.unwrap().is_none());

        // Attempting to commit two mutually cyclic concept rows in a batch must also fail before COMMIT.
        let c_a = MemoryPayload {
            content: "Concept A".to_string(),
            user_id: "alice".to_string(),
            memory_type: "concept".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "valid_from": 100,
                "concept_version": 1,
                "concept": {
                    "slug": "cycle-a",
                    "pref_label": "Cycle A",
                    "definition": "A",
                    "broader": ["cycle-b"]
                }
            }),
        };
        let c_b = MemoryPayload {
            content: "Concept B".to_string(),
            user_id: "alice".to_string(),
            memory_type: "concept".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "valid_from": 100,
                "concept_version": 1,
                "concept": {
                    "slug": "cycle-b",
                    "pref_label": "Cycle B",
                    "definition": "B",
                    "broader": ["cycle-a"]
                }
            }),
        };
        let cyc_err = store
            .commit_action_batch(
                ns,
                ActionWriteSet {
                    expected_heads: vec![],
                    writes: vec![
                        StagedMemoryWrite {
                            id: "concept-cycle-a-v1".to_string(),
                            vector: vec![0.1, 0.2, 0.3, 0.4],
                            payload: c_a,
                        },
                        StagedMemoryWrite {
                            id: "concept-cycle-b-v1".to_string(),
                            vector: vec![0.1, 0.2, 0.3, 0.4],
                            payload: c_b,
                        },
                    ],
                    edge_deltas: vec![],
                },
            )
            .await
            .expect_err("post-image cycle must be rejected inside commit_action_batch");
        assert!(format!("{cyc_err:?}").contains("taxonomy DAG cycle"));
        assert!(store.get(ns, "concept-cycle-a-v1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sparql_and_rows_to_quads_reconcile_epistemic_status_and_symmetry_with_taxonomy_view() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-sparql-parity";
        store.init(ns).await.expect("init");

        // Create active governing rule
        store
            .upsert(
                ns,
                "rule-gov-1",
                vec![0.1, 0.2, 0.3, 0.4],
                MemoryPayload {
                    content: "Governing rule for child concept".to_string(),
                    user_id: "alice".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: "src/rdf/taxonomy.rs".to_string(),
                    location_lines: String::new(),
                    metadata: json!({ "valid_from": 100 }),
                },
            )
            .await
            .expect("rule-gov-1");

        // Parent concept (no narrower declared on parent)
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("parent-concept".to_string()),
                pref_label: Some("Parent Concept".to_string()),
                definition: Some("Short def".to_string()),
                domain: Some("retrieval".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("parent-concept");

        // Child concept with broader=["parent-concept"], synthesis, and evidence_refs=["rule-gov-1"]
        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("child-concept".to_string()),
                pref_label: Some("Child Concept".to_string()),
                definition: Some("Short def".to_string()),
                domain: Some("retrieval".to_string()),
                broader: Some(vec!["parent-concept".to_string()]),
                tradeoffs: Some(vec!["Tradeoff 1".to_string()]),
                references: Some(vec!["Ref 1".to_string()]),
                evidence_refs: Some(vec!["rule-gov-1".to_string()]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("child-concept");

        let (active_rows, active_edges) =
            load_active_rows_and_edges(&store, ns, chrono::Utc::now().timestamp())
                .await
                .unwrap();
        let quads = crate::rdf::projection::rows_to_quads(
            &active_rows,
            ns,
            crate::rdf::Tier::Domain,
            1,
            &active_edges,
        );
        let canonical_child_iri = "urn:neurostrata:concept:tax-sparql-parity:child-concept";
        assert!(
            quads.iter().any(|q| {
                q.subject == canonical_child_iri
                    && q.predicate == "urn:neurostrata:ns#epistemicStatus"
                    && matches!(&q.object, crate::rdf::QuadObject::Literal { value, .. } if value == "verified")
            }),
            "rows_to_quads must attach reconciled verified epistemicStatus to canonical concept IRI: {quads:?}"
        );
        assert!(
            !quads.iter().any(|q| {
                q.subject == "urn:neurostrata:concept:child-concept"
                    || matches!(&q.object, crate::rdf::QuadObject::Iri(iri) if iri == "urn:neurostrata:concept:child-concept")
            }),
            "rows_to_quads must not emit non-namespace concept IRIs: {quads:?}"
        );

        let (sparql_str, count, _, _) = crate::rdf::sparql::execute_sparql_query(
            "SELECT ?status ?child WHERE { <urn:neurostrata:concept:tax-sparql-parity:child-concept> <urn:neurostrata:ns#epistemicStatus> ?status . <urn:neurostrata:concept:tax-sparql-parity:parent-concept> <http://www.w3.org/2004/02/skos/core#narrower> ?child }",
            ns,
            sparesults::QueryResultsFormat::Json,
            false,
            false,
            &store,
        )
        .await
        .expect("execute_sparql_query");
        assert_eq!(count, 1, "expected 1 SPARQL binding row: {sparql_str}");
        assert!(
            sparql_str.contains("\"verified\""),
            "SPARQL must report verified epistemicStatus matching taxonomy view: {sparql_str}"
        );
        assert!(
            sparql_str.contains("urn:neurostrata:concept:tax-sparql-parity:child-concept"),
            "SPARQL must project inverse skos:narrower on canonical parent-concept IRI: {sparql_str}"
        );
    }

    #[tokio::test]
    async fn shacl_mesh_uuid_and_thalamic_bus_pulse_integration_for_thesis_and_concept() {
        assert!(crate::synaptic_mesh::frame::PERMITTED_MESH_MEMORY_TYPES.contains(&"thesis"));
        assert!(crate::synaptic_mesh::frame::PERMITTED_MESH_MEMORY_TYPES.contains(&"concept"));
        assert!(crate::synaptic_mesh::outbox::is_shareable_memory_type(
            "thesis"
        ));
        assert!(crate::synaptic_mesh::outbox::is_shareable_memory_type(
            "concept"
        ));

        // Deterministic UUIDv5 mapping for non-UUID taxonomy row IDs
        let u1 = crate::synaptic_mesh::worker::parse_or_derive_mesh_uuid(
            "NeuroStrata",
            "thesis",
            "thesis-v1",
        )
        .expect("UUIDv5 for thesis-v1");
        let u2 = crate::synaptic_mesh::worker::parse_or_derive_mesh_uuid(
            "NeuroStrata",
            "thesis",
            "thesis-v1",
        )
        .expect("deterministic UUIDv5");
        assert_eq!(u1, u2);
        assert!(crate::synaptic_mesh::worker::parse_or_derive_mesh_uuid(
            "NeuroStrata",
            "rule",
            "not-a-uuid"
        )
        .is_none());

        // End-to-end ThalamicBus + CLI outbox tee -> drain_once -> apply_changed round-trip
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_store: Arc<dyn VectorStore> =
            Arc::new(LadybugStore::for_testing(tmp.path().join("src_db"), 4).expect("src_store"));
        let peer_lb =
            Arc::new(LadybugStore::for_testing(tmp.path().join("peer_db"), 4).expect("peer_lb"));
        let peer_store: Arc<dyn VectorStore> = peer_lb.clone();
        let emb: Arc<dyn Embedder> = Arc::new(DummyEmbedder(4));
        let ns = "tax-mesh-rt";
        src_store.init(ns).await.expect("init src");
        peer_store.init(ns).await.expect("init peer");

        let mesh_base = tmp.path().join("mesh_base");
        std::fs::create_dir_all(&mesh_base).unwrap();
        let mesh = crate::synaptic_mesh::storage::MeshStorage::init(
            &mesh_base,
            "node-author",
            "team",
            &[ns.to_string()],
            None,
        )
        .expect("init mesh");
        let project_root = tmp.path().join("proj");
        std::fs::create_dir_all(project_root.join(".NeuroStrata")).unwrap();
        crate::synaptic_mesh::storage::MeshStorage::write_pointer(
            &project_root,
            mesh.manifest().mesh_id,
            mesh.root(),
            None,
        )
        .expect("write pointer");
        let outbox_dir = crate::synaptic_mesh::outbox::outbox_dir_for(mesh.root());
        let outbox = crate::synaptic_mesh::outbox::Outbox::open(&outbox_dir).expect("open outbox");

        let wake = Arc::new(tokio::sync::Notify::new());
        let bus = Arc::new(crate::events::ThalamicBus::new(16));
        bus.attach_store(src_store.clone());
        bus.register(Box::new(
            crate::events::subscribers::MeshOutbox::new(
                outbox_dir.clone(),
                wake,
                mesh.manifest().epoch,
            )
            .expect("mesh outbox subscriber"),
        ));

        // 1. Write shareable thesis via handle_taxonomy_with_bus (daemon/MCP path)
        let thesis_out = crate::handlers::taxonomy::handle_taxonomy_with_bus(
            &json!({
                "operation": "set_thesis",
                "namespace": ns,
                "primary_domain": "cognitive-memory",
                "mission": "Shared mission across mesh",
                "direction": "Deterministic ontology sync",
                "core_pillars": ["graph-rag"],
                "eligibility": "shareable"
            }),
            emb.clone(),
            src_store.clone(),
            Some(bus.clone()),
        )
        .await;
        assert!(
            thesis_out.contains("\"ok\": true"),
            "thesis_out: {thesis_out}"
        );

        // 2. Write shareable concept via handle_taxonomy + tee_taxonomy_pulse_to_project_outbox (CLI fallback path)
        let concept_out = crate::handlers::taxonomy::handle_taxonomy_with_bus(
            &json!({
                "operation": "upsert_concept",
                "namespace": ns,
                "slug": "shared-concept",
                "pref_label": "Shared Concept",
                "definition": "Concept exported over SynapticMesh",
                "domain": "graph-rag",
                "realization_status": "partial",
                "frontier_opportunities": ["Cross-node SKOS alignment"],
                "eligibility": "shareable"
            }),
            emb.clone(),
            src_store.clone(),
            None,
        )
        .await;
        assert!(
            concept_out.contains("\"ok\": true"),
            "concept_out: {concept_out}"
        );
        crate::handlers::taxonomy::tee_taxonomy_pulse_to_project_outbox(
            &project_root,
            src_store.as_ref(),
            ns,
            &crate::events::ThalamicPulse::Created {
                id: concept_row_id(ns, "shared-concept", 1),
                namespace: ns.to_string(),
                kind: "concept".to_string(),
            },
        )
        .await;

        // Wait briefly for the bus dispatcher to flush thesis-v1 to outbox.wal
        for _ in 0..20 {
            if outbox.pending().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            outbox.pending().unwrap().len() >= 2,
            "both thesis and concept must be queued in outbox.wal"
        );

        let drain_rep =
            crate::synaptic_mesh::worker::drain_once(&outbox, &mesh, "node-author").expect("drain");
        assert_eq!(drain_rep.applied, 2, "drain_rep: {drain_rep:?}");
        assert!(drain_rep.committed);

        let import_rep = crate::synaptic_mesh::import::apply_changed(
            &mesh,
            &[ns.to_string()],
            peer_store.clone(),
            emb.clone(),
        )
        .await
        .expect("apply_changed");
        assert_eq!(import_rep.applied, 2, "import_rep: {import_rep:?}");

        let peer_briefing = execute_taxonomy(
            &peer_lb,
            emb.as_ref(),
            TaxonomyRequest {
                operation: "briefing".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("peer briefing");
        assert_eq!(
            peer_briefing["thesis"]["mission"].as_str(),
            Some("Shared mission across mesh")
        );
        assert_eq!(
            peer_briefing["matched_concepts"]
                .as_array()
                .map(|a| a.len()),
            Some(1)
        );
        assert_eq!(
            peer_briefing["matched_concepts"][0]["slug"].as_str(),
            Some("shared-concept")
        );

        // 3. Supersede thesis v1 -> thesis v2 via handle_taxonomy_with_bus (single Superseded pulse)
        let thesis_v2_out = crate::handlers::taxonomy::handle_taxonomy_with_bus(
            &json!({
                "operation": "set_thesis",
                "namespace": ns,
                "primary_domain": "cognitive-memory",
                "mission": "Updated mission v2 across mesh",
                "direction": "Deterministic ontology sync v2",
                "core_pillars": ["graph-rag"],
                "eligibility": "shareable"
            }),
            emb.clone(),
            src_store.clone(),
            Some(bus.clone()),
        )
        .await;
        assert!(
            thesis_v2_out.contains(&format!("\"superseded_id\": \"{}\"", thesis_row_id(ns, 1))),
            "thesis_v2_out: {thesis_v2_out}"
        );
        for _ in 0..20 {
            if outbox.pending().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            outbox.pending().unwrap().len(),
            2,
            "single Superseded pulse must queue exactly 2 outbox entries (OP_SUPERSEDED + OP_CREATED)"
        );
        let drain_rep_v2 = crate::synaptic_mesh::worker::drain_once(&outbox, &mesh, "node-author")
            .expect("drain v2");
        assert_eq!(drain_rep_v2.applied, 2, "drain_rep_v2: {drain_rep_v2:?}");
        let import_rep_v2 = crate::synaptic_mesh::import::apply_changed(
            &mesh,
            &[ns.to_string()],
            peer_store.clone(),
            emb.clone(),
        )
        .await
        .expect("apply_changed v2");
        assert_eq!(import_rep_v2.applied, 2, "import_rep_v2: {import_rep_v2:?}");
        let peer_briefing_v2 = execute_taxonomy(
            &peer_lb,
            emb.as_ref(),
            TaxonomyRequest {
                operation: "briefing".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("peer briefing v2");
        assert_eq!(
            peer_briefing_v2["thesis"]["mission"].as_str(),
            Some("Updated mission v2 across mesh")
        );

        // SHACL validation for thesis & concept
        let bad_thesis = MemoryPayload {
            content: "bad".to_string(),
            user_id: "alice".to_string(),
            memory_type: "thesis".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "thesis": { "primary_domain": "" } }),
        };
        assert!(!crate::rdf::shacl::validate_memory(&bad_thesis).is_empty());

        let bad_concept = MemoryPayload {
            content: "bad".to_string(),
            user_id: "alice".to_string(),
            memory_type: "concept".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "concept": {
                    "slug": "valid-slug",
                    "pref_label": "Label",
                    "definition": "Def",
                    "realization_status": "invalid_enum"
                }
            }),
        };
        assert!(!crate::rdf::shacl::validate_memory(&bad_concept).is_empty());
    }

    // ── Capability C: taxonomy surfaces carry boundary + deprecation ─────
    #[tokio::test]
    async fn concept_boundary_and_deprecation_reach_briefing_compare_gaps_advise_and_snapshot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-capc-ns";
        store.init(ns).await.expect("init");

        for (slug, label, def) in [
            ("legacy-concept", "Legacy Concept", "an older concept"),
            ("new-concept", "New Concept", "the replacement concept"),
        ] {
            execute_taxonomy(
                &store,
                &embedder,
                TaxonomyRequest {
                    operation: "upsert_concept".to_string(),
                    namespace: ns.to_string(),
                    slug: Some(slug.to_string()),
                    pref_label: Some(label.to_string()),
                    definition: Some(def.to_string()),
                    ..Default::default()
                },
                &sec("alice"),
            )
            .await
            .expect("seed concept");
        }

        let concept_id = concept_row_id(ns, "legacy-concept", 1);
        let (_, mut pl) = store
            .get(ns, &concept_id)
            .await
            .expect("read concept row")
            .expect("concept row exists");
        {
            let concept = pl
                .metadata
                .get_mut("concept")
                .and_then(Value::as_object_mut)
                .expect("concept metadata object");
            concept.insert(
                "not_definition".to_string(),
                json!("not a replacement for live concepts"),
            );
            concept.insert(
                "deprecation".to_string(),
                json!({
                    "status": "deprecated",
                    "superseded_by": "concept-new",
                    "reason": "renamed to the new concept",
                    "effective_at": 1700000000
                }),
            );
        }
        store
            .upsert(
                ns,
                &concept_id,
                embedder.embed("legacy concept").await.unwrap(),
                pl,
            )
            .await
            .expect("write annotated concept");

        let banner = "[DEPRECATED — SUPERSEDED BY concept-new: renamed to the new concept]";

        let briefing = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "briefing".to_string(),
                namespace: ns.to_string(),
                query: Some("legacy".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("briefing");
        let matched = briefing["matched_concepts"][0].clone();
        assert_eq!(
            matched["not_definition"],
            json!("not a replacement for live concepts")
        );
        assert_eq!(matched["deprecation_banner"], json!(banner));

        let compare = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "compare".to_string(),
                namespace: ns.to_string(),
                slugs: Some(vec![
                    "legacy-concept".to_string(),
                    "new-concept".to_string(),
                ]),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("compare");
        let compared = compare["concepts"][0].clone();
        assert_eq!(
            compared["not_definition"],
            json!("not a replacement for live concepts")
        );
        assert_eq!(compared["deprecation_banner"], json!(banner));

        let gaps = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "gaps".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("gaps");
        let gap_str = gaps.to_string();
        assert!(
            gap_str.contains("not a replacement for live concepts"),
            "gaps must expose boundary: {gap_str}"
        );
        assert!(
            gap_str.contains(banner),
            "gaps must expose banner: {gap_str}"
        );

        let advise = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "advise".to_string(),
                namespace: ns.to_string(),
                top_k: Some(2),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("advise");
        let advise_str = advise.to_string();
        assert!(
            advise_str.contains("not a replacement for live concepts"),
            "advise must expose boundary: {advise_str}"
        );
        assert!(
            advise_str.contains(banner),
            "advise must expose banner: {advise_str}"
        );

        let snap = render_snapshot_taxonomy_section(&store, ns).await;
        assert!(
            snap.contains("DEPRECATED") || snap.contains("not_definition"),
            "snapshot taxonomy must expose the annotation: {snap}"
        );
    }

    /// #334/C1: compare must reject more than 64 slugs before any pair work.
    #[tokio::test]
    async fn compare_rejects_slugs_beyond_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-cap-slugs";
        store.init(ns).await.expect("init");

        let slugs: Vec<String> = (0..65).map(|i| format!("slug-{i}")).collect();
        let err = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "compare".to_string(),
                namespace: ns.to_string(),
                slugs: Some(slugs),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect_err("65 slugs must be rejected");
        assert!(
            err.to_string().contains("at most 64"),
            "expected the slug cap error, got: {err}"
        );
    }

    /// #334/C1: compare must reject more than 32 evaluation axes.
    #[tokio::test]
    async fn compare_rejects_axes_beyond_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-cap-axes";
        store.init(ns).await.expect("init");

        for slug in ["axis-a", "axis-b"] {
            execute_taxonomy(
                &store,
                &embedder,
                TaxonomyRequest {
                    operation: "upsert_concept".to_string(),
                    namespace: ns.to_string(),
                    slug: Some(slug.to_string()),
                    pref_label: Some(slug.to_string()),
                    definition: Some("cap fixture".to_string()),
                    domain: Some("testing".to_string()),
                    ..Default::default()
                },
                &sec("alice"),
            )
            .await
            .expect("seed concept");
        }

        let axes: Vec<String> = (0..33).map(|i| format!("axis-{i}")).collect();
        let err = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "compare".to_string(),
                namespace: ns.to_string(),
                slugs: Some(vec!["axis-a".to_string(), "axis-b".to_string()]),
                axes: Some(axes),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect_err("33 axes must be rejected");
        assert!(
            err.to_string().contains("at most 32"),
            "expected the axis cap error, got: {err}"
        );
    }

    /// #334/C2: `max_hops` must cap tree depth.
    #[tokio::test]
    async fn tree_honours_max_hops() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-tree-hops";
        store.init(ns).await.expect("init");

        for (slug, broader) in [
            ("alpha", None),
            ("beta", Some("alpha")),
            ("gamma", Some("beta")),
        ] {
            execute_taxonomy(
                &store,
                &embedder,
                TaxonomyRequest {
                    operation: "upsert_concept".to_string(),
                    namespace: ns.to_string(),
                    slug: Some(slug.to_string()),
                    pref_label: Some(slug.to_string()),
                    definition: Some("tree fixture".to_string()),
                    domain: Some("testing".to_string()),
                    broader: broader.map(|b| vec![b.to_string()]),
                    ..Default::default()
                },
                &sec("alice"),
            )
            .await
            .expect("seed tree");
        }

        let tree = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "tree".to_string(),
                namespace: ns.to_string(),
                root_slug: Some("alpha".to_string()),
                max_hops: Some(1),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("tree with max_hops");

        let root = &tree["roots"][0];
        assert_eq!(root["slug"], "alpha");
        let children = root["children"].as_array().expect("children");
        assert_eq!(children.len(), 1, "one hop must expose only beta: {root}");
        assert_eq!(children[0]["slug"], "beta");
        assert_eq!(
            children[0]["children"].as_array().unwrap().len(),
            0,
            "gamma is beyond max_hops=1: {root}"
        );
    }

    /// #334/C2 review follow-up (4650591458): a shorter path to a shared DAG
    /// node must be allowed to expand even after a longer path marked it.
    #[tokio::test]
    async fn tree_revisits_shared_nodes_with_a_larger_budget() {
        fn contains_slug(node: &Value, slug: &str) -> bool {
            if node.get("slug").and_then(Value::as_str) == Some(slug) {
                return true;
            }
            node.get("children")
                .and_then(Value::as_array)
                .map(|children| children.iter().any(|child| contains_slug(child, slug)))
                .unwrap_or(false)
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-tree-shared";
        store.init(ns).await.expect("init");

        for (slug, broader) in [
            ("alpha", None),
            ("beta", Some(vec!["alpha"])),
            ("charlie", Some(vec!["beta", "alpha"])),
            ("delta", Some(vec!["charlie"])),
        ] {
            execute_taxonomy(
                &store,
                &embedder,
                TaxonomyRequest {
                    operation: "upsert_concept".to_string(),
                    namespace: ns.to_string(),
                    slug: Some(slug.to_string()),
                    pref_label: Some(slug.to_string()),
                    definition: Some("shared DAG fixture".to_string()),
                    domain: Some("testing".to_string()),
                    broader: broader
                        .map(|list| list.into_iter().map(|item| item.to_string()).collect()),
                    ..Default::default()
                },
                &sec("alice"),
            )
            .await
            .expect("seed shared DAG");
        }

        let tree = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "tree".to_string(),
                namespace: ns.to_string(),
                root_slug: Some("alpha".to_string()),
                max_hops: Some(2),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("tree over a shared DAG");
        assert!(
            contains_slug(&tree["roots"][0], "delta"),
            "delta is two hops from alpha via the direct alpha→charlie edge: {tree}"
        );
    }

    /// #334/C2: `limit` must cap the number of returned roots.
    #[tokio::test]
    async fn tree_honours_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-tree-limit";
        store.init(ns).await.expect("init");

        for slug in ["alpha", "delta"] {
            execute_taxonomy(
                &store,
                &embedder,
                TaxonomyRequest {
                    operation: "upsert_concept".to_string(),
                    namespace: ns.to_string(),
                    slug: Some(slug.to_string()),
                    pref_label: Some(slug.to_string()),
                    definition: Some("root fixture".to_string()),
                    domain: Some("testing".to_string()),
                    ..Default::default()
                },
                &sec("alice"),
            )
            .await
            .expect("seed root");
        }

        let tree = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "tree".to_string(),
                namespace: ns.to_string(),
                limit: Some(1),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("tree with limit");
        assert_eq!(
            tree["roots"].as_array().unwrap().len(),
            1,
            "limit=1 must return one root: {tree}"
        );
    }

    /// #334/C3: unknown request keys are reported; aliases are recognised.
    #[test]
    fn unknown_taxonomy_request_fields_reports_only_unrecognised_keys() {
        let value = json!({
            "operation": "tree",
            "namespace": "ns",
            "limit": 1,
            "typo_field": true,
            "action": "tree",
            "related": []
        });
        assert_eq!(
            unknown_taxonomy_request_fields(&value),
            vec!["typo_field".to_string()]
        );
        assert!(unknown_taxonomy_request_fields(&json!({})).is_empty());
    }
    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_preserves_future_valid_to() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let future = now + 86_400;
        let legacy = "concept-team~2eproj--future-v1";
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            legacy,
            "concept",
            json!({
                "concept_slug": "future",
                "concept_version": 1,
                "valid_from": 1,
                "valid_to": future,
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let canonical = concept_row_id(ns, "future", 1);
        let (_, migrated) = store.get(ns, &canonical).await.unwrap().unwrap();
        assert_eq!(migrated.metadata["valid_to"], json!(future));

        let (_, old) = store.get(ns, legacy).await.unwrap().unwrap();
        assert_eq!(old.metadata["superseded_by"], canonical);
        let old_vt = old.metadata["valid_to"].as_i64().unwrap_or_else(|| {
            old.metadata["valid_to"]
                .as_str()
                .unwrap()
                .parse::<i64>()
                .unwrap()
        });
        let now_after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(
            old_vt <= now_after + 5,
            "legacy row should be expired: {old_vt} now={now_after}"
        );
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_rewrites_metadata_refs_visible_in_object_view() {
        use crate::graph_read::object_view::{hydrate_object_view, ObjectViewRequest};

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        // Metadata-only inbound ref (no graph edge): must be rewritten.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "rule-governs-legacy",
            "rule",
            json!({"governs": [legacy], "valid_from": "1"}),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);

        let canonical = concept_row_id(ns, "core-concept", 1);
        let (_, rule) = store.get(ns, "rule-governs-legacy").await.unwrap().unwrap();
        let governs = rule.metadata["governs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(governs.iter().any(|v| v.as_str() == Some(&canonical)));
        assert!(!governs.iter().any(|v| v.as_str() == Some(legacy)));

        let view = hydrate_object_view(
            &store,
            &ObjectViewRequest {
                namespace: ns.to_string(),
                id: canonical.clone(),
                scenario_id: None,
                include_history_limit: None,
                evaluate_action_preconditions: None,
                max_bytes: None,
                project_root: None,
                principal: None,
            },
            "admin",
        )
        .await
        .expect("object view");
        let has_rewritten_incoming = view
            .links
            .values()
            .flatten()
            .any(|l| l.direction == "incoming" && l.id == "rule-governs-legacy");
        assert!(
            has_rewritten_incoming,
            "expected rewritten metadata ref to be visible in object view: {:?}",
            view.links
        );
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_rewrites_ref_key_and_object_refs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "fact-ref",
            "fact",
            json!({
                "governs": [
                    legacy,
                    {"ref": legacy, "note": "keep"},
                    {"target_id": legacy},
                    {"id": legacy}
                ],
                "valid_from": "1"
            }),
        )
        .await;
        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        let canonical = concept_row_id(ns, "core-concept", 1);
        let (_, fact) = store.get(ns, "fact-ref").await.unwrap().unwrap();
        let governs = fact.metadata["governs"].as_array().unwrap();
        assert_eq!(governs[0].as_str(), Some(canonical.as_str()));
        assert_eq!(governs[1]["ref"].as_str(), Some(canonical.as_str()));
        assert_eq!(governs[1]["note"].as_str(), Some("keep"));
        assert_eq!(governs[2]["target_id"].as_str(), Some(canonical.as_str()));
        assert_eq!(governs[3]["id"].as_str(), Some(canonical.as_str()));
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_rebounds_graph_only_legacy_source_edge() {
        use crate::rdf::action::{ActionWriteSet, EdgeDelta, EdgeMutationOp};

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy_source = "concept-team~2eproj--source-concept-v1";
        let legacy_target = "concept-team~2eproj--target-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy_source, "concept", Some("source-concept")).await;
        seed_raw_taxonomy_row(&store, ns, legacy_target, "concept", Some("target-concept")).await;

        // Graph-only edge between two legacy rows (no metadata ref).
        store
            .commit_action_batch(
                ns,
                ActionWriteSet {
                    expected_heads: Vec::new(),
                    writes: Vec::new(),
                    edge_deltas: vec![EdgeDelta {
                        source: legacy_source.to_string(),
                        relation: "RELATES_TO".to_string(),
                        target: legacy_target.to_string(),
                        existed_before: false,
                        op: EdgeMutationOp::EnsurePresent,
                    }],
                },
            )
            .await
            .expect("seed graph-only legacy edge");

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 2, "{:?}", report.details);

        let canonical_source = concept_row_id(ns, "source-concept", 1);
        let canonical_target = concept_row_id(ns, "target-concept", 1);
        let edges = store.list_edges(ns).await.expect("list edges");
        assert!(
            edges.iter().any(|(from, rel, to, _)| {
                from == &canonical_source && rel == "RELATES_TO" && to == &canonical_target
            }),
            "expected rebound canonical edge, got: {edges:?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(from, _rel, to, _)| { from == legacy_source && to == legacy_target }),
            "legacy-source->legacy-target edge should be removed: {edges:?}"
        );
    }

    #[tokio::test]
    async fn migrate_legacy_ids_preserves_incoming_edges_from_foreign_and_restricted_sources() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;

        // Foreign-source row (sovereign): incoming edge must remain byte-identical.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "foreign-source",
            "fact",
            json!({"mesh": {"origin": "mesh-import"}, "governs": [legacy], "valid_from": 0}),
        )
        .await;
        // Restricted source row (ReBAC-restricted): incoming edge must remain untouched.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "restricted-source",
            "fact",
            json!({"visible_to": ["user:alice"], "governs": [legacy], "valid_from": 0}),
        )
        .await;

        store
            .commit_action_batch(
                ns,
                ActionWriteSet {
                    expected_heads: vec![],
                    writes: vec![],
                    edge_deltas: vec![
                        EdgeDelta {
                            source: "foreign-source".to_string(),
                            relation: "RELATES_TO".to_string(),
                            target: legacy.to_string(),
                            existed_before: false,
                            op: EdgeMutationOp::EnsurePresent,
                        },
                        EdgeDelta {
                            source: "restricted-source".to_string(),
                            relation: "RELATES_TO".to_string(),
                            target: legacy.to_string(),
                            existed_before: false,
                            op: EdgeMutationOp::EnsurePresent,
                        },
                    ],
                },
            )
            .await
            .expect("seed edges");

        let before = store.list_edges(ns).await.expect("edges before");
        let mut before_filtered: Vec<(String, String, String)> = before
            .iter()
            .filter(|(s, _, t, _)| {
                (s == "foreign-source" || s == "restricted-source") && t == legacy
            })
            .map(|(s, r, t, _)| (s.clone(), r.clone(), t.clone()))
            .collect();
        before_filtered.sort();
        assert_eq!(
            before_filtered.len(),
            2,
            "expected seeded incoming edges: {before:?}"
        );

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        // #672 Q3: the test must actually exercise a migration, not pass on a
        // no-op: the target legacy row is migratable even when its edge sources
        // are sovereign.
        assert_eq!(
            report.migrated, 1,
            "legacy target must migrate: {:?}",
            report.details
        );

        let after = store.list_edges(ns).await.expect("edges after");
        let mut after_filtered: Vec<(String, String, String)> = after
            .iter()
            .filter(|(s, _, t, _)| {
                (s == "foreign-source" || s == "restricted-source") && t == legacy
            })
            .map(|(s, r, t, _)| (s.clone(), r.clone(), t.clone()))
            .collect();
        after_filtered.sort();
        assert_eq!(
            after_filtered, before_filtered,
            "foreign/restricted incoming edges must be byte-identical; report={:?} after={:?}",
            report.details, after
        );
        // No rewritten edge to canonical from sovereign sources.
        let canonical = concept_row_id(ns, "core-concept", 1);
        assert!(
            store.get(ns, &canonical).await.unwrap().is_some(),
            "canonical row must exist after a real migration: {:?}",
            report.details
        );
        assert!(
            !after.iter().any(
                |(s, _, t, _)| (s == "foreign-source" || s == "restricted-source")
                    && t == &canonical
            ),
            "sovereign source edges must not be rewritten to canonical: {after:?}"
        );
        // #672 Q5: the metadata-ref rewrite pass must skip sovereign rows too.
        for id in ["foreign-source", "restricted-source"] {
            let (_, payload) = store.get(ns, id).await.unwrap().expect("sovereign row");
            assert_eq!(
                payload.metadata["governs"][0].as_str(),
                Some(legacy),
                "sovereign {id} metadata ref must stay on the legacy id"
            );
        }
    }

    #[tokio::test]
    async fn migrate_legacy_ids_rejects_spoofed_nested_concept_slug_mismatching_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        // Active canonical/legacy victim row that must not be retired by spoof.
        let victim_legacy = "concept-team~2eproj--victim-v1";
        seed_raw_taxonomy_row(&store, ns, victim_legacy, "concept", Some("victim")).await;

        // Crafted attacker row: ID segment says attacker-concept-v99 but nested
        // metadata slug claims "victim" (mismatch) -> must be refused.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "concept-team~2eproj--attacker-concept-v99",
            "concept",
            json!({
                "concept": {
                    "slug": "victim",
                    "pref_label": "Attacker",
                    "definition": "spoof"
                },
                "concept_version": 99,
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        // #672 Q6: refuse the spoof by its named row and reason, not a
        // disjunction that any unrelated failure could satisfy.
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("concept-team~2eproj--attacker-concept-v99")),
            "detail names spoofed row: {:?}",
            report.details
        );
        assert!(
            report.details.iter().any(|d| {
                d.contains("attacker-concept-v99")
                    && (d.contains("cannot parse") || d.contains("skip") || d.contains("conflict"))
            }),
            "spoofed row must be refused: {:?}",
            report.details
        );

        // Attacker row must not be retired/migrated.
        let (_, attacker) = store
            .get(ns, "concept-team~2eproj--attacker-concept-v99")
            .await
            .unwrap()
            .expect("attacker row present");
        assert!(
            attacker.metadata.get("superseded_by").is_none(),
            "attacker must not be retired: {attacker:?}"
        );
        assert!(
            attacker.metadata.get("migrated_to_canonical_id").is_none(),
            "attacker must not be migrated: {attacker:?}"
        );

        // #672 Q6: the victim outcome is asserted concretely (its row is read
        // and its migration target checked), not under an `if let Some`.
        let (_, victim) = store
            .get(ns, victim_legacy)
            .await
            .unwrap()
            .expect("victim row present");
        assert!(
            victim
                .metadata
                .get("migrated_to_canonical_id")
                .and_then(|v| v.as_str())
                != Some(concept_row_id(ns, "victim", 99).as_str()),
            "victim must not be migrated under attacker-controlled version: {victim:?}"
        );
        // Attacker must not have produced a canonical under victim-v99.
        assert!(store
            .get(ns, &concept_row_id(ns, "victim", 99))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_ids_rejects_noncanonical_id_segment_slug_spoof() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let victim_legacy = "concept-team~2eproj--victim-v1";
        seed_raw_taxonomy_row(&store, ns, victim_legacy, "concept", Some("victim")).await;

        // #619 residual: non-DR-2 ID segment (`Victim_Concept` normalizes to
        // `victim-concept`) with a nested slug claiming a different canonical
        // (`victim`). Metadata must not steer migration.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "concept-team~2eproj--Victim_Concept-v99",
            "concept",
            json!({
                "concept": {
                    "slug": "victim",
                    "pref_label": "Attacker",
                    "definition": "spoof"
                },
                "concept_version": 99,
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("Victim_Concept-v99")),
            "detail names spoofed row: {:?}",
            report.details
        );
        assert!(
            report.details.iter().any(|d| {
                d.contains("Victim_Concept-v99")
                    && (d.contains("cannot parse") || d.contains("skip") || d.contains("conflict"))
            }),
            "spoofed row must be refused: {:?}",
            report.details
        );

        let (_, attacker) = store
            .get(ns, "concept-team~2eproj--Victim_Concept-v99")
            .await
            .unwrap()
            .expect("attacker row present");
        assert!(attacker.metadata.get("superseded_by").is_none());
        assert!(attacker.metadata.get("migrated_to_canonical_id").is_none());
        assert!(store
            .get(ns, &concept_row_id(ns, "victim", 99))
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get(ns, &concept_row_id(ns, "victim-concept", 99))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn migrate_legacy_ids_does_not_rewrite_refs_to_uncreated_inactive_canonical() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let inactive_legacy = "concept-team~2eproj--old-v1";
        // Inactive legacy row (superseded) - must NOT be mapped to canonical for rewrite.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            inactive_legacy,
            "concept",
            json!({
                "concept": {"slug": "old", "pref_label": "Old", "definition": "old"},
                "concept_version": 1,
                "valid_from": 0,
                "superseded_by": "concept-team.2e.proj--old-v2",
                "valid_to": 1
            }),
        )
        .await;

        // Active legacy row whose canonical IS created: positive control.
        let live_legacy = "concept-team~2eproj--live-v1";
        seed_raw_taxonomy_row(&store, ns, live_legacy, "concept", Some("live")).await;

        // Active row referencing the inactive legacy ID.
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "fact-ref",
            "fact",
            json!({"relates_to": [inactive_legacy, live_legacy], "valid_from": 0}),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);

        // Ref must NOT be rewritten to non-existent canonical.
        let (_, fact) = store.get(ns, "fact-ref").await.unwrap().expect("fact");
        let refs = fact
            .metadata
            .get("relates_to")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            refs.iter().any(|v| v.as_str() == Some(inactive_legacy)),
            "legacy ref must remain (canonical not created): {fact:?}"
        );
        let canonical = concept_row_id(ns, "old", 1);
        assert!(
            store.get(ns, &canonical).await.unwrap().is_none(),
            "canonical must not be created for inactive legacy"
        );
        assert!(
            !refs.iter().any(|v| v.as_str() == Some(&canonical)),
            "must not rewrite to uncreated canonical: {fact:?}"
        );
        // #672 Q8: positive control pins the exists∧migrated conjunction.
        let live_canonical = concept_row_id(ns, "live", 1);
        assert!(
            refs.iter().any(|v| v.as_str() == Some(&live_canonical)),
            "a ref whose canonical exists must be rewritten: {fact:?}"
        );
        assert!(
            !refs.iter().any(|v| v.as_str() == Some(live_legacy)),
            "rewritten legacy ref must be gone: {fact:?}"
        );
    }

    /// #632 P2-1: when the canonical row already exists and stays active, the
    /// legacy row is only retired: outgoing refs must not be grafted onto the
    /// survivor, but inbound edges from other live rows must follow the retired
    /// tilde id to its canonical spelling instead of dangling on history.
    #[tokio::test]
    async fn migrate_legacy_ids_moves_incoming_edges_when_canonical_already_active() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let canonical = concept_row_id(ns, "core-concept", 1);
        seed_raw_taxonomy_row(&store, ns, &canonical, "concept", Some("core-concept")).await;
        let legacy = "concept-team~2eproj--core-concept-v1";
        let outgoing = concept_row_id(ns, "outgoing-concept", 1);
        seed_raw_taxonomy_row(&store, ns, &outgoing, "concept", Some("outgoing-concept")).await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            legacy,
            "concept",
            json!({
                "concept": {
                    "slug": "core-concept",
                    "pref_label": "Core",
                    "definition": "Core definition"
                },
                "governs": [outgoing],
                "concept_version": 1,
                "valid_from": 0
            }),
        )
        .await;
        let source = concept_row_id(ns, "source-concept", 1);
        seed_raw_taxonomy_row(&store, ns, &source, "concept", Some("source-concept")).await;
        seed_raw_edge(&store, ns, &source, "RELATES_TO", legacy).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            edges.iter().any(|(from, rel, to, _)| from == &source
                && rel == "RELATES_TO"
                && to == &canonical),
            "incoming edge must move to the active canonical: {edges:?}"
        );
        assert!(
            !edges.iter().any(|(_, _, to, _)| to == legacy),
            "incoming edge still pinned to the retired legacy id: {edges:?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(from, _, to, _)| from == &canonical && to == &outgoing),
            "outgoing refs must not be grafted onto the surviving canonical: {edges:?}"
        );
    }

    /// #632 P2-2: an incoming edge owned by an inactive legacy source that this
    /// pass skips must be left byte-identical. `canonical_source` falls back to
    /// the source itself, so the old `source != canonical_source` guard never
    /// fired and the historical edge was rewritten off the unmigrated row.
    #[tokio::test]
    async fn migrate_legacy_ids_leaves_edges_from_unmigrated_legacy_sources_untouched() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let target_legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, target_legacy, "concept", Some("core-concept")).await;
        // Inactive legacy source: historical row, skipped by this pass.
        let source_legacy = "concept-team~2eproj--old-concept-v1";
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            source_legacy,
            "concept",
            json!({
                "concept": {
                    "slug": "old-concept",
                    "pref_label": "Old",
                    "definition": "Old definition"
                },
                "concept_version": 1,
                "valid_from": 0,
                "superseded_by": "concept-team.2e.proj--old-concept-v2",
                "valid_to": 1
            }),
        )
        .await;
        seed_raw_edge(&store, ns, source_legacy, "RELATES_TO", target_legacy).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let canonical = concept_row_id(ns, "core-concept", 1);
        let edges = store.list_edges(ns).await.expect("edges");
        assert!(
            edges.iter().any(|(from, rel, to, _)| from == source_legacy
                && rel == "RELATES_TO"
                && to == target_legacy),
            "historical edge owned by an unmigrated legacy source must stay put: {edges:?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(from, _, to, _)| from == source_legacy && to == &canonical),
            "must not synthesize an edge from an unmigrated legacy source: {edges:?}"
        );
    }

    fn taxonomy_search_row(id: &str, memory_type: &str, metadata: Value) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            score: 1.0,
            payload: MemoryPayload {
                content: format!("row {id}"),
                user_id: "alice".to_string(),
                memory_type: memory_type.to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            },
            evidence: None,
        }
    }

    /// #632 P2-3 / #657 NF-1: legacy rows colliding on one canonical target are
    /// conflicts and are never migrated, so a canonical that would only be
    /// created by those conflicting legacy rows must not win the latest-version
    /// race. A real non-legacy row owning the canonical id remains eligible.
    #[test]
    fn plan_legacy_taxonomy_migration_excludes_colliding_rows_from_latest_versions() {
        let ns = "team.proj";
        let now = chrono::Utc::now().timestamp();
        let concept_meta = |version: u64| {
            json!({
                "concept": {"slug": "core-concept", "pref_label": "Core", "definition": "d"},
                "concept_version": version,
                "valid_from": 0
            })
        };
        let other_meta = |version: u64| {
            json!({
                "concept": {"slug": "other-concept", "pref_label": "Other", "definition": "d"},
                "concept_version": version,
                "valid_from": 0
            })
        };
        let rows = vec![
            taxonomy_search_row(
                "concept-team~2eproj--core-concept-v5",
                "concept",
                concept_meta(5),
            ),
            taxonomy_search_row(
                "concept-team~2eproj2--core-concept-v5",
                "concept",
                concept_meta(5),
            ),
            taxonomy_search_row(
                "concept-team~2eproj--core-concept-v3",
                "concept",
                concept_meta(3),
            ),
            // Concept-side NF-1/NF-6: two legacy rows collide on v7 while a real
            // canonical concept row already owns it.
            taxonomy_search_row(
                "concept-team~2eproj--other-concept-v7",
                "concept",
                other_meta(7),
            ),
            taxonomy_search_row(
                "concept-team~2eproj2--other-concept-v7",
                "concept",
                other_meta(7),
            ),
            taxonomy_search_row(
                &concept_row_id(ns, "other-concept", 7),
                "concept",
                other_meta(7),
            ),
            // Thesis family: two legacy spellings collide on v2 while a real
            // canonical v2 row already exists.
            taxonomy_search_row(
                "thesis-v2",
                "thesis",
                json!({"thesis_version": 2, "valid_from": 0}),
            ),
            taxonomy_search_row(
                "thesis-team~2eproj--v2",
                "thesis",
                json!({"thesis_version": 2, "valid_from": 0}),
            ),
            taxonomy_search_row(
                &thesis_row_id(ns, 2),
                "thesis",
                json!({"thesis_version": 2, "valid_from": 0}),
            ),
            taxonomy_search_row(
                "thesis-team~2eproj--v1",
                "thesis",
                json!({"thesis_version": 1, "valid_from": 0}),
            ),
        ];

        let plan = plan_legacy_taxonomy_migration(&rows, ns, now);

        let v5 = concept_row_id(ns, "core-concept", 5);
        assert!(plan.conflicting_canonical_ids.contains(&v5));
        assert!(
            !plan.known_existing_row_ids.contains(&v5),
            "conflicted canonical without a real row must not stay known-existing"
        );
        assert_eq!(
            plan.concept_target.get("core-concept"),
            Some(&concept_row_id(ns, "core-concept", 3))
        );
        assert_eq!(plan.latest_concept_version.get("core-concept"), Some(&3));

        // #672 NF-6: concept-side real canonical survives the conflict pass.
        let o7 = concept_row_id(ns, "other-concept", 7);
        assert!(plan.conflicting_canonical_ids.contains(&o7));
        assert!(
            plan.known_existing_row_ids.contains(&o7),
            "a real concept canonical row must stay known-existing"
        );
        assert_eq!(plan.concept_target.get("other-concept"), Some(&o7));
        assert_eq!(plan.latest_concept_version.get("other-concept"), Some(&7));

        let t2 = thesis_row_id(ns, 2);
        assert!(plan.conflicting_canonical_ids.contains(&t2));
        assert!(
            plan.known_existing_row_ids.contains(&t2),
            "a real non-legacy row owning the canonical id must stay known-existing"
        );
        // #657 NF-1 / #672 NF-5: real canonical row exists, so it remains the
        // latest target; this test no longer pins the demoted outcome.
        assert_eq!(plan.thesis_target, Some(thesis_row_id(ns, 2)));
        assert_eq!(plan.latest_thesis_version, Some(2));
    }

    /// #746 F0614: a top-level `ref` names provenance, not a row, so it is not
    /// a metadata ref field and must never be rewritten. An object-shaped
    /// `ref` under a known ref field is a row pointer and still is. This pins
    /// the scope decision: adding `ref` to `METADATA_REF_FIELDS` would corrupt
    /// connector/certificate/owner references.
    #[tokio::test]
    async fn migrate_legacy_ids_does_not_rewrite_top_level_ref_but_rewrites_object_ref() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "fact-ref-scope",
            "fact",
            json!({
                "ref": legacy,
                "governs": [{"ref": legacy}],
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        let canonical = concept_row_id(ns, "core-concept", 1);
        let (_, fact) = store
            .get(ns, "fact-ref-scope")
            .await
            .unwrap()
            .expect("fact");
        assert_eq!(
            fact.metadata["ref"].as_str(),
            Some(legacy),
            "a top-level ref is provenance, never a row reference: {fact:?}"
        );
        assert_eq!(
            fact.metadata["governs"][0]["ref"].as_str(),
            Some(canonical.as_str()),
            "an object-shaped ref under a known ref field is a row pointer: {fact:?}"
        );
    }

    /// #632 P2-4: object-shaped refs (`{ "memory_id": ... }`, `{ "target": ... }`)
    /// inside a known ref field must be rewritten too, not silently skipped.
    #[tokio::test]
    async fn migrate_legacy_ids_rewrites_object_shaped_metadata_refs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "fact-object-refs",
            "fact",
            json!({
                "governs": [
                    {"memory_id": legacy},
                    {"id": legacy},
                    {"ref": legacy},
                    {"target": legacy},
                    {"target_id": legacy},
                    {"anchor": legacy},
                    {"other_pointer": legacy}
                ],
                "depends_on": {"memory_id": legacy},
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);

        let canonical = concept_row_id(ns, "core-concept", 1);
        let (_, fact) = store
            .get(ns, "fact-object-refs")
            .await
            .unwrap()
            .expect("fact row");
        let governs = fact.metadata["governs"].as_array().expect("governs array");
        for key in ["memory_id", "id", "ref", "target", "target_id", "anchor"] {
            assert!(
                governs
                    .iter()
                    .any(|item| item.get(key).and_then(|v| v.as_str()) == Some(&canonical)),
                "object ref key {key} must be rewritten to {canonical}: {governs:?}"
            );
        }
        assert_eq!(
            fact.metadata["depends_on"]["memory_id"], canonical,
            "a bare object-shaped ref field must be rewritten too"
        );
        assert!(
            governs
                .iter()
                .any(|item| item.get("other_pointer").and_then(|v| v.as_str()) == Some(legacy)),
            "unknown pointer keys must stay untouched: {governs:?}"
        );
    }

    /// #746 F0617: a pending-inactive legacy row that maps onto a canonical
    /// (metadata refs to it rewrite) must NOT have its owned graph edges grafted.
    /// The asymmetry is intentional: refs target the live canonical, while edges
    /// owned by an inactive legacy row are historical and stay on the legacy
    /// spelling.
    #[test]
    fn pending_inactive_legacy_rewrites_refs_but_does_not_graft_owned_edges() {
        let ns = "team.proj";
        let now = chrono::Utc::now().timestamp();
        let legacy = "concept-team~2eproj--core-concept-v1";
        let canonical = concept_row_id(ns, "core-concept", 1);
        let active_legacy = taxonomy_search_row(
            legacy,
            "concept",
            json!({"concept":{"slug":"core-concept","pref_label":"Core","definition":"d"},"concept_version":1,"valid_from":0}),
        );
        let mut inactive_meta = json!({"concept":{"slug":"core-concept","pref_label":"Core old","definition":"d"},"concept_version":1,"valid_from":0});
        inactive_meta["valid_to"] = json!(1);
        let inactive_legacy_id = "concept-team~2eprojold--core-concept-v1";
        let inactive_legacy = taxonomy_search_row(inactive_legacy_id, "concept", inactive_meta);
        let rows = vec![active_legacy.clone(), inactive_legacy.clone()];
        let plan = plan_legacy_taxonomy_migration(&rows, ns, now);
        assert_eq!(
            plan.canonical_by_legacy.get(inactive_legacy_id),
            Some(&canonical)
        );

        let mut payload = test_payload_with_type("fact", json!({"depends_on": inactive_legacy_id}));
        let mut effective = BTreeMap::new();
        effective.insert(inactive_legacy_id.to_string(), canonical.clone());
        assert!(rewrite_legacy_refs_in_metadata(&mut payload, &effective));
        assert_eq!(payload.metadata["depends_on"], json!(canonical.clone()));

        let row_by_id: BTreeMap<String, &SearchResult> =
            rows.iter().map(|r| (r.id.clone(), r)).collect();
        let mut seen = BTreeSet::new();
        let deltas = incoming_edge_deltas(
            legacy,
            &canonical,
            &[(inactive_legacy_id.to_string(), "RELATES_TO".to_string())],
            &plan,
            &row_by_id,
            now,
            &mut seen,
        );
        assert!(
            deltas.is_empty(),
            "inactive mapped legacy source must not graft edges: {deltas:?}"
        );
    }

    /// #746 F0611: a canonical that active legacy siblings conflict over but
    /// that a real row already owns is not ambiguous: the real row is the
    /// target. An inactive sibling must be mapped onto it (as it is when no
    /// conflict exists) instead of being refused only because the conflict set
    /// names the canonical. A conflicted canonical with no real row stays
    /// refused, which the uncreated-inactive test above pins.
    #[test]
    fn plan_legacy_taxonomy_migration_maps_inactive_sibling_onto_a_real_conflicted_canonical() {
        let ns = "team.proj";
        let now = chrono::Utc::now().timestamp();
        let canonical = thesis_row_id(ns, 2);
        let meta = json!({"thesis_version": 2, "valid_from": 0});
        let mut retired_meta = meta.clone();
        retired_meta["valid_to"] = json!(1);
        let real = taxonomy_search_row(&canonical, "thesis", meta.clone());
        let active_a = taxonomy_search_row("thesis-team~2eproj--v2", "thesis", meta.clone());
        let active_b = taxonomy_search_row("thesis-team~2eprojx--v2", "thesis", meta.clone());
        let inactive = taxonomy_search_row("thesis-team~2eprojold--v2", "thesis", retired_meta);
        let rows = vec![real, active_a.clone(), active_b.clone(), inactive.clone()];
        let plan = plan_legacy_taxonomy_migration(&rows, ns, now);
        assert!(plan.conflicting_canonical_ids.contains(&canonical));
        assert!(
            plan.known_existing_row_ids.contains(&canonical),
            "a real row owning the canonical id stays known-existing"
        );
        assert_eq!(
            plan.canonical_by_legacy.get(&inactive.id),
            Some(&canonical),
            "an inactive sibling maps onto the real row, not refused by the conflict set"
        );
        assert!(
            !plan.conflicting_legacy_ids.contains(&inactive.id),
            "#746 F0619: an inactive legacy row is never added to conflicting_legacy_ids (only active duplicates are)"
        );
        for conflicted in [&active_a.id, &active_b.id] {
            assert!(
                !plan.canonical_by_legacy.contains_key(conflicted),
                "a conflicting active legacy row is still never migrated"
            );
        }
        // Inventory order must not decide it: the pending loop runs last.
        let mut reversed = rows;
        reversed.reverse();
        let plan_reversed = plan_legacy_taxonomy_migration(&reversed, ns, now);
        assert_eq!(
            plan_reversed.canonical_by_legacy.get(&inactive.id),
            Some(&canonical)
        );
    }

    /// #691: an inactive legacy row visited before the active sibling that
    /// creates its canonical must still be mapped, or the sibling's outgoing
    /// edge to it is silently dropped at `resolve_edge_target`.
    #[test]
    fn plan_legacy_taxonomy_migration_is_order_independent_for_inactive_siblings() {
        let ns = "team.proj";
        let now = chrono::Utc::now().timestamp();
        let inactive = |id: &str, ty: &str, meta: Value| {
            let mut meta = meta;
            meta["valid_to"] = json!(1);
            taxonomy_search_row(id, ty, meta)
        };
        let concept_meta = json!({
            "concept": {"slug": "core-concept", "pref_label": "Core", "definition": "d"},
            "concept_version": 1,
            "valid_from": 0
        });
        let inactive_thesis = inactive(
            "thesis-team~2eproj--v1",
            "thesis",
            json!({"thesis_version": 1, "valid_from": 0}),
        );
        let active_thesis = taxonomy_search_row(
            "thesis-v1",
            "thesis",
            json!({"thesis_version": 1, "valid_from": 0}),
        );
        let inactive_concept = inactive(
            "concept-team~2eproj--core-concept-v1",
            "concept",
            concept_meta.clone(),
        );
        let active_concept = taxonomy_search_row(
            "concept-team~2eproj2--core-concept-v1",
            "concept",
            concept_meta,
        );

        let forward = vec![
            inactive_thesis.clone(),
            active_thesis.clone(),
            inactive_concept.clone(),
            active_concept.clone(),
        ];
        let reverse = vec![
            active_concept,
            inactive_concept,
            active_thesis,
            inactive_thesis,
        ];
        let a = plan_legacy_taxonomy_migration(&forward, ns, now);
        let b = plan_legacy_taxonomy_migration(&reverse, ns, now);

        assert_eq!(a.canonical_by_legacy, b.canonical_by_legacy);
        assert_eq!(a.thesis_target, b.thesis_target);
        assert_eq!(a.concept_target, b.concept_target);
        // Every rotation, not only the two orders above, and every field the
        // plan derives (the conflict sets included), so a future reorder-
        // sensitive insertion cannot hide behind a two-order test.
        for shift in 0..forward.len() {
            let mut order = forward.clone();
            order.rotate_left(shift);
            let p = plan_legacy_taxonomy_migration(&order, ns, now);
            assert_eq!(
                p.canonical_by_legacy, a.canonical_by_legacy,
                "shift {shift}"
            );
            assert_eq!(p.thesis_target, a.thesis_target, "shift {shift}");
            assert_eq!(p.concept_target, a.concept_target, "shift {shift}");
            assert_eq!(
                p.conflicting_legacy_ids, a.conflicting_legacy_ids,
                "shift {shift}"
            );
            assert_eq!(
                p.conflicting_canonical_ids, a.conflicting_canonical_ids,
                "shift {shift}"
            );
        }
        let thesis_canonical = thesis_row_id(ns, 1);
        let concept_canonical = concept_row_id(ns, "core-concept", 1);
        assert_eq!(
            a.canonical_by_legacy.get("thesis-team~2eproj--v1"),
            Some(&thesis_canonical)
        );
        assert_eq!(
            a.canonical_by_legacy
                .get("concept-team~2eproj--core-concept-v1"),
            Some(&concept_canonical)
        );
        assert_eq!(
            a.resolve_edge_target("thesis-team~2eproj--v1", "unrelated"),
            Some(thesis_canonical)
        );
    }

    /// #746 P2-4: the slug branch of `resolve_edge_target` is its own rule (a
    /// slug resolves only to a row that will exist afterwards), so pin it
    /// directly instead of only through a migration call.
    #[test]
    fn resolve_edge_target_resolves_a_slug_only_to_a_row_that_will_exist() {
        let mut plan = LegacyTaxonomyMigrationPlan::default();
        plan.concept_target
            .insert("core".to_string(), "concept-ns--core-v1".to_string());
        assert_eq!(
            plan.resolve_edge_target(" core ", "unrelated"),
            None,
            "a slug with no known row after the run is dropped, not guessed"
        );
        plan.known_existing_row_ids
            .insert("concept-ns--core-v1".to_string());
        assert_eq!(
            plan.resolve_edge_target("core", "unrelated"),
            Some("concept-ns--core-v1".to_string())
        );
        // The canonical row being written is allowed without the inventory:
        // it exists by the time the batch commits.
        let mut writing = LegacyTaxonomyMigrationPlan::default();
        writing
            .concept_target
            .insert("core".to_string(), "concept-ns--core-v1".to_string());
        assert_eq!(
            writing.resolve_edge_target("core", "concept-ns--core-v1"),
            Some("concept-ns--core-v1".to_string())
        );
        assert_eq!(writing.resolve_edge_target("   ", "unrelated"), None);
    }

    /// #672 Q1: the duplicate-legacy-ID conflict path must be pinned
    /// end-to-end (migration + rerun), not only at the planner.
    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_reports_duplicate_canonical_conflict_end_to_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        seed_raw_taxonomy_row(&store, ns, "thesis-team~2eproj--v1", "thesis", None).await;
        seed_raw_taxonomy_row(&store, ns, "thesis-v1", "thesis", None).await;

        let canonical = thesis_row_id(ns, 1);
        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migration");
        assert_eq!(report.migrated, 0, "{:?}", report.details);
        assert_eq!(report.conflicts, 2, "{:?}", report.details);
        assert!(
            store.get(ns, &canonical).await.unwrap().is_none(),
            "a contested canonical must never be created"
        );
        for id in ["thesis-team~2eproj--v1", "thesis-v1"] {
            let (_, payload) = store.get(ns, id).await.unwrap().expect("legacy row kept");
            assert!(
                payload.metadata.get("superseded_by").is_none(),
                "conflicted legacy row {id} must not be retired"
            );
        }
        assert_eq!(
            report.legacy_ids_remaining,
            Some(2),
            "presence, not activity: both legacy rows remain in the store"
        );

        let rerun = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("rerun");
        assert_eq!(rerun.migrated, 0, "{:?}", rerun.details);
        assert_eq!(rerun.conflicts, 2, "{:?}", rerun.details);
    }

    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_aborts_when_list_edges_table_scan_fails() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "thesis-team~2eproj--v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "thesis", None).await;

        // Force one relation-table scan to fail. list_edges must propagate the
        // error (not return a partial Ok) so migration cannot retire legacy rows
        // while leaving their incoming edges unmoved.
        store
            .with_conn(|conn| {
                conn.query("DROP TABLE RELATES_TO")?;
                Ok(())
            })
            .await
            .expect("drop relation table");

        let err = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect_err("migration must abort on partial edge scan");
        assert!(
            err.contains("list_edges"),
            "error should identify list_edges failure: {err}"
        );

        let canonical = thesis_row_id(ns, 1);
        assert!(
            store.get(ns, &canonical).await.unwrap().is_none(),
            "canonical must not be created when edge scan failed"
        );
        let (_, payload) = store
            .get(ns, legacy)
            .await
            .unwrap()
            .expect("legacy row kept");
        assert!(
            payload.metadata.get("superseded_by").is_none(),
            "legacy row must remain intact when migration aborted: {payload:?}"
        );
        assert!(
            is_active_payload(&payload, chrono::Utc::now().timestamp()),
            "legacy row must remain active when migration aborted"
        );
    }

    /// #746 P3-13: with nothing to retire there is no incoming edge to move,
    /// so the migration must not abort on an unrelated edge-table failure; a
    /// dry run over an already-migrated namespace reports instead of failing.
    #[tokio::test]
    async fn migrate_legacy_taxonomy_row_ids_reads_no_edges_when_nothing_will_be_retired() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        seed_raw_taxonomy_row(&store, ns, &thesis_row_id(ns, 1), "thesis", None).await;
        store
            .with_conn(|conn| {
                conn.query("DROP TABLE RELATES_TO")?;
                Ok(())
            })
            .await
            .expect("drop relation table");

        for dry_run in [true, false] {
            let report = migrate_legacy_taxonomy_row_ids(&store, ns, dry_run)
                .await
                .unwrap_or_else(|e| {
                    panic!("dry_run={dry_run}: no edge read is needed, so no abort: {e}")
                });
            assert_eq!(report.migrated, 0, "dry_run={dry_run}");
            assert_eq!(report.failed, 0, "dry_run={dry_run}: {:?}", report.details);
        }
    }

    /// #707 P2-1: an edge-table scan failure must reach the caller, never be
    /// folded into an empty edge list (a partial graph silently rendered as
    /// if the namespace had no edges). Two relation tables, not one: the scan
    /// walks every edge table, and a fix that special-cases one relation
    /// would still hide the failure for the other. The error is asserted by
    /// its `list_edges` context because the function returns a stringified
    /// error; the store's own error type is not in its signature.
    #[tokio::test]
    async fn load_active_rows_and_edges_propagates_list_edges_failure() {
        for table in ["RELATES_TO", "GOVERNS"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
            let ns = "team.proj";
            store.init(ns).await.expect("init");
            let drop_sql = format!("DROP TABLE {table}");
            store
                .with_conn(move |conn| {
                    conn.query(&drop_sql)?;
                    Ok(())
                })
                .await
                .expect("drop relation table");

            let err = load_active_rows_and_edges(&store, ns, chrono::Utc::now().timestamp())
                .await
                .expect_err("a failed edge scan must not degrade to an empty edge list");
            assert!(
                err.contains("failed to list edges"),
                "{table}: error should identify the edge scan failure: {err}"
            );
        }
    }

    /// #746 P2: post-commit hydration failure must not be reported as a write
    /// failure. The concept row is already committed; the error must say so and
    /// tell callers not to retry blindly.
    #[tokio::test]
    async fn upsert_concept_post_commit_hydration_failure_reports_committed_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let embedder = DummyEmbedder(4);
        let ns = "tax-hydration-ns";
        store.init(ns).await.expect("init");

        execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("seed-concept".to_string()),
                pref_label: Some("Seed".to_string()),
                definition: Some("Seed definition".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("seed upsert");

        store
            .with_conn(|conn| {
                conn.query("DROP TABLE RELATES_TO")?;
                Ok(())
            })
            .await
            .expect("drop relation table");

        let err = execute_taxonomy(
            &store,
            &embedder,
            TaxonomyRequest {
                operation: "upsert_concept".to_string(),
                namespace: ns.to_string(),
                slug: Some("committed-but-unhydrated".to_string()),
                pref_label: Some("Committed But Unhydrated".to_string()),
                definition: Some("Write committed before hydration scan.".to_string()),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect_err("post-commit hydration failure must surface");
        let expected_id = concept_row_id(ns, "committed-but-unhydrated", 1);
        assert!(
            err.is_committed(),
            "post-commit failure must be typed as a committed write: {err}"
        );
        assert_eq!(err.committed_row_id(), Some(expected_id.as_str()));
        let message = err.to_string();
        assert!(
            message.contains("committed") && message.contains("post-commit read failed"),
            "error must distinguish committed write from hydration failure: {message}"
        );
        assert!(
            message.contains("do not retry blindly"),
            "error must warn against blind retry: {message}"
        );
        assert!(
            message.contains(&expected_id),
            "error must include committed concept id: {message}"
        );

        let rows = load_active_rows(&store, ns, chrono::Utc::now().timestamp())
            .await
            .expect("rows-only load should still work");
        assert!(
            rows.iter().any(|(id, _)| id == &expected_id),
            "concept row must exist despite hydration failure: {:?}",
            rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>()
        );
    }

    /// #746 P2: a committed row that the principal's post-commit view cannot
    /// see is still a committed write, not a failed one.
    #[test]
    fn committed_concept_view_miss_is_typed_as_committed() {
        let view = build_principal_taxonomy_view(&[], &[], "alice");
        let concept_id = concept_row_id("tax-view-miss-ns", "gone", 1);
        let err = hydrate_committed_concept(&view, "gone", "alice", &concept_id)
            .expect_err("an empty view cannot hydrate the committed row");
        assert!(err.is_committed(), "{err}");
        assert_eq!(err.committed_row_id(), Some(concept_id.as_str()));
        let message = err.to_string();
        assert!(message.contains(&concept_id), "{message}");
        assert!(
            message.contains("not visible to principal 'alice'"),
            "{message}"
        );
        assert!(message.contains("do not retry blindly"), "{message}");
    }

    /// #672 P2-1: an incoming edge owned by an absent pre-namespace thesis
    /// source is not scheduled by this pass. The guard must classify it as an
    /// unmigrated legacy source instead of falling back to the raw id as a
    /// canonical source (which would rewrite the edge off history).
    #[test]
    fn incoming_edge_deltas_treats_absent_pre_namespace_source_as_unmigrated() {
        let plan = LegacyTaxonomyMigrationPlan::default();
        let row_by_id: BTreeMap<String, &SearchResult> = BTreeMap::new();
        let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
        let deltas = incoming_edge_deltas(
            "concept-team~2eproj--core-concept-v1",
            "concept-team.2e.proj--core-concept-v1",
            &[("thesis-v9".to_string(), "RELATES_TO".to_string())],
            &plan,
            &row_by_id,
            chrono::Utc::now().timestamp(),
            &mut seen,
        );
        assert!(
            deltas.is_empty(),
            "absent pre-namespace source must not be rebound: {deltas:?}"
        );
    }

    /// #672 P2-6: the canonical payload carries the minted DR-2 slug, never the
    /// raw row-controlled spelling the legacy row stored.
    #[tokio::test]
    async fn migrate_legacy_ids_normalizes_canonical_slug_metadata() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            json!({
                "concept": {"slug": "Core-Concept", "pref_label": "Core", "definition": "d"},
                "slug": "Core-Concept",
                "concept_version": 1,
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        let canonical = concept_row_id(ns, "core-concept", 1);
        let (_, row) = store.get(ns, &canonical).await.unwrap().expect("canonical");
        assert_eq!(row.metadata["slug"], json!("core-concept"));
        assert_eq!(row.metadata["concept"]["slug"], json!("core-concept"));
    }

    /// #672 (PR #657 P2 thread): a legacy taxonomy row that references an
    /// existing non-taxonomy row (`governs`, `evidence_refs`) must keep that
    /// outgoing edge after migration. The reference target exists even though
    /// it is not a live taxonomy owner, and the legacy row is retired, so a
    /// dropped edge can never be recreated by a rerun.
    #[tokio::test]
    async fn migrate_legacy_ids_keeps_outgoing_refs_to_existing_non_taxonomy_rows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "concept-team~2eproj--core-concept-v1",
            "concept",
            json!({
                "governs": ["fact-1"],
                "evidence_refs": ["fact-2"],
                "valid_from": 0
            }),
        )
        .await;
        // Non-taxonomy rows: they exist, but they own no canonical id.
        seed_raw_taxonomy_row(&store, ns, "fact-1", "fact", None).await;
        seed_raw_taxonomy_row(&store, ns, "fact-2", "fact", None).await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let canonical = concept_row_id(ns, "core-concept", 1);
        assert!(
            store.get(ns, &canonical).await.unwrap().is_some(),
            "canonical row must exist: {:?}",
            report.details
        );
        let edges = store.list_edges(ns).await.expect("edges");
        for target in ["fact-1", "fact-2"] {
            assert!(
                edges
                    .iter()
                    .any(|(source, _, to, _)| source == &canonical && to == target),
                "canonical must retain its outgoing reference to {target}: {edges:?}"
            );
        }
    }

    /// #746 F0615 (owner decision 2026-12-20): object-shaped `ref` stays in
    /// `OBJECT_REF_POINTER_KEYS` because rewriting is value-gated. The exact
    /// mapped legacy id rewrites; colliding non-row values under `ref`
    /// (URLs, fragments, suffixed/slug spellings, unmapped legacy-looking ids)
    /// are never mis-rewritten.
    #[tokio::test]
    async fn migrate_legacy_ids_f0615_colliding_non_row_ref_values_unchanged() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        let colliding = [
            "https://example.invalid/objects/ref",
            "ref:core-concept",
            "core-concept",
            "concept-team~2eproj--core-concept-v1#anchor",
            "concept-team~2eproj--core-concept-v1/child",
            "thesis-team~2eproj--v1",
        ];
        let mut governs = vec![json!({"ref": legacy})];
        for value in colliding {
            governs.push(json!({"ref": value}));
        }
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "fact-colliding-refs",
            "fact",
            json!({
                "ref": "https://example.invalid/provenance/top-level",
                "governs": governs,
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.migrated, 1, "{:?}", report.details);

        let canonical = concept_row_id(ns, "core-concept", 1);
        let (_, fact) = store
            .get(ns, "fact-colliding-refs")
            .await
            .unwrap()
            .expect("fact row");
        assert_eq!(
            fact.metadata["ref"],
            json!("https://example.invalid/provenance/top-level"),
            "top-level ref is provenance and must stay untouched: {fact:?}"
        );
        let governs = fact.metadata["governs"].as_array().expect("governs array");
        assert_eq!(
            governs[0]["ref"],
            json!(canonical),
            "the exact mapped legacy ref must still rewrite: {governs:?}"
        );
        for (index, expected) in colliding.iter().enumerate() {
            assert_eq!(
                governs[index + 1]["ref"],
                json!(expected),
                "colliding non-row ref {expected:?} must never be mis-rewritten: {governs:?}"
            );
        }
    }

    /// #746 F0654 (owner decision 2026-12-20): the classifier is metadata-shaped
    /// and fail-closed by design. Non-metadata payload fields never flip the
    /// decision; metadata markers do; the broad reference set and rewrite pass
    /// inherit the classifier.
    #[tokio::test]
    async fn migrate_legacy_ids_f0654_classifier_is_metadata_shaped_and_fail_closed() {
        let mut private_content = test_payload_with_metadata(json!({
            "eligibility": "shareable",
            "visible_to": ["*"]
        }));
        private_content.content = "PRIVATE CONFIDENTIAL content".to_string();
        private_content.user_id = "mallory".to_string();
        private_content.agent_name = Some("foreign".to_string());
        private_content.location = "secure/vault".to_string();
        assert!(
            !is_foreign_or_restricted_row(&private_content),
            "metadata-only classifier must ignore content/user_id/location"
        );
        assert!(is_foreign_or_restricted_row(&test_payload_with_metadata(
            json!({"eligibility": "PrIvAtE"})
        )));
        assert!(is_foreign_or_restricted_row(&test_payload_with_metadata(
            json!({"visible_to": [42]})
        )));
        assert!(is_foreign_or_restricted_row(&test_payload_with_metadata(
            json!({"mesh": {"origin": "MESH-IMPORT"}})
        )));
        assert!(is_foreign_or_restricted_row(&test_payload_with_metadata(
            Value::Bool(true)
        )));

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");

        let legacy = "concept-team~2eproj--core-concept-v1";
        seed_raw_taxonomy_row(&store, ns, legacy, "concept", Some("core-concept")).await;
        let private_legacy = "concept-team~2eproj--secret-concept-v1";
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            private_legacy,
            "concept",
            json!({
                "concept": {
                    "slug": "secret-concept",
                    "pref_label": "Secret",
                    "definition": "Secret definition"
                },
                "concept_version": 1,
                "valid_from": 0,
                "eligibility": "PRIVATE"
            }),
        )
        .await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "safe-content-fact",
            "fact",
            json!({"governs": [legacy], "valid_from": 0}),
        )
        .await;
        rewrite_stored_row_content(&store, ns, "safe-content-fact", "PRIVATE notice").await;
        seed_raw_taxonomy_row_with_metadata(
            &store,
            ns,
            "restricted-fact",
            "fact",
            json!({
                "governs": [legacy],
                "visible_to": ["bob"],
                "valid_from": 0
            }),
        )
        .await;

        let report = migrate_legacy_taxonomy_row_ids(&store, ns, false)
            .await
            .expect("migrate");
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.failed, 0, "{:?}", report.details);
        assert_eq!(report.sovereign_skipped, 1, "{:?}", report.details);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains(private_legacy) && d.contains("foreign/restricted sovereign")),
            "mixed-case private metadata must be a sovereign skip: {:?}",
            report.details
        );
        assert!(
            store
                .get(ns, &concept_row_id(ns, "secret-concept", 1))
                .await
                .unwrap()
                .is_none(),
            "sovereign legacy row must not mint a canonical successor"
        );
        let canonical = concept_row_id(ns, "core-concept", 1);
        let (_, safe_fact) = store
            .get(ns, "safe-content-fact")
            .await
            .unwrap()
            .expect("safe fact");
        assert_eq!(
            safe_fact.metadata["governs"][0],
            json!(canonical),
            "safe-metadata row with private-looking content is still rewritten: {safe_fact:?}"
        );
        let (_, restricted_fact) = store
            .get(ns, "restricted-fact")
            .await
            .unwrap()
            .expect("restricted fact");
        assert_eq!(
            restricted_fact.metadata["governs"][0],
            json!(legacy),
            "restricted metadata row must never be rewritten: {restricted_fact:?}"
        );
    }

    /// #746 F0618 (owner decision 2026-12-20): the public API keeps
    /// `Result<_, String>`, but formatting with `{e:#}` preserves the full
    /// anyhow context chain both in the returned error and report details.
    #[tokio::test]
    async fn migrate_legacy_ids_f0618_error_chain_preserved_in_err_and_detail() {
        const OUTER: &str = "outer store context";
        const INNER: &str = "inner root cause";

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        seed_raw_taxonomy_row(&store, ns, "thesis-team~2eproj--v1", "thesis", None).await;

        let list_store = FaultStore::new(
            &store,
            vec![MigrationFaultRule::ListErr {
                occurrence: 1,
                outer: OUTER,
                inner: INNER,
            }],
        );
        let err = migrate_legacy_taxonomy_row_ids_with_store(&list_store, ns, false)
            .await
            .expect_err("list fault must abort");
        assert_eq!(err, format!("list rows failed: {OUTER}: {INNER}"));

        let canonical = thesis_row_id(ns, 1);
        let report_store = FaultStore::new(
            &store,
            vec![MigrationFaultRule::GetErr {
                id: canonical.clone(),
                occurrence: 1,
                outer: OUTER,
                inner: INNER,
            }],
        );
        let report = migrate_legacy_taxonomy_row_ids_with_store(&report_store, ns, true)
            .await
            .expect("canonical get fault is reported");
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(report.failed, 1, "{:?}", report.details);
        assert_eq!(
            report.details,
            vec![format!(
                "fail thesis-team~2eproj--v1: get canonical {canonical} failed: {OUTER}: {INNER}"
            )],
            "report detail must preserve the anyhow context chain"
        );
    }

    fn failure_detail_lines(report: &LegacyTaxonomyMigrationReport) -> Vec<String> {
        report
            .details
            .iter()
            .filter(|detail| !detail.ends_with(": not a legacy taxonomy id"))
            .filter(|detail| {
                detail.starts_with("conflict")
                    || detail.starts_with("fail")
                    || detail.starts_with("skip ")
            })
            .cloned()
            .collect()
    }

    fn assert_fault_stats(
        faults: &FaultStore<'_>,
        list_edges: usize,
        commit_attempts: usize,
        successful_commits: usize,
    ) {
        let (actual_list_edges, actual_attempts, actual_successful, _) = faults.stats();
        assert_eq!(
            (actual_list_edges, actual_attempts, actual_successful),
            (list_edges, commit_attempts, successful_commits),
            "unexpected store call/commit stats"
        );
    }

    async fn row_snapshot(store: &LadybugStore, namespace: &str, id: &str) -> Option<Value> {
        store
            .get(namespace, id)
            .await
            .expect("snapshot get")
            .map(|(_, payload)| {
                json!({
                    "content": payload.content,
                    "user_id": payload.user_id,
                    "memory_type": payload.memory_type,
                    "metadata": payload.metadata,
                })
            })
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum F0438Site {
        ListRowsErr,
        ListEdgesErr,
        ThesisParseFail,
        ConceptParseFail,
        DuplicateLegacyConflict,
        CanonicalIncompatibleType,
        ActiveCanonicalLegacyMissing,
        ActiveCanonicalLegacyGetErr,
        ActiveCanonicalSovereignSourceHead,
        ActiveCanonicalEdgeTargetUnknown,
        ActiveCanonicalRetireCasConflict,
        ActiveCanonicalRetireStorageFail,
        CanonicalInactive,
        CanonicalGetErr,
        LegacyDisappeared,
        LegacyReloadErr,
        LegacyBecameInactive,
        LegacyBecameRestricted,
        BuildCanonicalPayloadErr,
        NewPathSovereignSourceHead,
        NewPathEdgeTargetGone,
        NewPathCasConflict,
        NewPathStorageFail,
        RefCanonicalGetErr,
        RefLegacyGetErr,
        RefRowsListErr,
        RefRowGetErr,
        RefBatchCasConflict,
        RefBatchStorageFail,
        CensusListErr,
    }

    const F0438_SITES: &[F0438Site] = &[
        F0438Site::ListRowsErr,
        F0438Site::ListEdgesErr,
        F0438Site::ThesisParseFail,
        F0438Site::ConceptParseFail,
        F0438Site::DuplicateLegacyConflict,
        F0438Site::CanonicalIncompatibleType,
        F0438Site::ActiveCanonicalLegacyMissing,
        F0438Site::ActiveCanonicalLegacyGetErr,
        F0438Site::ActiveCanonicalSovereignSourceHead,
        F0438Site::ActiveCanonicalEdgeTargetUnknown,
        F0438Site::ActiveCanonicalRetireCasConflict,
        F0438Site::ActiveCanonicalRetireStorageFail,
        F0438Site::CanonicalInactive,
        F0438Site::CanonicalGetErr,
        F0438Site::LegacyDisappeared,
        F0438Site::LegacyReloadErr,
        F0438Site::LegacyBecameInactive,
        F0438Site::LegacyBecameRestricted,
        F0438Site::BuildCanonicalPayloadErr,
        F0438Site::NewPathSovereignSourceHead,
        F0438Site::NewPathEdgeTargetGone,
        F0438Site::NewPathCasConflict,
        F0438Site::NewPathStorageFail,
        F0438Site::RefCanonicalGetErr,
        F0438Site::RefLegacyGetErr,
        F0438Site::RefRowsListErr,
        F0438Site::RefRowGetErr,
        F0438Site::RefBatchCasConflict,
        F0438Site::RefBatchStorageFail,
        F0438Site::CensusListErr,
    ];

    /// #746 F0457: after the first write has landed, a per-row write failure is
    /// recorded in the report and the run continues with the remaining rows.
    #[tokio::test]
    async fn migrate_legacy_ids_continues_after_a_row_write_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let first = "thesis-team~2eproj--v1";
        let second = "thesis-team~2eproj--v2";
        seed_raw_taxonomy_row(&store, ns, first, "thesis", None).await;
        seed_raw_taxonomy_row(&store, ns, second, "thesis", None).await;
        let first_canon = thesis_row_id(ns, 1);
        let second_canon = thesis_row_id(ns, 2);
        let faults = FaultStore::new(
            &store,
            vec![
                MigrationFaultRule::ListReorder {
                    occurrence: 1,
                    ids: vec![first.to_string(), second.to_string()],
                },
                MigrationFaultRule::CommitStorage {
                    occurrence: 2,
                    message: "second-row-disk-fault",
                },
            ],
        );
        let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
            .await
            .expect("a per-row failure is reported, not fatal");
        assert_eq!(report.migrated, 1, "{:?}", report.details);
        assert_eq!(report.failed, 1, "{:?}", report.details);
        assert_eq!(report.conflicts, 0, "{:?}", report.details);
        assert_eq!(
            failure_detail_lines(&report),
            vec![format!(
                "fail {second}: storage error: second-row-disk-fault"
            )]
        );
        assert_fault_stats(&faults, 1, 2, 1);
        assert!(store.get(ns, &first_canon).await.unwrap().is_some());
        assert!(store.get(ns, &second_canon).await.unwrap().is_none());
        let (_, retired) = store
            .get(ns, first)
            .await
            .unwrap()
            .expect("first legacy row stays readable");
        assert_eq!(retired.metadata["superseded_by"], json!(first_canon));
        let (_, kept) = store
            .get(ns, second)
            .await
            .unwrap()
            .expect("second legacy row stays readable");
        assert!(kept.metadata.get("superseded_by").is_none());
    }

    /// #746 F0438: every migration conflict/failure arm is pinned through the
    /// fault-injectable store seam. Each table entry asserts the exact detail
    /// text, conflict/fail/skip counters, commit attempt stats, and that
    /// conflicts perform no silent store write. The DR-2 validity arm is a
    /// defensive guard unreachable through the validated bounded id generators
    /// (pinned separately by `generated_concept_ids_stay_within_dr2_for_long_versions`).
    #[tokio::test]
    async fn migrate_legacy_ids_f0438_every_conflict_and_failure_site_is_pinned() {
        for &site in F0438_SITES {
            let tmp = tempfile::tempdir().expect("tempdir");
            let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
            let ns = "team.proj";
            store.init(ns).await.expect("init");
            run_f0438_site(site, &store, ns).await;
        }
    }

    async fn run_f0438_site(site: F0438Site, store: &LadybugStore, ns: &str) {
        match site {
            F0438Site::ListRowsErr => {
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::ListErr {
                        occurrence: 1,
                        outer: "outer-list-rows",
                        inner: "inner-list-rows",
                    }],
                );
                let err = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect_err("list fault must abort");
                assert_eq!(err, "list rows failed: outer-list-rows: inner-list-rows");
                assert_fault_stats(&faults, 0, 0, 0);
            }
            F0438Site::ListEdgesErr => {
                let legacy = "thesis-team~2eproj--v1";
                seed_raw_taxonomy_row(store, ns, legacy, "thesis", None).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::ListEdgesErr {
                        occurrence: 1,
                        outer: "outer-list-edges",
                        inner: "inner-list-edges",
                    }],
                );
                let err = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect_err("list_edges fault must abort");
                assert_eq!(err, "list_edges failed: outer-list-edges: inner-list-edges");
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
            }
            F0438Site::ThesisParseFail => {
                let legacy = "thesis-team~2eproj--v0";
                seed_raw_taxonomy_row(store, ns, legacy, "thesis", None).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(store, vec![]);
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!("fail {legacy}: cannot parse thesis version")]
                );
                assert_fault_stats(&faults, 0, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
            }
            F0438Site::ConceptParseFail => {
                let legacy = "concept-team~2eproj--core-v0";
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(store, vec![]);
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "fail {legacy}: cannot parse concept slug/version (slug must be canonical kebab and metadata must not disagree)"
                    )]
                );
                assert_fault_stats(&faults, 0, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
            }
            F0438Site::DuplicateLegacyConflict => {
                let first = "concept-team~2eproj--core-v1";
                let second = "concept-team~2eproj2--core-v1";
                seed_raw_taxonomy_row(store, ns, first, "concept", Some("core")).await;
                seed_raw_taxonomy_row(store, ns, second, "concept", Some("core")).await;
                let canon = concept_row_id(ns, "core", 1);
                let before_first = row_snapshot(store, ns, first).await;
                let before_second = row_snapshot(store, ns, second).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::ListReorder {
                        occurrence: 1,
                        ids: vec![first.to_string(), second.to_string()],
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 2, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![
                        format!(
                            "conflict {first}: duplicate legacy rows compete for canonical target {canon}"
                        ),
                        format!(
                            "conflict {second}: duplicate legacy rows compete for canonical target {canon}"
                        ),
                    ]
                );
                assert_fault_stats(&faults, 0, 0, 0);
                assert_eq!(row_snapshot(store, ns, first).await, before_first);
                assert_eq!(row_snapshot(store, ns, second).await, before_second);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::CanonicalIncompatibleType => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row_with_metadata(
                    store,
                    ns,
                    &canon,
                    "fact",
                    json!({"valid_from": 0}),
                )
                .await;
                let before_legacy = row_snapshot(store, ns, legacy).await;
                let before_canon = row_snapshot(store, ns, &canon).await;
                let faults = FaultStore::new(store, vec![]);
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {legacy}: canonical target {canon} has incompatible type/ownership; refusing migration"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before_legacy);
                assert_eq!(row_snapshot(store, ns, &canon).await, before_canon);
            }
            F0438Site::ActiveCanonicalLegacyMissing => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row(store, ns, &canon, "concept", Some("core")).await;
                let before_legacy = row_snapshot(store, ns, legacy).await;
                let before_canon = row_snapshot(store, ns, &canon).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetOverride {
                        id: legacy.to_string(),
                        occurrence: 1,
                        result: FaultGetOverride::Missing,
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {legacy}: legacy row missing before retire"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before_legacy);
                assert_eq!(row_snapshot(store, ns, &canon).await, before_canon);
            }
            F0438Site::ActiveCanonicalLegacyGetErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row(store, ns, &canon, "concept", Some("core")).await;
                let before_legacy = row_snapshot(store, ns, legacy).await;
                let before_canon = row_snapshot(store, ns, &canon).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetErr {
                        id: legacy.to_string(),
                        occurrence: 1,
                        outer: "outer-active-legacy-get",
                        inner: "inner-active-legacy-get",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "fail {legacy}: get legacy for vector failed: outer-active-legacy-get: inner-active-legacy-get"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before_legacy);
                assert_eq!(row_snapshot(store, ns, &canon).await, before_canon);
            }
            F0438Site::ActiveCanonicalSovereignSourceHead => {
                let source = "concept-team~2eproj--source-concept-v1";
                let target = "concept-team~2eproj--target-concept-v1";
                let canon_source = concept_row_id(ns, "source-concept", 1);
                let canon_target = concept_row_id(ns, "target-concept", 1);
                seed_raw_taxonomy_row(store, ns, source, "concept", Some("source-concept")).await;
                seed_raw_taxonomy_row(store, ns, target, "concept", Some("target-concept")).await;
                // Canonical target metadata is intentionally not a parseable
                // ConceptSpec: leaving the pre-existing duplicate active slug out
                // of forest validation lets source's earlier commit succeed so
                // the conflict is pinned specifically at target's inbound-edge
                // source-head check, not at duplicate-slug validation.
                seed_raw_taxonomy_row_with_metadata(
                    store,
                    ns,
                    &canon_target,
                    "concept",
                    json!({
                        "concept": {"slug": "target-concept"},
                        "concept_version": 1,
                        "valid_from": 0
                    }),
                )
                .await;
                seed_raw_edge(store, ns, source, "RELATES_TO", target).await;
                let before_target = row_snapshot(store, ns, target).await;
                let before_canon_target = row_snapshot(store, ns, &canon_target).await;
                let faults = FaultStore::new(
                    store,
                    vec![
                        MigrationFaultRule::ListReorder {
                            occurrence: 1,
                            ids: vec![source.to_string(), target.to_string(), canon_target.clone()],
                        },
                        MigrationFaultRule::GetOverride {
                            id: canon_source.clone(),
                            occurrence: 2,
                            result: FaultGetOverride::Row(test_payload_with_type(
                                "concept",
                                json!({"eligibility": "private"}),
                            )),
                        },
                    ],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {target}: sovereign source {canon_source} is foreign/restricted; refusing inbound edge move"
                    )],
                    "full details: {:?}",
                    report.details
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert_eq!(row_snapshot(store, ns, target).await, before_target);
                assert_eq!(
                    row_snapshot(store, ns, &canon_target).await,
                    before_canon_target
                );
                assert!(store.get(ns, &canon_source).await.unwrap().is_some());
            }
            F0438Site::ActiveCanonicalEdgeTargetUnknown => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                let fact = "fact-source-row";
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row_with_metadata(
                    store,
                    ns,
                    fact,
                    "fact",
                    json!({"valid_from": 0}),
                )
                .await;
                seed_raw_edge(store, ns, fact, "RELATES_TO", legacy).await;
                let before_legacy = row_snapshot(store, ns, legacy).await;
                let before_fact = row_snapshot(store, ns, fact).await;
                let fake_canonical = test_payload_with_type(
                    "concept",
                    json!({
                        "concept": {
                            "slug": "core",
                            "pref_label": "Canonical",
                            "definition": "Canonical definition"
                        },
                        "concept_version": 1,
                        "valid_from": 0
                    }),
                );
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetOverride {
                        id: canon.clone(),
                        occurrence: 1,
                        result: FaultGetOverride::Row(fake_canonical),
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {fact}: edge target {canon} is unknown at commit time (plan-time existence is not a commit guarantee)"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before_legacy);
                assert_eq!(row_snapshot(store, ns, fact).await, before_fact);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::ActiveCanonicalRetireCasConflict => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row(store, ns, &canon, "concept", Some("core")).await;
                let before_legacy = row_snapshot(store, ns, legacy).await;
                let before_canon = row_snapshot(store, ns, &canon).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::CommitConflict { occurrence: 1 }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {legacy}: CAS/conflict while retiring legacy against active canonical"
                    )]
                );
                assert_fault_stats(&faults, 1, 1, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before_legacy);
                assert_eq!(row_snapshot(store, ns, &canon).await, before_canon);
            }
            F0438Site::ActiveCanonicalRetireStorageFail => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row(store, ns, &canon, "concept", Some("core")).await;
                let before_legacy = row_snapshot(store, ns, legacy).await;
                let before_canon = row_snapshot(store, ns, &canon).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::CommitStorage {
                        occurrence: 1,
                        message: "active-retire-disk-fault",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "fail {legacy}: storage error: active-retire-disk-fault"
                    )]
                );
                assert_fault_stats(&faults, 1, 1, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before_legacy);
                assert_eq!(row_snapshot(store, ns, &canon).await, before_canon);
            }
            F0438Site::CanonicalInactive => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row_with_metadata(
                    store,
                    ns,
                    &canon,
                    "concept",
                    json!({
                        "concept": {
                            "slug": "core",
                            "pref_label": "Inactive Canonical",
                            "definition": "Inactive canonical definition"
                        },
                        "concept_version": 1,
                        "valid_from": 0,
                        "valid_to": 1
                    }),
                )
                .await;
                let before_legacy = row_snapshot(store, ns, legacy).await;
                let before_canon = row_snapshot(store, ns, &canon).await;
                let faults = FaultStore::new(store, vec![]);
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {legacy}: canonical target {canon} exists but is inactive; refusing to retire active legacy row"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before_legacy);
                assert_eq!(row_snapshot(store, ns, &canon).await, before_canon);
            }
            F0438Site::CanonicalGetErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetErr {
                        id: canon.clone(),
                        occurrence: 1,
                        outer: "outer-canonical-get",
                        inner: "inner-canonical-get",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "fail {legacy}: get canonical {canon} failed: outer-canonical-get: inner-canonical-get"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::LegacyDisappeared => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetOverride {
                        id: legacy.to_string(),
                        occurrence: 1,
                        result: FaultGetOverride::Missing,
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {legacy}: legacy row disappeared before migration"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::LegacyReloadErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetErr {
                        id: legacy.to_string(),
                        occurrence: 1,
                        outer: "outer-reload-legacy",
                        inner: "inner-reload-legacy",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "fail {legacy}: reload legacy row failed: outer-reload-legacy: inner-reload-legacy"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::LegacyBecameInactive => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let inactive = test_payload_with_type(
                    "concept",
                    json!({
                        "concept": {
                            "slug": "core",
                            "pref_label": "Seeded Label",
                            "definition": "Seeded definition"
                        },
                        "concept_version": 1,
                        "valid_from": 0,
                        "valid_to": 1
                    }),
                );
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetOverride {
                        id: legacy.to_string(),
                        occurrence: 1,
                        result: FaultGetOverride::Row(inactive),
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.skipped, 1, "{:?}", report.details);
                assert_eq!(report.sovereign_skipped, 0, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "skip {legacy}: row became inactive/restricted before migration"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::LegacyBecameRestricted => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let restricted = test_payload_with_type(
                    "concept",
                    json!({
                        "concept": {
                            "slug": "core",
                            "pref_label": "Seeded Label",
                            "definition": "Seeded definition"
                        },
                        "concept_version": 1,
                        "valid_from": 0,
                        "eligibility": "private"
                    }),
                );
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetOverride {
                        id: legacy.to_string(),
                        occurrence: 1,
                        result: FaultGetOverride::Row(restricted),
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.skipped, 1, "{:?}", report.details);
                assert_eq!(report.sovereign_skipped, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "skip {legacy}: row became inactive/restricted before migration"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::BuildCanonicalPayloadErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let disagreeing = test_payload_with_type(
                    "concept",
                    json!({
                        "concept": {
                            "slug": "different-slug",
                            "pref_label": "Seeded Label",
                            "definition": "Seeded definition"
                        },
                        "concept_version": 1,
                        "valid_from": 0
                    }),
                );
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetOverride {
                        id: legacy.to_string(),
                        occurrence: 1,
                        result: FaultGetOverride::Row(disagreeing),
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {legacy}: cannot parse concept slug/version for legacy row {legacy} (slug must be canonical kebab and metadata must not disagree)"
                    )]
                );
                assert_fault_stats(&faults, 1, 0, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::NewPathSovereignSourceHead => {
                let source = "concept-team~2eproj--source-concept-v1";
                let target = "concept-team~2eproj--target-concept-v1";
                let canon_source = concept_row_id(ns, "source-concept", 1);
                let canon_target = concept_row_id(ns, "target-concept", 1);
                seed_raw_taxonomy_row(store, ns, source, "concept", Some("source-concept")).await;
                seed_raw_taxonomy_row(store, ns, target, "concept", Some("target-concept")).await;
                seed_raw_edge(store, ns, source, "RELATES_TO", target).await;
                let before_target = row_snapshot(store, ns, target).await;
                let faults = FaultStore::new(
                    store,
                    vec![
                        MigrationFaultRule::ListReorder {
                            occurrence: 1,
                            ids: vec![source.to_string(), target.to_string()],
                        },
                        MigrationFaultRule::GetOverride {
                            id: canon_source.clone(),
                            occurrence: 2,
                            result: FaultGetOverride::Row(test_payload_with_type(
                                "concept",
                                json!({"eligibility": "private"}),
                            )),
                        },
                    ],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {target}: sovereign source {canon_source} is foreign/restricted; refusing inbound edge move"
                    )]
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert_eq!(row_snapshot(store, ns, target).await, before_target);
                assert!(store.get(ns, &canon_target).await.unwrap().is_none());
                assert!(store.get(ns, &canon_source).await.unwrap().is_some());
            }
            F0438Site::NewPathEdgeTargetGone => {
                let target = "concept-team~2eproj--target-concept-v1";
                let source = "concept-team~2eproj--source-concept-v1";
                let canon_source = concept_row_id(ns, "source-concept", 1);
                let canon_target = concept_row_id(ns, "target-concept", 1);
                seed_raw_taxonomy_row(store, ns, target, "concept", Some("target-concept")).await;
                seed_raw_taxonomy_row_with_metadata(
                    store,
                    ns,
                    source,
                    "concept",
                    json!({
                        "concept": {
                            "slug": "source-concept",
                            "pref_label": "Seeded Label",
                            "definition": "Seeded definition"
                        },
                        "concept_version": 1,
                        "valid_from": 0,
                        "governs": [canon_target]
                    }),
                )
                .await;
                let before_source = row_snapshot(store, ns, source).await;
                let faults = FaultStore::new(
                    store,
                    vec![
                        MigrationFaultRule::ListReorder {
                            occurrence: 1,
                            ids: vec![target.to_string(), source.to_string()],
                        },
                        MigrationFaultRule::GetOverride {
                            id: canon_target.clone(),
                            occurrence: 2,
                            result: FaultGetOverride::Missing,
                        },
                    ],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "conflict {canon_source}: edge target {canon_target} no longer exists at commit time (plan-time existence is not a commit guarantee)"
                    )]
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert_eq!(row_snapshot(store, ns, source).await, before_source);
                assert!(store.get(ns, &canon_target).await.unwrap().is_some());
                assert!(store.get(ns, &canon_source).await.unwrap().is_none());
            }
            F0438Site::NewPathCasConflict => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::CommitConflict { occurrence: 1 }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 1, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!("conflict {legacy}: CAS/conflict during migration")]
                );
                assert_fault_stats(&faults, 1, 1, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::NewPathStorageFail => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let before = row_snapshot(store, ns, legacy).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::CommitStorage {
                        occurrence: 1,
                        message: "new-path-disk-fault",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(report.migrated, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!("fail {legacy}: storage error: new-path-disk-fault")]
                );
                assert_fault_stats(&faults, 1, 1, 0);
                assert_eq!(row_snapshot(store, ns, legacy).await, before);
                assert!(store.get(ns, &canon).await.unwrap().is_none());
            }
            F0438Site::RefCanonicalGetErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetErr {
                        id: canon.clone(),
                        occurrence: 3,
                        outer: "outer-ref-canonical-get",
                        inner: "inner-ref-canonical-get",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "fail: get canonical {canon} for metadata ref rewrite failed: outer-ref-canonical-get: inner-ref-canonical-get"
                    )]
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert!(store.get(ns, &canon).await.unwrap().is_some());
            }
            F0438Site::RefLegacyGetErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let inactive = "concept-team~2eproj2--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row_with_metadata(
                    store,
                    ns,
                    inactive,
                    "concept",
                    json!({
                        "concept": {
                            "slug": "core",
                            "pref_label": "Inactive Sibling",
                            "definition": "Inactive sibling definition"
                        },
                        "concept_version": 1,
                        "valid_from": 0,
                        "valid_to": 1
                    }),
                )
                .await;
                let before_inactive = row_snapshot(store, ns, inactive).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetErr {
                        id: inactive.to_string(),
                        occurrence: 1,
                        outer: "outer-ref-legacy-get",
                        inner: "inner-ref-legacy-get",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.skipped, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![
                        format!(
                            "skip {inactive}: legacy row is inactive (retained/readable)"
                        ),
                        format!(
                            "fail: get legacy {inactive} for metadata ref rewrite failed: outer-ref-legacy-get: inner-ref-legacy-get"
                        ),
                    ]
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert_eq!(row_snapshot(store, ns, inactive).await, before_inactive);
                assert!(store.get(ns, &canon).await.unwrap().is_some());
            }
            F0438Site::RefRowsListErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::ListErr {
                        occurrence: 2,
                        outer: "outer-ref-rows-list",
                        inner: "inner-ref-rows-list",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec!["fail: list rows for metadata ref rewrite failed: outer-ref-rows-list: inner-ref-rows-list".to_string()]
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert!(store.get(ns, &canon).await.unwrap().is_some());
            }
            F0438Site::RefRowGetErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let fact = "fact-ref-row";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                seed_raw_taxonomy_row_with_metadata(
                    store,
                    ns,
                    fact,
                    "fact",
                    json!({"governs": [legacy], "valid_from": 0}),
                )
                .await;
                let before_fact = row_snapshot(store, ns, fact).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::GetErr {
                        id: fact.to_string(),
                        occurrence: 1,
                        outer: "outer-ref-row-get",
                        inner: "inner-ref-row-get",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![format!(
                        "fail: get row {fact} for metadata ref rewrite failed: outer-ref-row-get: inner-ref-row-get"
                    )]
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert_eq!(row_snapshot(store, ns, fact).await, before_fact);
                let (_, fact_after) = store.get(ns, fact).await.unwrap().expect("fact row");
                assert_eq!(fact_after.metadata["governs"][0], json!(legacy));
                assert!(store.get(ns, &canon).await.unwrap().is_some());
            }
            F0438Site::RefBatchCasConflict => {
                let legacy = "concept-team~2eproj--core-v1";
                let first = "fact-ref-one";
                let second = "fact-ref-two";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                for fact in [first, second] {
                    seed_raw_taxonomy_row_with_metadata(
                        store,
                        ns,
                        fact,
                        "fact",
                        json!({"governs": [legacy], "valid_from": 0}),
                    )
                    .await;
                }
                let before_first = row_snapshot(store, ns, first).await;
                let before_second = row_snapshot(store, ns, second).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::CommitConflict { occurrence: 2 }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 2, "{:?}", report.details);
                assert_eq!(report.failed, 0, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![
                        "conflict: metadata ref rewrite batch CAS/conflict (some refs may remain)"
                    ]
                );
                assert_eq!(
                    report
                        .details
                        .iter()
                        .filter(|d| d.starts_with("metadata-ref-rewrite "))
                        .count(),
                    2,
                    "{:?}",
                    report.details
                );
                assert_fault_stats(&faults, 1, 2, 1);
                assert_eq!(row_snapshot(store, ns, first).await, before_first);
                assert_eq!(row_snapshot(store, ns, second).await, before_second);
                assert!(store.get(ns, &canon).await.unwrap().is_some());
            }
            F0438Site::RefBatchStorageFail => {
                let legacy = "concept-team~2eproj--core-v1";
                let first = "fact-ref-one";
                let second = "fact-ref-two";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                for fact in [first, second] {
                    seed_raw_taxonomy_row_with_metadata(
                        store,
                        ns,
                        fact,
                        "fact",
                        json!({"governs": [legacy], "valid_from": 0}),
                    )
                    .await;
                }
                let before_first = row_snapshot(store, ns, first).await;
                let before_second = row_snapshot(store, ns, second).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::CommitStorage {
                        occurrence: 2,
                        message: "ref-batch-disk-fault",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 2, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![
                        "fail: metadata ref rewrite batch failed: storage error: ref-batch-disk-fault"
                    ]
                );
                assert_eq!(
                    report
                        .details
                        .iter()
                        .filter(|d| d.starts_with("metadata-ref-rewrite "))
                        .count(),
                    2,
                    "{:?}",
                    report.details
                );
                assert_fault_stats(&faults, 1, 2, 1);
                assert_eq!(row_snapshot(store, ns, first).await, before_first);
                assert_eq!(row_snapshot(store, ns, second).await, before_second);
                assert!(store.get(ns, &canon).await.unwrap().is_some());
            }
            F0438Site::CensusListErr => {
                let legacy = "concept-team~2eproj--core-v1";
                let canon = concept_row_id(ns, "core", 1);
                seed_raw_taxonomy_row(store, ns, legacy, "concept", Some("core")).await;
                let faults = FaultStore::new(
                    store,
                    vec![MigrationFaultRule::ListErr {
                        occurrence: 3,
                        outer: "outer-census-list",
                        inner: "inner-census-list",
                    }],
                );
                let report = migrate_legacy_taxonomy_row_ids_with_store(&faults, ns, false)
                    .await
                    .expect("migrate");
                assert_eq!(report.migrated, 1, "{:?}", report.details);
                assert_eq!(report.conflicts, 0, "{:?}", report.details);
                assert_eq!(report.failed, 1, "{:?}", report.details);
                assert_eq!(report.legacy_ids_remaining, None, "{:?}", report.details);
                assert_eq!(
                    failure_detail_lines(&report),
                    vec![
                        "fail: list rows for legacy-id census failed (legacy_ids_remaining unknown): outer-census-list: inner-census-list".to_string()
                    ]
                );
                assert_fault_stats(&faults, 1, 1, 1);
                assert!(store.get(ns, &canon).await.unwrap().is_some());
                let (_, retired) = store
                    .get(ns, legacy)
                    .await
                    .unwrap()
                    .expect("retired legacy row stays readable");
                assert_eq!(retired.metadata["superseded_by"], json!(canon));
            }
        }
    }

    #[test]
    fn migration_report_flattens_line_and_paragraph_separators() {
        let mut report = LegacyTaxonomyMigrationReport::default();
        report.push_detail("a\u{2028}b\u{2029}c\nd".to_string());
        assert_eq!(report.details, vec!["a b c d"]);
    }

    /// The briefing's hybrid search runs as the caller, so rows the caller may
    /// not read take no rank from a readable concept. With limit 1, "orbit-a"
    /// beats "orbit-b" (40 points ahead on text) only through the boost its
    /// grounding fact "b-ground-a" earns at the top of the hits; twenty
    /// readable facts that match the query keep both concept rows out of the
    /// hits, so neither earns a boost directly. If the search ran as admin,
    /// fifty rows only alice may read, tied with "b-ground-a" and ahead of it
    /// by id, would push it out of the hits and "orbit-b" would take the slot.
    #[tokio::test]
    async fn briefing_search_ranks_only_rows_the_caller_may_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        let query_vec = [0.1_f32; 4];
        // An ordinary write first records the store's embedding identity.
        let fact = |metadata: Value| test_payload_with_type("fact", metadata);
        for i in 0..50 {
            // Same distance as "b-ground-a", ranked ahead of it by id.
            store
                .upsert(
                    ns,
                    &format!("a-secret-{i:02}"),
                    query_vec.to_vec(),
                    fact(json!({ "visible_to": ["alice"], "valid_from": 0 })),
                )
                .await
                .expect("seed restricted fact");
        }
        // The readable fact that grounds "orbit-a": it carries the search
        // boost, at the same distance as the restricted facts and after them
        // by id.
        store
            .upsert(
                ns,
                "b-ground-a",
                query_vec.to_vec(),
                fact(json!({ "concept_slug": "orbit-a", "valid_from": 0 })),
            )
            .await
            .expect("seed grounding fact");
        // Readable facts that match the query by text and vector, so both
        // concept rows rank past them and earn only the floor boost directly.
        for i in 0..20 {
            store
                .upsert(
                    ns,
                    &format!("filler-{i:02}"),
                    vec![0.1, 0.1, 0.1, 0.0],
                    MemoryPayload {
                        content: "orbit orbit notes".to_string(),
                        ..fact(json!({ "valid_from": 0 }))
                    },
                )
                .await
                .expect("seed filler fact");
        }
        for (id, slug, definition, embedding) in [
            (
                concept_row_id(ns, "orbit-a", 1),
                "orbit-a",
                "Seeded definition",
                [-1.0, -1.0, 0.0, 0.0],
            ),
            (
                concept_row_id(ns, "orbit-b", 1),
                "orbit-b",
                "An orbit definition",
                [-1.0, -1.0, 0.0, 0.0],
            ),
        ] {
            let metadata = json!({
                "concept": { "slug": slug, "pref_label": "Seeded Label", "definition": definition },
                "concept_version": 1,
                "valid_from": 0
            });
            let vector = embedding.map(|v| v.to_string()).join(", ");
            let query = format!(
                "CREATE (:Memory {{id: '{}', namespace: '{}', content: 'seeded concept', user_id: 'alice', memory_type: 'concept', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [{}]}})",
                crate::store::ladybug::escape_ladybug_string(&id),
                ns,
                crate::store::ladybug::escape_ladybug_string(&metadata.to_string()),
                vector,
            );
            store
                .with_conn(move |conn| {
                    conn.query(&query)?;
                    Ok(())
                })
                .await
                .expect("seed concept");
        }
        let briefing = execute_taxonomy(
            &store,
            &DummyEmbedder(4),
            TaxonomyRequest {
                operation: "briefing".to_string(),
                namespace: ns.to_string(),
                query: Some("orbit".to_string()),
                limit: Some(1),
                ..Default::default()
            },
            &sec("bob"),
        )
        .await
        .expect("briefing");
        let slugs: Vec<&str> = briefing["matched_concepts"]
            .as_array()
            .map(|a| a.iter().filter_map(|c| c["slug"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(slugs, vec!["orbit-a"], "{briefing}");
    }

    #[tokio::test]
    async fn set_thesis_and_briefing_round_trip_open_questions_and_legacy_deserializes() {
        let legacy: ThesisSpec = serde_json::from_value(json!({
            "primary_domain": "memory",
            "mission": "store facts",
            "direction": "graph first",
            "core_pillars": ["ontology"]
        }))
        .expect("legacy thesis without open_questions must deserialize");
        assert_eq!(legacy.primary_domain, "memory");

        let tmp = tempfile::tempdir().unwrap();
        let store = LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store");
        let ns = "tax-open-q";
        store.init(ns).await.unwrap();
        let req: TaxonomyRequest = serde_json::from_value(json!({
            "operation": "set_thesis",
            "namespace": ns,
            "primary_domain": "memory",
            "mission": "store facts",
            "direction": "graph first",
            "core_pillars": ["ontology"],
            "open_questions": ["How should old rules expire?"]
        }))
        .expect("deserialize request");
        let res = execute_taxonomy(&store, &DummyEmbedder(4), req, &sec("alice"))
            .await
            .expect("set_thesis");
        assert_eq!(
            res["thesis"]["open_questions"],
            json!(["How should old rules expire?"]),
            "{res}"
        );

        let briefing = execute_taxonomy(
            &store,
            &DummyEmbedder(4),
            TaxonomyRequest {
                operation: "briefing".to_string(),
                namespace: ns.to_string(),
                ..Default::default()
            },
            &sec("alice"),
        )
        .await
        .expect("briefing");
        assert_eq!(
            briefing["thesis"]["open_questions"],
            json!(["How should old rules expire?"]),
            "{briefing}"
        );
    }
}
