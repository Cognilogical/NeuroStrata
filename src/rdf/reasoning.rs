use crate::rdf::ontology::ClosureResult;
use crate::rdf::ontology::OntologyIndex;
use crate::rdf::ontology::QueryBudget;
use crate::traits::{EvidenceEdge, EvidenceKind, MemoryPayload, SearchEvidence, SearchResult};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

/// Configuration for deterministic reasoning.
#[derive(Debug, Clone, Copy)]
pub struct ReasoningConfig {
    pub governs_max_hops: u8,
    pub closure_budget: QueryBudget,
}

impl Default for ReasoningConfig {
    fn default() -> Self {
        Self {
            governs_max_hops: 2,
            closure_budget: QueryBudget {
                max_ms: 50,
                max_nodes: 256,
            },
        }
    }
}

/// ReasoningAdapter — deterministic query-time RDFS/OWL 2 RL reasoning.
/// Bounded BFS via QueryBudget, no tableau reasoner.
pub struct ReasoningAdapter {
    pub config: ReasoningConfig,
    /// Payload lookup keyed by memory id, populated by the call site from the
    /// store so `execute` can hydrate inferred `SearchResult` rows with real
    /// `MemoryPayload`s instead of empty stubs.
    payloads: HashMap<String, MemoryPayload>,
}

impl ReasoningAdapter {
    pub fn new() -> Self {
        Self {
            config: ReasoningConfig::default(),
            payloads: HashMap::new(),
        }
    }

    pub fn new_with(config: ReasoningConfig) -> Self {
        Self {
            config,
            payloads: HashMap::new(),
        }
    }

    /// Builder: register a payload lookup map (id -> MemoryPayload).
    pub fn with_payloads(mut self, payloads: HashMap<String, MemoryPayload>) -> Self {
        self.payloads = payloads;
        self
    }

    /// Hydrate a payload for `id`, falling back to the empty stub.
    fn payload_for(&self, id: &str) -> MemoryPayload {
        self.payloads
            .get(id)
            .cloned()
            .unwrap_or_else(Self::empty_payload)
    }

    fn empty_payload() -> MemoryPayload {
        MemoryPayload {
            content: String::new(),
            user_id: String::new(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        }
    }

    /// Expand domain via subClassOf* closure (RDFS §5.3 query-time expansion).
    pub fn expand_domain(&self, ontology: &OntologyIndex, domain: &str) -> Vec<String> {
        if self.config.governs_max_hops == 0 || self.config.closure_budget.max_nodes == 0 {
            return vec![domain.to_string()];
        }
        ontology.expand_domain(domain)
    }

    /// Expand identifiers via exactMatch / altLabels equivalence closure.
    pub fn expand_identifiers(&self, ontology: &OntologyIndex, query: &str) -> Vec<String> {
        let mut out: BTreeSet<String> = BTreeSet::new();
        out.insert(query.to_string());
        for e in ontology.equivalents_of(query) {
            out.insert(e);
        }
        for a in ontology.alt_labels_for(query) {
            out.insert(a);
        }
        for a in ontology.aliases_for(query) {
            out.insert(a);
        }
        let mut v: Vec<String> = out.into_iter().collect();
        v.sort();
        v
    }

    /// Expand relation filters via subPropertyOf* closure.
    pub fn expand_relation(&self, ontology: &OntologyIndex, relation: &str) -> Vec<String> {
        ontology.expand_relation(relation)
    }

    /// Bounded transitive GOVERNS closure (default 2 hops, §5.5).
    pub fn closure_governs(
        &self,
        ontology: &OntologyIndex,
        root: &str,
        edges: &[String],
    ) -> ClosureResult {
        // GOVERNS closure expands over subPropertyOf*: an edge carrying any
        // sub-relation of GOVERNS (e.g. a strict-governs variant) participates.
        let governed_rels: Vec<String> = self
            .expand_relation(ontology, "GOVERNS")
            .into_iter()
            .map(|r| r.to_lowercase())
            .collect();
        let mut result = ClosureResult::default();
        let max_hops = self.config.governs_max_hops as usize;
        let budget = self.config.closure_budget;
        let start = std::time::Instant::now();
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut frontier: VecDeque<String> = VecDeque::new();
        let mut node_count = 0usize;

        // Hop 0: direct outgoing edges from root
        for edge in edges {
            let parts: Vec<String> = edge.split("::").map(|s| s.to_string()).collect();
            if parts.len() < 2 || parts[0] != root {
                continue;
            }
            // 2-part edges carry no explicit relation; 3-part "src::tgt::rel" must be a
            // GOVERNS sub-relation (lowercase compare) to participate.
            let relates =
                parts.len() == 2 || governed_rels.iter().any(|r| *r == parts[2].to_lowercase());
            if !relates {
                continue;
            }
            let target = &parts[1];
            if !visited.contains(target) {
                visited.insert(target.clone());
                result.results.push(target.clone());
                result.evidence.push(SearchEvidence {
                    kind: EvidenceKind::Governs2hop,
                    path: vec![EvidenceEdge {
                        source: root.to_string(),
                        relation: "governs".to_string(),
                        target: target.clone(),
                    }],
                    explanation: format!("GOVERNS {}::{}", root, target),
                    derivation: vec!["reasoning".to_string()],
                });
                // Only unvisited targets seed the frontier; re-pushing an
                // already-visited node wastes a BFS slot (AN-R3).
                frontier.push_back(target.clone());
            }
        }

        // BFS for further bounded transitive hops
        let mut current_hops = 1usize;
        while current_hops < max_hops
            && node_count < budget.max_nodes
            && (budget.max_ms == 0 || start.elapsed().as_millis() as u64 <= budget.max_ms)
        {
            let frontier_len = frontier.len();
            for _ in 0..frontier_len {
                let node = match frontier.pop_front() {
                    Some(n) => n,
                    None => break,
                };
                node_count += 1;
                for edge in edges {
                    let parts: Vec<String> = edge.split("::").map(|s| s.to_string()).collect();
                    if parts.len() < 2 || parts[0] != node {
                        continue;
                    }
                    let relates = parts.len() == 2
                        || governed_rels.iter().any(|r| *r == parts[2].to_lowercase());
                    if !relates {
                        continue;
                    }
                    let target = &parts[1];
                    if !visited.contains(target) {
                        visited.insert(target.clone());
                        result.results.push(target.clone());
                        frontier.push_back(target.clone());
                        result.evidence.push(SearchEvidence {
                            kind: EvidenceKind::Governs2hop,
                            path: vec![EvidenceEdge {
                                source: node.clone(),
                                relation: "governs".to_string(),
                                target: target.clone(),
                            }],
                            explanation: format!("GOVERNS {}::{}", node, target),
                            derivation: vec!["reasoning".to_string()],
                        });
                    }
                }
            }
            current_hops += 1;
            if node_count >= budget.max_nodes {
                break;
            }
        }

        result
    }

    /// Execute reasoning-backed search expansion over domain, query, and edges.
    pub fn execute(
        &self,
        ontology: &OntologyIndex,
        domain: &str,
        query: &str,
        edges: &[String],
    ) -> Vec<SearchResult> {
        // Domain expansion via subClassOf*
        let expanded_domains = self.expand_domain(ontology, domain);
        let expanded_query = self.expand_identifiers(ontology, query);

        // Bounded GOVERNS closure over expanded domains; closure evidence is
        // attached to the SearchResult rows it discovered.
        let mut all_results: Vec<String> = Vec::new();
        let mut closure_evidence: HashMap<String, Vec<SearchEvidence>> = HashMap::new();
        for d in &expanded_domains {
            let closure = self.closure_governs(ontology, d, edges);
            for ev in closure.evidence {
                if let Some(target) = ev.path.first().map(|e| e.target.clone()) {
                    closure_evidence.entry(target).or_default().push(ev);
                }
            }
            for r in closure.results {
                all_results.push(r);
            }
        }

        // Build SearchResults
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut out: Vec<SearchResult> = Vec::new();
        for e in &expanded_query {
            if seen.insert(e.clone()) {
                out.push(SearchResult {
                    id: e.clone(),
                    score: 1.0,
                    payload: self.payload_for(e),
                    evidence: None,
                });
            }
        }
        for r in &all_results {
            if seen.insert(r.clone()) {
                out.push(SearchResult {
                    id: r.clone(),
                    score: 0.8,
                    payload: self.payload_for(r),
                    evidence: closure_evidence.get(r).cloned(),
                });
            }
        }
        // If nothing expanded, fall back to baseline
        if out.is_empty() {
            out.push(SearchResult {
                id: query.to_string(),
                score: 1.0,
                payload: self.payload_for(query),
                evidence: None,
            });
        }
        out
    }

    /// Production search-side domain expansion (§5.3): subclass-closure BFS,
    /// class/superclass resolution, equivalence, and identifier expansion.
    pub fn expand_domains_for_search(
        &self,
        index: &OntologyIndex,
        seed_domains: &[String],
    ) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        for d in seed_domains {
            if d.is_empty() || !out.insert(d.clone()) {
                continue;
            }
            for r in index
                .closure_subclasses(d, &self.config.closure_budget)
                .results
            {
                out.insert(r);
            }
            for p in index.expand_class(d) {
                out.insert(p);
            }
            for p in index.subclasses_of(d) {
                out.insert(p);
            }
            for p in index.superclasses_of(d) {
                out.insert(p);
            }
            for p in index.super_classes(d) {
                out.insert(p);
            }
            if let Some(e) = index.equivalent_of(d) {
                out.insert(e);
            }
            for e in index.equivalents_of(d) {
                out.insert(e);
            }
            for a in index.aliases_for(d) {
                out.insert(a);
            }
            for a in index.alt_labels_for(d) {
                out.insert(a);
            }
        }
        out
    }

    /// Production search-side relation expansion (§5.4): subPropertyOf* chain,
    /// direct subproperties, and inverses.
    pub fn expand_relations_for_search(
        &self,
        index: &OntologyIndex,
        rel: &str,
    ) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        out.insert(rel.to_string());
        for r in index.expand_relation(rel) {
            out.insert(r);
        }
        for r in index.subproperties_of(rel) {
            out.insert(r);
        }
        for r in index.inverse_of(rel) {
            out.insert(r);
        }
        // Transitive properties keep the seed relation across chains.
        if index.is_transitive(rel) {
            out.insert(rel.to_string());
        }
        out
    }

    /// SHACL validation of a payload against the index's loaded shapes.
    /// Returns no violations when no shapes are loaded.
    pub fn validate_payload(
        &self,
        index: &OntologyIndex,
        payload: &crate::traits::MemoryPayload,
    ) -> Vec<crate::rdf::shacl::ShaclViolation> {
        if index.shacl_shapes_loaded() > 0 {
            index.shacl_validate(payload)
        } else {
            Vec::new()
        }
    }
}

// ---------------------------------------------------------------------------
// OWL 2 RL materialization with proof-carrying derivation certificates.
//
// `reasonable 0.5.0-a2` (DataFrog) performs the fixed-point closure but does not
// expose which rule produced which triple. NeuroStrata therefore deterministically
// reconstructs, for every inferred triple, the exact rule instance that
// establishes it, over the base + materialized triple sets. Any inferred triple
// whose derivation cannot be reconstructed fails the whole call closed — no
// uncertified output is ever returned.
// ---------------------------------------------------------------------------

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Reasoning profile recorded on every materialization certificate so an
/// operator can tell which rule set produced an entailment (spec §2.2a).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningProfile {
    /// Restricted RDFS closure: only RDFS-allowed rules survive the audit
    /// filter (`prp-dom`, `prp-rng`, `prp-spo1`, `cax-sco`, `rdfs11-subClassOf`,
    /// `scm-spo`, `rdfs-container-membership`); OWL-only entailments and OWL
    /// inconsistency violations are pruned before certification.
    Rdfs,
    /// Full supported DataFrog OWL 2 RL materialization + certified derivations.
    #[default]
    OwlRl,
}

impl ReasoningProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rdfs => "rdfs",
            Self::OwlRl => "owl-rl",
        }
    }
}

include!("owl2rl_rules_generated.rs");

/// A single derivation step in a proof-carrying inference DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivationStep {
    pub rule: Owl2RlRuleId,
    /// Canonical N-Triple strings for the premise triples that triggered `rule`.
    pub premises: Vec<String>,
    /// Canonical N-Triple string for the entailed conclusion triple.
    pub conclusion: String,
}

/// Complete proof certificate for a materialized closure pass, suitable for
/// verification by the Lean 4 formal kernel (`src/formal_kernel.rs`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DerivationCertificate {
    pub namespace: String,
    pub profile: ReasoningProfile,
    pub base_triple_count: usize,
    pub inferred_triple_count: usize,
    pub steps: Vec<DerivationStep>,
    pub disjointness_violations: Vec<DerivationStep>,
    /// Deterministic SHA-256 digest over canonicalized profile + steps.
    pub certificate_sha256: String,
    /// True when materialization stopped early under a bound; the certified
    /// prefix is valid but incomplete and must not be presented as a full closure.
    #[serde(default)]
    pub truncated: bool,
}

/// Fail-closed outcome for `materialize_owl2_rl_with_proofs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasoningMaterializeError {
    /// Explicit base triple count exceeded the hard materialization bound.
    BaseLimitExceeded { max: usize, actual: usize },
    /// Inferred closure exceeded the caller-provided bound.
    InferredLimitExceeded { max: usize, actual: usize },
    /// Global sameAs/equality work budget exceeded (work-op units).
    WorkBudgetExceeded { max_ops: usize, actual_ops: usize },
    /// Preflight subPropertyOf/equivalentProperty closure index exceeded the
    /// hard cap tied to the base pre-allocation contract.
    ClosureLimitExceeded { max: usize, actual: usize },
    /// A property chain feeding a functional/inverse-functional join cannot be
    /// bounded from the base graph alone: its RDF list is ambiguous or
    /// incomplete, or one of its steps is supplied by another chain's
    /// fixpoint-derived triples.
    UnboundedChain { chain: String, reason: String },
    /// An inferred triple's derivation could not be reconstructed by audit.
    /// Carries the offending triple and the reason; the whole call fails closed.
    ProofUnavailable { triple: String, reason: String },
    /// The kernel chain/hash self-check rejected the certificate.
    KernelVerificationFailed { reason: String },
}

impl std::fmt::Display for ReasoningMaterializeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BaseLimitExceeded { max, actual } => write!(
                f,
                "OWL 2 RL base triple count {actual} exceeds maximum {max}"
            ),
            Self::InferredLimitExceeded { max, actual } => write!(
                f,
                "inferred triple count {actual} exceeds max_inferred_triples {max}"
            ),
            Self::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => write!(
                f,
                "sameAs work budget exceeded: {actual_ops} work ops > max {max_ops} work ops"
            ),
            Self::ClosureLimitExceeded { max, actual } => write!(
                f,
                "preflight subproperty closure entries {actual} exceed maximum {max}"
            ),
            Self::UnboundedChain { chain, reason } => write!(
                f,
                "cannot bound property chain {chain} feeding a functional property: {reason}"
            ),
            Self::ProofUnavailable { triple, reason } => write!(
                f,
                "proof unavailable for inferred triple {triple}: {reason}"
            ),
            Self::KernelVerificationFailed { reason } => {
                write!(f, "formal kernel verification failed: {reason}")
            }
        }
    }
}

impl std::error::Error for ReasoningMaterializeError {}

/// Inferred triples plus the certificate that proves them. Returned only when
/// every single inferred triple carries a reconstructed, kernel-checked proof.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterializationCertificate {
    /// Skipped in serde: oxrdf::Triple has no serde impl; the certified
    /// conclusions are available as `certificate.steps[*].conclusion` / nquads.
    #[serde(skip)]
    pub inferred_triples: Vec<oxrdf::Triple>,
    pub certificate: DerivationCertificate,
    /// Named graph IRI that isolates inferred entailments from explicit asserts.
    pub inference_graph: String,
    /// N-Quads placing every certified inferred triple in `inference_graph`.
    pub inferred_nquads: Vec<String>,
    /// RDF-star provenance annotations emitted from verified steps only:
    /// `<< s p o >> ns:derivedByRule "rule" .` and
    /// `<< s p o >> ns:certificateHash "sha256" .`
    pub rdf_star_annotations: Vec<String>,
    /// True when a bounded materialization phase stopped early because the
    /// inferred budget was exhausted. The returned triples are in-budget and
    /// certified, but the closure is incomplete and must not be presented as a
    /// full closure.
    pub truncated: bool,
    /// True when the greedy proof-closed prefix selector exhausted its bounded
    /// audit-work budget before certifying the full in-budget prefix. This is a
    /// deterministic fail-closed signal: selection stopped to guarantee prompt
    /// termination, not because the prefix was fully certified.
    pub audit_work_budget_exhausted: bool,
}

impl MaterializationCertificate {
    /// Operator-facing summary. The profile is honest: RDFS restricts the
    /// closure to the RDFS allowlist, OWL RL materializes the full closure.
    #[allow(dead_code)]
    pub fn materialization_summary(&self) -> String {
        let restricts = matches!(self.certificate.profile, ReasoningProfile::Rdfs);
        format!(
            "profile={} materialization={} profile_restricts_closure={} inferred={} verified=true",
            self.certificate.profile.as_str(),
            if restricts { "rdfs" } else { "owl-rl" },
            if restricts { "true" } else { "false" },
            self.certificate.inferred_triple_count
        )
    }
}

fn escape_nt(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            _ => out.push(c),
        }
    }
    out
}

fn nt_literal(l: &oxrdf::Literal) -> String {
    let value = escape_nt(l.value());
    match (l.language(), l.direction()) {
        (Some(lang), Some(dir)) => {
            let d = match dir {
                oxrdf::BaseDirection::Ltr => "ltr",
                oxrdf::BaseDirection::Rtl => "rtl",
            };
            format!("\"{value}\"@{lang}--{d}")
        }
        (Some(lang), None) => format!("\"{value}\"@{lang}"),
        (None, _) => {
            let dt = l.datatype().as_str();
            if dt == "http://www.w3.org/2001/XMLSchema#string" {
                format!("\"{value}\"")
            } else {
                format!("\"{value}\"^^<{}>", escape_nt(dt))
            }
        }
    }
}

fn nt_term(term: &oxrdf::Term) -> String {
    match term {
        oxrdf::Term::NamedNode(n) => format!("<{}>", escape_nt(n.as_str())),
        oxrdf::Term::BlankNode(b) => format!("_:{}", b.as_str()),
        oxrdf::Term::Literal(l) => nt_literal(l),
        oxrdf::Term::Triple(t) => format!(
            "<<({} <{}> {})>>",
            nt_subject(&t.subject),
            escape_nt(t.predicate.as_str()),
            nt_term(&t.object)
        ),
    }
}

fn nt_subject(subject: &oxrdf::NamedOrBlankNode) -> String {
    match subject {
        oxrdf::NamedOrBlankNode::NamedNode(n) => format!("<{}>", escape_nt(n.as_str())),
        oxrdf::NamedOrBlankNode::BlankNode(b) => format!("_:{}", b.as_str()),
    }
}

#[cfg(test)]
thread_local! {
    static NT_TRIPLE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_nt_calls() {
    NT_TRIPLE_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
fn nt_calls() -> usize {
    NT_TRIPLE_CALLS.with(|c| c.get())
}

/// Canonical, single-line N-Triples rendering used for digests and premises.
pub fn nt_triple(triple: &oxrdf::Triple) -> String {
    #[cfg(test)]
    NT_TRIPLE_CALLS.with(|c| c.set(c.get() + 1));
    format!(
        "{} <{}> {} .",
        nt_subject(&triple.subject),
        escape_nt(triple.predicate.as_str()),
        nt_term(&triple.object)
    )
}

fn parse_nt_triple(line: &str) -> Option<oxrdf::Triple> {
    use oxttl::NTriplesParser;
    let mut parser = NTriplesParser::new().for_reader(line.as_bytes());
    match parser.next() {
        Some(Ok(quad)) => Some(oxrdf::Triple::new(
            quad.subject,
            quad.predicate,
            quad.object,
        )),
        _ => None,
    }
}

/// Canonical material hashed into `certificate_sha256`. Covers the profile,
/// the truncation marker and every step (derivations and disjointness
/// violations), in DAG order.
///
/// A set truncation flag is committed: the certified prefix is incomplete, so
/// a verifier must not accept the certificate after the flag is cleared.
/// Unset is the historical pre-field format, so certificates persisted before
/// the field existed keep verifying (a cleared flag still changes the material
/// of a truncated certificate, and setting it changes the material of a
/// complete one, so tampering in either direction is rejected).
fn canonical_certificate_material(
    profile: ReasoningProfile,
    steps: &[DerivationStep],
    violations: &[DerivationStep],
    truncated: bool,
) -> String {
    let mut out = String::new();
    out.push_str("profile:");
    out.push_str(profile.as_str());
    out.push('\n');
    if truncated {
        out.push_str("truncated:true\n");
    }
    let mut push_step = |tag: &str, st: &DerivationStep| {
        out.push_str(tag);
        out.push('|');
        out.push_str(st.rule.as_str());
        for p in &st.premises {
            out.push('|');
            out.push_str(p);
        }
        out.push('|');
        out.push_str(&st.conclusion);
        out.push('\n');
    };
    for st in steps {
        push_step("step", st);
    }
    for st in violations {
        push_step("violation", st);
    }
    out
}

/// Named graph isolating inferred entailments from explicit ABox/TBox
/// assertions (spec §2.4.6).
pub fn inference_graph_iri(namespace: &str) -> String {
    format!("https://neurostrata.io/ns/graph/inferred#{namespace}")
}

/// SHA-256 of the canonical certificate material; hex-encoded.
pub fn certificate_digest(material: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(material.as_bytes());
    hex::encode(hasher.finalize())
}

fn iri(iri_str: &str) -> oxrdf::NamedNode {
    // Only called with vetted absolute-IRI constants; unchecked construction
    // mirrors the crate's internal conventions.
    oxrdf::NamedNode::new_unchecked(iri_str.to_string())
}

fn named_term(iri_str: &str) -> oxrdf::Term {
    oxrdf::Term::NamedNode(iri(iri_str))
}

const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_PROPERTY: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const RDFS_SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const RDFS_SUBPROP_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
const RDFS_MEMBER: &str = "http://www.w3.org/2000/01/rdf-schema#member";
const RDFS_CONTAINER_MEMBERSHIP_PROPERTY: &str =
    "http://www.w3.org/2000/01/rdf-schema#ContainerMembershipProperty";
const RDFS_DOMAIN: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const OWL_TRANSITIVE: &str = "http://www.w3.org/2002/07/owl#TransitiveProperty";
const OWL_SYMMETRIC: &str = "http://www.w3.org/2002/07/owl#SymmetricProperty";
const OWL_INVERSE_OF: &str = "http://www.w3.org/2002/07/owl#inverseOf";
const OWL_EQUIV_CLASS: &str = "http://www.w3.org/2002/07/owl#equivalentClass";
const OWL_EQUIV_PROP: &str = "http://www.w3.org/2002/07/owl#equivalentProperty";
const OWL_CHAIN_AXIOM: &str = "http://www.w3.org/2002/07/owl#propertyChainAxiom";
const OWL_ON_PROPERTY: &str = "http://www.w3.org/2002/07/owl#onProperty";
const OWL_HAS_VALUE: &str = "http://www.w3.org/2002/07/owl#hasValue";
const OWL_SOME_VALUES: &str = "http://www.w3.org/2002/07/owl#someValuesFrom";
const OWL_ALL_VALUES: &str = "http://www.w3.org/2002/07/owl#allValuesFrom";
const OWL_DISJOINT_WITH: &str = "http://www.w3.org/2002/07/owl#disjointWith";
const OWL_NOTHING: &str = "http://www.w3.org/2002/07/owl#Nothing";
const OWL_THING: &str = "http://www.w3.org/2002/07/owl#Thing";
const OWL_CLASS: &str = "http://www.w3.org/2002/07/owl#Class";
const OWL_SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";
const OWL_INTERSECTION_OF: &str = "http://www.w3.org/2002/07/owl#intersectionOf";
const OWL_UNION_OF: &str = "http://www.w3.org/2002/07/owl#unionOf";
const OWL_ONE_OF: &str = "http://www.w3.org/2002/07/owl#oneOf";
const OWL_FUNCTIONAL_PROPERTY: &str = "http://www.w3.org/2002/07/owl#FunctionalProperty";
const OWL_INVERSE_FUNCTIONAL_PROPERTY: &str =
    "http://www.w3.org/2002/07/owl#InverseFunctionalProperty";
const OWL_IRREFLEXIVE_PROPERTY: &str = "http://www.w3.org/2002/07/owl#IrreflexiveProperty";
const OWL_ASYMMETRIC_PROPERTY: &str = "http://www.w3.org/2002/07/owl#AsymmetricProperty";
const OWL_PROPERTY_DISJOINT_WITH: &str = "http://www.w3.org/2002/07/owl#propertyDisjointWith";
const OWL_COMPLEMENT_OF: &str = "http://www.w3.org/2002/07/owl#complementOf";

/// Deterministic audit index over `base ∪ inferred`, keyed by predicate IRI.
struct AuditGraph {
    all: Vec<oxrdf::Triple>,
    by_pred: HashMap<String, Vec<usize>>,
    /// Subject index: the triples whose subject matches a given node. Lets
    /// chain-shaped audits (scm-spo) jump straight to the candidate second
    /// hop instead of rescanning every triple of the relation, keeping a long
    /// `rdfs:subPropertyOf` chain O(chain) rather than O(chain^2).
    by_subject: HashMap<oxrdf::NamedOrBlankNode, Vec<usize>>,
    /// Canonical N-Triples of the authoritative base assertions. Used to rank
    /// derivations by grounding: a proof from base facts is preferred over one
    /// that depends on other inferred triples, which breaks equality/subclass
    /// cycles while keeping the reconstruction deterministic.
    base_nts: HashSet<String>,
}

impl AuditGraph {
    #[cfg(test)]
    fn new(all: Vec<oxrdf::Triple>) -> Self {
        Self::new_with_base(all.clone(), all)
    }

    fn new_with_base(all: Vec<oxrdf::Triple>, base: Vec<oxrdf::Triple>) -> Self {
        let mut by_pred: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_subject: HashMap<oxrdf::NamedOrBlankNode, Vec<usize>> = HashMap::new();
        for (i, t) in all.iter().enumerate() {
            by_pred
                .entry(t.predicate.as_str().to_string())
                .or_default()
                .push(i);
            by_subject.entry(t.subject.clone()).or_default().push(i);
        }
        let base_nts = base.iter().map(nt_triple).collect();
        Self {
            all,
            by_pred,
            by_subject,
            base_nts,
        }
    }

    /// Append one triple to the incremental graph (indexes updated in O(1)).
    fn push_triple(&mut self, t: oxrdf::Triple) {
        let i = self.all.len();
        self.by_pred
            .entry(t.predicate.as_str().to_string())
            .or_default()
            .push(i);
        self.by_subject
            .entry(t.subject.clone())
            .or_default()
            .push(i);
        self.all.push(t);
    }

    /// Remove the last triple appended by `push_triple`. Panics on empty graph.
    fn pop_triple(&mut self) {
        let Some(t) = self.all.pop() else {
            return;
        };
        let i = self.all.len();
        if let Some(v) = self.by_pred.get_mut(t.predicate.as_str()) {
            if v.last() == Some(&i) {
                v.pop();
            }
        }
        if let Some(v) = self.by_subject.get_mut(&t.subject) {
            if v.last() == Some(&i) {
                v.pop();
            }
        }
    }

    fn is_base(&self, nt: &str) -> bool {
        self.base_nts.contains(nt)
    }

    fn triples_with_pred<'s>(
        &'s self,
        pred: &str,
    ) -> impl Iterator<Item = &'s oxrdf::Triple> + use<'s> {
        self.by_pred
            .get(pred)
            .into_iter()
            .flat_map(|idxs| idxs.iter().map(|&i| &self.all[i]))
    }

    fn triples_with_subject<'s>(
        &'s self,
        subj: &oxrdf::NamedOrBlankNode,
    ) -> impl Iterator<Item = &'s oxrdf::Triple> + use<'s> {
        self.by_subject
            .get(subj)
            .into_iter()
            .flat_map(|idxs| idxs.iter().map(|&i| &self.all[i]))
    }
}

/// Keep the lexicographically smallest (deterministic) premise tuple.
fn pick_minimal(candidates: Vec<Vec<oxrdf::Triple>>) -> Option<Vec<oxrdf::Triple>> {
    candidates.into_iter().min_by(|a, b| {
        a.iter()
            .map(nt_triple)
            .collect::<Vec<_>>()
            .cmp(&b.iter().map(nt_triple).collect::<Vec<_>>())
    })
}

fn mk_step(
    rule: Owl2RlRuleId,
    premises: Vec<oxrdf::Triple>,
    conclusion: &oxrdf::Triple,
) -> DerivationStep {
    DerivationStep {
        rule,
        premises: premises.iter().map(nt_triple).collect(),
        conclusion: nt_triple(conclusion),
    }
}

/// Pick a minimal premise set that never depends on its own conclusion.
/// A self-referential candidate (e.g. reflexive subClassOf/sameAs, where
/// another sound derivation exists) forms a dependency cycle in the
/// topological order even though a well-founded proof is available. Circular
/// reasoning is unsound, so such candidates are discarded before selection.
fn pick_minimal_step(
    rule: Owl2RlRuleId,
    candidates: Vec<Vec<oxrdf::Triple>>,
    conclusion: &oxrdf::Triple,
) -> Option<DerivationStep> {
    let concl_nt = nt_triple(conclusion);
    let well_founded: Vec<_> = candidates
        .into_iter()
        .filter(|p| !p.iter().any(|t| nt_triple(t) == concl_nt))
        .collect();
    pick_minimal(well_founded).map(|p| mk_step(rule, p, conclusion))
}

fn nb_to_term(s: &oxrdf::NamedOrBlankNode) -> oxrdf::Term {
    match s {
        oxrdf::NamedOrBlankNode::NamedNode(n) => oxrdf::Term::NamedNode(n.clone()),
        oxrdf::NamedOrBlankNode::BlankNode(b) => oxrdf::Term::BlankNode(b.clone()),
    }
}

fn nb_iri(s: &oxrdf::NamedOrBlankNode) -> &str {
    match s {
        oxrdf::NamedOrBlankNode::NamedNode(n) => n.as_str(),
        _ => "",
    }
}

fn term_named(t: &oxrdf::Term) -> Option<&oxrdf::NamedNode> {
    match t {
        oxrdf::Term::NamedNode(n) => Some(n),
        _ => None,
    }
}

fn term_to_nb(t: &oxrdf::Term) -> Option<oxrdf::NamedOrBlankNode> {
    match t {
        oxrdf::Term::NamedNode(n) => Some(oxrdf::NamedOrBlankNode::NamedNode(n.clone())),
        oxrdf::Term::BlankNode(b) => Some(oxrdf::NamedOrBlankNode::BlankNode(b.clone())),
        _ => None,
    }
}

/// The subject term of a member/type triple expressed as `NamedOrBlankNode`.
fn member_nb(t: &oxrdf::Triple) -> &oxrdf::NamedOrBlankNode {
    &t.subject
}

fn audit_cax_sco(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(RDFS_SUBCLASS_OF) {
        if ax.object != t.object {
            continue;
        }
        let c1 = nb_to_term(&ax.subject);
        for m in g.triples_with_pred(RDF_TYPE) {
            if member_nb(m) == &t.subject && m.object == c1 {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::CaxSco, cand, t)
}

fn audit_cax_eqc(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_EQUIV_CLASS) {
        // Orientation 1: (c1, equivClass, t.object-class) ; member in c1.
        if ax.object == t.object {
            let c1 = nb_to_term(&ax.subject);
            for m in g.triples_with_pred(RDF_TYPE) {
                if member_nb(m) == &t.subject && m.object == c1 {
                    cand.push(vec![ax.clone(), m.clone()]);
                }
            }
        }
        // Orientation 2: t.object-class is the axiom subject (symmetric).
        if let Some(t_obj_nb) = term_to_nb(&t.object) {
            if ax.subject == t_obj_nb {
                let c1 = ax.object.clone();
                for m in g.triples_with_pred(RDF_TYPE) {
                    if member_nb(m) == &t.subject && m.object == c1 {
                        cand.push(vec![ax.clone(), m.clone()]);
                    }
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::CaxEqc, cand, t)
}

fn audit_prp_dom(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(RDFS_DOMAIN) {
        if ax.object != t.object {
            continue;
        }
        let p = nb_iri(&ax.subject);
        for m in g.triples_with_pred(p) {
            if member_nb(m) == &t.subject {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpDom, cand, t)
}

fn audit_prp_rng(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(RDFS_RANGE) {
        if ax.object != t.object {
            continue;
        }
        let p = nb_iri(&ax.subject);
        for m in g.triples_with_pred(p) {
            if m.object == nb_to_term(&t.subject) {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpRng, cand, t)
}

fn audit_prp_spo1(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(RDFS_SUBPROP_OF) {
        if ax.object != oxrdf::Term::NamedNode(t.predicate.clone()) {
            continue;
        }
        let p1 = nb_iri(&ax.subject);
        for m in g.triples_with_pred(p1) {
            if member_nb(m) == &t.subject && m.object == t.object {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpSpo1, cand, t)
}

fn audit_prp_eqp(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_EQUIV_PROP) {
        // Direction A: (A, eqp, t.pred) ; member predicate A.
        if ax.object == oxrdf::Term::NamedNode(t.predicate.clone()) {
            let p_other = nb_iri(&ax.subject);
            for m in g.triples_with_pred(p_other) {
                if member_nb(m) == &t.subject && m.object == t.object {
                    cand.push(vec![ax.clone(), m.clone()]);
                }
            }
        }
        // Direction B: (t.pred, eqp, B) ; member predicate B.
        if ax.subject == oxrdf::NamedOrBlankNode::NamedNode(t.predicate.clone()) {
            if let Some(p_other) = term_named(&ax.object) {
                for m in g.triples_with_pred(p_other.as_str()) {
                    if member_nb(m) == &t.subject && m.object == t.object {
                        cand.push(vec![ax.clone(), m.clone()]);
                    }
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpEqp, cand, t)
}

fn audit_prp_inv(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let t_obj_nb = term_to_nb(&t.object)?;
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_INVERSE_OF) {
        // t=(y, P, x). Case 1: ax=(q, inverseOf, P); m=(x, q, y).
        if ax.object == oxrdf::Term::NamedNode(t.predicate.clone()) {
            let q = nb_iri(&ax.subject);
            for m in g.triples_with_pred(q) {
                if member_nb(m) == &t_obj_nb && m.object == nb_to_term(&t.subject) {
                    cand.push(vec![ax.clone(), m.clone()]);
                }
            }
        }
        // Case 2: ax=(P, inverseOf, q); m=(x, q, y).
        if ax.subject == oxrdf::NamedOrBlankNode::NamedNode(t.predicate.clone()) {
            if let Some(q) = term_named(&ax.object) {
                for m in g.triples_with_pred(q.as_str()) {
                    if member_nb(m) == &t_obj_nb && m.object == nb_to_term(&t.subject) {
                        cand.push(vec![ax.clone(), m.clone()]);
                    }
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpInv, cand, t)
}

fn audit_prp_symp(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let p = t.predicate.as_str();
    let mut cand = Vec::new();
    let sym: Vec<oxrdf::Triple> = g
        .triples_with_pred(RDF_TYPE)
        .filter(|m| m.object == named_term(OWL_SYMMETRIC))
        .filter(|m| nb_iri(&m.subject) == p)
        .cloned()
        .collect();
    let t_obj_nb = term_to_nb(&t.object)?;
    for ax in sym {
        for m in g.triples_with_pred(p) {
            if member_nb(m) == &t_obj_nb && m.object == nb_to_term(&t.subject) {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpSymp, cand, t)
}

fn audit_prp_trp(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let p = t.predicate.as_str();
    let trans: Vec<oxrdf::Triple> = g
        .triples_with_pred(RDF_TYPE)
        .filter(|m| m.object == named_term(OWL_TRANSITIVE))
        .filter(|m| nb_iri(&m.subject) == p)
        .cloned()
        .collect();
    if trans.is_empty() {
        return None;
    }
    let mut cand = Vec::new();
    for ax in &trans {
        for m1 in g.triples_with_pred(p) {
            if member_nb(m1) != &t.subject {
                continue;
            }
            let Some(mid) = term_to_nb(&m1.object) else {
                continue;
            };
            for m2 in g.triples_with_pred(p) {
                if member_nb(m2) == &mid && m2.object == t.object {
                    cand.push(vec![ax.clone(), m1.clone(), m2.clone()]);
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpTrp, cand, t)
}

fn audit_prp_spo2(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_CHAIN_AXIOM) {
        if nb_iri(&ax.subject) != t.predicate.as_str() {
            continue;
        }
        // Walk the rdf:List chain from the axiom object. Malformed/cyclic
        // lists are skipped (not a usable chain axiom) rather than aborting
        // the whole audit, so other valid chain axioms can still be proven.
        let Some((chain_nodes, cells)) = walk_list(g, &ax.object) else {
            continue;
        };
        if chain_nodes.is_empty() {
            continue;
        }
        // Chain N member triples from t.subject to t.object across the full
        // property list [p1, ..., pk] (supports >2-step chains). Backtrack so a
        // dead-end lexicographically-first branch at an intermediate hop does not
        // mask a valid later branch (#602).
        fn dfs_prp_spo2(
            g: &AuditGraph,
            chain: &[oxrdf::NamedNode],
            hop: usize,
            cur: &oxrdf::NamedOrBlankNode,
            target: &oxrdf::Term,
            path: &mut Vec<oxrdf::Triple>,
            visited: &mut HashSet<(usize, oxrdf::NamedOrBlankNode)>,
        ) -> bool {
            if hop == chain.len() || hop >= MAX_PRP_SPO2_CHAIN_DEPTH {
                return false;
            }
            let last = hop + 1 == chain.len();
            let mut candidates: Vec<oxrdf::Triple> = g
                .triples_with_pred(chain[hop].as_str())
                .filter(|m| member_nb(m) == cur)
                .filter(|m| !last || &m.object == target)
                .cloned()
                .collect();
            candidates.sort_by_key(nt_triple);
            for m in candidates {
                if last {
                    path.push(m);
                    return true;
                }
                let Some(next_nb) = term_to_nb(&m.object) else {
                    continue;
                };
                let state = (hop + 1, next_nb.clone());
                if !visited.insert(state) {
                    continue;
                }
                path.push(m.clone());
                if dfs_prp_spo2(g, chain, hop + 1, &next_nb, target, path, visited) {
                    return true;
                }
                path.pop();
                // keep visited: same (hop,node) suffix is a dead end
            }
            false
        }

        let mut members: Vec<oxrdf::Triple> = Vec::with_capacity(chain_nodes.len());
        let mut visited: HashSet<(usize, oxrdf::NamedOrBlankNode)> = HashSet::new();
        visited.insert((0, t.subject.clone()));
        if !dfs_prp_spo2(
            g,
            &chain_nodes,
            0,
            &t.subject,
            &t.object,
            &mut members,
            &mut visited,
        ) {
            continue;
        }
        let mut premises = vec![ax.clone()];
        premises.extend(cells);
        premises.extend(members);
        cand.push(premises);
    }
    pick_minimal_step(Owl2RlRuleId::PrpSpo2, cand, t)
}

fn audit_cls_hv(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let p = t.predicate.as_str();
    let mut cand = Vec::new();
    for ax1 in g.triples_with_pred(OWL_ON_PROPERTY) {
        if ax1.object != oxrdf::Term::NamedNode(t.predicate.clone()) {
            continue;
        }
        let c_nb = ax1.subject.clone();
        for ax2 in g.triples_with_pred(OWL_HAS_VALUE) {
            if ax2.subject != c_nb || ax2.object != t.object {
                continue;
            }
            for m in g.triples_with_pred(RDF_TYPE) {
                if member_nb(m) == &t.subject && m.object == nb_to_term(&c_nb) {
                    cand.push(vec![ax1.clone(), ax2.clone(), m.clone()]);
                }
            }
        }
    }
    let _ = p;
    // cls-hv2: (x onProperty p) ^ (x hasValue y) ^ (u p y) => (u rdf:type x)
    if t.predicate.as_str() == RDF_TYPE {
        for ax2 in g.triples_with_pred(OWL_HAS_VALUE) {
            if nb_to_term(&ax2.subject) != t.object {
                continue;
            }
            let y = ax2.object.clone();
            for ax1 in g.triples_with_pred(OWL_ON_PROPERTY) {
                if ax1.subject != ax2.subject {
                    continue;
                }
                let Some(p1n) = term_named(&ax1.object) else {
                    continue;
                };
                let p1 = p1n.as_str().to_string();
                for m in g.triples_with_pred(&p1) {
                    if member_nb(m) == &t.subject && m.object == y {
                        cand.push(vec![ax1.clone(), ax2.clone(), m.clone()]);
                    }
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::ClsHv, cand, t)
}

fn audit_cls_svf(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    // t = (x, rdf:type, C) : C onProperty P, C someValuesFrom C2, (x P y), (y a C2).
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax1 in g.triples_with_pred(OWL_ON_PROPERTY) {
        if term_named(&ax1.object).is_none() {
            continue;
        }
        if nb_to_term(&ax1.subject) != t.object {
            continue;
        }
        let p = term_named(&ax1.object).unwrap().as_str().to_string();
        for ax2 in g.triples_with_pred(OWL_SOME_VALUES) {
            if ax2.subject != ax1.subject {
                continue;
            }
            let c2 = ax2.object.clone();
            for m1 in g.triples_with_pred(&p) {
                if member_nb(m1) != &t.subject {
                    continue;
                }
                let Some(filler) = term_to_nb(&m1.object) else {
                    continue;
                };
                for m2 in g.triples_with_pred(RDF_TYPE) {
                    if member_nb(m2) == &filler && m2.object == c2 {
                        cand.push(vec![ax1.clone(), ax2.clone(), m1.clone(), m2.clone()]);
                    }
                }
            }
        }
    }
    // cls-svf2: (x someValuesFrom owl:Thing) ^ (x onProperty p) ^ (u p v) => (u rdf:type x)
    for ax2 in g.triples_with_pred(OWL_SOME_VALUES) {
        if nb_to_term(&ax2.subject) != t.object {
            continue;
        }
        if ax2.object != named_term(OWL_THING) {
            continue;
        }
        for ax1 in g.triples_with_pred(OWL_ON_PROPERTY) {
            if ax1.subject != ax2.subject {
                continue;
            }
            let Some(p1n) = term_named(&ax1.object) else {
                continue;
            };
            let p1 = p1n.as_str().to_string();
            for m in g.triples_with_pred(&p1) {
                if member_nb(m) == &t.subject {
                    cand.push(vec![ax1.clone(), ax2.clone(), m.clone()]);
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::ClsSvf, cand, t)
}

fn audit_cls_avf(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    // t = (y, rdf:type, C2) : C onProperty P, C allValuesFrom C2, (x a C), (x P y).
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax2 in g.triples_with_pred(OWL_ALL_VALUES) {
        if ax2.object != t.object {
            continue;
        }
        for ax1 in g.triples_with_pred(OWL_ON_PROPERTY) {
            if ax1.subject != ax2.subject {
                continue;
            }
            let p = term_named(&ax1.object)?.as_str().to_string();
            let c = ax1.subject.clone();
            for m1 in g.triples_with_pred(&p) {
                if m1.object != nb_to_term(&t.subject) {
                    continue;
                }
                for m2 in g.triples_with_pred(RDF_TYPE) {
                    if member_nb(m2) == &m1.subject && m2.object == nb_to_term(&c) {
                        cand.push(vec![ax1.clone(), ax2.clone(), m2.clone(), m1.clone()]);
                    }
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::ClsAvf, cand, t)
}

/// Walk an rdf:List from `head`; returns (member URIs, cell triples).
/// Fuel derives from graph size, so any finite valid list is supported;
/// revisiting a cell means a cycle and the list is rejected.
fn walk_list(
    g: &AuditGraph,
    head: &oxrdf::Term,
) -> Option<(Vec<oxrdf::NamedNode>, Vec<oxrdf::Triple>)> {
    let mut members = Vec::new();
    let mut cells = Vec::new();
    let mut cur = head.clone();
    let fuel = g.all.len() + 1;
    let mut visited: HashSet<oxrdf::Term> = HashSet::new();
    for _ in 0..fuel {
        if cur == named_term(RDF_NIL) {
            return Some((members, cells));
        }
        if !visited.insert(cur.clone()) {
            return None;
        }
        let cur_nb = term_to_nb(&cur)?;
        let first = g
            .triples_with_pred(RDF_FIRST)
            .find(|c| c.subject == cur_nb)
            .cloned();
        let rest = g
            .triples_with_pred(RDF_REST)
            .find(|c| c.subject == cur_nb)
            .cloned();
        let (first, rest) = match (first, rest) {
            (Some(f), Some(r)) => (f, r),
            _ => return None,
        };
        let pi = term_named(&first.object)?;
        members.push(pi.clone());
        cells.push(first);
        cells.push(rest.clone());
        cur = rest.object;
    }
    None
}

/// scm-eqc: EQC(c1,c2) -> SCO(c1,c2) and SCO(c2,c1). One premise.
fn audit_scm_eqc(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDFS_SUBCLASS_OF {
        return None;
    }
    let t_subject_term = nb_to_term(&t.subject);
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_EQUIV_CLASS) {
        // EQC(a,b) -> SCO(a,b): t = (a SCO b)
        if nb_to_term(&ax.subject) == t_subject_term && ax.object == t.object {
            cand.push(vec![ax.clone()]);
            continue;
        }
        // EQC(b,a) -> SCO(a,b): t = (a SCO b) with premise EQC(b,a)
        if nb_to_term(&ax.subject) == t.object && ax.object == t_subject_term {
            cand.push(vec![ax.clone()]);
        }
    }
    pick_minimal_step(Owl2RlRuleId::ScmEqc, cand, t)
}

/// scm-eqp1/2: EQP(p1,p2) -> SPO(p1,p2) (scm-eqp1, forward) and
/// SPO(p2,p1) from EQP(p1,p2) (scm-eqp2, reverse link). One premise.
fn audit_scm_eqp1(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDFS_SUBPROP_OF {
        return None;
    }
    let t_subject_term = nb_to_term(&t.subject);
    let mut cand_eqp1 = Vec::new();
    let mut cand_eqp2 = Vec::new();
    for ax in g.triples_with_pred(OWL_EQUIV_PROP) {
        // EQP(a,b) -> SPO(a,b): t = (a SPO b)
        if nb_to_term(&ax.subject) == t_subject_term && ax.object == t.object {
            cand_eqp1.push(vec![ax.clone()]);
            continue;
        }
        // EQP(b,a) -> SPO(a,b): t = (a SPO b) with premise EQP(b,a) (reverse link)
        if nb_to_term(&ax.subject) == t.object && ax.object == t_subject_term {
            cand_eqp2.push(vec![ax.clone()]);
        }
    }
    let s1 = pick_minimal_step(Owl2RlRuleId::ScmEqp1, cand_eqp1, t);
    let s2 = pick_minimal_step(Owl2RlRuleId::ScmEqp2, cand_eqp2, t);
    match (s1, s2) {
        (Some(a), Some(b)) => {
            let na = a.premises.iter().filter(|p| !g.is_base(p)).count();
            let nb = b.premises.iter().filter(|p| !g.is_base(p)).count();
            if na <= nb { Some(a) } else { Some(b) }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// rdfs11-subClassOf: SCO(A,B) ^ SCO(B,C) => SCO(A,C) (A==C allowed).
fn audit_rdfs11(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDFS_SUBCLASS_OF {
        return None;
    }
    let mut cand = Vec::new();
    for ax1 in g.triples_with_pred(RDFS_SUBCLASS_OF) {
        if ax1.subject != t.subject {
            continue;
        }
        let Some(mid) = term_to_nb(&ax1.object) else {
            continue;
        };
        for ax2 in g.triples_with_pred(RDFS_SUBCLASS_OF) {
            if ax2.subject == mid && ax2.object == t.object {
                cand.push(vec![ax1.clone(), ax2.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::RdfsScoTrans, cand, t)
}

/// scm-spo: SPO(p1,p2) ^ SPO(p2,p3) => SPO(p1,p3) (p1==p3 allowed).
fn audit_scm_spo(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDFS_SUBPROP_OF {
        return None;
    }
    let mut cand = Vec::new();
    for ax1 in g.triples_with_pred(RDFS_SUBPROP_OF) {
        if ax1.subject != t.subject {
            continue;
        }
        let Some(mid) = term_to_nb(&ax1.object) else {
            continue;
        };
        // Jump straight to the triples whose subject is the midpoint instead
        // of rescanning every subPropertyOf triple: a 100-link chain runs
        // hundreds of millions of scans in the quadratic form.
        for ax2 in g.triples_with_subject(&mid) {
            if ax2.predicate.as_str() == RDFS_SUBPROP_OF && ax2.object == t.object {
                cand.push(vec![ax1.clone(), ax2.clone()]);
            }
        }
    }
    let concl_nt = nt_triple(t);
    let well_founded: Vec<_> = cand
        .into_iter()
        .filter(|p| !p.iter().any(|x| nt_triple(x) == concl_nt))
        .collect();
    // scm-spo witness ranking (#585/#602, J-P2-1/J-P2-4/J-P2-6/J-P2-10):
    // rank by groundedness preference, not proof of acyclicity. "Grounded"
    // means each hop lies on a finite base-only rdfs:subPropertyOf path
    // (s ->* mid and mid ->* o). When any grounded witness exists, discard
    // ungrounded candidates so re-selection prefers finite/base-anchored
    // evidence. Tie-break by total grounded path length, then fewest non-base
    // premises, then lexicographic premise tuple for determinism.
    fn base_spo_distance(
        g: &AuditGraph,
        src: &oxrdf::NamedOrBlankNode,
        dst: &oxrdf::Term,
    ) -> Option<usize> {
        if &nb_to_term(src) == dst {
            return Some(0);
        }
        let mut q: std::collections::VecDeque<(oxrdf::NamedOrBlankNode, usize)> =
            std::collections::VecDeque::new();
        let mut seen: HashSet<oxrdf::NamedOrBlankNode> = HashSet::new();
        q.push_back((src.clone(), 0));
        seen.insert(src.clone());
        while let Some((cur, d)) = q.pop_front() {
            for ax in g.triples_with_subject(&cur) {
                if ax.predicate.as_str() != RDFS_SUBPROP_OF {
                    continue;
                }
                if !g.is_base(&nt_triple(ax)) {
                    continue;
                }
                if &ax.object == dst {
                    return Some(d + 1);
                }
                let Some(nb) = term_to_nb(&ax.object) else {
                    continue;
                };
                if seen.insert(nb.clone()) {
                    q.push_back((nb, d + 1));
                }
            }
        }
        None
    }
    // Schwartzian transform: compute distance key once per candidate (J-P2-4).
    type KeyedCandidate = (bool, usize, usize, Vec<String>, Vec<oxrdf::Triple>);
    let mut keyed: Vec<KeyedCandidate> = well_founded
        .into_iter()
        .map(|p| {
            let (d1, d2) = if p.len() == 2 {
                let mid = term_to_nb(&p[0].object);
                let d1 = base_spo_distance(g, &t.subject, &p[0].object);
                let d2 = mid
                    .as_ref()
                    .and_then(|m| base_spo_distance(g, m, &t.object));
                (d1, d2)
            } else {
                (None, None)
            };
            let grounded = d1.is_some() && d2.is_some();
            let total = d1.unwrap_or(usize::MAX / 2) + d2.unwrap_or(usize::MAX / 2);
            let non_base = p.iter().filter(|x| !g.is_base(&nt_triple(x))).count();
            let lex = p.iter().map(nt_triple).collect::<Vec<_>>();
            (!grounded, total, non_base, lex, p)
        })
        .collect();
    // Grounded candidates already sort before non-grounded by the `!grounded`
    // key, and we return only the first candidate; no retain needed.
    keyed.sort_by(|a, b| (&a.0, a.1, a.2, &a.3).cmp(&(&b.0, b.1, b.2, &b.3)));
    keyed
        .into_iter()
        .next()
        .map(|(_, _, _, _, p)| mk_step(Owl2RlRuleId::ScmSpo, p, t))
}

/// eq-sym: sameAs(x,y) => sameAs(y,x). One premise.
fn audit_eq_sym(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != OWL_SAME_AS {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_SAME_AS) {
        // ax=(a, SA, b) -> t=(b, SA, a)
        let ax_obj_nb = term_to_nb(&ax.object);
        if ax_obj_nb.as_ref() == Some(&t.subject) && nb_to_term(&ax.subject) == t.object.clone() {
            cand.push(vec![ax.clone()]);
        }
    }
    pick_minimal_step(Owl2RlRuleId::EqSym, cand, t)
}

/// eq-trans: sameAs(x,y) ^ sameAs(y,z) => sameAs(x,z). Two premises.
fn audit_eq_trans(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != OWL_SAME_AS {
        return None;
    }
    let mut cand = Vec::new();
    for ax1 in g.triples_with_pred(OWL_SAME_AS) {
        if nb_to_term(&ax1.subject) != nb_to_term(&t.subject) {
            continue;
        }
        let Some(mid) = term_to_nb(&ax1.object) else {
            continue;
        };
        for ax2 in g.triples_with_pred(OWL_SAME_AS) {
            if ax2.subject == mid && ax2.object == t.object {
                // A cyclic trans step would leave its premises unavailable in
                // the certificate order. A chain is safe when it is grounded
                // in base facts, or when its intermediate sorts strictly
                // between the endpoints: every premise is then strictly
                // shorter than the conclusion it proves, so dependencies
                // cannot loop back.
                let grounded = g.is_base(&nt_triple(ax1)) && g.is_base(&nt_triple(ax2));
                if grounded || trans_intermediate_is_between(&t.subject, &ax1.object, &t.object) {
                    cand.push(vec![ax1.clone(), ax2.clone()]);
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::EqTrans, cand, t)
}

/// eq-rep-s: sameAs(s1,s2) ^ T(s1,p,o) => T(s2,p,o) (sameAs symmetric).
fn audit_eq_rep_s(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let t_subj = nb_to_term(&t.subject);
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_SAME_AS) {
        let other = if ax.object == t_subj {
            nb_to_term(&ax.subject)
        } else if nb_to_term(&ax.subject) == t_subj {
            ax.object.clone()
        } else {
            continue;
        };
        let Some(other_nb) = term_to_nb(&other) else {
            continue;
        };
        for m in g.triples_with_pred(t.predicate.as_str()) {
            if m.subject == other_nb && m.object == t.object {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::EqRepS, cand, t)
}

/// eq-rep-p: sameAs(p1,p2) ^ T(s,p1,o) => T(s,p2,o).
fn audit_eq_rep_p(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let t_pred_term = oxrdf::Term::NamedNode(t.predicate.clone());
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_SAME_AS) {
        let other = if ax.object == t_pred_term {
            nb_to_term(&ax.subject)
        } else if nb_to_term(&ax.subject) == t_pred_term {
            ax.object.clone()
        } else {
            continue;
        };
        let Some(p1n) = term_named(&other) else {
            continue;
        };
        let p1 = p1n.as_str().to_string();
        for m in g.triples_with_pred(&p1) {
            if m.subject == t.subject && m.object == t.object {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::EqRepP, cand, t)
}

/// eq-rep-o: sameAs(o1,o2) ^ T(s,p,o1) => T(s,p,o2).
fn audit_eq_rep_o(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_SAME_AS) {
        let other = if ax.object == t.object {
            nb_to_term(&ax.subject)
        } else if nb_to_term(&ax.subject) == t.object {
            ax.object.clone()
        } else {
            continue;
        };
        for m in g.triples_with_pred(t.predicate.as_str()) {
            if m.subject == t.subject && m.object == other {
                cand.push(vec![ax.clone(), m.clone()]);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::EqRepO, cand, t)
}

/// prp-fp: functional property values are the same individual.
/// (?p rdf:type owl:FunctionalProperty) ^ (?x ?p ?y1) ^ (?x ?p ?y2),
/// y1 != y2 => (?y1 owl:sameAs ?y2)
fn audit_prp_fp(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != OWL_SAME_AS {
        return None;
    }
    let y1 = nb_to_term(&t.subject);
    if y1 == t.object {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(RDF_TYPE) {
        if ax.object != named_term(OWL_FUNCTIONAL_PROPERTY) {
            continue;
        }
        let p = nb_iri(&ax.subject);
        if p.is_empty() {
            continue;
        }
        for m1 in g.triples_with_pred(p) {
            if m1.object != y1 {
                continue;
            }
            let x = m1.subject.clone();
            for m2 in g.triples_with_pred(p) {
                if m2.subject == x && m2.object == t.object && m2.object != m1.object {
                    cand.push(vec![ax.clone(), m1.clone(), m2.clone()]);
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpFp, cand, t)
}

/// prp-ifp: inverse-functional property subjects are the same individual.
/// (?p rdf:type owl:InverseFunctionalProperty) ^ (?x1 ?p ?y) ^ (?x2 ?p ?y),
/// x1 != x2 => (?x1 owl:sameAs ?x2)
fn audit_prp_ifp(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != OWL_SAME_AS {
        return None;
    }
    let x1 = nb_to_term(&t.subject);
    if x1 == t.object {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(RDF_TYPE) {
        if ax.object != named_term(OWL_INVERSE_FUNCTIONAL_PROPERTY) {
            continue;
        }
        let p = nb_iri(&ax.subject);
        if p.is_empty() {
            continue;
        }
        for m1 in g.triples_with_pred(p) {
            if m1.subject != t.subject {
                continue;
            }
            let y = m1.object.clone();
            for m2 in g.triples_with_pred(p) {
                if m2.object == y && m2.subject != m1.subject && nb_to_term(&m2.subject) == t.object
                {
                    cand.push(vec![ax.clone(), m1.clone(), m2.clone()]);
                }
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::PrpIfp, cand, t)
}

/// cls-int1: T(x, each part of I) ^ T(I owl:intersectionOf L) => T(x, I).
fn audit_cls_int1(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_INTERSECTION_OF) {
        if nb_to_term(&ax.subject) != t.object {
            continue;
        }
        // Malformed/cyclic/unterminated intersection lists are skipped (not a
        // usable axiom) rather than aborting the whole audit.
        let Some((members, cells)) = walk_list(g, &ax.object) else {
            continue;
        };
        if members.is_empty() {
            continue;
        }
        let mut premises = vec![ax.clone()];
        premises.extend(cells);
        let mut ok = true;
        for m_class in &members {
            match g
                .triples_with_pred(RDF_TYPE)
                .find(|m| m.subject == t.subject && m.object == named_term(m_class.as_str()))
                .cloned()
            {
                Some(m) => premises.push(m),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            cand.push(premises);
        }
    }
    pick_minimal_step(Owl2RlRuleId::ClsInt1, cand, t)
}

/// cls-int2: T(x, I) ^ T(I owl:intersectionOf L) => T(x, each part of L).
fn audit_cls_int2(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_INTERSECTION_OF) {
        let target = ax.subject.clone();
        let (members, cells) = match walk_list(g, &ax.object) {
            Some(v) => v,
            None => continue,
        };
        if !members.iter().any(|m| named_term(m.as_str()) == t.object) {
            continue;
        }
        // premises: axiom + cells + membership triple T(t.subject, I)
        let membership = g
            .triples_with_pred(RDF_TYPE)
            .find(|m| m.subject == t.subject && m.object == nb_to_term(&target));
        match membership {
            Some(m) => {
                let mut premises = vec![ax.clone()];
                premises.extend(cells);
                premises.push(m.clone());
                cand.push(premises);
            }
            None => continue,
        }
    }
    pick_minimal_step(Owl2RlRuleId::ClsInt2, cand, t)
}

/// cls-uni: T(x, ci in L) ^ T(U owl:unionOf L) => T(x, U).
fn audit_cls_uni(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let mut cand = Vec::new();
    for ax in g.triples_with_pred(OWL_UNION_OF) {
        if nb_to_term(&ax.subject) != t.object {
            continue;
        }
        let (members, cells) = match walk_list(g, &ax.object) {
            Some(v) => v,
            None => continue,
        };
        for m_class in &members {
            let member = g
                .triples_with_pred(RDF_TYPE)
                .find(|m| m.subject == t.subject && m.object == named_term(m_class.as_str()));
            if let Some(m) = member {
                let mut premises = vec![ax.clone()];
                premises.extend(cells.iter().cloned());
                premises.push(m.clone());
                cand.push(premises);
            }
        }
    }
    pick_minimal_step(Owl2RlRuleId::ClsUni, cand, t)
}

/// cls-oo: T(c owl:oneOf L) ^ yi in L => T(yi rdf:type c).
fn audit_cls_oo(g: &AuditGraph, t: &oxrdf::Triple) -> (Option<DerivationStep>, bool) {
    let (step, _fuel, exhausted) = audit_cls_oo_impl(g, t);
    (step, exhausted)
}

#[cfg(test)]
fn audit_cls_oo_with_stats(
    g: &AuditGraph,
    t: &oxrdf::Triple,
) -> (Option<DerivationStep>, usize, bool) {
    audit_cls_oo_impl(g, t)
}

fn audit_cls_oo_impl(g: &AuditGraph, t: &oxrdf::Triple) -> (Option<DerivationStep>, usize, bool) {
    if t.predicate.as_str() != RDF_TYPE {
        return (None, 0, false);
    }
    let t_subject_term = nb_to_term(&t.subject);
    let mut cand = Vec::new();
    let mut max_arena: usize = 0;
    let mut fuel_exhausted = false;
    for ax in g.triples_with_pred(OWL_ONE_OF) {
        if nb_to_term(&ax.subject) != t.object {
            continue;
        }
        // Walk the RDF list, considering all matching rdf:first/rdf:rest arcs
        // (malformed multi-arcs) and emitting a proof per matching member arc
        // using only the prefix cells needed to reach that member (#585).
        // Parent-pointer arena avoids per-node cloning (#602 J-P2-3). Fuel is
        // charged per (first,rest) expansion pair (#618) so a single multi-arc
        // list cell cannot push an unbounded number of arena entries. BFS
        // (FIFO) explores shorter prefixes first. Cycle membership is checked
        // by walking the parent chain (O(depth), no heap allocation per push).
        let mut arena: Vec<(oxrdf::Triple, oxrdf::Triple, Option<usize>)> = Vec::new();
        let mut queue: std::collections::VecDeque<(oxrdf::Term, Option<usize>)> =
            std::collections::VecDeque::new();
        queue.push_back((ax.object.clone(), None));
        let fuel_budget = g.all.len().saturating_mul(4).saturating_add(16);
        let mut fuel = fuel_budget;
        'bfs: while let Some((cur, prefix_tail)) = queue.pop_front() {
            if cur == named_term(RDF_NIL) {
                continue;
            }
            let Some(cur_nb) = term_to_nb(&cur) else {
                continue;
            };
            // Cyclic branch guard: walk ancestor chain for current node.
            // The immediate parent edge's object is always `cur` (it is how we
            // arrived), so only the root and strictly earlier ancestors count
            // as a revisit; a rest self-loop is a cycle too.
            let mut seen_on_path = false;
            if let Some(parent_idx) = prefix_tail {
                let (_, parent_rest, _) = &arena[parent_idx];
                if cur == ax.object || parent_rest.subject == cur_nb {
                    seen_on_path = true;
                }
                let mut anc = arena[parent_idx].2;
                while let Some(i) = anc {
                    if arena[i].1.object == cur {
                        seen_on_path = true;
                        break;
                    }
                    anc = arena[i].2;
                }
            }
            if seen_on_path {
                continue;
            }

            let firsts: Vec<oxrdf::Triple> = g
                .triples_with_pred(RDF_FIRST)
                .filter(|c| c.subject == cur_nb)
                .cloned()
                .collect();
            let rests: Vec<oxrdf::Triple> = g
                .triples_with_pred(RDF_REST)
                .filter(|c| c.subject == cur_nb)
                .cloned()
                .collect();
            if firsts.is_empty() || rests.is_empty() {
                continue; // malformed/unterminated branch
            }
            for first in &firsts {
                for rest in &rests {
                    if fuel == 0 {
                        // #746 F0073: surface exhaustion so callers can
                        // distinguish "no proof found" from "search truncated".
                        fuel_exhausted = true;
                        break 'bfs;
                    }
                    fuel = fuel.saturating_sub(1);
                    let idx = arena.len();
                    arena.push((first.clone(), rest.clone(), prefix_tail));
                    debug_assert!(arena.len() <= fuel_budget);
                    if first.object == t_subject_term {
                        let mut pairs: Vec<(oxrdf::Triple, oxrdf::Triple)> = Vec::new();
                        let mut cur_idx = Some(idx);
                        while let Some(i) = cur_idx {
                            let (f, r, parent) = &arena[i];
                            pairs.push((f.clone(), r.clone()));
                            cur_idx = *parent;
                        }
                        pairs.reverse();
                        let mut premises = vec![ax.clone()];
                        for (f, r) in pairs {
                            premises.push(f);
                            premises.push(r);
                        }
                        cand.push(premises);
                    }
                    queue.push_back((rest.object.clone(), Some(idx)));
                }
            }
        }
        if arena.len() > max_arena {
            max_arena = arena.len();
        }
        // Sound positive witnesses discovered before fuel exhaustion are kept
        // in `cand`; unexplored branches after fuel exhaustion simply emit no
        // candidates (fail-closed for unreached members).
    }
    (
        pick_minimal_step(Owl2RlRuleId::ClsOo, cand, t),
        max_arena,
        fuel_exhausted,
    )
}

/// Zero-premise universe axioms emitted by the engine (owl:Thing / owl:Class /
/// True for `rdf:_1`, `rdf:_2`, ... container-membership predicate IRIs.
fn is_container_membership_iri(s: &str) -> bool {
    match s.strip_prefix(RDF_NS) {
        Some(rest) => {
            !rest.is_empty()
                && rest.starts_with('_')
                && rest[1..].bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// rdfs12: using `rdf:_n` as a predicate yields three axiomatic consequences
/// (rdf:Property typing, ContainerMembershipProperty typing, and
/// rdfs:subPropertyOf rdfs:member). The single premise is a graph triple that
/// actually uses `rdf:_n` as its predicate.
fn audit_rdfs_container(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    let cm = nb_iri(&t.subject);
    if !is_container_membership_iri(cm) {
        return None;
    }
    let p = t.predicate.as_str();
    let shape_ok = (p == RDF_TYPE
        && (t.object == named_term(RDF_PROPERTY)
            || t.object == named_term(RDFS_CONTAINER_MEMBERSHIP_PROPERTY)))
        || (p == RDFS_SUBPROP_OF && t.object == named_term(RDFS_MEMBER));
    if !shape_ok {
        return None;
    }
    let usage = g.triples_with_pred(cm).next()?.clone();
    Some(mk_step(Owl2RlRuleId::RdfsContainer, vec![usage], t))
}

/// owl:Nothing reflexivity plus universal T(?x rdf:type owl:Thing) for subject
/// nodes). Deterministic and zero-premise; certified as axiom steps.
fn audit_owl_universe(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    if t.predicate.as_str() != RDF_TYPE {
        return None;
    }
    let thing = named_term(OWL_THING);
    let class = named_term(OWL_CLASS);
    let axiom = (nb_to_term(&t.subject) == thing && t.object == thing)
        || (nb_to_term(&t.subject) == thing && t.object == class)
        || (nb_to_term(&t.subject) == named_term(OWL_NOTHING) && t.object == thing)
        || (nb_to_term(&t.subject) == named_term(OWL_NOTHING) && t.object == class);
    // Universal T(?x rdf:type owl:Thing) is certified only when ?x occurs as a
    // subject in the authoritative graph; no free membership for object-only nodes.
    let universal = t.object == thing && g.all.iter().any(|src| src.subject == t.subject);
    if axiom || universal {
        return Some(mk_step(Owl2RlRuleId::OwlUniverse, Vec::new(), t));
    }
    None
}

/// Attempt to reconstruct one auditable rule instance for `t`.
///
/// Every applicable rule contributes a candidate. Candidates are ranked by
/// grounding (fewest non-base premises) then by fixed rule priority, with the
/// zero-premise owl-universe axiom ranked last so a real derivation is never
/// pre-empted. This prefers base-fact proofs over mutually-dependent inferred
/// chains, which would otherwise form cycles (e.g. eq-sym deriving
/// x sameAs z from z sameAs x while eq-trans has a base-grounded proof).
fn audit_step(g: &AuditGraph, t: &oxrdf::Triple) -> Option<DerivationStep> {
    audit_step_outcome(g, t).step
}

/// Outcome of reconstructing one derivation step.
///
/// `exhausted` is true when a bounded rule search (the cls-oo RDF list walk)
/// hit its fuel cap. With no step, exhaustion means "unknown", not "no proof
/// exists": callers must not read it as a definitive negative (F0073).
struct AuditStepOutcome {
    step: Option<DerivationStep>,
    exhausted: bool,
}

fn audit_step_outcome(g: &AuditGraph, t: &oxrdf::Triple) -> AuditStepOutcome {
    let mut steps: Vec<(usize, DerivationStep)> = Vec::new();
    let mut push = |priority: usize, st: Option<DerivationStep>| {
        if let Some(s) = st {
            steps.push((priority, s));
        }
    };
    // Fixed priority order keeps reconstruction deterministic on ties.
    push(0, audit_cax_sco(g, t));
    push(1, audit_cax_eqc(g, t));
    push(2, audit_prp_dom(g, t));
    push(3, audit_prp_rng(g, t));
    push(4, audit_prp_spo1(g, t));
    push(5, audit_prp_eqp(g, t));
    push(6, audit_prp_inv(g, t));
    push(7, audit_prp_symp(g, t));
    push(8, audit_prp_trp(g, t));
    push(9, audit_prp_spo2(g, t));
    push(10, audit_cls_hv(g, t));
    push(11, audit_cls_svf(g, t));
    push(12, audit_cls_avf(g, t));
    push(13, audit_scm_eqc(g, t));
    push(14, audit_rdfs11(g, t));
    push(15, audit_eq_sym(g, t));
    push(16, audit_eq_trans(g, t));
    push(17, audit_eq_rep_s(g, t));
    push(18, audit_eq_rep_p(g, t));
    push(19, audit_eq_rep_o(g, t));
    push(20, audit_cls_int1(g, t));
    push(21, audit_cls_int2(g, t));
    push(22, audit_cls_uni(g, t));
    push(23, audit_rdfs_container(g, t));
    push(24, audit_scm_spo(g, t));
    push(25, audit_scm_eqp1(g, t));
    let (cls_oo_step, cls_oo_exhausted) = audit_cls_oo(g, t);
    // #746 F0073: exhaustion is reported, not discarded; fail-closed (no step).
    push(26, cls_oo_step);
    push(27, audit_prp_fp(g, t));
    push(28, audit_prp_ifp(g, t));
    // Universe is axiomatically last: a genuine rule derivation wins on ties.
    push(29, audit_owl_universe(g, t));

    let step = steps
        .into_iter()
        .min_by(|(pa, a), (pb, b)| {
            let na = a.premises.iter().filter(|p| !g.is_base(p)).count();
            let nb = b.premises.iter().filter(|p| !g.is_base(p)).count();
            na.cmp(&nb)
                .then(pa.cmp(pb))
                .then(a.conclusion.cmp(&b.conclusion))
        })
        .map(|(_, s)| s);
    AuditStepOutcome {
        step,
        exhausted: cls_oo_exhausted,
    }
}

/// Detect owl:disjointWith inconsistencies (same individual typed by both
/// classes). Emitted as separate violation steps, never as inferred triples.
fn audit_disjointness_violations(g: &AuditGraph) -> Vec<DerivationStep> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for ax in g.triples_with_pred(OWL_DISJOINT_WITH) {
        let Some(c2) = term_to_nb(&ax.object) else {
            continue;
        };
        let c1 = ax.subject.clone();
        let c1_t = nb_to_term(&c1);
        let c2_t = nb_to_term(&c2);
        let m1: Vec<oxrdf::Triple> = g
            .triples_with_pred(RDF_TYPE)
            .filter(|m| m.object == c1_t.clone())
            .cloned()
            .collect();
        for ma in &m1 {
            let x = &ma.subject;
            for mb in g.triples_with_pred(RDF_TYPE) {
                if mb.subject != *x || mb.object != c2_t {
                    continue;
                }
                let (lo, hi) = if nt_term(&c1_t) <= nt_term(&c2_t) {
                    (c1_t.clone(), c2_t.clone())
                } else {
                    (c2_t.clone(), c1_t.clone())
                };
                let key = format!("{}|{}|{}", nt_subject(x), nt_term(&lo), nt_term(&hi));
                if !seen.insert(key) {
                    continue;
                }
                let conclusion =
                    oxrdf::Triple::new(x.clone(), iri(RDF_TYPE), named_term(OWL_NOTHING));
                out.push(mk_step(
                    Owl2RlRuleId::CaxDwViolation,
                    vec![ax.clone(), ma.clone(), mb.clone()],
                    &conclusion,
                ));
            }
        }
    }
    out.extend(audit_irp_violations(g));
    out.extend(audit_asyp_violations(g));
    out.extend(audit_pdw_violations(g));
    out.extend(audit_cls_com_violations(g));
    out.sort_by(|a, b| {
        a.conclusion
            .cmp(&b.conclusion)
            .then(a.premises.cmp(&b.premises))
    });
    out
}

/// Canonical inconsistency conclusion shared by every OWL inconsistency rule:
/// `?x rdf:type owl:Nothing` (the exact shape `cax-dw` already emits).
fn inconsistency_conclusion(subject: &oxrdf::NamedOrBlankNode) -> oxrdf::Triple {
    oxrdf::Triple::new(subject.clone(), iri(RDF_TYPE), named_term(OWL_NOTHING))
}

/// Record one deduplicated violation step. Premises are sorted so the stored
/// proof is canonical regardless of graph iteration order.
fn push_violation(
    out: &mut Vec<DerivationStep>,
    seen: &mut BTreeSet<String>,
    rule: Owl2RlRuleId,
    mut premises: Vec<oxrdf::Triple>,
    subject: &oxrdf::NamedOrBlankNode,
) {
    premises.sort_by_key(nt_triple);
    let conclusion = inconsistency_conclusion(subject);
    let mut key = format!("{}|{}", rule.as_str(), nt_triple(&conclusion));
    for p in &premises {
        key.push('|');
        key.push_str(&nt_triple(p));
    }
    if !seen.insert(key) {
        return;
    }
    out.push(mk_step(rule, premises, &conclusion));
}

/// prp-irp: (?p rdf:type owl:IrreflexiveProperty) ^ (?x ?p ?x) => inconsistency.
fn audit_irp_violations(g: &AuditGraph) -> Vec<DerivationStep> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for ax in g.triples_with_pred(RDF_TYPE) {
        if ax.object != named_term(OWL_IRREFLEXIVE_PROPERTY) {
            continue;
        }
        let p = nb_iri(&ax.subject);
        if p.is_empty() {
            continue;
        }
        for m in g.triples_with_pred(p) {
            if nb_to_term(&m.subject) != m.object {
                continue;
            }
            push_violation(
                &mut out,
                &mut seen,
                Owl2RlRuleId::PrpIrp,
                vec![ax.clone(), m.clone()],
                &m.subject,
            );
        }
    }
    out
}

/// prp-asyp: (?p rdf:type owl:AsymmetricProperty) ^ (?x ?p ?y) ^ (?y ?p ?x)
/// => inconsistency.
fn audit_asyp_violations(g: &AuditGraph) -> Vec<DerivationStep> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for ax in g.triples_with_pred(RDF_TYPE) {
        if ax.object != named_term(OWL_ASYMMETRIC_PROPERTY) {
            continue;
        }
        let p = nb_iri(&ax.subject);
        if p.is_empty() {
            continue;
        }
        for m1 in g.triples_with_pred(p) {
            let Some(y) = term_to_nb(&m1.object) else {
                continue;
            };
            for m2 in g.triples_with_pred(p) {
                if m2.subject != y || m2.object != nb_to_term(&m1.subject) {
                    continue;
                }
                // Canonical orientation: the conclusion names the smaller
                // endpoint, so both directions collapse to one violation.
                let (subject, a, b) = if nt_subject(&m1.subject) <= nt_subject(&y) {
                    (m1.subject.clone(), m1.clone(), m2.clone())
                } else {
                    (y.clone(), m2.clone(), m1.clone())
                };
                push_violation(
                    &mut out,
                    &mut seen,
                    Owl2RlRuleId::PrpAsyp,
                    vec![ax.clone(), a, b],
                    &subject,
                );
            }
        }
    }
    out
}

/// prp-pdw: (?p1 owl:propertyDisjointWith ?p2) ^ (?x ?p1 ?y) ^ (?x ?p2 ?y)
/// => inconsistency.
fn audit_pdw_violations(g: &AuditGraph) -> Vec<DerivationStep> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for ax in g.triples_with_pred(OWL_PROPERTY_DISJOINT_WITH) {
        let p1 = nb_iri(&ax.subject);
        let Some(p2) = term_named(&ax.object) else {
            continue;
        };
        if p1.is_empty() {
            continue;
        }
        for m1 in g.triples_with_pred(p1) {
            for m2 in g.triples_with_pred(p2.as_str()) {
                if m1.subject != m2.subject || m1.object != m2.object {
                    continue;
                }
                push_violation(
                    &mut out,
                    &mut seen,
                    Owl2RlRuleId::PrpPdw,
                    vec![ax.clone(), m1.clone(), m2.clone()],
                    &m1.subject,
                );
            }
        }
    }
    out
}

/// cls-com: (?c1 owl:complementOf ?c2) ^ (?x rdf:type ?c1) ^ (?x rdf:type ?c2)
/// => inconsistency.
fn audit_cls_com_violations(g: &AuditGraph) -> Vec<DerivationStep> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for ax in g.triples_with_pred(OWL_COMPLEMENT_OF) {
        let Some(c2) = term_to_nb(&ax.object) else {
            continue;
        };
        let c1 = nb_to_term(&ax.subject);
        for m1 in g.triples_with_pred(RDF_TYPE) {
            if m1.object != c1 {
                continue;
            }
            for m2 in g.triples_with_pred(RDF_TYPE) {
                if m2.subject != m1.subject || m2.object != nb_to_term(&c2) {
                    continue;
                }
                push_violation(
                    &mut out,
                    &mut seen,
                    Owl2RlRuleId::ClsCom,
                    vec![ax.clone(), m1.clone(), m2.clone()],
                    &m1.subject,
                );
            }
        }
    }
    out
}

/// Locked RDFS-profile allowlist (spec §4.2). `owl-universe`, `scm-eqp*` and
/// every OWL-only rule are deliberately excluded.
const RDFS_PROFILE_RULES: [Owl2RlRuleId; 7] = [
    Owl2RlRuleId::PrpDom,
    Owl2RlRuleId::PrpRng,
    Owl2RlRuleId::PrpSpo1,
    Owl2RlRuleId::CaxSco,
    Owl2RlRuleId::RdfsScoTrans,
    Owl2RlRuleId::ScmSpo,
    Owl2RlRuleId::RdfsContainer,
];

fn is_rdfs_profile_rule(rule: &Owl2RlRuleId) -> bool {
    RDFS_PROFILE_RULES.contains(rule)
}

/// Whether the intermediate of a would-be `eq-trans` step sorts strictly
/// between its endpoints. Such a step strictly decreases the span it covers,
/// so chained steps cannot depend on each other in a cycle.
///
/// Soundness trace (F14/#687): equality is an equivalence relation, so any
/// sameAs closure is complete when every pair is connected by some path; this
/// lexical-betweenness gate admits one canonical path (the intermediate is
/// always between endpoints in N-Triples term order), which is acyclic and
/// reaches full closure together with eq-sym/eq-rep without admitting
/// self/cyclic transitive derivations.
fn trans_intermediate_is_between(
    subject: &oxrdf::NamedOrBlankNode,
    mid: &oxrdf::Term,
    object: &oxrdf::Term,
) -> bool {
    let (Some(mid_nb), Some(object_nb)) = (term_to_nb(mid), term_to_nb(object)) else {
        return false;
    };
    let s = nt_subject(subject);
    let m = nt_subject(&mid_nb);
    let o = nt_subject(&object_nb);
    (s < m && m < o) || (o < m && m < s)
}

/// Insertion-ordered candidate collector with structural membership.
/// Deterministic output order comes from the N-Triples key while existence
/// checks compare `oxrdf::Triple` values directly, so an already-present
/// candidate never pays N-Triples formatting (#746 F0022).
#[derive(Default)]
struct CandidateOut {
    ordered: BTreeMap<String, oxrdf::Triple>,
    structural: HashSet<oxrdf::Triple>,
}

impl CandidateOut {
    fn new() -> Self {
        Self::default()
    }

    fn contains(&self, triple: &oxrdf::Triple) -> bool {
        self.structural.contains(triple)
    }

    fn len(&self) -> usize {
        self.ordered.len()
    }

    fn insert(&mut self, nt: String, triple: oxrdf::Triple) -> bool {
        if !self.structural.insert(triple.clone()) {
            return false;
        }
        self.ordered.insert(nt, triple);
        true
    }

    fn into_values(self) -> std::collections::btree_map::IntoValues<String, oxrdf::Triple> {
        self.ordered.into_values()
    }
}

/// Reflexive `owl:sameAs` carries no information and feeds cyclic eq-rep
/// proofs that fail schema verification. Structural comparison avoids
/// formatting either term (#746 F0022).
fn is_reflexive_same_as(triple: &oxrdf::Triple) -> bool {
    if triple.predicate.as_str() != OWL_SAME_AS {
        return false;
    }
    match (&triple.subject, &triple.object) {
        (oxrdf::NamedOrBlankNode::NamedNode(s), oxrdf::Term::NamedNode(o)) => s == o,
        (oxrdf::NamedOrBlankNode::BlankNode(s), oxrdf::Term::BlankNode(o)) => s == o,
        _ => false,
    }
}

/// Canonicalize a symmetric `owl:sameAs` triple to subject < object
/// orientation so equality closure emits one direction per pair regardless of
/// input edge order (#746 F0422). Non-sameAs triples pass through unchanged.
fn canonicalize_same_as(triple: oxrdf::Triple) -> oxrdf::Triple {
    if triple.predicate.as_str() != OWL_SAME_AS {
        return triple;
    }
    let swap = match (&triple.subject, &triple.object) {
        (oxrdf::NamedOrBlankNode::NamedNode(s), oxrdf::Term::NamedNode(o)) => {
            o.as_str() < s.as_str()
        }
        (oxrdf::NamedOrBlankNode::BlankNode(s), oxrdf::Term::BlankNode(o)) => {
            o.as_str() < s.as_str()
        }
        _ => false,
    };
    if !swap {
        return triple;
    }
    let new_subject = match &triple.object {
        oxrdf::Term::NamedNode(n) => oxrdf::NamedOrBlankNode::NamedNode(n.clone()),
        oxrdf::Term::BlankNode(b) => oxrdf::NamedOrBlankNode::BlankNode(b.clone()),
        _ => return triple,
    };
    let new_object = nb_to_term(&triple.subject);
    oxrdf::Triple::new(new_subject, triple.predicate, new_object)
}

/// Record one candidate inferred triple unless it already exists, truncating
/// (not failing) as soon as the remaining inferred budget is spent. Returns
/// `false` when the budget is exhausted so callers keep the in-budget results.
fn push_bounded_candidate(
    out: &mut CandidateOut,
    existing: &HashSet<oxrdf::Triple>,
    triple: oxrdf::Triple,
    remaining_budget: usize,
) -> bool {
    if is_reflexive_same_as(&triple) {
        return true;
    }
    // #746 F0022: structural existence checks before NT formatting.
    if out.contains(&triple) || existing.contains(&triple) {
        return true;
    }
    if out.len() >= remaining_budget {
        return false;
    }
    let nt = nt_triple(&triple);
    out.insert(nt, triple);
    true
}

/// Named work units charged against the single reasoning work counter
/// (#746 F0033/F0056). Every charge site names what it spends so the global
/// budget covers scans, rebuilds, pair generation and equality replacement
/// alike; the local structural caps remain policy limits checked before a
/// charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkUnit {
    Scan,
    Dedup,
    Pair,
    EqualityPair,
    Replacement,
    IndexBuild,
    Rebuild,
    Clone,
}

impl WorkUnit {
    #[cfg(test)]
    const ALL: [WorkUnit; 8] = [
        WorkUnit::Scan,
        WorkUnit::Dedup,
        WorkUnit::Pair,
        WorkUnit::EqualityPair,
        WorkUnit::Replacement,
        WorkUnit::IndexBuild,
        WorkUnit::Rebuild,
        WorkUnit::Clone,
    ];

    fn charge(
        self,
        limits: &ReasoningLimits,
        work: &mut usize,
        ops: usize,
    ) -> Result<(), ReasoningMaterializeError> {
        // The unit label is documentation at each call site; the budget itself
        // is one counter shared by every unit (#746 F0056).
        let _ = self;
        *work = work.saturating_add(ops);
        if *work > limits.max_work_ops {
            return Err(ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops: limits.max_work_ops,
                actual_ops: *work,
            });
        }
        Ok(())
    }
}

/// One named policy for every reasoning cap (#746 F0016/F0033).
///
/// `max_work_ops` is the global budget across ALL fixpoint rounds (including
/// re-paid scans). It bounds time-axis DoS (#648 P1-2 / #672): pair generation
/// is O(V^2) and eq-rep scans are O(K^2*N); without a global cap a pathological
/// graph can force many rounds that each re-pay scan/generation cost even when
/// few triples are emitted. The remaining fields are the local per-pass caps
/// that truncate in-budget results per #686; `max_audit_work_per_inferred` and
/// `min_audit_work` size the audit prefix-selector work bound.
#[derive(Debug, Clone, Copy)]
struct ReasoningLimits {
    max_work_ops: usize,
    max_group_values: usize,
    max_pairs_per_property: usize,
    max_class_size: usize,
    max_pairs_per_class: usize,
    max_audit_work_per_inferred: usize,
    min_audit_work: usize,
}

const REASONING_LIMITS: ReasoningLimits = ReasoningLimits {
    max_work_ops: 250_000,
    max_group_values: 4_096,
    max_pairs_per_property: 65_536,
    max_class_size: 256,
    max_pairs_per_class: 16_384,
    max_audit_work_per_inferred: 256,
    min_audit_work: 4_096,
};

/// Number of not-yet-known `owl:sameAs` triples an unordered pair would add.
/// Reflexive pairs carry no information (and feed cyclic eq-rep proofs), so
/// they count as no work, matching `push_bounded_candidate`.
fn same_as_pair_adds_new(
    out: &CandidateOut,
    existing: &HashSet<oxrdf::Triple>,
    a: &oxrdf::NamedOrBlankNode,
    b: &oxrdf::NamedOrBlankNode,
) -> bool {
    [(a, b), (b, a)].into_iter().any(|(s, o)| {
        let t = oxrdf::Triple::new(s.clone(), iri(OWL_SAME_AS), nb_to_term(o));
        !is_reflexive_same_as(&t) && !out.contains(&t) && !existing.contains(&t)
    })
}

/// Push both directions of one symmetric `owl:sameAs` pair, or neither.
///
/// `owl:sameAs` is symmetric, so a truncated prefix that keeps only one
/// direction is directionally biased. Reserving capacity for the whole pair
/// keeps the returned prefix pair-complete (#746 F0031).
fn push_same_as_pair_bounded(
    out: &mut CandidateOut,
    existing: &HashSet<oxrdf::Triple>,
    a: &oxrdf::NamedOrBlankNode,
    b: &oxrdf::NamedOrBlankNode,
    remaining_budget: usize,
) -> bool {
    let fwd = oxrdf::Triple::new(a.clone(), iri(OWL_SAME_AS), nb_to_term(b));
    let rev = oxrdf::Triple::new(b.clone(), iri(OWL_SAME_AS), nb_to_term(a));
    let need = [&fwd, &rev]
        .into_iter()
        .filter(|t| !is_reflexive_same_as(t) && !existing.contains(*t) && !out.contains(t))
        .count();
    if out.len() + need > remaining_budget {
        return false;
    }
    for t in [fwd, rev] {
        if !push_bounded_candidate(out, existing, t, remaining_budget) {
            // The reservation above makes this unreachable; keep the honest
            // signal instead of assuming the invariant.
            return false;
        }
    }
    true
}

/// Deterministic `owl:sameAs` post-pass for `prp-fp`/`prp-ifp`.
///
/// The upstream reasoner's rule coverage is an external dependency, so the
/// adapter re-derives these entailments itself before the audit fixpoint.
/// Only resources participate: `term_to_nb` rejects literals, so a
/// literal-valued clash is deliberately not collapsed into `owl:sameAs`
/// (#672 P3-9).
/// Both directions of each equality are emitted: `owl:sameAs` is symmetric,
/// and emitting only the canonical orientation would leave the reverse fact
/// uncertifiable. Returns only triples not already present, sorted by
/// canonical N-Triples. When `remaining_budget` is exhausted the in-budget
/// prefix is returned together with `truncated=true` so callers never present
/// a partial closure as complete.
fn same_as_post_pass(
    g: &AuditGraph,
    existing: &HashSet<oxrdf::Triple>,
    remaining_budget: usize,
    policy: &ReasoningLimits,
    work: &mut usize,
) -> Result<(Vec<oxrdf::Triple>, bool), ReasoningMaterializeError> {
    let mut out = CandidateOut::new();
    let mut truncated = false;

    // prp-fp: a functional property maps one subject to at most one value.
    for ax in g.triples_with_pred(RDF_TYPE) {
        WorkUnit::Scan.charge(policy, work, 1)?;
        if ax.object != named_term(OWL_FUNCTIONAL_PROPERTY) {
            continue;
        }
        let p = nb_iri(&ax.subject);
        if p.is_empty() {
            continue;
        }
        let mut by_subject: BTreeMap<
            String,
            (oxrdf::NamedOrBlankNode, Vec<oxrdf::NamedOrBlankNode>),
        > = BTreeMap::new();
        for t in g.triples_with_pred(p) {
            WorkUnit::Scan.charge(policy, work, 1)?;
            let Some(y) = term_to_nb(&t.object) else {
                continue;
            };
            let key = nt_subject(&t.subject);
            let entry = by_subject
                .entry(key)
                .or_insert_with(|| (t.subject.clone(), Vec::new()));
            let mut seen = false;
            for v in &entry.1 {
                WorkUnit::Dedup.charge(policy, work, 1)?;
                if v == &y {
                    seen = true;
                    break;
                }
            }
            if !seen {
                entry.1.push(y);
            }
        }
        // #746 F0010: the pair cap is per property across every subject group,
        // and only pairs that add a not-yet-known triple count against it. A
        // pair already closed by `existing` is no work, and a duplicate group
        // must not spend another group's budget.
        let mut property_pairs: usize = 0;
        'groups_fp: for (_subject, values) in by_subject.values() {
            if values.len() <= 1 {
                continue;
            }
            if values.len() > policy.max_group_values {
                // #746 F0036: oversized group is only a problem if it would add
                // new pairs; fully-existing groups consume no cap.
                let has_new_pair = values.iter().enumerate().any(|(i, y1)| {
                    values[i + 1..]
                        .iter()
                        .any(|y2| same_as_pair_adds_new(&out, existing, y1, y2))
                });
                if has_new_pair {
                    // Work cap, not a caller budget: skip this oversized group and
                    // keep the certified prefix; never present partial closure as complete.
                    truncated = true;
                    continue;
                }
            }
            for (i, y1) in values.iter().enumerate() {
                for y2 in &values[i + 1..] {
                    WorkUnit::Pair.charge(policy, work, 1)?;
                    if same_as_pair_adds_new(&out, existing, y1, y2) {
                        property_pairs += 1;
                    }
                    if property_pairs > policy.max_pairs_per_property {
                        // Work cap, not a caller budget: truncate the property,
                        // keep already emitted groups.
                        truncated = true;
                        break 'groups_fp;
                    }
                    if !push_same_as_pair_bounded(&mut out, existing, y1, y2, remaining_budget) {
                        truncated = true;
                        return Ok((out.into_values().collect(), truncated));
                    }
                }
            }
        }
    }

    // prp-ifp: an inverse-functional property maps at most one subject to a value.
    for ax in g.triples_with_pred(RDF_TYPE) {
        WorkUnit::Scan.charge(policy, work, 1)?;
        if ax.object != named_term(OWL_INVERSE_FUNCTIONAL_PROPERTY) {
            continue;
        }
        let p = nb_iri(&ax.subject);
        if p.is_empty() {
            continue;
        }
        let mut by_object: BTreeMap<String, (oxrdf::Term, Vec<oxrdf::NamedOrBlankNode>)> =
            BTreeMap::new();
        for t in g.triples_with_pred(p) {
            WorkUnit::Scan.charge(policy, work, 1)?;
            let key = nt_term(&t.object);
            let entry = by_object
                .entry(key)
                .or_insert_with(|| (t.object.clone(), Vec::new()));
            let mut seen = false;
            for v in &entry.1 {
                WorkUnit::Dedup.charge(policy, work, 1)?;
                if v == &t.subject {
                    seen = true;
                    break;
                }
            }
            if !seen {
                entry.1.push(t.subject.clone());
            }
        }
        // Same per-property, dedup-aware pair accounting as prp-fp (F0010).
        let mut property_pairs: usize = 0;
        'groups_ifp: for (_object, subjects) in by_object.values() {
            if subjects.len() <= 1 {
                continue;
            }
            if subjects.len() > policy.max_group_values {
                // #746 F0036: oversized group is only a problem if it would add
                // new pairs; fully-existing groups consume no cap.
                let has_new_pair = subjects.iter().enumerate().any(|(i, s1)| {
                    subjects[i + 1..]
                        .iter()
                        .any(|s2| same_as_pair_adds_new(&out, existing, s1, s2))
                });
                if has_new_pair {
                    // Work cap, not a caller budget: skip this oversized group and
                    // keep the certified prefix; never present partial closure as complete.
                    truncated = true;
                    continue;
                }
            }
            for (i, s1) in subjects.iter().enumerate() {
                for s2 in &subjects[i + 1..] {
                    WorkUnit::Pair.charge(policy, work, 1)?;
                    if same_as_pair_adds_new(&out, existing, s1, s2) {
                        property_pairs += 1;
                    }
                    if property_pairs > policy.max_pairs_per_property {
                        // Work cap, not a caller budget: truncate the property,
                        // keep already emitted groups.
                        truncated = true;
                        break 'groups_ifp;
                    }
                    if !push_same_as_pair_bounded(&mut out, existing, s1, s2, remaining_budget) {
                        truncated = true;
                        return Ok((out.into_values().collect(), truncated));
                    }
                }
            }
        }
    }

    Ok((out.into_values().collect(), truncated))
}

/// Union-find helpers for the equality post-pass.
fn uf_find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn uf_union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (uf_find(parent, a), uf_find(parent, b));
    if ra != rb {
        if ra < rb {
            parent[rb] = ra;
        } else {
            parent[ra] = rb;
        }
    }
}

/// Close the generated `owl:sameAs` facts over the OWL 2 RL equality rules
/// (`eq-sym`, `eq-trans`, `eq-rep-s`, `eq-rep-p`, `eq-rep-o`).
///
/// `prp-fp`/`prp-ifp` only conclude `owl:sameAs`; without this pass the
/// replacement consequences (and the reverse equality) never enter the
/// closure or the certificate. Only equivalence classes touched by a
/// non-base equality edge are expanded, keeping the pass proportional to the
/// generated facts. Equality triples are emitted in one canonical direction
/// per pair; the audit's symmetric handling of `owl:sameAs` still certifies
/// replacement in both directions, and the pass stays acyclic by preferring
/// span-decreasing `eq-trans` chains. Every generated triple is bounded by
/// `remaining_budget` before it is collected. When the budget is exhausted the
/// in-budget prefix is returned together with `truncated=true`.
fn equality_closure_post_pass(
    g: &AuditGraph,
    existing: &HashSet<oxrdf::Triple>,
    remaining_budget: usize,
    policy: &ReasoningLimits,
    work: &mut usize,
) -> Result<(Vec<oxrdf::Triple>, bool), ReasoningMaterializeError> {
    let mut out = CandidateOut::new();
    let mut truncated = false;

    // Index every owl:sameAs participant deterministically and union the edges.
    let mut key_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut terms: Vec<oxrdf::Term> = Vec::new();
    let mut parent: Vec<usize> = Vec::new();
    let mut edges: Vec<(usize, usize, bool)> = Vec::new();
    for t in g.triples_with_pred(OWL_SAME_AS) {
        WorkUnit::Scan.charge(policy, work, 1)?;
        let s_term = nb_to_term(&t.subject);
        let Some(o_nb) = term_to_nb(&t.object) else {
            continue;
        };
        let o_term = nb_to_term(&o_nb);
        let mut intern = |term: oxrdf::Term, terms: &mut Vec<oxrdf::Term>| {
            let key = term.to_string();
            if let Some(&i) = key_index.get(&key) {
                return i;
            }
            let i = terms.len();
            terms.push(term);
            parent.push(i);
            key_index.insert(key, i);
            i
        };
        let si = intern(s_term, &mut terms);
        let oi = intern(o_term, &mut terms);
        edges.push((si, oi, g.is_base(&nt_triple(t))));
    }
    for (s, o, _) in &edges {
        uf_union(&mut parent, *s, *o);
    }

    // Group members per equivalence class, ordered deterministically.
    let mut classes: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..terms.len() {
        let root = uf_find(&mut parent, i);
        classes.entry(root).or_default().push(i);
    }
    // Only classes joined by a generated (non-base) equality edge can gain
    // new consequences; base classes are already closed by the reasoner.
    let mut active: BTreeSet<usize> = BTreeSet::new();
    for (s, _, is_base) in &edges {
        if !*is_base {
            active.insert(uf_find(&mut parent, *s));
        }
    }

    // eq-rep-o lookup index, built lazily on the first active class so a
    // graph with no active class pays nothing. Building it is charged per
    // graph triple, and each matching triple scanned below is charged too:
    // a full-graph scan per equality pair was the quadratic time-axis DoS.
    let mut object_index: Option<HashMap<&oxrdf::Term, Vec<&oxrdf::Triple>>> = None;

    for root in active {
        let Some(members) = classes.get(&root) else {
            continue;
        };
        if members.len() < 2 {
            continue;
        }
        let mut members = members.clone();
        members.sort_by_key(|&i| terms[i].to_string());
        if members.len() > policy.max_class_size {
            // Work cap, not a caller budget: skip this oversized class and
            // keep the certified prefix; never present partial closure as complete.
            truncated = true;
            continue;
        }
        let mut class_pairs: usize = 0;
        let mut class_pair_capped = false;

        // Equality closure: one canonical direction per unordered pair.
        'eq_pairs: for i in 0..members.len() {
            for j in i + 1..members.len() {
                let Some(s) = term_to_nb(&terms[members[i]]) else {
                    continue;
                };
                let o = terms[members[j]].clone();
                let triple = canonicalize_same_as(oxrdf::Triple::new(
                    s.clone(),
                    iri(OWL_SAME_AS),
                    o.clone(),
                ));
                let rev = oxrdf::Triple::new(
                    match &o {
                        oxrdf::Term::NamedNode(n) => oxrdf::NamedOrBlankNode::NamedNode(n.clone()),
                        oxrdf::Term::BlankNode(b) => oxrdf::NamedOrBlankNode::BlankNode(b.clone()),
                        _ => {
                            continue;
                        }
                    },
                    iri(OWL_SAME_AS),
                    nb_to_term(&s),
                );
                // Only genuinely new pairs count against the per-class cap:
                // an already-closed class joined by one member must not be
                // rejected for pairs that are already present.
                // #746 F0022/F0422: treat either direction as already present
                // structurally, before formatting any N-Triples key.
                if out.contains(&triple) || out.contains(&rev) {
                    // #746 F0059: skipped candidates still consume work budget.
                    WorkUnit::EqualityPair.charge(policy, work, 1)?;
                    continue;
                }
                // Canonical direction only: if the reverse orientation is
                // already known, emit the missing canonical direction (#746
                // F0022/F0422); the audit accepts either orientation.
                if existing.contains(&triple) {
                    // #746 F0059: skipped candidates still consume work budget.
                    WorkUnit::EqualityPair.charge(policy, work, 1)?;
                    continue;
                }
                class_pairs += 1;
                // #746 F0058: check local cap before charging global work so a
                // local truncation is reported as truncation, not global error.
                if class_pairs > policy.max_pairs_per_class {
                    // Work cap, not a caller budget: truncate this class, keep others.
                    truncated = true;
                    class_pair_capped = true;
                    break 'eq_pairs;
                }
                WorkUnit::EqualityPair.charge(policy, work, 1)?;
                if out.len() >= remaining_budget {
                    truncated = true;
                    return Ok((out.into_values().collect(), truncated));
                }
                let nt = nt_triple(&triple);
                out.insert(nt, triple);
            }
        }
        if class_pair_capped {
            // A capped class must not get replacement consequences: they would
            // cite sameAs pairs that were never emitted, so the reconstruction
            // audit fails with ProofUnavailable instead of returning the
            // certified truncated prefix.
            continue;
        }

        // Replacement consequences for every unordered pair, applied in both
        // directions: the audit accepts either orientation of the equality
        // premise, so one stored direction certifies both substitutions.
        let mut rep_pairs: usize = 0;
        for i in 0..members.len() {
            for j in i + 1..members.len() {
                let ti = terms[members[i]].clone();
                let tj = terms[members[j]].clone();
                let (Some(ni), Some(nj)) = (term_to_nb(&ti), term_to_nb(&tj)) else {
                    continue;
                };
                let emitted_before = out.len();
                for (from, to) in [(&ni, &nj), (&nj, &ni)] {
                    WorkUnit::Replacement.charge(policy, work, 1)?;
                    let from_term = nb_to_term(from);
                    let emit = |triple: oxrdf::Triple, out: &mut CandidateOut| -> bool {
                        let triple = canonicalize_same_as(triple);
                        // Reflexive sameAs carries no information and only
                        // feeds cyclic equality proofs.
                        if is_reflexive_same_as(&triple) {
                            return true;
                        }
                        push_bounded_candidate(out, existing, triple, remaining_budget)
                    };
                    // eq-rep-s
                    let subject_triples: Vec<oxrdf::Triple> =
                        g.triples_with_subject(from).cloned().collect();
                    for m in subject_triples {
                        WorkUnit::Scan.charge(policy, work, 1)?;
                        if !emit(
                            oxrdf::Triple::new(to.clone(), m.predicate, m.object),
                            &mut out,
                        ) {
                            truncated = true;
                            return Ok((out.into_values().collect(), truncated));
                        }
                    }
                    // eq-rep-o: use an object index instead of scanning the
                    // whole graph per pair, charging index construction once
                    // and every scanned matching triple.
                    if object_index.is_none() {
                        let mut idx: HashMap<&oxrdf::Term, Vec<&oxrdf::Triple>> = HashMap::new();
                        for m in &g.all {
                            idx.entry(&m.object).or_default().push(m);
                        }
                        WorkUnit::IndexBuild.charge(policy, work, g.all.len())?;
                        object_index = Some(idx);
                    }
                    if let Some(matches) = object_index.as_ref().and_then(|idx| idx.get(&from_term))
                    {
                        for m in matches {
                            WorkUnit::Scan.charge(policy, work, 1)?;
                            if !emit(
                                oxrdf::Triple::new(
                                    m.subject.clone(),
                                    m.predicate.clone(),
                                    nb_to_term(to),
                                ),
                                &mut out,
                            ) {
                                return Ok((out.into_values().collect(), {
                                    truncated = true;
                                    truncated
                                }));
                            }
                        }
                    }
                    // eq-rep-p
                    if let (
                        oxrdf::NamedOrBlankNode::NamedNode(pf),
                        oxrdf::NamedOrBlankNode::NamedNode(pt),
                    ) = (from, to)
                    {
                        let predicate_triples: Vec<oxrdf::Triple> =
                            g.triples_with_pred(pf.as_str()).cloned().collect();
                        for m in predicate_triples {
                            WorkUnit::Scan.charge(policy, work, 1)?;
                            if !emit(
                                oxrdf::Triple::new(m.subject, pt.clone(), m.object),
                                &mut out,
                            ) {
                                return Ok((out.into_values().collect(), {
                                    truncated = true;
                                    truncated
                                }));
                            }
                        }
                    }
                }
                // Only pairs that produced new consequences count against
                // the per-class cap; a pair whose substitutions are all
                // already present is not new work.
                if out.len() > emitted_before {
                    rep_pairs += 1;
                    WorkUnit::Replacement.charge(policy, work, 1)?;
                    if rep_pairs > policy.max_pairs_per_class {
                        // Work cap, not a caller budget: truncate, never error.
                        return Ok((out.into_values().collect(), {
                            truncated = true;
                            truncated
                        }));
                    }
                }
            }
        }
    }

    Ok((out.into_values().collect(), truncated))
}

/// Post-filter a full OWL 2 RL closure down to the RDFS profile.
///
/// Starts from the full inferred set, keeps only RDFS-allowed rules, rebuilds
/// the inferred set from their conclusions, and prunes to a fixed point so no
/// surviving step depends on a filtered-out premise. Every survivor is
/// re-audited over the restricted graph, so independent verification
/// reconstructs the exact same certificate.
fn restrict_to_rdfs_profile(
    base_triples: &[oxrdf::Triple],
    full_inferred: &[oxrdf::Triple],
) -> (Vec<oxrdf::Triple>, Vec<DerivationStep>) {
    let mut keep: BTreeSet<String> = full_inferred.iter().map(nt_triple).collect();
    loop {
        let mut triples = base_triples.to_vec();
        triples.extend(
            full_inferred
                .iter()
                .filter(|t| keep.contains(&nt_triple(t)))
                .cloned(),
        );
        let graph = AuditGraph::new_with_base(triples, base_triples.to_vec());
        let mut next = BTreeSet::new();
        for t in full_inferred {
            if !keep.contains(&nt_triple(t)) {
                continue;
            }
            let Some(step) = audit_step(&graph, t) else {
                continue;
            };
            if is_rdfs_profile_rule(&step.rule) {
                next.insert(nt_triple(t));
            }
        }
        if next == keep {
            break;
        }
        keep = next;
    }

    let mut triples = base_triples.to_vec();
    triples.extend(
        full_inferred
            .iter()
            .filter(|t| keep.contains(&nt_triple(t)))
            .cloned(),
    );
    let graph = AuditGraph::new_with_base(triples, base_triples.to_vec());
    let mut inferred = Vec::new();
    let mut steps = Vec::new();
    for t in full_inferred {
        if !keep.contains(&nt_triple(t)) {
            continue;
        }
        if let Some(step) = audit_step(&graph, t) {
            if is_rdfs_profile_rule(&step.rule) {
                inferred.push(t.clone());
                steps.push(step);
            }
        }
    }
    (inferred, steps)
}

/// Topologically order derivation steps (Kahn, lexicographic tie-break) so DAG
/// order matches dependency order and the kernel continuity check is meaningful.
/// Schematic verifier for a persisted step (J-P2-8): checks the step's own
/// rule/premises/conclusion shape without re-running producer search.
///
/// Contract: this is a coarse schema/shape gate (rule-family predicate/premise
/// presence + min premise count), not a full per-rule semantic proof. Some
/// grouped arms intentionally share predicates; full soundness is enforced by
/// producer-side audit + certificate verification.
fn verify_step_schema(step: &DerivationStep) -> bool {
    let concl = match parse_nt_triple(&step.conclusion) {
        Some(t) => t,
        None => return false,
    };
    let premises: Vec<oxrdf::Triple> = step
        .premises
        .iter()
        .filter_map(|p| parse_nt_triple(p))
        .collect();
    if premises.len() != step.premises.len() {
        return false;
    }
    let min = step.rule.min_premise_count();
    if premises.len() < min {
        return false;
    }
    // #746 F0054: duplicate premises may not satisfy arity when distinct < min.
    let distinct_premises = {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        premises
            .iter()
            .filter(|p| seen.insert(nt_triple(p)))
            .count()
    };
    if distinct_premises < min {
        return false;
    }
    // #746 F0074: conclusion must be term-bound to premises, not merely
    // same-shaped. At least one conclusion subject/object term must appear in
    // some premise subject/object; zero-premise rules are exempt.
    if !premises.is_empty() {
        let concl_terms = [nt_subject(&concl.subject), nt_term(&concl.object)];
        let mut premise_terms: std::collections::HashSet<String> = std::collections::HashSet::new();
        for p in &premises {
            premise_terms.insert(nt_subject(&p.subject));
            premise_terms.insert(nt_term(&p.object));
            // rdfs-container-membership binds the conclusion subject to the
            // premise predicate (rdf:_n), so predicate terms participate.
            premise_terms.insert(format!("<{}>", escape_nt(p.predicate.as_str())));
        }
        if !concl_terms.iter().any(|t| premise_terms.contains(t)) {
            return false;
        }
    }
    let pred = concl.predicate.as_str();
    let has_pred = |p: &str| premises.iter().any(|t| t.predicate.as_str() == p);
    match step.rule {
        Owl2RlRuleId::PrpDom => pred == RDF_TYPE && has_pred(RDFS_DOMAIN),
        Owl2RlRuleId::PrpRng => pred == RDF_TYPE && has_pred(RDFS_RANGE),
        Owl2RlRuleId::PrpSpo1 => has_pred(RDFS_SUBPROP_OF),
        Owl2RlRuleId::PrpTrp => {
            has_pred(RDF_TYPE)
                && premises.iter().any(|t| {
                    t.predicate.as_str() == RDF_TYPE && t.object == named_term(OWL_TRANSITIVE)
                })
        }
        Owl2RlRuleId::PrpSymp => has_pred(RDF_TYPE),
        Owl2RlRuleId::PrpInv => has_pred(OWL_INVERSE_OF),
        Owl2RlRuleId::PrpSpo2 => has_pred(OWL_CHAIN_AXIOM),
        Owl2RlRuleId::PrpEqp | Owl2RlRuleId::CaxSco | Owl2RlRuleId::CaxEqc => {
            has_pred(pred)
                || has_pred(OWL_EQUIV_PROP)
                || has_pred(RDFS_SUBCLASS_OF)
                || has_pred(OWL_EQUIV_CLASS)
        }
        Owl2RlRuleId::ClsHv => {
            pred == RDF_TYPE && has_pred(OWL_HAS_VALUE) && has_pred(OWL_ON_PROPERTY)
        }
        Owl2RlRuleId::ClsSvf => {
            pred == RDF_TYPE && has_pred(OWL_SOME_VALUES) && has_pred(OWL_ON_PROPERTY)
        }
        Owl2RlRuleId::ClsAvf => {
            pred == RDF_TYPE && has_pred(OWL_ALL_VALUES) && has_pred(OWL_ON_PROPERTY)
        }
        Owl2RlRuleId::CaxDwViolation => {
            pred == RDF_TYPE
                && concl.object == named_term(OWL_NOTHING)
                && has_pred(OWL_DISJOINT_WITH)
        }
        Owl2RlRuleId::OwlUniverse => {
            pred == RDF_TYPE
                && (concl.object == named_term(OWL_THING) || concl.object == named_term(OWL_CLASS))
        }
        Owl2RlRuleId::ScmEqc => pred == RDFS_SUBCLASS_OF && has_pred(OWL_EQUIV_CLASS),
        Owl2RlRuleId::RdfsScoTrans | Owl2RlRuleId::ScmSpo => {
            pred == RDFS_SUBPROP_OF || pred == RDFS_SUBCLASS_OF
        }
        Owl2RlRuleId::EqSym | Owl2RlRuleId::EqTrans => pred == OWL_SAME_AS,
        Owl2RlRuleId::EqRepS | Owl2RlRuleId::EqRepP | Owl2RlRuleId::EqRepO => has_pred(OWL_SAME_AS),
        Owl2RlRuleId::ClsInt1 | Owl2RlRuleId::ClsInt2 => {
            pred == RDF_TYPE && has_pred(OWL_INTERSECTION_OF)
        }
        Owl2RlRuleId::ClsUni => pred == RDF_TYPE && has_pred(OWL_UNION_OF),
        Owl2RlRuleId::RdfsContainer => {
            has_pred(pred)
                || premises
                    .iter()
                    .any(|t| is_container_membership_iri(t.predicate.as_str()))
        }
        Owl2RlRuleId::ScmEqp1 | Owl2RlRuleId::ScmEqp2 => {
            pred == RDFS_SUBPROP_OF && has_pred(OWL_EQUIV_PROP)
        }
        Owl2RlRuleId::ClsOo => pred == RDF_TYPE && has_pred(OWL_ONE_OF),
        Owl2RlRuleId::PrpFp => {
            pred == OWL_SAME_AS
                && premises.iter().any(|t| {
                    t.predicate.as_str() == RDF_TYPE
                        && t.object == named_term(OWL_FUNCTIONAL_PROPERTY)
                })
        }
        Owl2RlRuleId::PrpIfp => {
            pred == OWL_SAME_AS
                && premises.iter().any(|t| {
                    t.predicate.as_str() == RDF_TYPE
                        && t.object == named_term(OWL_INVERSE_FUNCTIONAL_PROPERTY)
                })
        }
        Owl2RlRuleId::PrpIrp => {
            pred == RDF_TYPE
                && concl.object == named_term(OWL_NOTHING)
                && premises.iter().any(|t| {
                    t.predicate.as_str() == RDF_TYPE
                        && t.object == named_term(OWL_IRREFLEXIVE_PROPERTY)
                })
        }
        Owl2RlRuleId::PrpAsyp => {
            pred == RDF_TYPE
                && concl.object == named_term(OWL_NOTHING)
                && premises.iter().any(|t| {
                    t.predicate.as_str() == RDF_TYPE
                        && t.object == named_term(OWL_ASYMMETRIC_PROPERTY)
                })
        }
        Owl2RlRuleId::PrpPdw => {
            pred == RDF_TYPE
                && concl.object == named_term(OWL_NOTHING)
                && has_pred(OWL_PROPERTY_DISJOINT_WITH)
        }
        Owl2RlRuleId::ClsCom => {
            pred == RDF_TYPE
                && concl.object == named_term(OWL_NOTHING)
                && has_pred(OWL_COMPLEMENT_OF)
        }
    }
}

fn topo_order_steps(
    steps: Vec<DerivationStep>,
    base_nt: &HashSet<String>,
) -> Result<Vec<DerivationStep>, ReasoningMaterializeError> {
    let n = steps.len();
    let mut available: HashSet<String> = base_nt.clone();

    // For every not-yet-available premise, record which steps wait on it and
    // how many distinct premises each step still needs. Distinct premises
    // matter: a step listing the same premise twice needs it only once.
    let mut waiting: HashMap<String, Vec<usize>> = HashMap::new();
    let mut unmet = vec![0usize; n];
    for (i, st) in steps.iter().enumerate() {
        let mut seen = HashSet::new();
        for premise in &st.premises {
            if base_nt.contains(premise) || !seen.insert(premise.as_str()) {
                continue;
            }
            waiting.entry(premise.clone()).or_default().push(i);
            unmet[i] += 1;
        }
    }

    // The original greedy scan picked the ready step with the smallest
    // conclusion (index-stable ties). Keying the ready set by
    // (conclusion, index) reproduces that exact order in O(n log n) with no
    // Vec::remove shifts or repeated full rescans.
    let mut ready: BTreeSet<(String, usize)> = BTreeSet::new();
    for i in 0..n {
        if unmet[i] == 0 {
            ready.insert((steps[i].conclusion.clone(), i));
        }
    }

    let mut emitted = vec![false; n];
    let mut out = Vec::with_capacity(n);
    while let Some((_, i)) = ready.pop_first() {
        emitted[i] = true;
        let conclusion = steps[i].conclusion.clone();
        out.push(steps[i].clone());
        if !available.insert(conclusion.clone()) {
            continue;
        }
        if let Some(waiters) = waiting.get(&conclusion) {
            for &w in waiters {
                if emitted[w] {
                    continue;
                }
                unmet[w] -= 1;
                if unmet[w] == 0 {
                    ready.insert((steps[w].conclusion.clone(), w));
                }
            }
        }
    }

    if out.len() != n {
        // Cycle fallback (J-P2-1): no remaining step can make progress because
        // the selected witness set contains a dependency cycle. Append the
        // unreachable remainder deterministically by (grounded premise count,
        // conclusion, premises) rather than arbitrary/hash order. Downstream
        // independent certificate verification still fails closed when a
        // required premise is unavailable in the reconstructed chain.
        let mut remainder: Vec<(usize, String, Vec<String>, DerivationStep)> = steps
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !emitted[*i])
            .map(|(_, st)| {
                let grounded = st.premises.iter().filter(|p| base_nt.contains(*p)).count();
                let concl = st.conclusion.clone();
                let prem = st.premises.clone();
                (grounded, concl, prem, st)
            })
            .collect();
        remainder.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        for (_, _, _, st) in remainder {
            out.push(st);
        }
    }
    Ok(out)
}

/// Independently verify a persisted materialization certificate.
///
/// Unlike the in-line construction check, this entry point never trusts
/// caller-supplied booleans: it recomputes the canonical digest over the
/// persisted profile + steps + violations, derives proof coverage from the
/// actual inferred triple set, independently re-derives every step's rule
/// instance (and the disjointness-violation set) over `base ∪ inferred`,
/// rebuilds kernel witnesses with genuine premise availability, and passes only
/// computed booleans to the formal kernel. A forged conclusion whose digest was
/// recomputed, a mismatched rule, tampered steps, a tampered digest, a missing
/// proof, or a broken chain are all rejected (I2).
pub fn verify_persisted_certificate(
    certificate: &DerivationCertificate,
    inferred_triples: &[oxrdf::Triple],
    base_triples: &[oxrdf::Triple],
) -> Result<(), ReasoningMaterializeError> {
    let material = canonical_certificate_material(
        certificate.profile,
        &certificate.steps,
        &certificate.disjointness_violations,
        certificate.truncated,
    );
    let recomputed = certificate_digest(&material);
    let digest_matches = recomputed == certificate.certificate_sha256;
    if !digest_matches {
        return Err(ReasoningMaterializeError::KernelVerificationFailed {
            reason: format!(
                "certificate digest mismatch: stored {} recomputed {}",
                certificate.certificate_sha256, recomputed
            ),
        });
    }

    // Real coverage: one certified step per inferred triple, with matching
    // canonical conclusions. No blanket `true`.
    let all_inferred_have_proof = certificate.steps.len() == inferred_triples.len()
        && inferred_triples.iter().all(|t| {
            let nt = nt_triple(t);
            certificate.steps.iter().any(|st| st.conclusion == nt)
        });

    // Independent semantic re-derivation. The kernel verifier only sees rule
    // tags, premise counts and availability booleans; those are all attacker
    // forgeable when the digest is unkeyed. Here, with the real triples in hand,
    // every certified step is reconstructed from its rule instance over
    // base ∪ inferred using the SAME deterministic audit that produced it. A
    // fabricated conclusion, a mismatched rule tag, or a premise set that does
    // not actually fire the rule cannot be reconstructed and fails closed.
    let mut audit_triples = base_triples.to_vec();
    audit_triples.extend_from_slice(inferred_triples);
    let graph = AuditGraph::new_with_base(audit_triples, base_triples.to_vec());
    for st in &certificate.steps {
        if !verify_step_schema(st) {
            return Err(ReasoningMaterializeError::KernelVerificationFailed {
                reason: format!(
                    "step for {} has invalid schematic shape for {}",
                    st.conclusion,
                    st.rule.as_str()
                ),
            });
        }
        let conclusion = match inferred_triples
            .iter()
            .find(|t| nt_triple(t) == st.conclusion)
        {
            Some(t) => t,
            None => {
                return Err(ReasoningMaterializeError::KernelVerificationFailed {
                    reason: format!(
                        "step conclusion {} is not an inferred triple",
                        st.conclusion
                    ),
                });
            }
        };
        let outcome = audit_step_outcome(&graph, conclusion);
        let matches = outcome.step.as_ref().is_some_and(|r| {
            r.rule == st.rule
                && r.premises.iter().cloned().collect::<BTreeSet<_>>()
                    == st.premises.iter().cloned().collect::<BTreeSet<_>>()
        });
        if !matches {
            // F0073: name fuel exhaustion so a bounded search is not read as a
            // definitive "no rule derives this".
            let exhaustion = if outcome.exhausted {
                " (cls-oo list search exhausted its fuel budget)"
            } else {
                ""
            };
            return Err(ReasoningMaterializeError::KernelVerificationFailed {
                reason: format!(
                    "step for {} is not derivable by {} from its premises{}",
                    st.conclusion,
                    st.rule.as_str(),
                    exhaustion
                ),
            });
        }
    }
    // Disjointness/inconsistency violations carry the same proof obligation:
    // re-derive the authoritative violation set and require an exact match. The
    // RDFS profile omits every OWL violation by construction.
    //
    // The profile label is attacker-controlled certificate data, so it cannot
    // by itself excuse the OWL audit: an RDFS certificate whose steps include
    // any OWL-only rule is rejected instead of silently skipping disjointness
    // (#672 P2-8).
    if certificate.profile == ReasoningProfile::Rdfs
        && certificate
            .steps
            .iter()
            .any(|st| !is_rdfs_profile_rule(&st.rule))
    {
        return Err(ReasoningMaterializeError::KernelVerificationFailed {
            reason: "rdfs certificate contains a non-RDFS rule step".to_string(),
        });
    }
    let expected_violations: HashSet<_> = if certificate.profile == ReasoningProfile::Rdfs {
        HashSet::new()
    } else {
        audit_disjointness_violations(&graph)
            .into_iter()
            .map(|v| (v.rule, v.premises, v.conclusion))
            .collect()
    };
    let certified_violations: HashSet<_> = certificate
        .disjointness_violations
        .iter()
        .map(|v| (v.rule, v.premises.clone(), v.conclusion.clone()))
        .collect();
    if certified_violations != expected_violations {
        return Err(ReasoningMaterializeError::KernelVerificationFailed {
            reason: "disjointness violations do not match an independent re-derivation".to_string(),
        });
    }

    let profile_tag = match certificate.profile {
        ReasoningProfile::Rdfs => 0,
        ReasoningProfile::OwlRl => 1,
    };
    let base_nt: HashSet<String> = base_triples.iter().map(nt_triple).collect();
    let mut available = base_nt;
    let mut kernel_steps = Vec::with_capacity(certificate.steps.len());
    for st in &certificate.steps {
        if st.premises.len() > u16::MAX as usize {
            return Err(ReasoningMaterializeError::KernelVerificationFailed {
                reason: format!(
                    "step for {} has {} premises (kernel cap {})",
                    st.conclusion,
                    st.premises.len(),
                    u16::MAX
                ),
            });
        }
        let premises_available = st.premises.iter().all(|p| available.contains(p));
        kernel_steps.push(crate::formal_kernel::KernelCertificateStep {
            rule_tag: st.rule.to_kernel_tag(),
            premise_count: st.premises.len() as u16,
            premises_available,
        });
        available.insert(st.conclusion.clone());
    }

    let verdict = crate::formal_kernel::verify_derivation_certificate(
        profile_tag,
        digest_matches,
        &kernel_steps,
        all_inferred_have_proof,
    );
    if verdict != crate::formal_kernel::KernelCertificateVerdict::Valid {
        return Err(ReasoningMaterializeError::KernelVerificationFailed {
            reason: format!("certificate verdict: {}", verdict.as_str()),
        });
    }
    Ok(())
}

/// Hard cap on explicit base triples accepted by OWL 2 RL materialization.
/// Checked before any allocation or reasoning so an oversized input fails
/// closed immediately instead of driving an unbounded reasoner load.
pub const MAX_BASE_TRIPLES: usize = 50_000;
/// Max property-chain hop depth for prp-spo2 (#694). Shared by production
/// audit/materialization and boundary tests (single source of truth).
pub const MAX_PRP_SPO2_CHAIN_DEPTH: usize = 256;

/// Pre-flight bound on the upstream reasoner's functional-property joins.
///
/// `Reasoner::reason_full()` implements prp-fp/prp-ifp: it emits `owl:sameAs`
/// for every ordered pair (reflexive pairs included, so `n^2` for a group of
/// `n` values) of values on one functional-property subject, and likewise for
/// every pair of subjects sharing an inverse-functional-property value. Those
/// cross products are materialized in full before any inferred cap is
/// consulted, so a small base can drive O(n^2) allocation. Count the cross
/// products first and fail closed before constructing the reasoner.
///
/// Scope of this bound: it counts functional/inverse-functional axioms declared
/// literally in the base, and gathers each group from explicit base triples whose
/// predicate entails that property through the base `rdfs:subPropertyOf` /
/// `owl:equivalentProperty` closure. Chain bodies that feed such a target are
/// composed one level deep over base triples; a step supplied by another
/// chain's fixpoint-derived triples (nested or recursive chains) is refused
/// with `UnboundedChain` rather than under-counted (P1). Not counted here:
/// functional typing the reasoner derives from other axioms, `prp-trp` /
/// `prp-symp` entailments, and `owl:sameAs`-merged values; the
/// post-materialization inferred cap remains the backstop for those. `n^2` is
/// exact for the join above, so the boundary check rejects only groups the
/// reasoner would actually overrun the cap with.
#[cfg(test)]
fn functional_pair_count(n: usize) -> usize {
    // Saturating: an overflowing group must still compare greater than any cap.
    n.saturating_mul(n)
}

/// Insert one value into a functional/inverse-functional group, charging the
/// unique ordered `owl:sameAs` pairs as values are added. Tracking unique pairs
/// (bounded by cap+1) avoids double-counting the same pair produced by multiple
/// functional groups while keeping memory bounded. `group_entries` bounds total
/// stored group memberships independently so many targets cannot grow group maps
/// without growing the unique-pair count (S2/S6).
fn insert_functional_group(
    groups: &mut BTreeMap<(String, String), BTreeSet<String>>,
    key: (String, String),
    value: String,
    pair_keys: &mut BTreeSet<(String, String)>,
    group_entries: &mut usize,
    max_inferred_triples: usize,
) -> Result<(), ReasoningMaterializeError> {
    let values = groups.entry(key).or_default();
    if !values.insert(value.clone()) {
        return Ok(());
    }
    *group_entries = group_entries.saturating_add(1);
    if *group_entries > max_inferred_triples {
        return Err(ReasoningMaterializeError::InferredLimitExceeded {
            max: max_inferred_triples,
            actual: *group_entries,
        });
    }
    // New ordered pairs introduced by `value`: (value, existing) for every
    // existing value (including the reflexive pair) and (existing, value) for
    // distinct existing values. Iterate by reference (no full-group clone).
    for existing in values.iter() {
        if pair_keys.insert((value.clone(), existing.clone()))
            && pair_keys.len() > max_inferred_triples
        {
            return Err(ReasoningMaterializeError::InferredLimitExceeded {
                max: max_inferred_triples,
                actual: pair_keys.len(),
            });
        }
        if value != *existing
            && pair_keys.insert((existing.clone(), value.clone()))
            && pair_keys.len() > max_inferred_triples
        {
            return Err(ReasoningMaterializeError::InferredLimitExceeded {
                max: max_inferred_triples,
                actual: pair_keys.len(),
            });
        }
    }
    Ok(())
}

/// Outcome of interpreting one `owl:propertyChainAxiom` RDF list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainBodyParse {
    /// The list terminated at `rdf:nil` and every cell carried exactly one
    /// distinct `rdf:first` and one distinct `rdf:rest` value.
    Complete,
    /// The list is unterminated, cyclic, over-deep, or names a non-IRI member.
    Incomplete,
    /// A cell carries more than one distinct `rdf:first` or `rdf:rest` value.
    Ambiguous,
}

/// Parse a propertyChainAxiom RDF list into named-property IRIs.
/// Duplicate identical triples collapse; two different values for one list
/// cell are ambiguous and are refused instead of silently selecting one.
fn parse_property_chain_body(
    head: &oxrdf::Term,
    base_triples: &[oxrdf::Triple],
) -> (Vec<String>, ChainBodyParse) {
    let mut first: BTreeMap<String, Vec<oxrdf::Term>> = BTreeMap::new();
    let mut rest: BTreeMap<String, Vec<oxrdf::Term>> = BTreeMap::new();
    for t in base_triples {
        let s = nt_subject(&t.subject);
        match t.predicate.as_str() {
            RDF_FIRST => first.entry(s).or_default().push(t.object.clone()),
            RDF_REST => rest.entry(s).or_default().push(t.object.clone()),
            _ => {}
        }
    }
    // `None` for an empty cell, `Some(None)` for an ambiguous one, and
    // `Some(Some(term))` for exactly one distinct value.
    fn unique(terms: &[oxrdf::Term]) -> Option<Option<&oxrdf::Term>> {
        let distinct: BTreeSet<String> = terms.iter().map(nt_term).collect();
        match distinct.len() {
            0 => None,
            1 => Some(terms.first()),
            _ => Some(None),
        }
    }
    let mut out = Vec::new();
    let mut cur = head.clone();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for _ in 0..MAX_PRP_SPO2_CHAIN_DEPTH {
        if cur == named_term(RDF_NIL) {
            return (out, ChainBodyParse::Complete);
        }
        let cur_key = nt_term(&cur);
        if !seen.insert(cur_key.clone()) {
            return (out, ChainBodyParse::Incomplete); // cycle
        }
        let Some(fs) = first.get(&cur_key) else {
            return (out, ChainBodyParse::Incomplete);
        };
        let Some(f) = unique(fs) else {
            return (out, ChainBodyParse::Incomplete);
        };
        let Some(f) = f else {
            return (out, ChainBodyParse::Ambiguous);
        };
        let Some(n) = term_named(f) else {
            // Non-IRI member cannot name a property; incomplete for soundness.
            return (out, ChainBodyParse::Incomplete);
        };
        out.push(n.as_str().to_owned());
        let Some(rs) = rest.get(&cur_key) else {
            return (out, ChainBodyParse::Incomplete);
        };
        let Some(r) = unique(rs) else {
            return (out, ChainBodyParse::Incomplete);
        };
        let Some(r) = r else {
            return (out, ChainBodyParse::Ambiguous);
        };
        cur = r.clone();
    }
    if cur == named_term(RDF_NIL) {
        (out, ChainBodyParse::Complete)
    } else {
        (out, ChainBodyParse::Incomplete)
    }
}

/// Compose one chain body over the indexed base relations, aggregating end
/// values per start subject (the fan-in the reasoner joins). Every stored end
/// and every carried frontier entry is charged against `max_inferred_triples`
/// while it is produced, so neither one huge start set nor many starts can
/// materialize an unbounded frontier before the cap applies (P2-2): a
/// per-start cap alone still allows `starts * cap` entries.
fn compose_chain_ends(
    pred_so: &BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    body: &[String],
    max_inferred_triples: usize,
) -> Result<BTreeMap<String, BTreeSet<String>>, ReasoningMaterializeError> {
    let cap_err = |actual: usize| ReasoningMaterializeError::InferredLimitExceeded {
        max: max_inferred_triples,
        actual,
    };
    let Some(first_map) = body.first().and_then(|p| pred_so.get(p)) else {
        return Ok(BTreeMap::new());
    };
    let mut frontier: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut frontier_entries: usize = 0;
    for (start, ends) in first_map {
        frontier_entries = frontier_entries.saturating_add(ends.len());
        if frontier_entries > max_inferred_triples {
            return Err(cap_err(frontier_entries));
        }
        frontier.insert(start.clone(), ends.clone());
    }
    for pred in body.iter().skip(1) {
        let Some(next_map) = pred_so.get(pred) else {
            return Ok(BTreeMap::new());
        };
        let mut next_frontier: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut total: usize = 0;
        for (start, mids) in &frontier {
            let mut ends: BTreeSet<String> = BTreeSet::new();
            'mids: for mid in mids {
                if let Some(nends) = next_map.get(mid) {
                    for end in nends {
                        ends.insert(end.clone());
                        if ends.len() > max_inferred_triples {
                            break 'mids;
                        }
                    }
                }
            }
            if !ends.is_empty() {
                total = total.saturating_add(ends.len());
                if total > max_inferred_triples {
                    return Err(cap_err(total));
                }
                next_frontier.insert(start.clone(), ends);
            }
        }
        frontier = next_frontier;
    }
    Ok(frontier)
}

fn preflight_functional_cross_product(
    base_triples: &[oxrdf::Triple],
    max_inferred_triples: usize,
) -> Result<(), ReasoningMaterializeError> {
    let mut functional: BTreeSet<String> = BTreeSet::new();
    let mut inverse_functional: BTreeSet<String> = BTreeSet::new();
    let mut property_chain_heads: BTreeSet<String> = BTreeSet::new();
    let mut sub_class_of: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in base_triples {
        let pred = t.predicate.as_str();
        if pred == RDF_TYPE {
            if t.object == named_term(OWL_FUNCTIONAL_PROPERTY) {
                functional.insert(nb_iri(&t.subject).to_owned());
            } else if t.object == named_term(OWL_INVERSE_FUNCTIONAL_PROPERTY) {
                inverse_functional.insert(nb_iri(&t.subject).to_owned());
            }
        } else if pred == OWL_CHAIN_AXIOM {
            let head = nb_iri(&t.subject);
            if !head.is_empty() {
                property_chain_heads.insert(head.to_owned());
            }
        } else if pred == RDFS_SUBCLASS_OF {
            let subject = nb_iri(&t.subject);
            let object = term_named(&t.object).map(|n| n.as_str()).unwrap_or("");
            if !subject.is_empty() && !object.is_empty() {
                sub_class_of
                    .entry(subject.to_owned())
                    .or_default()
                    .insert(object.to_owned());
            }
        }
    }
    // Subclass functional typing: a property typed by a class whose
    // rdfs:subClassOf closure reaches owl:FunctionalProperty /
    // owl:InverseFunctionalProperty is functional for preflight purposes.
    if !sub_class_of.is_empty() {
        let mut functional_classes = BTreeSet::from([OWL_FUNCTIONAL_PROPERTY.to_owned()]);
        let mut inverse_functional_classes =
            BTreeSet::from([OWL_INVERSE_FUNCTIONAL_PROPERTY.to_owned()]);
        // Monotonic propagation over at most n subclass edges: after k rounds
        // every class within k edges of a functional class is marked, so n
        // rounds reach the fixpoint and round n+1 observes no change.
        let max_iters = sub_class_of.len().saturating_add(1);
        for _ in 0..max_iters {
            let mut changed = false;
            for (sub, sups) in &sub_class_of {
                if !functional_classes.contains(sub)
                    && sups.iter().any(|s| functional_classes.contains(s))
                {
                    functional_classes.insert(sub.clone());
                    changed = true;
                }
                if !inverse_functional_classes.contains(sub)
                    && sups.iter().any(|s| inverse_functional_classes.contains(s))
                {
                    inverse_functional_classes.insert(sub.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for t in base_triples {
            if t.predicate.as_str() != RDF_TYPE {
                continue;
            }
            let Some(obj) = term_named(&t.object) else {
                continue;
            };
            let obj = obj.as_str();
            if functional_classes.contains(obj) {
                functional.insert(nb_iri(&t.subject).to_owned());
            }
            if inverse_functional_classes.contains(obj) {
                inverse_functional.insert(nb_iri(&t.subject).to_owned());
            }
        }
    }
    if functional.is_empty() && inverse_functional.is_empty() {
        // No declared functional targets; property chains cannot produce
        // functional sameAs joins without one.
        return Ok(());
    }

    // Reverse adjacency over base schema edges: sub_of[q] contains p when
    // p rdfs:subPropertyOf q, and equivalentProperty contributes both ways.
    // Only IRI property terms participate; blank nodes/literals cannot be
    // properties. Size is bounded by base_triples.len() (<= MAX_BASE_TRIPLES).
    let mut sub_of: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let link_sub = |sub: &str, sup: &str, sub_of: &mut BTreeMap<String, BTreeSet<String>>| {
        sub_of
            .entry(sup.to_owned())
            .or_default()
            .insert(sub.to_owned());
    };
    for t in base_triples {
        let subject = nb_iri(&t.subject);
        let object = term_named(&t.object).map(|n| n.as_str()).unwrap_or("");
        if subject.is_empty() || object.is_empty() {
            continue;
        }
        match t.predicate.as_str() {
            RDFS_SUBPROP_OF => link_sub(subject, object, &mut sub_of),
            OWL_EQUIV_PROP => {
                link_sub(subject, object, &mut sub_of);
                link_sub(object, subject, &mut sub_of);
            }
            _ => {}
        }
    }

    // Reverse reachability only from functional/inverse-functional targets.
    // For each target q, every visited predicate p entails q (p =>* q).
    // This avoids the all-pairs super-property closure (P2-2 OOM) and gives
    // direct predicate lookup during the base scan (P2-1).
    // Hard cap tied to the existing pre-allocation contract (MAX_BASE_TRIPLES):
    // fail closed if the entailment index would exceed it.
    let mut entails_functional: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut entails_inverse: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut closure_entries: usize = 0;
    let mut index_target = |target: &str,
                            out: &mut BTreeMap<String, BTreeSet<String>>|
     -> Result<(), ReasoningMaterializeError> {
        let mut stack: Vec<String> = vec![target.to_owned()];
        let mut seen: BTreeSet<String> = BTreeSet::new();
        while let Some(p) = stack.pop() {
            if !seen.insert(p.clone()) {
                continue;
            }
            closure_entries = closure_entries.saturating_add(1);
            if closure_entries > MAX_BASE_TRIPLES {
                return Err(ReasoningMaterializeError::ClosureLimitExceeded {
                    max: MAX_BASE_TRIPLES,
                    actual: closure_entries,
                });
            }
            out.entry(p.clone()).or_default().insert(target.to_owned());
            if let Some(subs) = sub_of.get(&p) {
                for s in subs {
                    if !seen.contains(s) {
                        stack.push(s.clone());
                    }
                }
            }
        }
        Ok(())
    };
    for q in &functional {
        index_target(q, &mut entails_functional)?;
    }
    for q in &inverse_functional {
        index_target(q, &mut entails_inverse)?;
    }

    // Reasoner-derived functional groups: property-chain heads that entail a
    // functional/inverse-functional target can produce values not present as
    // base assertions of that target. Account conservatively before reason_full
    // materializes quadratic sameAs joins.
    let mut chain_fed_functional_targets: BTreeSet<String> = BTreeSet::new();
    let mut chain_fed_inverse_targets: BTreeSet<String> = BTreeSet::new();
    for head in &property_chain_heads {
        if functional.contains(head) {
            chain_fed_functional_targets.insert(head.clone());
        }
        if inverse_functional.contains(head) {
            chain_fed_inverse_targets.insert(head.clone());
        }
        if let Some(targets) = entails_functional.get(head) {
            chain_fed_functional_targets.extend(targets.iter().cloned());
        }
        if let Some(targets) = entails_inverse.get(head) {
            chain_fed_inverse_targets.extend(targets.iter().cloned());
        }
    }

    let mut values_by_subject: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut subjects_by_value: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut pair_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut group_entries: usize = 0;

    // Conservative pre-accounting for chain-fed functional targets. Only chain
    // bodies that feed a functional/inverse target are considered, and derived
    // end values are aggregated per start subject (fan-in) so the pair count
    // reflects the actual quadratic join the reasoner materializes (P1/S3),
    // without charging unrelated base triples (P2).
    if !chain_fed_functional_targets.is_empty() || !chain_fed_inverse_targets.is_empty() {
        let mut chain_bodies: BTreeMap<String, Vec<(Vec<String>, ChainBodyParse)>> =
            BTreeMap::new();
        for t in base_triples {
            if t.predicate.as_str() != OWL_CHAIN_AXIOM {
                continue;
            }
            let head = nb_iri(&t.subject);
            if head.is_empty() {
                continue;
            }
            let (body, parse) = parse_property_chain_body(&t.object, base_triples);
            chain_bodies
                .entry(head.to_owned())
                .or_default()
                .push((body, parse));
        }

        // Only complete, non-empty bodies are accountable from base triples.
        // An ambiguous or unterminated list cannot be interpreted soundly, so
        // it is refused instead of falling back to a base-only charge.
        let mut feeding_chains: Vec<(String, Vec<String>)> = Vec::new();
        let mut feeding_body_preds: BTreeSet<String> = BTreeSet::new();
        for (head, bodies) in &chain_bodies {
            let feeds_functional = chain_fed_functional_targets.contains(head)
                || entails_functional
                    .get(head)
                    .is_some_and(|ts| ts.iter().any(|q| chain_fed_functional_targets.contains(q)));
            let feeds_inverse = chain_fed_inverse_targets.contains(head)
                || entails_inverse
                    .get(head)
                    .is_some_and(|ts| ts.iter().any(|q| chain_fed_inverse_targets.contains(q)));
            if !feeds_functional && !feeds_inverse {
                continue;
            }
            for (body, parse) in bodies {
                let reason = match parse {
                    ChainBodyParse::Complete if !body.is_empty() => {
                        feeding_body_preds.extend(body.iter().cloned());
                        feeding_chains.push((head.clone(), body.clone()));
                        continue;
                    }
                    ChainBodyParse::Complete => "empty chain body",
                    ChainBodyParse::Incomplete => "unterminated, cyclic or over-deep chain list",
                    ChainBodyParse::Ambiguous => {
                        "ambiguous chain list (multiple rdf:first/rdf:rest values)"
                    }
                };
                return Err(ReasoningMaterializeError::UnboundedChain {
                    chain: head.clone(),
                    reason: reason.to_string(),
                });
            }
        }
        // Subproperties of a body predicate also feed that chain step.
        let mut feeders_of_body_pred: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for p in &feeding_body_preds {
            let mut feeders = BTreeSet::from([p.clone()]);
            let mut stack: Vec<String> = vec![p.clone()];
            let mut seen_preds: BTreeSet<String> = BTreeSet::from([p.clone()]);
            while let Some(cur) = stack.pop() {
                if let Some(subs) = sub_of.get(&cur) {
                    for sub in subs {
                        if seen_preds.insert(sub.clone()) {
                            feeders.insert(sub.clone());
                            stack.push(sub.clone());
                        }
                    }
                }
            }
            feeders_of_body_pred.insert(p.clone(), feeders);
        }
        // A body step supplied by another chain's derived triples would need
        // the reasoner's fixpoint to compose. Refuse instead of charging only
        // the base triples: nested and recursive chains bypass that charge.
        for (head, body) in &feeding_chains {
            for p in body {
                if feeders_of_body_pred
                    .get(p)
                    .is_some_and(|feeders| feeders.iter().any(|f| chain_bodies.contains_key(f)))
                {
                    return Err(ReasoningMaterializeError::UnboundedChain {
                        chain: head.clone(),
                        reason: format!(
                            "chain step {p} is supplied by another property chain's derived triples"
                        ),
                    });
                }
            }
        }

        let mut pred_so: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
        for t in base_triples {
            let p = t.predicate.as_str();
            let s = nt_subject(&t.subject);
            let o = nt_term(&t.object);
            for (body_pred, feeders) in &feeders_of_body_pred {
                if feeders.contains(p) {
                    pred_so
                        .entry(body_pred.clone())
                        .or_default()
                        .entry(s.clone())
                        .or_default()
                        .insert(o.clone());
                }
            }
        }

        for (head, body) in &feeding_chains {
            let mut func_targets: BTreeSet<String> = BTreeSet::new();
            let mut inv_targets: BTreeSet<String> = BTreeSet::new();
            if chain_fed_functional_targets.contains(head) {
                func_targets.insert(head.clone());
            }
            if chain_fed_inverse_targets.contains(head) {
                inv_targets.insert(head.clone());
            }
            if let Some(ts) = entails_functional.get(head) {
                for q in ts {
                    if chain_fed_functional_targets.contains(q) {
                        func_targets.insert(q.clone());
                    }
                }
            }
            if let Some(ts) = entails_inverse.get(head) {
                for q in ts {
                    if chain_fed_inverse_targets.contains(q) {
                        inv_targets.insert(q.clone());
                    }
                }
            }
            if func_targets.is_empty() && inv_targets.is_empty() {
                continue;
            }

            let derived = compose_chain_ends(&pred_so, body, max_inferred_triples)?;
            if derived.is_empty() {
                continue;
            }
            for q in &func_targets {
                for (s, ends) in &derived {
                    for o in ends {
                        insert_functional_group(
                            &mut values_by_subject,
                            (q.clone(), s.clone()),
                            o.clone(),
                            &mut pair_keys,
                            &mut group_entries,
                            max_inferred_triples,
                        )?;
                    }
                }
            }
            for q in &inv_targets {
                for (s, ends) in &derived {
                    for o in ends {
                        insert_functional_group(
                            &mut subjects_by_value,
                            (q.clone(), o.clone()),
                            s.clone(),
                            &mut pair_keys,
                            &mut group_entries,
                            max_inferred_triples,
                        )?;
                    }
                }
            }
        }
    }

    for t in base_triples {
        let p = t.predicate.as_str();
        if let Some(targets) = entails_functional.get(p) {
            let subject = nt_subject(&t.subject);
            let object = nt_term(&t.object);
            for q in targets {
                insert_functional_group(
                    &mut values_by_subject,
                    (q.clone(), subject.clone()),
                    object.clone(),
                    &mut pair_keys,
                    &mut group_entries,
                    max_inferred_triples,
                )?;
            }
        }
        if let Some(targets) = entails_inverse.get(p) {
            let subject = nt_subject(&t.subject);
            let object = nt_term(&t.object);
            for q in targets {
                insert_functional_group(
                    &mut subjects_by_value,
                    (q.clone(), object.clone()),
                    subject.clone(),
                    &mut pair_keys,
                    &mut group_entries,
                    max_inferred_triples,
                )?;
            }
        }
    }
    Ok(())
}

impl ReasoningAdapter {
    /// Materialize the DataFrog OWL 2 RL closure over `base_triples` and return
    /// every inferred triple together with a proof-carrying certificate.
    ///
    /// Fail-closed contract: each inferred triple must be reconstructible by
    /// deterministic audit over `base ∪ inferred`; if any single triple cannot be
    /// certified, the whole call fails and no uncertified output is returned.
    /// `max_inferred_triples` bounds the closure (default callers should pass
    /// 50_000). `profile` is recorded on the certificate for operator visibility.
    pub fn materialize_owl2_rl_with_proofs(
        &self,
        base_triples: &[oxrdf::Triple],
        namespace: &str,
        max_inferred_triples: usize,
        profile: ReasoningProfile,
    ) -> Result<MaterializationCertificate, ReasoningMaterializeError> {
        self.materialize_owl2_rl_with_proofs_bounded(
            base_triples,
            namespace,
            max_inferred_triples,
            profile,
            None,
        )
    }

    /// Test-only seam for the greedy prefix-selector audit-work budget.
    ///
    /// Compiled under `cfg(test)` only: production code has no way to pass an
    /// override, tiny or otherwise, and always runs the default budget through
    /// [`Self::materialize_owl2_rl_with_proofs`].
    ///
    /// Contract for `max_audit_work_override` (audit-step units, one candidate
    /// audit per unit):
    /// - `None` preserves the production default sized by
    ///   [`ReasoningLimits::max_audit_work_per_inferred`] and
    ///   [`ReasoningLimits::min_audit_work`]:
    ///   `max_inferred_triples.saturating_mul(256).max(4096)`.
    /// - `Some(0)` is normalized to that same default: a zero budget can never
    ///   certify a triple and would silently mark every closure truncated.
    /// - `Some(n)` for `n > 0` is honored verbatim so bounded-work tests can
    ///   force exhaustion.
    #[cfg(test)]
    fn materialize_owl2_rl_with_proofs_with_audit_budget(
        &self,
        base_triples: &[oxrdf::Triple],
        namespace: &str,
        max_inferred_triples: usize,
        profile: ReasoningProfile,
        max_audit_work_override: Option<usize>,
    ) -> Result<MaterializationCertificate, ReasoningMaterializeError> {
        self.materialize_owl2_rl_with_proofs_bounded(
            base_triples,
            namespace,
            max_inferred_triples,
            profile,
            max_audit_work_override.filter(|budget| *budget > 0),
        )
    }

    fn materialize_owl2_rl_with_proofs_bounded(
        &self,
        base_triples: &[oxrdf::Triple],
        namespace: &str,
        max_inferred_triples: usize,
        profile: ReasoningProfile,
        max_audit_work_override: Option<usize>,
    ) -> Result<MaterializationCertificate, ReasoningMaterializeError> {
        self.materialize_owl2_rl_with_proofs_with_limits(
            base_triples,
            namespace,
            max_inferred_triples,
            profile,
            REASONING_LIMITS,
            max_audit_work_override,
        )
    }

    /// Core materialization entry point; every cap site reads `limits` so a
    /// policy override is observed uniformly (#746 F0033).
    fn materialize_owl2_rl_with_proofs_with_limits(
        &self,
        base_triples: &[oxrdf::Triple],
        namespace: &str,
        max_inferred_triples: usize,
        profile: ReasoningProfile,
        limits: ReasoningLimits,
        max_audit_work_override: Option<usize>,
    ) -> Result<MaterializationCertificate, ReasoningMaterializeError> {
        // Fail before allocating the base set or constructing a reasoner. The
        // inferred cap is enforced below, but that bound is only meaningful if
        // the explicit input itself is bounded first.
        if base_triples.len() > MAX_BASE_TRIPLES {
            return Err(ReasoningMaterializeError::BaseLimitExceeded {
                max: MAX_BASE_TRIPLES,
                actual: base_triples.len(),
            });
        }
        // The upstream reasoner materializes prp-fp/prp-ifp cross products in
        // full before any cap is consulted. The RDFS profile filters them only
        // after reason_full(), so every profile needs this guard.
        preflight_functional_cross_product(base_triples, max_inferred_triples)?;
        let base_nt: HashSet<String> = base_triples.iter().map(nt_triple).collect();

        // Single load + single full materialization. Re-deriving the closure
        // after every 16 explicit triples did not make the cap check any
        // earlier: only the post-`reason_full` check bounds the final result.
        let mut reasoner = reasonable::reasoner::Reasoner::new();
        reasoner.load_triples(base_triples.to_vec());

        // Enforce the inferred cap on the borrowed view BEFORE copying the
        // closure or allocating any proof/nquad vectors (I2, I6).
        reasoner.reason_full();
        let inferred_len = reasoner
            .view_output()
            .iter()
            .filter(|t| !is_reflexive_same_as(t))
            .filter(|t| !base_nt.contains(&nt_triple(t)))
            .count();
        let main_phase_truncated = inferred_len > max_inferred_triples;

        // Deterministic inferred set: sorted by canonical N-Triple rendering.
        let full = reasoner.view_output().to_vec();
        let mut inferred: Vec<oxrdf::Triple> = full
            .into_iter()
            // Reflexive `owl:sameAs` carries no information and its eq-rep
            // reconstruction reuses one premise twice, which the distinct-
            // premise schema gate rejects. Drop it from the upstream closure.
            .filter(|t| !is_reflexive_same_as(t))
            .filter(|t| !base_nt.contains(&nt_triple(t)))
            .collect();
        inferred.sort_by_key(nt_triple);
        inferred.dedup();
        let mut truncated = main_phase_truncated;
        let mut audit_work_budget_exhausted = false;
        if main_phase_truncated {
            // #718/#746: truncate to a deterministic, proof-closed in-budget prefix
            // (fail-closed) instead of erroring. A blind prefix can include triples
            // whose premises were truncated away; greedy audit keeps only certifiable
            // triples so the truncated certificate is verifiable and callers can
            // bail on the explicit truncated flag before query evaluation.
            let mut kept: Vec<oxrdf::Triple> = Vec::with_capacity(max_inferred_triples);
            let mut kept_set: HashSet<String> = HashSet::new();
            let mut pending: Vec<oxrdf::Triple> = inferred;
            // Incremental graph holds base + kept; candidates are pushed/popped so
            // we never rebuild indexes per candidate (P1 #746 / neurostrata-5a5g).
            let mut audit_graph =
                AuditGraph::new_with_base(base_triples.to_vec(), base_triples.to_vec());
            // Bounded work guarantees prompt termination on adversarial/large
            // over-budget closures while preserving a deterministic proof-closed
            // prefix. When the budget is exhausted we stop selecting and mark the
            // result truncated (fail-closed).
            let mut audit_work: usize = 0;
            let max_audit_work: usize = max_audit_work_override.unwrap_or_else(|| {
                max_inferred_triples
                    .saturating_mul(limits.max_audit_work_per_inferred)
                    .max(limits.min_audit_work)
            });
            let mut progress = true;
            while progress && kept.len() < max_inferred_triples && !audit_work_budget_exhausted {
                progress = false;
                let mut next_pending: Vec<oxrdf::Triple> = Vec::new();
                for t in std::mem::take(&mut pending) {
                    if kept.len() >= max_inferred_triples || audit_work_budget_exhausted {
                        break;
                    }
                    let nt = nt_triple(&t);
                    if kept_set.contains(&nt) {
                        continue;
                    }
                    audit_work = audit_work.saturating_add(1);
                    if audit_work > max_audit_work {
                        audit_work_budget_exhausted = true;
                        break;
                    }
                    audit_graph.push_triple(t.clone());
                    let certifiable = audit_step(&audit_graph, &t).is_some();
                    audit_graph.pop_triple();
                    if certifiable {
                        audit_graph.push_triple(t.clone());
                        kept_set.insert(nt);
                        kept.push(t);
                        progress = true;
                    } else {
                        next_pending.push(t);
                    }
                }
                if !audit_work_budget_exhausted {
                    pending = next_pending;
                }
            }
            if audit_work_budget_exhausted {
                truncated = true;
            }
            inferred = kept;
        }

        // OWL-only owl:sameAs post-pass (prp-fp/prp-ifp). `reasonable` does not
        // emit these entailments, so inject the missing conclusions at a fixed
        // point and let the audit certify them. The RDFS profile excludes every
        // OWL-only rule, so the post-pass runs for OWL RL only.
        // Skip post-pass when main phase already truncated: prefix is bounded and
        // proof-closed; post-pass would add non-prefix work.
        if !truncated && profile == ReasoningProfile::OwlRl {
            // Fast path: the sameAs/equality post-pass can only produce work when
            // the graph contains an owl:sameAs triple or a FunctionalProperty /
            // InverseFunctionalProperty declaration. Skipping rebuild/clone budget
            // charges for signal-free graphs keeps the documented MAX_BASE_TRIPLES
            // cap materializable for ordinary zero-sameAs OWL RL graphs without
            // weakening the DoS budget for graphs that do carry a sameAs signal.
            let has_same_as_signal = base_triples.iter().chain(inferred.iter()).any(|t| {
                t.predicate.as_str() == OWL_SAME_AS
                    || (t.predicate.as_str() == RDF_TYPE
                        && matches!(
                            &t.object,
                            oxrdf::Term::NamedNode(n)
                                if n.as_str() == OWL_FUNCTIONAL_PROPERTY
                                    || n.as_str() == OWL_INVERSE_FUNCTIONAL_PROPERTY
                        ))
            });
            if has_same_as_signal {
                // The upstream reasoner emits neither `prp-fp`/`prp-ifp` sameAs
                // conclusions nor the equality consequences of injecting them.
                // Run both passes to a fixpoint, always bounded by the remaining
                // inferred budget so combinatorial pair generation stops early.
                // `same_as_work` is a single global work/operation budget across all
                // rounds (pair generation + equality closure + re-paid scans) so a
                // pathological graph cannot pay O(V^2)/O(K^2*N) work every round
                // (#648 P1-2 / #672).
                let mut same_as_work: usize = 0;
                loop {
                    let mut all = base_triples.to_vec();
                    all.extend(inferred.iter().cloned());
                    WorkUnit::Clone.charge(&limits, &mut same_as_work, all.len())?;
                    let graph = AuditGraph::new_with_base(all, base_triples.to_vec());
                    WorkUnit::Rebuild.charge(
                        &limits,
                        &mut same_as_work,
                        graph.all.len().saturating_add(base_triples.len()),
                    )?;
                    let existing: HashSet<oxrdf::Triple> = graph.all.iter().cloned().collect();
                    WorkUnit::IndexBuild.charge(&limits, &mut same_as_work, graph.all.len())?;
                    let remaining = max_inferred_triples.saturating_sub(inferred.len());
                    let (same_as, same_as_truncated) = same_as_post_pass(
                        &graph,
                        &existing,
                        remaining,
                        &limits,
                        &mut same_as_work,
                    )?;

                    let mut closure_all = graph.all.clone();
                    closure_all.extend(same_as.iter().cloned());
                    WorkUnit::Clone.charge(&limits, &mut same_as_work, closure_all.len())?;
                    let closure_graph =
                        AuditGraph::new_with_base(closure_all, base_triples.to_vec());
                    WorkUnit::Rebuild.charge(
                        &limits,
                        &mut same_as_work,
                        closure_graph.all.len().saturating_add(base_triples.len()),
                    )?;
                    let mut closure_existing = existing;
                    closure_existing.extend(same_as.iter().cloned());
                    WorkUnit::IndexBuild.charge(&limits, &mut same_as_work, same_as.len())?;
                    let remaining = max_inferred_triples
                        .saturating_sub(inferred.len())
                        .saturating_sub(same_as.len());
                    let (equality, equality_truncated) = equality_closure_post_pass(
                        &closure_graph,
                        &closure_existing,
                        remaining,
                        &limits,
                        &mut same_as_work,
                    )?;

                    let mut extra = same_as;
                    extra.extend(equality);
                    if extra.is_empty() {
                        if same_as_truncated || equality_truncated {
                            truncated = true;
                        }
                        break;
                    }
                    inferred.extend(extra);
                    inferred.sort_by_key(nt_triple);
                    inferred.dedup();
                    if same_as_truncated || equality_truncated {
                        truncated = true;
                        break;
                    }
                }
            }
        }

        let mut audit_graph_triples = base_triples.to_vec();
        audit_graph_triples.extend(inferred.iter().cloned());
        let graph = AuditGraph::new_with_base(audit_graph_triples, base_triples.to_vec());

        // Deterministic reconstruction audit for every inferred triple.
        let mut audited: Vec<DerivationStep> = Vec::with_capacity(inferred.len());
        for t in &inferred {
            let outcome = audit_step_outcome(&graph, t);
            match outcome.step {
                Some(st) => audited.push(st),
                // F0073: exhaustion with no proof is "unknown", not "no rule
                // applies"; saying so keeps a truncated search from being
                // reported as an unsupported entailment.
                None if outcome.exhausted => {
                    return Err(ReasoningMaterializeError::ProofUnavailable {
                        triple: nt_triple(t),
                        reason: "cls-oo list search exhausted its fuel budget before a proof could be reconstructed"
                            .to_string(),
                    })
                }
                None => {
                    return Err(ReasoningMaterializeError::ProofUnavailable {
                        triple: nt_triple(t),
                        reason: "no supported OWL 2 RL rule reconstructs this entailment"
                            .to_string(),
                    })
                }
            }
        }

        // The RDFS profile is a real restriction: keep only the locked RDFS
        // allowlist to a fixed point and clear OWL inconsistency violations.
        // OWL RL keeps the full closure and every audited violation.
        let (inferred, audited, violations) = if profile == ReasoningProfile::Rdfs {
            let (inferred, steps) = restrict_to_rdfs_profile(base_triples, &inferred);
            (inferred, steps, Vec::new())
        } else {
            (inferred, audited, audit_disjointness_violations(&graph))
        };
        let steps = topo_order_steps(audited, &base_nt)?;

        // Build the digest from canonical material, then verify the assembled
        // certificate through the independent entry point. No constant kernel
        // booleans and no u64 self-comparison of the same digest (I2).
        let material = canonical_certificate_material(profile, &steps, &violations, truncated);
        let certificate_sha256 = certificate_digest(&material);
        let certificate = DerivationCertificate {
            namespace: namespace.to_string(),
            profile,
            base_triple_count: base_triples.len(),
            inferred_triple_count: inferred.len(),
            steps,
            disjointness_violations: violations,
            certificate_sha256,
            truncated,
        };
        verify_persisted_certificate(&certificate, &inferred, base_triples)?;

        // Named-graph isolation and RDF-star provenance are emitted only after
        // the certificate has been independently verified (I6).
        let inference_graph = inference_graph_iri(namespace);
        let inferred_nquads: Vec<String> = certificate
            .steps
            .iter()
            .map(|st| {
                let core = st.conclusion.strip_suffix(" .").unwrap_or(&st.conclusion);
                format!("{core} <{inference_graph}> .")
            })
            .collect();
        let mut rdf_star_annotations = Vec::with_capacity(certificate.steps.len() * 2);
        for st in &certificate.steps {
            let core = st.conclusion.strip_suffix(" .").unwrap_or(&st.conclusion);
            rdf_star_annotations.push(format!(
                "<< {core} >> <https://neurostrata.io/ns/derivedByRule> \"{}\" .",
                st.rule.as_str()
            ));
            rdf_star_annotations.push(format!(
                "<< {core} >> <https://neurostrata.io/ns/certificateHash> \"{}\" .",
                certificate.certificate_sha256
            ));
        }

        Ok(MaterializationCertificate {
            inferred_triples: inferred,
            certificate,
            inference_graph,
            inferred_nquads,
            rdf_star_annotations,
            truncated,
            audit_work_budget_exhausted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_adapter_expands_and_executes_within_budget() {
        let idx = OntologyIndex::from_registry_metadata(&json!({
            "domain_registry": {
                "domains": [
                    {"slug": "auth", "aliases": ["authn"]},
                    {"slug": "tls", "parent": "auth", "aliases": ["ssl"]}
                ]
            }
        }));
        let adapter = ReasoningAdapter::new_with(ReasoningConfig::default());
        assert!(
            adapter
                .expand_domain(&idx, "auth")
                .contains(&"tls".to_string())
        );
        assert!(
            adapter
                .expand_identifiers(&idx, "ssl")
                .contains(&"tls".to_string())
        );
        assert!(!adapter.expand_relation(&idx, "GOVERNS").is_empty());
        let results = adapter.execute(&idx, "auth", "ssl", &["tls::src/tls.rs".to_string()]);
        assert!(results.iter().any(|r| r.id == "src/tls.rs"));
    }

    #[test]
    fn reasoning_adapter_hydrates_registered_payloads() {
        let idx = OntologyIndex::from_registry_metadata(&json!({
            "domain_registry": {
                "domains": [
                    {"slug": "auth", "aliases": ["authn"]},
                    {"slug": "tls", "parent": "auth", "aliases": ["ssl"]}
                ]
            }
        }));
        let mut payloads: HashMap<String, MemoryPayload> = HashMap::new();
        payloads.insert(
            "src/tls.rs".to_string(),
            MemoryPayload {
                content: "TLS terminates at src/tls.rs".to_string(),
                user_id: "agent:bosun".to_string(),
                memory_type: "rule".to_string(),
                agent_name: Some("bosun".to_string()),
                location: "src/tls.rs".to_string(),
                location_lines: "1-10".to_string(),
                metadata: json!({"domain": "tls"}),
            },
        );
        let adapter =
            ReasoningAdapter::new_with(ReasoningConfig::default()).with_payloads(payloads);

        let results = adapter.execute(&idx, "auth", "ssl", &["tls::src/tls.rs".to_string()]);
        let hit = results
            .iter()
            .find(|r| r.id == "src/tls.rs")
            .expect("governs closure result must be present");
        assert_eq!(hit.payload.content, "TLS terminates at src/tls.rs");
        assert_eq!(hit.payload.memory_type, "rule");
        assert_eq!(hit.payload.user_id, "agent:bosun");

        // Unregistered ids still fall back to the empty stub.
        let miss = results
            .iter()
            .find(|r| r.id != "src/tls.rs")
            .expect("expanded query result must be present");
        assert_eq!(miss.payload.content, "");
        assert_eq!(miss.payload.memory_type, "fact");
    }

    fn ex_tb(s: &str, p: &str, o: &str) -> oxrdf::Triple {
        oxrdf::Triple::new(iri(s), iri(p), named_term(o))
    }

    const EX_SCO: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
    const EX_INV: &str = "http://www.w3.org/2002/07/owl#inverseOf";
    const EX_CHAIN: &str = "http://www.w3.org/2002/07/owl#propertyChainAxiom";
    const EX_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
    const EX_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
    const EX_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
    const EX_TRP: &str = "http://www.w3.org/2002/07/owl#TransitiveProperty";
    const EX_DW: &str = "http://www.w3.org/2002/07/owl#disjointWith";

    fn all_inferred_are_certified(out: &MaterializationCertificate) {
        let certified: HashSet<&str> = out
            .certificate
            .steps
            .iter()
            .map(|s| s.conclusion.as_str())
            .collect();
        for t in &out.inferred_triples {
            assert!(
                certified.contains(nt_triple(t).as_str()),
                "inferred triple must carry a certified derivation"
            );
        }
        assert_eq!(
            out.certificate.steps.len(),
            out.inferred_triples.len(),
            "exactly one derivation step per inferred triple"
        );
    }

    #[test]
    fn materialize_owl2_rl_certifies_subclass_entailment() {
        let base = vec![
            ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B"),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");
        let want = "<http://ex.org/x> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://ex.org/B> .";
        let step = out
            .certificate
            .steps
            .iter()
            .find(|s| s.conclusion == want)
            .expect("cax-sco derivation must be present");
        assert_eq!(step.rule, Owl2RlRuleId::CaxSco);
        assert_eq!(step.premises.len(), 2);
        assert_eq!(out.certificate.base_triple_count, 2);
        assert_eq!(out.certificate.profile, ReasoningProfile::OwlRl);
        assert_eq!(out.certificate.certificate_sha256.len(), 64);
        all_inferred_are_certified(&out);
    }

    #[test]
    fn materialize_owl2_rl_transitive_property() {
        let base = vec![
            ex_tb("http://ex.org/p", RDF_TYPE, EX_TRP),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/y"),
            ex_tb("http://ex.org/y", "http://ex.org/p", "http://ex.org/z"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");
        let want = "<http://ex.org/x> <http://ex.org/p> <http://ex.org/z> .";
        let step = out
            .certificate
            .steps
            .iter()
            .find(|s| s.conclusion == want)
            .expect("prp-trp derivation must be present");
        assert_eq!(step.rule, Owl2RlRuleId::PrpTrp);
        assert_eq!(step.premises.len(), 3);
        all_inferred_are_certified(&out);
    }

    #[test]
    fn materialize_owl2_rl_inverse_property() {
        let base = vec![
            ex_tb("http://ex.org/p", EX_INV, "http://ex.org/q"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/y"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");
        let want = "<http://ex.org/y> <http://ex.org/q> <http://ex.org/x> .";
        let step = out
            .certificate
            .steps
            .iter()
            .find(|s| s.conclusion == want)
            .expect("prp-inv derivation must be present");
        assert_eq!(step.rule, Owl2RlRuleId::PrpInv);
        all_inferred_are_certified(&out);
    }

    #[test]
    fn materialize_owl2_rl_property_chain() {
        let base = vec![
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/l1"),
            ex_tb("http://ex.org/l1", EX_FIRST, "http://ex.org/p1"),
            ex_tb("http://ex.org/l1", EX_REST, "http://ex.org/l2"),
            ex_tb("http://ex.org/l2", EX_FIRST, "http://ex.org/p2"),
            ex_tb("http://ex.org/l2", EX_REST, EX_NIL),
            ex_tb("http://ex.org/s", "http://ex.org/p1", "http://ex.org/m"),
            ex_tb("http://ex.org/m", "http://ex.org/p2", "http://ex.org/o"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");
        let want = "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .";
        let step = out
            .certificate
            .steps
            .iter()
            .find(|s| s.conclusion == want)
            .expect("prp-spo2 derivation must be present");
        assert_eq!(step.rule, Owl2RlRuleId::PrpSpo2);
        assert!(step.premises.len() >= 3);
        all_inferred_are_certified(&out);
    }

    #[test]
    fn materialize_owl2_rl_property_chain_three_hop() {
        // p owl:propertyChainAxiom (p1 p2 p3) and s p1 m1, m1 p2 m2, m2 p3 o => s p o
        let base = vec![
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/l1"),
            ex_tb("http://ex.org/l1", EX_FIRST, "http://ex.org/p1"),
            ex_tb("http://ex.org/l1", EX_REST, "http://ex.org/l2"),
            ex_tb("http://ex.org/l2", EX_FIRST, "http://ex.org/p2"),
            ex_tb("http://ex.org/l2", EX_REST, "http://ex.org/l3"),
            ex_tb("http://ex.org/l3", EX_FIRST, "http://ex.org/p3"),
            ex_tb("http://ex.org/l3", EX_REST, EX_NIL),
            ex_tb("http://ex.org/s", "http://ex.org/p1", "http://ex.org/m1"),
            ex_tb("http://ex.org/m1", "http://ex.org/p2", "http://ex.org/m2"),
            ex_tb("http://ex.org/m2", "http://ex.org/p3", "http://ex.org/o"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");
        let want = "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .";
        let step = out
            .certificate
            .steps
            .iter()
            .find(|s| s.conclusion == want)
            .expect("prp-spo2 3-hop derivation must be present");
        assert_eq!(step.rule, Owl2RlRuleId::PrpSpo2);
        assert!(
            step.premises.len() >= 4,
            "3-hop chain should include axiom+list cells+3 member premises: {:?}",
            step.premises
        );
        all_inferred_are_certified(&out);
    }

    /// #746 F0422: reverse-ordered input yields same canonical emitted pair set.
    #[test]
    fn equality_closure_direction_invariant_is_canonical_under_reverse_edges() {
        let (a, b, c) = ("http://ex.org/a", "http://ex.org/b", "http://ex.org/c");
        let p = "http://ex.org/p";
        // Case 1: edges b->a, c->b
        let base1 = vec![
            ex_tb(b, OWL_SAME_AS, a),
            ex_tb(c, OWL_SAME_AS, b),
            ex_tb(a, p, "http://ex.org/v"),
        ];
        let graph1 = AuditGraph::new_with_base(base1.clone(), vec![]);
        let existing1: HashSet<oxrdf::Triple> = HashSet::new();
        let mut work = 0usize;
        let (out1, trunc1) =
            equality_closure_post_pass(&graph1, &existing1, 50_000, &REASONING_LIMITS, &mut work)
                .expect("closure");
        assert!(!trunc1);
        // Case 2: reverse-ordered edges a->b, b->c
        let base2 = vec![
            ex_tb(a, OWL_SAME_AS, b),
            ex_tb(b, OWL_SAME_AS, c),
            ex_tb(a, p, "http://ex.org/v"),
        ];
        let graph2 = AuditGraph::new_with_base(base2.clone(), vec![]);
        let existing2: HashSet<oxrdf::Triple> = HashSet::new();
        let mut work2 = 0usize;
        let (out2, trunc2) =
            equality_closure_post_pass(&graph2, &existing2, 50_000, &REASONING_LIMITS, &mut work2)
                .expect("closure");
        assert!(!trunc2);
        let norm = |v: &[oxrdf::Triple]| {
            let mut s: Vec<String> = v
                .iter()
                .filter(|t| t.predicate.as_str() == OWL_SAME_AS)
                .map(nt_triple)
                .collect();
            s.sort();
            s
        };
        // Emitted pairs are canonical (subject < object) and never include
        // the reverse of an emitted pair; existing reverse edges are not
        // re-emitted, while the missing canonical direction is.
        assert_eq!(
            norm(&out1),
            norm(&out2),
            "reverse-ordered edges must yield the same canonical emitted pair set"
        );
        assert_eq!(
            norm(&out1),
            vec![
                nt_triple(&ex_tb(a, OWL_SAME_AS, b)),
                nt_triple(&ex_tb(a, OWL_SAME_AS, c)),
                nt_triple(&ex_tb(b, OWL_SAME_AS, c)),
            ],
            "emitted sameAs pairs must be the exact canonical set"
        );
        // The union of existing and emitted is the same complete closure in
        // both orientations.
        let full = |existing: &HashSet<oxrdf::Triple>, out: &[oxrdf::Triple]| {
            let mut pairs: Vec<String> = existing
                .iter()
                .chain(out.iter())
                .filter(|t| t.predicate.as_str() == OWL_SAME_AS)
                .map(|t| {
                    let (oxrdf::NamedOrBlankNode::NamedNode(s), oxrdf::Term::NamedNode(o)) =
                        (&t.subject, &t.object)
                    else {
                        return nt_triple(t);
                    };
                    if s.as_str() < o.as_str() {
                        nt_triple(&ex_tb(s.as_str(), OWL_SAME_AS, o.as_str()))
                    } else {
                        nt_triple(&ex_tb(o.as_str(), OWL_SAME_AS, s.as_str()))
                    }
                })
                .collect();
            pairs.sort();
            pairs.dedup();
            pairs
        };
        assert_eq!(full(&existing1, &out1), full(&existing2, &out2));
        // no emitted pair has its reverse emitted
        for t in out1
            .iter()
            .chain(out2.iter())
            .filter(|t| t.predicate.as_str() == OWL_SAME_AS)
        {
            if let (oxrdf::Term::NamedNode(o), oxrdf::NamedOrBlankNode::NamedNode(s)) =
                (&t.object, &t.subject)
            {
                assert!(
                    s.as_str() < o.as_str(),
                    "emitted sameAs must use canonical orientation: {}",
                    nt_triple(t)
                );
                let rev = ex_tb(o.as_str(), OWL_SAME_AS, s.as_str());
                assert!(
                    !out1.contains(&rev) && !out2.contains(&rev),
                    "both directions emitted for {}",
                    nt_triple(t)
                );
            }
        }
    }

    #[test]
    fn prp_spo2_malformed_or_cyclic_list_does_not_panic_or_entail() {
        // Cyclic list: l1 rest points back to l1.
        let mut base = vec![
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/l1"),
            ex_tb("http://ex.org/l1", EX_FIRST, "http://ex.org/p1"),
            ex_tb("http://ex.org/l1", EX_REST, "http://ex.org/l1"),
            ex_tb("http://ex.org/s", "http://ex.org/p1", "http://ex.org/o"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("malformed cyclic chain list must not panic/fail certification");
        assert!(
            !out.inferred_triples.contains(&ex_tb(
                "http://ex.org/s",
                "http://ex.org/p",
                "http://ex.org/o"
            )),
            "cyclic property chain must not produce a false entailment"
        );

        // Unterminated list: missing rdf:rest for l2.
        base = vec![
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/l1"),
            ex_tb("http://ex.org/l1", EX_FIRST, "http://ex.org/p1"),
            ex_tb("http://ex.org/l1", EX_REST, "http://ex.org/l2"),
            ex_tb("http://ex.org/l2", EX_FIRST, "http://ex.org/p2"),
            // no rdf:rest for l2
            ex_tb("http://ex.org/s", "http://ex.org/p1", "http://ex.org/m"),
            ex_tb("http://ex.org/m", "http://ex.org/p2", "http://ex.org/o"),
        ];
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("unterminated chain list must not panic/fail certification");
        assert!(
            !out.inferred_triples.contains(&ex_tb(
                "http://ex.org/s",
                "http://ex.org/p",
                "http://ex.org/o"
            )),
            "unterminated property chain must not produce a false entailment"
        );
    }

    #[test]
    fn prp_spo2_backtracks_over_dead_end_intermediate_hop() {
        // 3-hop chain p1,p2,p3 => p. Hop 0 from :a has b1 (lexicographically
        // first) and b2. b1 is a dead end for p2->p3, b2 reaches :d via :c.
        let mut base = list_triples(
            "http://ex.org/L",
            &["http://ex.org/p1", "http://ex.org/p2", "http://ex.org/p3"],
        );
        base.push(ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/L_c0"));
        // dead-end first branch at hop 1
        base.push(ex_tb(
            "http://ex.org/a",
            "http://ex.org/p1",
            "http://ex.org/b1",
        ));
        // valid branch
        base.push(ex_tb(
            "http://ex.org/a",
            "http://ex.org/p1",
            "http://ex.org/b2",
        ));
        base.push(ex_tb(
            "http://ex.org/b2",
            "http://ex.org/p2",
            "http://ex.org/c",
        ));
        base.push(ex_tb(
            "http://ex.org/c",
            "http://ex.org/p3",
            "http://ex.org/d",
        ));

        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("dead-end branch must not block valid prp-spo2 certification");
        let conclusion = ex_tb("http://ex.org/a", "http://ex.org/p", "http://ex.org/d");
        assert!(
            out.inferred_triples.contains(&conclusion),
            "expected prp-spo2 conclusion to be inferred"
        );
        let step = out
            .certificate
            .steps
            .iter()
            .find(|s| s.rule == Owl2RlRuleId::PrpSpo2 && s.conclusion == nt_triple(&conclusion))
            .expect("expected certified prp-spo2 step");
        assert!(step.premises.iter().any(|p| p
            == &nt_triple(&ex_tb(
                "http://ex.org/a",
                "http://ex.org/p1",
                "http://ex.org/b2"
            ))));
        assert!(!step.premises.iter().any(|p| p
            == &nt_triple(&ex_tb(
                "http://ex.org/a",
                "http://ex.org/p1",
                "http://ex.org/b1"
            ))));
        all_inferred_are_certified(&out);
    }

    /// Drive both bounded post-passes over their limit. The upstream reasoner
    /// already emits the complete sameAs/equality closure, so an end-to-end
    /// budget window that truncates a post-pass does not exist; this is the
    /// reachable place to assert the truncation signal and in-budget prefix.
    fn assert_post_pass_limit_truncates() {
        let p = "http://ex.org/p";
        let x = "http://ex.org/x";
        let y = "http://ex.org/y";
        let z = "http://ex.org/z";
        let w = "http://ex.org/w";
        let sa_base = vec![
            ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY),
            ex_tb(x, p, y),
            ex_tb(x, p, z),
            ex_tb(x, p, w),
        ];
        let sa_graph = AuditGraph::new_with_base(sa_base.clone(), sa_base.clone());
        let sa_existing: HashSet<oxrdf::Triple> = sa_base.iter().cloned().collect();
        let mut work = 0usize;
        // Two unordered pairs need four triples; a budget of three fits one
        // whole pair, so the second pair is deferred rather than half-emitted.
        let (same_as, same_as_truncated) =
            same_as_post_pass(&sa_graph, &sa_existing, 3, &REASONING_LIMITS, &mut work)
                .expect("budgeted sameAs post-pass should truncate, not error");
        assert!(
            same_as_truncated,
            "sameAs post-pass must signal a budget hit, not silently overrun"
        );
        // #746 F0052: assert the exact kept prefix, not only flag+count.
        let expected_same_as = vec![ex_tb(y, OWL_SAME_AS, z), ex_tb(z, OWL_SAME_AS, y)];
        assert_eq!(
            same_as, expected_same_as,
            "sameAs post-pass must keep the exact pair-complete prefix"
        );

        let (a, b, c) = ("http://ex.org/a", "http://ex.org/b", "http://ex.org/c");
        let eq_triples = vec![
            ex_tb(a, OWL_SAME_AS, b),
            ex_tb(b, OWL_SAME_AS, c),
            ex_tb(a, "http://ex.org/label", "http://ex.org/v"),
        ];
        // Empty base set: every sameAs edge is a generated (non-base) edge, so
        // the equivalence class is active for the closure.
        let eq_graph = AuditGraph::new_with_base(eq_triples.clone(), vec![]);
        let eq_existing: HashSet<oxrdf::Triple> = eq_triples.iter().cloned().collect();
        let mut work = 0usize;
        let (equality, equality_truncated) =
            equality_closure_post_pass(&eq_graph, &eq_existing, 1, &REASONING_LIMITS, &mut work)
                .expect("budgeted equality post-pass should truncate, not error");
        assert!(
            equality_truncated,
            "equality post-pass must signal a budget hit, not silently overrun"
        );
        // #746 F0052: exact kept prefix.
        assert_eq!(
            equality,
            vec![ex_tb(a, OWL_SAME_AS, c)],
            "equality post-pass must keep the exact in-budget prefix"
        );
    }

    #[test]
    fn materialize_owl2_rl_truncated_post_pass_is_explicit() {
        // prp-fp: functional property forces a owl:sameAs b; both directions emitted.
        let base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/a"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/b"),
        ];
        let adapter = ReasoningAdapter::new();
        let full = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("full materialization must certify");
        assert!(
            !full.truncated,
            "unbounded materialization must not be truncated"
        );
        assert!(
            !full.inferred_triples.is_empty(),
            "expected inferences to be present"
        );
        all_inferred_are_certified(&full);

        // No end-to-end budget window truncates a post-pass: the upstream
        // reasoner already emits the whole sameAs/equality closure, so any
        // smaller budget fails closed in the main phase. Assert the truncation
        // signal where it is reachable instead of silently passing.
        assert_post_pass_limit_truncates();
    }

    #[test]
    fn materialize_owl2_rl_disjoint_violation_reported() {
        let base = vec![
            ex_tb("http://ex.org/C1", EX_DW, "http://ex.org/C2"),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/C1"),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/C2"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("disjoint classes are an inconsistency report, not a rejection");
        assert_eq!(out.certificate.disjointness_violations.len(), 1);
        let v = &out.certificate.disjointness_violations[0];
        assert_eq!(v.rule, Owl2RlRuleId::CaxDwViolation);
        assert_eq!(v.premises.len(), 3);
        all_inferred_are_certified(&out);
    }

    #[test]
    fn materialize_owl2_rl_enforces_inferred_limit() {
        let base = vec![
            ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B"),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
        ];
        let adapter = ReasoningAdapter::new();
        // #718/#746: over-budget main phase returns a deterministic proof-closed
        // truncated prefix (fail-closed) so callers bail on truncated flag.
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 0, ReasoningProfile::OwlRl)
            .expect("over-budget main phase must truncate (fail-closed), not error");
        assert!(out.truncated, "cap exceeded must mark closure truncated");
        assert!(
            out.inferred_triples.is_empty(),
            "cap 0 must yield empty certified prefix"
        );
        all_inferred_are_certified(&out);
    }

    #[test]
    fn materialize_owl2_rl_digest_is_deterministic() {
        let base = vec![
            ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B"),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
        ];
        let adapter = ReasoningAdapter::new();
        let run = || {
            adapter
                .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
                .expect("materialization must certify")
                .certificate
                .certificate_sha256
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn materialize_owl2_rl_profile_is_recorded() {
        let base = vec![ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A")];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::Rdfs)
            .expect("materialization must certify");
        assert_eq!(out.certificate.profile, ReasoningProfile::Rdfs);
        assert_eq!(out.certificate.profile.as_str(), "rdfs");
        let summary = out.materialization_summary();
        assert!(
            summary.contains("profile_restricts_closure=true"),
            "materialization summary missing profile restriction marker"
        );
        assert!(
            summary.contains("materialization=rdfs"),
            "materialization summary missing rdfs marker"
        );
    }

    #[test]
    fn materialize_owl2_rl_rejects_oversized_base_before_reasoning() {
        let one = ex_tb("http://ex.org/s", "http://ex.org/p", "http://ex.org/o");
        let base = vec![one; MAX_BASE_TRIPLES + 1];
        let adapter = ReasoningAdapter::new();
        let err = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect_err("base above MAX_BASE_TRIPLES must fail closed immediately");
        assert!(
            err.to_string().contains("exceeds maximum"),
            "unexpected error"
        );
    }

    #[test]
    fn materialize_owl2_rl_rejects_functional_cross_product_before_reasoning() {
        // prp-fp emits sameAs for every ordered value pair on one subject
        // (reflexive pairs included, so n^2). A 5,000-value group would
        // allocate 25,000,000 triples inside reason_full() before the inferred
        // cap was consulted. The pre-flight guard fails during insertion at
        // the 224th value (224^2 = 50,176 > 50,000).
        let mut base = vec![ex_tb(
            "http://ex.org/p",
            RDF_TYPE,
            "http://www.w3.org/2002/07/owl#FunctionalProperty",
        )];
        for i in 0..5_000usize {
            let value = format!("http://ex.org/v{i}");
            base.push(ex_tb("http://ex.org/x", "http://ex.org/p", &value));
        }
        let adapter = ReasoningAdapter::new();
        let err = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect_err("oversized functional group must fail closed before reason_full()");
        assert_eq!(
            err.to_string(),
            "inferred triple count 50001 exceeds max_inferred_triples 50000"
        );
    }

    #[test]
    fn preflight_functional_cross_product_accumulates_across_groups() {
        // Three groups of five values produce 25 directed pairs each. The
        // first group fills a cap of 25; the second group's first value raises
        // the accumulated count to 26 and the guard fails during insertion.
        let mut base = Vec::new();
        for p in 0..3 {
            let prop = format!("http://ex.org/p{p}");
            base.push(ex_tb(
                &prop,
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ));
            for i in 0..5 {
                let value = format!("http://ex.org/v{p}_{i}");
                base.push(ex_tb("http://ex.org/x", &prop, &value));
            }
        }
        let err = preflight_functional_cross_product(&base, 25)
            .expect_err("cross products must accumulate across groups");
        assert_eq!(
            err.to_string(),
            "inferred triple count 26 exceeds max_inferred_triples 25"
        );
    }

    #[test]
    fn preflight_counts_subproperty_values_under_the_functional_property() {
        // prp-spo1 derives `x q a` and `x q b` from `p rdfs:subPropertyOf q`
        // before prp-fp joins on q, so the group has two values, not zero.
        let mut base = vec![
            ex_tb(
                "http://ex.org/q",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/p", RDFS_SUBPROP_OF, "http://ex.org/q"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/a"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/b"),
        ];
        let err = preflight_functional_cross_product(&base, 2)
            .expect_err("sub-property values join the functional group");
        assert_eq!(
            err.to_string(),
            "inferred triple count 3 exceeds max_inferred_triples 2"
        );
        // Equivalent-property edges contribute the same way.
        base.remove(1);
        base.push(ex_tb("http://ex.org/p", OWL_EQUIV_PROP, "http://ex.org/q"));
        assert!(preflight_functional_cross_product(&base, 2).is_err());
    }

    #[test]
    fn preflight_counts_subclass_functional_typing() {
        // A property typed by a subclass of owl:FunctionalProperty is functional.
        let base = vec![
            ex_tb(
                "http://ex.org/MyFunc",
                RDFS_SUBCLASS_OF,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/p", RDF_TYPE, "http://ex.org/MyFunc"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/a"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/b"),
        ];
        let err = preflight_functional_cross_product(&base, 2)
            .expect_err("subclass-functional typing must be counted");
        assert_eq!(
            err.to_string(),
            "inferred triple count 3 exceeds max_inferred_triples 2"
        );
    }

    #[test]
    fn preflight_accounts_for_chain_head_functional_property() {
        // A functional property that is also a propertyChainAxiom head can
        // produce reasoner-derived groups not visible in the base scan.
        // Chain: p = [q, r], p is functional.
        // q(x,m1), q(x,m2), r(m1,a), r(m2,b) => derived p(x,a), p(x,b):
        // 2 values for one subject => 4 ordered sameAs pairs, exceeding cap 2.
        let base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb(
                "http://ex.org/p",
                "http://www.w3.org/2002/07/owl#propertyChainAxiom",
                "http://ex.org/list1",
            ),
            ex_tb(
                "http://ex.org/list1",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#first",
                "http://ex.org/q",
            ),
            ex_tb(
                "http://ex.org/list1",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest",
                "http://ex.org/list2",
            ),
            ex_tb(
                "http://ex.org/list2",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#first",
                "http://ex.org/r",
            ),
            ex_tb(
                "http://ex.org/list2",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil",
            ),
            ex_tb("http://ex.org/x", "http://ex.org/q", "http://ex.org/m1"),
            ex_tb("http://ex.org/x", "http://ex.org/q", "http://ex.org/m2"),
            ex_tb("http://ex.org/m1", "http://ex.org/r", "http://ex.org/a"),
            ex_tb("http://ex.org/m2", "http://ex.org/r", "http://ex.org/b"),
        ];
        let err = preflight_functional_cross_product(&base, 2)
            .expect_err("chain-derived functional values must be accounted for");
        assert!(matches!(
            err,
            ReasoningMaterializeError::InferredLimitExceeded { .. }
        ));
        // Without the chain axiom, q/r do not entail p and must not trip p's cap.
        let mut no_chain = base.clone();
        no_chain
            .retain(|t| t.predicate.as_str() != "http://www.w3.org/2002/07/owl#propertyChainAxiom");
        assert!(preflight_functional_cross_product(&no_chain, 2).is_ok());
    }

    #[test]
    fn preflight_accounts_for_chain_fan_in_derived_group() {
        // p is functional, chain p = [q, r].
        // x has q to 30 intermediates; each intermediate has r to 30 distinct leaves.
        // Derived p(x, leaf_*) gives 900 values => 810000 ordered pairs, exceeding
        // the 50,000 cap. Per-triple (non-aggregated) accounting would spread values
        // across 31 subject groups (27,900 pairs) and wrongly pass.
        let cap = 50_000usize;
        let intermediates = 30usize;
        let leaves = 30usize;
        let mut base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb(
                "http://ex.org/p",
                "http://www.w3.org/2002/07/owl#propertyChainAxiom",
                "http://ex.org/list1",
            ),
            ex_tb(
                "http://ex.org/list1",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#first",
                "http://ex.org/q",
            ),
            ex_tb(
                "http://ex.org/list1",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest",
                "http://ex.org/list2",
            ),
            ex_tb(
                "http://ex.org/list2",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#first",
                "http://ex.org/r",
            ),
            ex_tb(
                "http://ex.org/list2",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil",
            ),
        ];
        for i in 0..intermediates {
            let mid = format!("http://ex.org/m{i}");
            base.push(ex_tb("http://ex.org/x", "http://ex.org/q", &mid));
            for j in 0..leaves {
                base.push(ex_tb(
                    &mid,
                    "http://ex.org/r",
                    &format!("http://ex.org/l{i}_{j}"),
                ));
            }
        }
        let err = preflight_functional_cross_product(&base, cap)
            .expect_err("fan-in chain-derived group must exceed cap");
        assert!(matches!(
            err,
            ReasoningMaterializeError::InferredLimitExceeded { max, .. } if max == cap
        ));
        // Removing the chain axiom removes the derived fan-in group.
        let mut no_chain = base.clone();
        no_chain
            .retain(|t| t.predicate.as_str() != "http://www.w3.org/2002/07/owl#propertyChainAxiom");
        assert!(preflight_functional_cross_product(&no_chain, cap).is_ok());
    }

    #[test]
    fn preflight_refuses_ambiguous_chain_list_for_functional_target() {
        // p is functional, chain p = [q]. A list cell with two different
        // rdf:first values cannot be interpreted soundly: silently taking the
        // first would under-count the derived p values.
        let base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/list1"),
            ex_tb("http://ex.org/list1", EX_FIRST, "http://ex.org/q"),
            ex_tb("http://ex.org/list1", EX_FIRST, "http://ex.org/r"),
            ex_tb("http://ex.org/list1", EX_REST, EX_NIL),
            ex_tb("http://ex.org/x", "http://ex.org/q", "http://ex.org/a"),
            ex_tb("http://ex.org/x", "http://ex.org/r", "http://ex.org/b"),
        ];
        match preflight_functional_cross_product(&base, 50_000) {
            Err(ReasoningMaterializeError::UnboundedChain { chain, reason }) => {
                assert_eq!(chain, "http://ex.org/p");
                assert!(reason.contains("ambiguous"), "reason: {reason}");
            }
            other => panic!("expected UnboundedChain, got {other:?}"),
        }

        // Identical duplicate rdf:first/rdf:rest triples collapse and stay
        // interpretable: the chain is [q] and the group has two values.
        let mut duplicated = base.clone();
        duplicated.retain(|t| nt_term(&t.object) != "<http://ex.org/r>");
        duplicated.push(ex_tb("http://ex.org/list1", EX_FIRST, "http://ex.org/q"));
        duplicated.push(ex_tb("http://ex.org/list1", EX_REST, EX_NIL));
        duplicated.push(ex_tb(
            "http://ex.org/x",
            "http://ex.org/q",
            "http://ex.org/c",
        ));
        let err = preflight_functional_cross_product(&duplicated, 2)
            .expect_err("duplicate identical list triples must still count the group");
        assert_eq!(
            err.to_string(),
            "inferred triple count 3 exceeds max_inferred_triples 2"
        );
    }

    #[test]
    fn preflight_refuses_nested_chain_supplying_outer_chain_step() {
        // p is functional, outer chain p = [q, r]; inner chain q = [a, b].
        // The 900 q ends come from the inner chain's fixpoint, not from base q
        // triples, so composing the outer chain over base triples alone would
        // see zero ends. 900 outer values would be 810,000 ordered pairs,
        // far above the cap; the preflight must refuse instead of under-count.
        let mut base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/outer1"),
            ex_tb("http://ex.org/outer1", EX_FIRST, "http://ex.org/q"),
            ex_tb("http://ex.org/outer1", EX_REST, "http://ex.org/outer2"),
            ex_tb("http://ex.org/outer2", EX_FIRST, "http://ex.org/r"),
            ex_tb("http://ex.org/outer2", EX_REST, EX_NIL),
            ex_tb("http://ex.org/q", EX_CHAIN, "http://ex.org/inner1"),
            ex_tb("http://ex.org/inner1", EX_FIRST, "http://ex.org/a"),
            ex_tb("http://ex.org/inner1", EX_REST, "http://ex.org/inner2"),
            ex_tb("http://ex.org/inner2", EX_FIRST, "http://ex.org/b"),
            ex_tb("http://ex.org/inner2", EX_REST, EX_NIL),
        ];
        for i in 0..30 {
            let mid = format!("http://ex.org/m{i}");
            base.push(ex_tb("http://ex.org/x", "http://ex.org/a", &mid));
            for j in 0..30 {
                let leaf = format!("http://ex.org/l{i}_{j}");
                base.push(ex_tb(&mid, "http://ex.org/b", &leaf));
                base.push(ex_tb(&leaf, "http://ex.org/r", &leaf));
            }
        }
        match preflight_functional_cross_product(&base, 50_000) {
            Err(ReasoningMaterializeError::UnboundedChain { chain, reason }) => {
                assert_eq!(chain, "http://ex.org/p");
                assert!(
                    reason.contains("another property chain"),
                    "reason: {reason}"
                );
            }
            other => panic!("expected UnboundedChain, got {other:?}"),
        }
    }

    #[test]
    fn preflight_refuses_self_recursive_chain() {
        // p is functional and chain p = [p, r]: the p step is itself derived
        // by the chain's fixpoint, so base p triples do not bound the join.
        let base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/list1"),
            ex_tb("http://ex.org/list1", EX_FIRST, "http://ex.org/p"),
            ex_tb("http://ex.org/list1", EX_REST, "http://ex.org/list2"),
            ex_tb("http://ex.org/list2", EX_FIRST, "http://ex.org/r"),
            ex_tb("http://ex.org/list2", EX_REST, EX_NIL),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/m"),
            ex_tb("http://ex.org/m", "http://ex.org/r", "http://ex.org/a"),
            ex_tb("http://ex.org/a", "http://ex.org/r", "http://ex.org/b"),
        ];
        match preflight_functional_cross_product(&base, 50_000) {
            Err(ReasoningMaterializeError::UnboundedChain { chain, reason }) => {
                assert_eq!(chain, "http://ex.org/p");
                assert!(
                    reason.contains("another property chain"),
                    "reason: {reason}"
                );
            }
            other => panic!("expected UnboundedChain, got {other:?}"),
        }
    }

    #[test]
    fn preflight_charges_chain_frontier_globally_across_starts() {
        // p is functional, chain p = [q, r, s]. Two starts each reach 40
        // intermediates (80 first-step entries) and then 80 distinct leaves
        // (160 second-step entries). Each start stays under the per-start cap
        // and the final group has one value per start, so a per-start-only
        // bound accepts; the global frontier bound refuses at 160 > 100.
        let cap = 100usize;
        let mut base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/p", EX_CHAIN, "http://ex.org/list1"),
            ex_tb("http://ex.org/list1", EX_FIRST, "http://ex.org/q"),
            ex_tb("http://ex.org/list1", EX_REST, "http://ex.org/list2"),
            ex_tb("http://ex.org/list2", EX_FIRST, "http://ex.org/r"),
            ex_tb("http://ex.org/list2", EX_REST, "http://ex.org/list3"),
            ex_tb("http://ex.org/list3", EX_FIRST, "http://ex.org/s"),
            ex_tb("http://ex.org/list3", EX_REST, EX_NIL),
        ];
        for start in 0..2 {
            let s = format!("http://ex.org/s{start}");
            let end = format!("http://ex.org/end{start}");
            for i in 0..40 {
                let mid = format!("http://ex.org/m{start}_{i}");
                base.push(ex_tb(&s, "http://ex.org/q", &mid));
                for j in 0..2 {
                    let leaf = format!("http://ex.org/l{start}_{i}_{j}");
                    base.push(ex_tb(&mid, "http://ex.org/r", &leaf));
                    base.push(ex_tb(&leaf, "http://ex.org/s", &end));
                }
            }
        }
        match preflight_functional_cross_product(&base, cap) {
            Err(ReasoningMaterializeError::InferredLimitExceeded { max, actual }) => {
                assert_eq!(max, cap);
                assert!(actual > cap, "actual: {actual}");
            }
            other => panic!("expected InferredLimitExceeded, got {other:?}"),
        }
    }

    #[test]
    fn preflight_counts_inverse_functional_groups() {
        // prp-ifp joins on (property, value): two subjects sharing one value
        // produce a 2^2 group.
        let base = vec![
            ex_tb(
                "http://ex.org/p",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#InverseFunctionalProperty",
            ),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/y"),
            ex_tb("http://ex.org/z", "http://ex.org/p", "http://ex.org/y"),
        ];
        let err = preflight_functional_cross_product(&base, 2)
            .expect_err("inverse-functional group must be counted");
        assert_eq!(
            err.to_string(),
            "inferred triple count 3 exceeds max_inferred_triples 2"
        );
    }

    #[test]
    fn preflight_accepts_exactly_at_the_cap() {
        let mut base = vec![ex_tb(
            "http://ex.org/p",
            RDF_TYPE,
            "http://www.w3.org/2002/07/owl#FunctionalProperty",
        )];
        for i in 0..3usize {
            base.push(ex_tb(
                "http://ex.org/x",
                "http://ex.org/p",
                &format!("http://ex.org/v{i}"),
            ));
        }
        // 3^2 == 9: at the cap is accepted, one below is rejected.
        assert!(preflight_functional_cross_product(&base, 9).is_ok());
        assert!(preflight_functional_cross_product(&base, 8).is_err());
    }

    #[test]
    fn preflight_functional_multi_target_expansion_stops_at_budget() {
        // Each assertion on p joins every functional superproperty's group. The
        // guard must reject while groups grow, not allocate every target group
        // before checking the pair budget. Unique-pair dedup across groups
        // means the same subject/value pairs count once (#778 issue 5).
        let targets = 50usize;
        let values = 230usize;
        let mut base = vec![ex_tb(
            "http://ex.org/p",
            RDF_TYPE,
            "http://www.w3.org/2002/07/owl#FunctionalProperty",
        )];
        for t in 0..targets {
            let q = format!("http://ex.org/q{t}");
            base.push(ex_tb(
                &q,
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ));
            base.push(ex_tb("http://ex.org/p", RDFS_SUBPROP_OF, &q));
        }
        for i in 0..values {
            base.push(ex_tb(
                "http://ex.org/x",
                "http://ex.org/p",
                &format!("http://ex.org/v{i}"),
            ));
        }
        match preflight_functional_cross_product(&base, 50_000) {
            Err(ReasoningMaterializeError::InferredLimitExceeded { max, actual }) => {
                assert_eq!(max, 50_000);
                assert!(
                    actual <= max + 2 * values,
                    "budget must stop during insertion, got actual {actual}"
                );
            }
            other => panic!("expected InferredLimitExceeded, got {other:?}"),
        }
    }

    #[test]
    fn preflight_inverse_functional_multi_target_expansion_stops_at_budget() {
        // Inverse-functional superproperties expand one shared value across
        // every target group; the budget must stop insertion just the same.
        // (Count is deduped across groups per #778 issue 5.)
        let targets = 50usize;
        let subjects = 230usize;
        let mut base = vec![ex_tb(
            "http://ex.org/p",
            RDF_TYPE,
            "http://www.w3.org/2002/07/owl#InverseFunctionalProperty",
        )];
        for t in 0..targets {
            let q = format!("http://ex.org/q{t}");
            base.push(ex_tb(
                &q,
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#InverseFunctionalProperty",
            ));
            base.push(ex_tb("http://ex.org/p", RDFS_SUBPROP_OF, &q));
        }
        for i in 0..subjects {
            base.push(ex_tb(
                &format!("http://ex.org/s{i}"),
                "http://ex.org/p",
                "http://ex.org/shared",
            ));
        }
        match preflight_functional_cross_product(&base, 50_000) {
            Err(ReasoningMaterializeError::InferredLimitExceeded { max, actual }) => {
                assert_eq!(max, 50_000);
                assert!(
                    actual <= max + 2 * subjects,
                    "budget must stop during insertion, got actual {actual}"
                );
            }
            other => panic!("expected InferredLimitExceeded, got {other:?}"),
        }
    }

    #[test]
    fn preflight_functional_multi_target_group_growth_is_bounded() {
        // Many functional targets sharing the same subject/value assertions must not
        // grow per-group maps without bound when unique pair keys are deduped (S2/S6).
        let targets = 60usize;
        let values = 2usize;
        let mut base = vec![ex_tb(
            "http://ex.org/p",
            RDF_TYPE,
            "http://www.w3.org/2002/07/owl#FunctionalProperty",
        )];
        for t in 0..targets {
            let q = format!("http://ex.org/q{t}");
            base.push(ex_tb(
                &q,
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ));
            base.push(ex_tb("http://ex.org/p", RDFS_SUBPROP_OF, &q));
        }
        for i in 0..values {
            base.push(ex_tb(
                "http://ex.org/x",
                "http://ex.org/p",
                &format!("http://ex.org/v{i}"),
            ));
        }
        // Unique pairs are only 4, but group memberships are targets*values = 120.
        let err = preflight_functional_cross_product(&base, 50)
            .expect_err("group-map growth must be bounded independently of unique pairs");
        assert!(matches!(
            err,
            ReasoningMaterializeError::InferredLimitExceeded { max, .. } if max == 50
        ));
    }

    #[test]
    fn functional_pair_count_saturates() {
        assert_eq!(functional_pair_count(0), 0);
        assert_eq!(functional_pair_count(3), 9);
        // An overflowing group must still compare greater than any cap.
        assert_eq!(functional_pair_count(usize::MAX), usize::MAX);
    }

    #[test]
    fn preflight_counts_multi_hop_and_cyclic_subproperty_chains() {
        // p -> mid -> q (multi-hop) and a q <-> alt cycle: values asserted on p
        // must be counted under the functional target q.
        let mut base = vec![
            ex_tb(
                "http://ex.org/q",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/mid", RDFS_SUBPROP_OF, "http://ex.org/q"),
            ex_tb("http://ex.org/p", RDFS_SUBPROP_OF, "http://ex.org/mid"),
            // Cycle via equivalentProperty; must not loop and must still entail q.
            ex_tb("http://ex.org/q", OWL_EQUIV_PROP, "http://ex.org/alt"),
            ex_tb("http://ex.org/alt", OWL_EQUIV_PROP, "http://ex.org/q"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/a"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/b"),
        ];
        let err = preflight_functional_cross_product(&base, 2)
            .expect_err("multi-hop sub-property values must join the functional group");
        assert_eq!(
            err.to_string(),
            "inferred triple count 3 exceeds max_inferred_triples 2"
        );
        // The reverse equivalent edge also makes alt entail q; data asserted on
        // alt joins the same (q, x) group.
        base.push(ex_tb(
            "http://ex.org/x",
            "http://ex.org/alt",
            "http://ex.org/c",
        ));
        let err = preflight_functional_cross_product(&base, 8)
            .expect_err("equivalent/cyclic edge must contribute values");
        assert_eq!(
            err.to_string(),
            "inferred triple count 9 exceeds max_inferred_triples 8"
        );
    }

    #[test]
    fn preflight_rejects_large_closure_index_without_huge_fixture() {
        // Many functional targets share one sub-property chain. The base is
        // small (chain + declarations), but reverse reachability walks the
        // chain once per target, so closure entries grow as targets * depth.
        // The cap is tied to the existing pre-allocation contract
        // (MAX_BASE_TRIPLES); exceeding it must fail closed.
        let chain_depth: usize = 200;
        let targets: usize = 300;
        let mut base: Vec<oxrdf::Triple> = Vec::with_capacity(chain_depth + targets * 2);
        for i in 0..chain_depth {
            base.push(ex_tb(
                &format!("http://ex.org/p{i}"),
                RDFS_SUBPROP_OF,
                &format!("http://ex.org/p{}", i + 1),
            ));
        }
        let top = format!("http://ex.org/p{chain_depth}");
        for t in 0..targets {
            let q = format!("http://ex.org/f{t}");
            base.push(ex_tb(
                &q,
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ));
            base.push(ex_tb(&top, RDFS_SUBPROP_OF, &q));
        }
        assert!(
            base.len() < 1_000,
            "fixture must stay small (got {} triples)",
            base.len()
        );
        let err = preflight_functional_cross_product(&base, usize::MAX)
            .expect_err("closure index must fail closed at the pre-allocation cap");
        assert!(matches!(
            err,
            ReasoningMaterializeError::ClosureLimitExceeded {
                max: MAX_BASE_TRIPLES,
                ..
            }
        ));
    }

    #[test]
    fn preflight_counts_inverse_functional_multi_hop_subproperty() {
        let base = vec![
            ex_tb(
                "http://ex.org/q",
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#InverseFunctionalProperty",
            ),
            ex_tb("http://ex.org/mid", RDFS_SUBPROP_OF, "http://ex.org/q"),
            ex_tb("http://ex.org/p", RDFS_SUBPROP_OF, "http://ex.org/mid"),
            ex_tb("http://ex.org/a", "http://ex.org/p", "http://ex.org/shared"),
            ex_tb("http://ex.org/b", "http://ex.org/p", "http://ex.org/shared"),
        ];
        let err = preflight_functional_cross_product(&base, 2)
            .expect_err("inverse-functional multi-hop subproperty must be counted");
        assert_eq!(
            err.to_string(),
            "inferred triple count 3 exceeds max_inferred_triples 2"
        );
    }

    #[test]
    fn materialize_rdfs_rejects_functional_cross_product_before_reasoning() {
        // reason_full() materializes prp-fp pairs for every profile; the RDFS
        // filter only prunes the output afterwards. The guard must also run
        // for Rdfs or an RDFS request with the same input still OOMs.
        let mut base = vec![ex_tb(
            "http://ex.org/p",
            RDF_TYPE,
            "http://www.w3.org/2002/07/owl#FunctionalProperty",
        )];
        for i in 0..5_000usize {
            let value = format!("http://ex.org/v{i}");
            base.push(ex_tb("http://ex.org/x", "http://ex.org/p", &value));
        }
        let adapter = ReasoningAdapter::new();
        let err = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::Rdfs)
            .expect_err("RDFS profile must also reject before reason_full()");
        assert!(err.to_string().contains("inferred triple count"), "{err}");
    }

    #[test]
    fn topo_order_steps_orders_chain_with_conclusion_tie_break() {
        let base_nt: HashSet<String> = ["http://ex.org/base"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mk = |conclusion: &str, premises: &[&str]| DerivationStep {
            rule: Owl2RlRuleId::CaxSco,
            premises: premises.iter().map(|s| s.to_string()).collect(),
            conclusion: conclusion.to_string(),
        };
        // Deliberately shuffled. After `s1` is emitted, `s_a` and `s_b`
        // become ready together; the original greedy scan tie-breaks by
        // conclusion string, so `s_a` must precede `s_b`.
        let steps = vec![
            mk("s_b", &["s1"]),
            mk("s_a", &["s1"]),
            mk("s2", &["s_a", "s_b"]),
            mk("s1", &["http://ex.org/base"]),
        ];
        let ordered = topo_order_steps(steps, &base_nt).expect("chain must be orderable");
        let conclusions: Vec<&str> = ordered.iter().map(|s| s.conclusion.as_str()).collect();
        assert_eq!(conclusions, vec!["s1", "s_a", "s_b", "s2"]);
    }

    #[test]
    fn multi_step_materialization_chain_preserves_topological_order_and_certificate() {
        let p = "http://ex.org/p";
        let base = vec![
            ex_tb(p, RDF_TYPE, EX_TRP),
            ex_tb("http://ex.org/a", p, "http://ex.org/b"),
            ex_tb("http://ex.org/b", p, "http://ex.org/c"),
            ex_tb("http://ex.org/c", p, "http://ex.org/d"),
            ex_tb("http://ex.org/d", p, "http://ex.org/e"),
        ];
        let adapter = ReasoningAdapter::new();
        let out = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");

        let base_nt: HashSet<String> = base.iter().map(nt_triple).collect();
        let mut seen: HashSet<&str> = base_nt.iter().map(|s| s.as_str()).collect();
        for st in &out.certificate.steps {
            for premise in &st.premises {
                assert!(
                    seen.contains(premise.as_str()),
                    "premise must precede its consumer"
                );
            }
            seen.insert(st.conclusion.as_str());
        }
        verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base)
            .expect("topologically ordered certificate must verify");
    }

    // ---- independent-review remediation (C1-C4, I1-I10) ----

    #[test]
    fn audit_universe_is_last_and_specific_rule_wins() {
        // (A subClassOf owl:Thing), (x type A) entail (x type owl:Thing) via
        // cax-sco; the zero-premise universe axiom must not pre-empt it.
        let all = vec![
            ex_tb("http://ex.org/A", EX_SCO, OWL_THING),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
            ex_tb("http://ex.org/x", RDF_TYPE, OWL_THING),
        ];
        let g = AuditGraph::new(all);
        let t = &g.all[2];
        let st = audit_step(&g, t).expect("entailment must be auditable");
        assert_eq!(st.rule, Owl2RlRuleId::CaxSco);
    }

    #[test]
    fn universe_has_no_free_membership_for_object_only_node() {
        let g = AuditGraph::new(vec![ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B")]);
        // B occurs only as object: no universal T(B type owl:Thing) proof.
        let object_only = ex_tb("http://ex.org/B", RDF_TYPE, OWL_THING);
        assert!(audit_owl_universe(&g, &object_only).is_none());
        // A occurs as subject: universal membership is certified.
        let as_subject = ex_tb("http://ex.org/A", RDF_TYPE, OWL_THING);
        assert!(audit_owl_universe(&g, &as_subject).is_some());
    }

    #[test]
    fn walk_list_handles_more_than_16_cells_and_detects_cycles() {
        let mut all = Vec::new();
        let n = 20usize;
        for i in 0..n {
            let cell = format!("http://ex.org/l{i}");
            let next = if i + 1 == n {
                RDF_NIL.to_string()
            } else {
                format!("http://ex.org/l{}", i + 1)
            };
            all.push(ex_tb(&cell, EX_FIRST, &format!("http://ex.org/m{i}")));
            all.push(ex_tb(&cell, EX_REST, &next));
        }
        let g = AuditGraph::new(all);
        let (members, cells) =
            walk_list(&g, &named_term("http://ex.org/l0")).expect("20-cell list must be walked");
        assert_eq!(members.len(), n);
        assert_eq!(cells.len(), 2 * n);

        let cyclic = AuditGraph::new(vec![
            ex_tb("http://ex.org/c0", EX_FIRST, "http://ex.org/m0"),
            ex_tb("http://ex.org/c0", EX_REST, "http://ex.org/c0"),
        ]);
        assert!(walk_list(&cyclic, &named_term("http://ex.org/c0")).is_none());
    }

    #[test]
    fn rdfs12_container_axioms_are_certified() {
        let cm = "http://www.w3.org/1999/02/22-rdf-syntax-ns#_1";
        let base = vec![ex_tb("http://ex.org/x", cm, "http://ex.org/y")];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("container closure must certify");
        all_inferred_are_certified(&out);
        let property = out.inferred_triples.iter().any(|t| {
            nb_iri(&t.subject) == cm
                && t.predicate.as_str() == RDF_TYPE
                && t.object == named_term(RDF_PROPERTY)
        });
        assert!(property, "rdf:_n rdf:type rdf:Property must be inferred");
        assert!(
            out.certificate
                .steps
                .iter()
                .any(|st| st.rule == Owl2RlRuleId::RdfsContainer)
        );
    }

    #[test]
    fn cls_com_is_diagnostic_only_no_emitted_triples() {
        let base = vec![
            ex_tb(
                "http://ex.org/A",
                "http://www.w3.org/2002/07/owl#complementOf",
                "http://ex.org/B",
            ),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");
        let contradiction = ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/B");
        assert!(!out.inferred_triples.contains(&contradiction));
        assert!(out.certificate.disjointness_violations.is_empty());
    }

    #[test]
    fn named_graph_and_rdf_star_emitted_after_verification() {
        let base = vec![ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B")];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "team/alpha", 50_000, ReasoningProfile::OwlRl)
            .expect("materialization must certify");
        let graph = inference_graph_iri("team/alpha");
        assert_eq!(out.inference_graph, graph);
        assert_eq!(out.inferred_nquads.len(), out.inferred_triples.len());
        for q in &out.inferred_nquads {
            assert!(q.ends_with(&format!("<{graph}> .")));
        }
        assert_eq!(
            out.rdf_star_annotations.len(),
            out.certificate.steps.len() * 2
        );
        assert!(
            out.rdf_star_annotations
                .iter()
                .any(|a| a.contains("derivedByRule"))
        );
        assert!(
            out.rdf_star_annotations
                .iter()
                .any(|a| a.contains("certificateHash"))
        );
        assert!(
            out.rdf_star_annotations
                .iter()
                .any(|a| a.contains(&out.certificate.certificate_sha256))
        );
    }

    #[test]
    fn certificate_over_64_steps_is_fully_verified() {
        let p = "http://ex.org/p";
        let mut base = vec![ex_tb(p, RDF_TYPE, EX_TRP)];
        for i in 0..13 {
            base.push(ex_tb(
                &format!("http://ex.org/n{i}"),
                p,
                &format!("http://ex.org/n{}", i + 1),
            ));
        }
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("large closure must certify");
        assert!(out.certificate.steps.len() > 64);
        all_inferred_are_certified(&out);
    }

    #[test]
    fn rdfs_profile_rule_predicate_matches_constant() {
        // F0425: is_rdfs_profile_rule must stay in lockstep with RDFS_PROFILE_RULES.
        for rule in Owl2RlRuleId::ALL {
            assert_eq!(
                is_rdfs_profile_rule(&rule),
                RDFS_PROFILE_RULES.contains(&rule),
                "is_rdfs_profile_rule drift for {rule:?}"
            );
        }
        assert_eq!(RDFS_PROFILE_RULES.len(), 7, "RDFS profile size is pinned");
    }

    #[test]
    fn rdfs_profile_restricts_closure_and_summary_is_honest() {
        let p = "http://ex.org/q";
        let base = vec![
            ex_tb(p, RDF_TYPE, EX_TRP),
            ex_tb("http://ex.org/a", p, "http://ex.org/b"),
            ex_tb("http://ex.org/b", p, "http://ex.org/c"),
            ex_tb("http://ex.org/c", p, "http://ex.org/d"),
        ];
        let adapter = ReasoningAdapter::new();
        let rdfs = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::Rdfs)
            .expect("rdfs profile must certify its restricted closure");
        assert!(
            !rdfs
                .inferred_triples
                .contains(&ex_tb("http://ex.org/a", p, "http://ex.org/d")),
            "OWL-only transitive entailment must be pruned under RDFS"
        );
        assert!(
            !rdfs
                .certificate
                .steps
                .iter()
                .any(|s| s.rule == Owl2RlRuleId::PrpTrp),
            "no OWL-only rule steps survive under RDFS"
        );
        assert!(rdfs.certificate.disjointness_violations.is_empty());
        let summary = rdfs.materialization_summary();
        assert!(
            summary.contains("profile=rdfs"),
            "summary must include profile=rdfs"
        );
        assert!(
            summary.contains("materialization=rdfs"),
            "summary must include materialization=rdfs"
        );
        assert!(
            summary.contains("profile_restricts_closure=true"),
            "summary must include profile_restricts_closure=true"
        );
        all_inferred_are_certified(&rdfs);

        let owl = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("owl-rl must certify");
        assert!(
            owl.inferred_triples
                .contains(&ex_tb("http://ex.org/a", p, "http://ex.org/d"))
        );
        let summary = owl.materialization_summary();
        assert!(
            summary.contains("profile=owl-rl"),
            "summary must include profile=owl-rl"
        );
        assert!(
            summary.contains("materialization=owl-rl"),
            "summary must include materialization=owl-rl"
        );
        assert!(
            summary.contains("profile_restricts_closure=false"),
            "summary must include profile_restricts_closure=false"
        );
    }

    #[test]
    fn rdfs_profile_excludes_owl_only_entailments() {
        let p = "http://ex.org/p";
        let x = "http://ex.org/x";
        let y = "http://ex.org/y";
        let c = "http://ex.org/C";
        let base = vec![
            ex_tb(p, "http://www.w3.org/2000/01/rdf-schema#domain", c),
            ex_tb(x, p, y),
            ex_tb(p, RDF_TYPE, OWL_SYMMETRIC),
        ];
        let adapter = ReasoningAdapter::new();

        let owl = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("owl-rl must certify");
        assert!(
            owl.inferred_triples.contains(&ex_tb(y, p, x)),
            "OWL RL must materialize the symmetric entailment"
        );
        assert!(
            owl.certificate
                .steps
                .iter()
                .any(|s| s.rule == Owl2RlRuleId::PrpSymp)
        );

        let rdfs = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::Rdfs)
            .expect("rdfs profile must certify its restricted closure");
        assert!(
            rdfs.inferred_triples.contains(&ex_tb(x, RDF_TYPE, c)),
            "RDFS must keep the domain/type entailment"
        );
        assert!(
            !rdfs.inferred_triples.contains(&ex_tb(y, p, x)),
            "RDFS must prune the symmetric entailment"
        );
        assert!(
            !rdfs
                .certificate
                .steps
                .iter()
                .any(|s| s.rule == Owl2RlRuleId::PrpSymp),
            "no prp-symp step survives under RDFS"
        );
        all_inferred_are_certified(&rdfs);
    }

    #[test]
    fn prp_fp_generates_same_as_and_is_certified() {
        let p = "http://ex.org/p";
        let base = vec![
            ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY),
            ex_tb("http://ex.org/x", p, "http://ex.org/y1"),
            ex_tb("http://ex.org/x", p, "http://ex.org/y2"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("functional property materialization must certify");
        let want = ex_tb("http://ex.org/y1", OWL_SAME_AS, "http://ex.org/y2");
        assert!(
            out.inferred_triples.contains(&want),
            "prp-fp must entail owl:sameAs between the two values"
        );
        assert!(
            out.certificate
                .steps
                .iter()
                .any(|s| s.rule == Owl2RlRuleId::PrpFp && s.conclusion == nt_triple(&want))
        );
        all_inferred_are_certified(&out);
    }

    #[test]
    fn prp_ifp_generates_same_as_and_is_certified() {
        let p = "http://ex.org/p";
        let base = vec![
            ex_tb(p, RDF_TYPE, OWL_INVERSE_FUNCTIONAL_PROPERTY),
            ex_tb("http://ex.org/x1", p, "http://ex.org/y"),
            ex_tb("http://ex.org/x2", p, "http://ex.org/y"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("inverse-functional materialization must certify");
        let want = ex_tb("http://ex.org/x1", OWL_SAME_AS, "http://ex.org/x2");
        assert!(
            out.inferred_triples.contains(&want),
            "prp-ifp must entail owl:sameAs between the two subjects"
        );
        assert!(
            out.certificate
                .steps
                .iter()
                .any(|s| s.rule == Owl2RlRuleId::PrpIfp && s.conclusion == nt_triple(&want))
        );
        all_inferred_are_certified(&out);
    }

    #[test]
    fn functional_property_same_as_stops_at_max_inferred_triples_limit() {
        let p = "http://ex.org/p";
        let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
        for i in 0..20 {
            triples.push(ex_tb(
                "http://ex.org/x",
                p,
                &format!("http://ex.org/v{i:02}"),
            ));
        }
        // 20 values are 190 unordered pairs, i.e. 380 directed owl:sameAs
        // facts: far past the budget. The pass must stop while generating,
        // not collect every pair and reject afterwards.
        let base = triples.clone();
        let graph = AuditGraph::new_with_base(triples, base);
        let existing: HashSet<oxrdf::Triple> = HashSet::new();
        let mut work = 0usize;
        let (out, truncated) =
            same_as_post_pass(&graph, &existing, 10, &REASONING_LIMITS, &mut work)
                .expect("sameAs post-pass should truncate, not error");
        assert!(
            truncated,
            "sameAs pair generation must signal truncation at the inferred limit"
        );
        assert!(
            !out.is_empty(),
            "truncated sameAs pass must still emit an in-budget prefix"
        );
        assert!(
            out.len() <= 10,
            "sameAs pair generation must truncate at the inferred limit, got {}",
            out.len()
        );
        assert!(out.iter().all(|t| t.predicate.as_str() == OWL_SAME_AS));
    }

    #[test]
    fn functional_property_same_as_closes_over_eq_sym_and_eq_rep() {
        let p = "http://ex.org/p";
        let a = "http://ex.org/a";
        let b = "http://ex.org/b";
        let label = "http://ex.org/label";
        let alpha = || oxrdf::Term::Literal(oxrdf::Literal::new_simple_literal("Alpha"));
        let base = vec![
            ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY),
            ex_tb("http://ex.org/x", p, a),
            ex_tb("http://ex.org/x", p, b),
            oxrdf::Triple::new(iri(a), iri(label), alpha()),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("equality closure of prp-fp sameAs must certify");
        let a_same_b = ex_tb(a, OWL_SAME_AS, b);
        let b_same_a = ex_tb(b, OWL_SAME_AS, a);
        let b_label = oxrdf::Triple::new(iri(b), iri(label), alpha());
        assert!(
            out.inferred_triples.contains(&a_same_b),
            "prp-fp must entail owl:sameAs between the two values"
        );
        assert!(
            out.inferred_triples.contains(&b_same_a),
            "eq-sym must reverse the generated owl:sameAs"
        );
        assert!(
            out.inferred_triples.contains(&b_label),
            "eq-rep-s must substitute the equal subject"
        );
        assert!(
            out.certificate
                .steps
                .iter()
                .any(|s| s.rule == Owl2RlRuleId::EqRepS && s.conclusion == nt_triple(&b_label))
        );
        all_inferred_are_certified(&out);

        // Direct drive of the equality closure: the reverse equality is
        // already inferred upstream, so the closure must add the missing
        // forward direction and the subject-substitution consequence.
        let reverse = ex_tb(b, OWL_SAME_AS, a);
        let mut triples = base.clone();
        triples.push(reverse);
        let graph = AuditGraph::new_with_base(triples.clone(), base.clone());
        let existing: HashSet<oxrdf::Triple> = triples.iter().cloned().collect();
        let mut work = 0usize;
        let (closed, truncated) =
            equality_closure_post_pass(&graph, &existing, 50_000, &REASONING_LIMITS, &mut work)
                .expect("equality closure should not error at generous budget");
        assert!(
            !truncated,
            "bounded equality closure should not truncate at generous budget"
        );
        assert!(
            closed.contains(&a_same_b),
            "eq-sym must close the reverse owl:sameAs: {closed:?}"
        );
        assert!(
            closed.contains(&b_label),
            "eq-rep-s must substitute the equal subject: {closed:?}"
        );

        // Every generated equality consequence must be reconstructible by the
        // certificate audit, or the whole materialization would fail closed.
        let mut full = graph.all.clone();
        full.extend(closed.iter().cloned());
        let audit = AuditGraph::new_with_base(full, base);
        for t in &closed {
            assert!(
                audit_step(&audit, t).is_some(),
                "generated equality consequence must be certifiable: {}",
                nt_triple(t)
            );
        }
    }

    #[test]
    fn equality_closure_does_not_count_already_closed_pairs_against_class_cap() {
        // The class ends with 182 members: the first 181 are already fully
        // closed in `existing`, and the base chain plus one generated equality
        // edge join the 182nd. C(182, 2) = 16_471 exceeds the 16_384 per-class
        // pair cap, but only the 181 pairs to the 182nd member are new work,
        // so the closure must stay within the cap.
        let closed = 181usize;
        let iri = |i: usize| format!("http://ex.org/m{i:03}");

        let mut triples = Vec::new();
        // Base chain unions all 182 members (indices 0..=181).
        for i in 0..closed {
            triples.push(ex_tb(&iri(i), OWL_SAME_AS, &iri(i + 1)));
        }
        // Generated (non-base) edge joins the new member.
        triples.push(ex_tb(&iri(0), OWL_SAME_AS, &iri(closed)));
        let base = triples[..closed].to_vec();
        let graph = AuditGraph::new_with_base(triples, base);

        // Every pair among the closed members is already present, in both
        // directions, exactly as a completed reasoner fixpoint would leave it.
        let mut existing: HashSet<oxrdf::Triple> = HashSet::new();
        for i in 0..closed {
            for j in i + 1..closed {
                existing.insert(ex_tb(&iri(i), OWL_SAME_AS, &iri(j)));
                existing.insert(ex_tb(&iri(j), OWL_SAME_AS, &iri(i)));
            }
        }

        let mut work = 0usize;
        let (closed_out, truncated) =
            equality_closure_post_pass(&graph, &existing, 50_000, &REASONING_LIMITS, &mut work)
                .expect("only the new member's pairs are new work; the cap must not trip");
        assert!(
            !truncated,
            "only the new member's pairs are new work; the cap must not trip"
        );
        for i in 0..closed {
            assert!(
                closed_out.contains(&ex_tb(&iri(i), OWL_SAME_AS, &iri(closed))),
                "the new member must be joined to member {i}"
            );
        }
        assert!(
            closed_out.len() < 1_000,
            "only a small number of new facts are needed, got {}",
            closed_out.len()
        );
    }

    /// #849 P2: a class that hits `max_pairs_per_class` must be skipped for
    /// replacement consequences. Emitting eq-rep steps for equality pairs that
    /// were never emitted makes the reconstruction audit fail with
    /// `ProofUnavailable` instead of returning the certified truncated prefix.
    #[test]
    fn equality_pair_cap_skips_replacement_consequences_for_capped_class() {
        let p = "http://ex.org/p";
        let iri = |i: usize| format!("http://ex.org/m{i}");
        // A base chain unions four members; a generated (non-base) reverse edge
        // makes the class active, and three canonical pairs are still missing.
        let base = vec![
            ex_tb(&iri(0), OWL_SAME_AS, &iri(1)),
            ex_tb(&iri(1), OWL_SAME_AS, &iri(2)),
            ex_tb(&iri(2), OWL_SAME_AS, &iri(3)),
            ex_tb(&iri(0), p, "http://ex.org/value"),
        ];
        let mut triples = base.clone();
        triples.push(ex_tb(&iri(3), OWL_SAME_AS, &iri(0)));
        let graph = AuditGraph::new_with_base(triples.clone(), base.clone());
        let existing: HashSet<oxrdf::Triple> = triples.iter().cloned().collect();
        let policy = ReasoningLimits {
            max_pairs_per_class: 1,
            ..REASONING_LIMITS
        };
        let mut work = 0usize;
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 50_000, &policy, &mut work)
                .expect("a capped class is a truncation, not an error");
        assert!(truncated, "the pair cap must flag the result truncated");
        assert!(
            out.iter().all(|t| t.predicate.as_str() == OWL_SAME_AS),
            "no replacement consequence may escape for a capped class: {:?}",
            out.iter().map(nt_triple).collect::<Vec<_>>()
        );
        // The in-cap prefix stays certifiable by the same audit the
        // materializer runs over base ∪ inferred.
        let mut full = graph.all.clone();
        full.extend(out.iter().cloned());
        let audit = AuditGraph::new_with_base(full, base);
        for t in &out {
            assert!(
                audit_step(&audit, t).is_some(),
                "in-cap equality consequence must be certifiable: {}",
                nt_triple(t)
            );
        }
    }

    /// #746 F0010: pairs already closed in both directions are no work and
    /// must not consume the per-property pair cap.
    #[test]
    fn same_as_pair_cap_counts_only_pairs_that_add_new_triples() {
        let p = "http://ex.org/p";
        let x = "http://ex.org/x";
        let values = ["http://ex.org/v0", "http://ex.org/v1", "http://ex.org/v2"];
        let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
        for v in values {
            triples.push(ex_tb(x, p, v));
        }
        let base = triples.clone();
        let graph = AuditGraph::new_with_base(triples, base);
        let mut existing: HashSet<oxrdf::Triple> = graph.all.iter().cloned().collect();
        for i in 0..values.len() {
            for j in i + 1..values.len() {
                existing.insert(ex_tb(values[i], OWL_SAME_AS, values[j]));
                existing.insert(ex_tb(values[j], OWL_SAME_AS, values[i]));
            }
        }
        // Three pairs, all already present, against a cap of one.
        let policy = ReasoningLimits {
            max_pairs_per_property: 1,
            ..REASONING_LIMITS
        };
        let mut work = 0usize;
        let (out, truncated) = same_as_post_pass(&graph, &existing, 50_000, &policy, &mut work)
            .expect("closed pairs are no work");
        assert!(
            !truncated,
            "already-closed pairs must not count against the pair cap"
        );
        assert!(out.is_empty(), "no new sameAs triples expected: {out:?}");
    }

    /// #746 F0014/F0036: group and class size caps are boundaries: a group at
    /// the cap is processed, one member more is skipped and flagged.
    #[test]
    fn same_as_group_and_equality_class_size_caps_are_boundaries() {
        let p = "http://ex.org/p";
        let x = "http://ex.org/x";
        let group = |values: usize| {
            let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
            for i in 0..values {
                triples.push(ex_tb(x, p, &format!("http://ex.org/v{i}")));
            }
            let base = triples.clone();
            AuditGraph::new_with_base(triples, base)
        };
        let policy = ReasoningLimits {
            max_group_values: 2,
            ..REASONING_LIMITS
        };
        let existing = HashSet::new();
        let mut work = 0usize;
        let (out, truncated) = same_as_post_pass(&group(2), &existing, 50_000, &policy, &mut work)
            .expect("at the group cap is in budget");
        assert!(!truncated, "a group exactly at the cap must be processed");
        assert_eq!(out.len(), 2, "the cap-sized group emits its one pair");

        let (out, truncated) = same_as_post_pass(&group(3), &existing, 50_000, &policy, &mut work)
            .expect("over the group cap is a truncation, not an error");
        assert!(truncated, "a group over the cap must be flagged");
        assert!(out.is_empty(), "the oversized group is skipped: {out:?}");

        let class = |members: usize| {
            let mut triples = Vec::new();
            for i in 0..members - 1 {
                triples.push(ex_tb(
                    &format!("http://ex.org/m{i}"),
                    OWL_SAME_AS,
                    &format!("http://ex.org/m{}", i + 1),
                ));
            }
            AuditGraph::new_with_base(triples, vec![])
        };
        let policy = ReasoningLimits {
            max_class_size: 2,
            ..REASONING_LIMITS
        };
        let existing = HashSet::new();
        let (out, truncated) =
            equality_closure_post_pass(&class(2), &existing, 50_000, &policy, &mut work)
                .expect("at the class cap is in budget");
        assert!(!truncated, "a class exactly at the cap must be processed");
        assert_eq!(out.len(), 1, "the cap-sized class emits its one pair");

        let (out, truncated) =
            equality_closure_post_pass(&class(3), &existing, 50_000, &policy, &mut work)
                .expect("over the class cap is a truncation, not an error");
        assert!(truncated, "a class over the cap must be flagged");
        assert!(out.is_empty(), "the oversized class is skipped: {out:?}");
    }

    #[test]
    fn same_as_work_policy_default_boundaries_are_pinned() {
        // F0014: pin named policy defaults so boundary changes are explicit.
        assert_eq!(REASONING_LIMITS.max_work_ops, 250_000);
        assert_eq!(REASONING_LIMITS.max_group_values, 4_096);
        assert_eq!(REASONING_LIMITS.max_pairs_per_property, 65_536);
        assert_eq!(REASONING_LIMITS.max_class_size, 256);
        assert_eq!(REASONING_LIMITS.max_pairs_per_class, 16_384);
        assert_eq!(REASONING_LIMITS.max_audit_work_per_inferred, 256);
        assert_eq!(REASONING_LIMITS.min_audit_work, 4_096);
    }

    /// #746 F0037: one capped rule/group must not suppress independent derivations.
    #[test]
    fn same_as_capped_rule_does_not_suppress_independent_rule() {
        // FP group is oversized (cap 2, 3 values => truncated) but IFP derivation is independent.
        let fp = "http://ex.org/fp";
        let ifp = "http://ex.org/ifp";
        let base = vec![
            ex_tb(fp, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY),
            ex_tb("http://ex.org/s", fp, "http://ex.org/a"),
            ex_tb("http://ex.org/s", fp, "http://ex.org/b"),
            ex_tb("http://ex.org/s", fp, "http://ex.org/c"),
            ex_tb(ifp, RDF_TYPE, OWL_INVERSE_FUNCTIONAL_PROPERTY),
            ex_tb("http://ex.org/s1", ifp, "http://ex.org/o"),
            ex_tb("http://ex.org/s2", ifp, "http://ex.org/o"),
        ];
        let graph = AuditGraph::new_with_base(base.clone(), base.clone());
        let existing: HashSet<oxrdf::Triple> = base.iter().cloned().collect();
        let policy = ReasoningLimits {
            max_group_values: 2,
            ..REASONING_LIMITS
        };
        let mut work = 0usize;
        let (out, truncated) = same_as_post_pass(&graph, &existing, 50_000, &policy, &mut work)
            .expect("local cap truncates, does not error");
        assert!(truncated, "oversized fp group must truncate");
        assert!(
            out.iter().any(
                |t| t == &ex_tb("http://ex.org/s1", OWL_SAME_AS, "http://ex.org/s2")
                    || t == &ex_tb("http://ex.org/s2", OWL_SAME_AS, "http://ex.org/s1")
            ),
            "independent ifp derivation must still be emitted: {out:?}"
        );
    }

    /// #746 F0036: re-deriving an existing pair consumes no pair cap.
    #[test]
    fn same_as_existing_pair_does_not_consume_pair_cap() {
        let p = "http://ex.org/p";
        let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
        // group1 already closed
        triples.push(ex_tb("http://ex.org/s0", p, "http://ex.org/a"));
        triples.push(ex_tb("http://ex.org/s0", p, "http://ex.org/b"));
        triples.push(ex_tb("http://ex.org/a", OWL_SAME_AS, "http://ex.org/b"));
        triples.push(ex_tb("http://ex.org/b", OWL_SAME_AS, "http://ex.org/a"));
        // group2 needs new pair
        triples.push(ex_tb("http://ex.org/s1", p, "http://ex.org/c"));
        triples.push(ex_tb("http://ex.org/s1", p, "http://ex.org/d"));
        let graph = AuditGraph::new_with_base(triples.clone(), triples.clone());
        let existing: HashSet<oxrdf::Triple> = triples.iter().cloned().collect();
        let policy = ReasoningLimits {
            max_pairs_per_property: 1,
            ..REASONING_LIMITS
        };
        let mut work = 0usize;
        let (out, truncated) = same_as_post_pass(&graph, &existing, 50_000, &policy, &mut work)
            .expect("existing pair must not consume cap");
        assert!(!truncated, "existing pair should not consume cap: {out:?}");
        assert!(out.iter().any(
            |t| t == &ex_tb("http://ex.org/c", OWL_SAME_AS, "http://ex.org/d")
                || t == &ex_tb("http://ex.org/d", OWL_SAME_AS, "http://ex.org/c")
        ));
    }

    /// #746 F0010: the pair cap is per property across subject groups, not
    /// reset for every group.
    #[test]
    fn same_as_pair_cap_is_cumulative_per_property_across_groups() {
        let p = "http://ex.org/p";
        let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
        for (s, v1, v2) in [
            ("http://ex.org/s0", "http://ex.org/a", "http://ex.org/b"),
            ("http://ex.org/s1", "http://ex.org/c", "http://ex.org/d"),
        ] {
            triples.push(ex_tb(s, p, v1));
            triples.push(ex_tb(s, p, v2));
        }
        let base = triples.clone();
        let graph = AuditGraph::new_with_base(triples, base);
        let existing: HashSet<oxrdf::Triple> = graph.all.iter().cloned().collect();
        let policy = ReasoningLimits {
            max_pairs_per_property: 1,
            ..REASONING_LIMITS
        };
        let mut work = 0usize;
        let (out, truncated) = same_as_post_pass(&graph, &existing, 50_000, &policy, &mut work)
            .expect("second pair is a work-cap truncation, not an error");
        assert!(truncated, "the per-property cap must span subject groups");
        assert_eq!(out.len(), 2, "only the first group's pair fits: {out:?}");
    }

    /// #672 N-C1: the `eq-trans` span guard certifies a chain step only when
    /// the intermediate sorts strictly between its endpoints; out-of-span and
    /// literal intermediates are rejected.
    #[test]
    fn trans_intermediate_must_sort_between_endpoints() {
        let s = oxrdf::NamedOrBlankNode::NamedNode(iri("http://ex.org/a"));
        let o = named_term("http://ex.org/c");
        assert!(trans_intermediate_is_between(
            &s,
            &named_term("http://ex.org/b"),
            &o
        ));
        // Out of span on either side: the chain step is not certifiable.
        assert!(!trans_intermediate_is_between(
            &s,
            &named_term("http://ex.org/z"),
            &o
        ));
        assert!(!trans_intermediate_is_between(
            &s,
            &named_term("http://ex.org/a0"),
            &o
        ));
        // Literals are not named-or-blank nodes.
        assert!(!trans_intermediate_is_between(
            &s,
            &oxrdf::Term::Literal(oxrdf::Literal::new_simple_literal("b")),
            &o
        ));
    }

    /// #672 N-Q2: the `prp-ifp` branch stops generating `owl:sameAs` pairs at
    /// the inferred-triple budget and reports truncation instead of collecting
    /// every pair and rejecting afterwards.
    #[test]
    fn inverse_functional_property_same_as_stops_at_max_inferred_triples_limit() {
        // 20 subjects sharing one object are 190 unordered pairs, i.e. 380
        // directed owl:sameAs facts: far past the budget. The ifp branch must
        // stop while generating, not collect every pair and reject afterwards.
        let p = "http://ex.org/p";
        let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_INVERSE_FUNCTIONAL_PROPERTY)];
        for i in 0..20 {
            triples.push(ex_tb(
                &format!("http://ex.org/s{i:02}"),
                p,
                "http://ex.org/o",
            ));
        }
        let base = triples.clone();
        let graph = AuditGraph::new_with_base(triples, base);
        let existing: HashSet<oxrdf::Triple> = HashSet::new();
        let mut work = 0usize;
        let (out, truncated) =
            same_as_post_pass(&graph, &existing, 10, &REASONING_LIMITS, &mut work)
                .expect("ifp post-pass should truncate, not error");
        assert!(
            truncated,
            "ifp pair generation must signal truncation at the inferred limit"
        );
        assert!(
            !out.is_empty(),
            "truncated ifp pass must still emit an in-budget prefix"
        );
        assert!(
            out.len() <= 10,
            "ifp pair generation must truncate at the inferred limit, got {}",
            out.len()
        );
        assert!(out.iter().all(|t| t.predicate.as_str() == OWL_SAME_AS));
        // #746 F0429: exact work counter at the bounded inferred-triple limit.
        // fp type scan (1) + ifp type scan (1) + 20 ifp pred scans + dedup checks sum(0..20)=190
        // + 6 pair attempts (5 pairs * 2 triples = 10 fit budget; 6th exceeds remaining_budget=10) = 218.
        let expected_work = 1 + 1 + 20 + (0usize..20).sum::<usize>() + 6;
        assert_eq!(
            work, expected_work,
            "exact work counter at inferred-triple limit"
        );
    }

    /// #672 N-Q3: a 3-member equality class is transitively joined and
    /// `eq-rep-s` substitutes every equal subject in an existing triple.
    #[test]
    fn equality_closure_joins_transitive_members_and_replaces_subject() {
        let (a, b, c) = ("http://ex.org/a", "http://ex.org/b", "http://ex.org/c");
        let p = "http://ex.org/p";
        let base = vec![
            ex_tb(a, OWL_SAME_AS, b),
            ex_tb(b, OWL_SAME_AS, c),
            ex_tb(a, p, "http://ex.org/v"),
        ];
        let mut triples = base.clone();
        // A generated edge (not in base) activates the class for the post-pass.
        triples.push(ex_tb(c, OWL_SAME_AS, a));
        let graph = AuditGraph::new_with_base(triples.clone(), base);
        let existing: HashSet<oxrdf::Triple> = triples.iter().cloned().collect();
        let mut work = 0usize;
        let (closed, truncated) =
            equality_closure_post_pass(&graph, &existing, 50_000, &REASONING_LIMITS, &mut work)
                .expect("closure must not error at a generous budget");
        assert!(!truncated, "generous budget must not truncate");
        assert!(
            closed.contains(&ex_tb(a, OWL_SAME_AS, c)),
            "transitively joined pair must be materialized: {closed:?}"
        );
        for member in [b, c] {
            assert!(
                closed.contains(&ex_tb(member, p, "http://ex.org/v")),
                "eq-rep-s must substitute the equal subject {member}: {closed:?}"
            );
        }
    }

    #[test]
    fn verify_persisted_certificate_rejects_forged_rdfs_profile() {
        let p = "http://ex.org/p";
        let base = vec![
            ex_tb(p, RDF_TYPE, OWL_SYMMETRIC),
            ex_tb("http://ex.org/x", p, "http://ex.org/y"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("symmetric-property materialization must certify");
        assert!(
            out.certificate
                .steps
                .iter()
                .any(|s| s.rule == Owl2RlRuleId::PrpSymp),
            "fixture must contain an OWL-only step"
        );
        let mut forged = out.certificate.clone();
        forged.profile = ReasoningProfile::Rdfs;
        forged.disjointness_violations.clear();
        let material = canonical_certificate_material(
            forged.profile,
            &forged.steps,
            &forged.disjointness_violations,
            forged.truncated,
        );
        forged.certificate_sha256 = certificate_digest(&material);
        let err = verify_persisted_certificate(&forged, &out.inferred_triples, &base)
            .expect_err("a self-declared rdfs profile must not excuse OWL-only steps");
        assert!(
            format!("{err:?}").contains("non-RDFS"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn prp_irp_violation_detected() {
        let base = vec![
            ex_tb("http://ex.org/p", RDF_TYPE, OWL_IRREFLEXIVE_PROPERTY),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/x"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("irreflexive self-loop is an inconsistency report, not a rejection");
        assert!(
            out.certificate
                .disjointness_violations
                .iter()
                .any(|v| v.rule == Owl2RlRuleId::PrpIrp)
        );
    }

    #[test]
    fn prp_asyp_violation_detected() {
        let p = "http://ex.org/p";
        let base = vec![
            ex_tb(p, RDF_TYPE, OWL_ASYMMETRIC_PROPERTY),
            ex_tb("http://ex.org/x", p, "http://ex.org/y"),
            ex_tb("http://ex.org/y", p, "http://ex.org/x"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("asymmetric cycle is an inconsistency report, not a rejection");
        assert!(
            out.certificate
                .disjointness_violations
                .iter()
                .any(|v| v.rule == Owl2RlRuleId::PrpAsyp)
        );
    }

    #[test]
    fn prp_pdw_violation_detected() {
        let base = vec![
            ex_tb(
                "http://ex.org/p1",
                OWL_PROPERTY_DISJOINT_WITH,
                "http://ex.org/p2",
            ),
            ex_tb("http://ex.org/x", "http://ex.org/p1", "http://ex.org/y"),
            ex_tb("http://ex.org/x", "http://ex.org/p2", "http://ex.org/y"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("disjoint properties are an inconsistency report, not a rejection");
        assert!(
            out.certificate
                .disjointness_violations
                .iter()
                .any(|v| v.rule == Owl2RlRuleId::PrpPdw)
        );
    }

    #[test]
    fn cls_com_violation_detected() {
        let c1 = "http://ex.org/C1";
        let c2 = "http://ex.org/C2";
        let base = vec![
            ex_tb(c1, OWL_COMPLEMENT_OF, c2),
            ex_tb("http://ex.org/x", RDF_TYPE, c1),
            ex_tb("http://ex.org/x", RDF_TYPE, c2),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("complementary classes are an inconsistency report, not a rejection");
        assert!(
            out.certificate
                .disjointness_violations
                .iter()
                .any(|v| v.rule == Owl2RlRuleId::ClsCom)
        );
    }

    // ---- I2: independent persisted-certificate verification (RED-first) ----

    fn persisted_fixture() -> (
        ReasoningProfile,
        Vec<oxrdf::Triple>,
        MaterializationCertificate,
    ) {
        let profile = ReasoningProfile::OwlRl;
        let base = vec![
            ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B"),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, profile)
            .expect("valid certificate required for tamper fixtures");
        (profile, base, out)
    }

    #[test]
    fn verify_persisted_certificate_accepts_valid_certificate() {
        let (_profile, base, out) = persisted_fixture();
        verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base)
            .expect("valid persisted certificate must verify");
    }

    #[test]
    fn verify_persisted_certificate_rejects_tampered_step() {
        let (_profile, base, mut out) = persisted_fixture();
        out.certificate.steps[0].rule = Owl2RlRuleId::PrpDom;
        assert!(
            verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base).is_err()
        );
    }

    #[test]
    fn verify_persisted_certificate_rejects_tampered_digest() {
        let (_profile, base, mut out) = persisted_fixture();
        out.certificate.certificate_sha256 = "00".repeat(32);
        assert!(
            verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base).is_err()
        );
    }

    /// #849 P3: the truncation marker is part of the committed material.
    /// Setting it on a complete certificate and clearing it on a truncated one
    /// must both fail verification: a cleared flag would present an incomplete
    /// closure as complete.
    #[test]
    fn verify_persisted_certificate_rejects_tampered_truncated_flag() {
        let (_profile, base, mut out) = persisted_fixture();
        assert!(!out.certificate.truncated);
        out.certificate.truncated = true;
        assert!(
            verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base).is_err(),
            "setting the truncated flag must change the committed digest"
        );

        let base = vec![ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B")];
        let mut capped = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 0, ReasoningProfile::OwlRl)
            .expect("over-budget materialization returns a certified truncated prefix");
        assert!(capped.certificate.truncated);
        capped.certificate.truncated = false;
        assert!(
            verify_persisted_certificate(&capped.certificate, &capped.inferred_triples, &base)
                .is_err(),
            "clearing the truncated flag must fail verification"
        );
    }

    #[test]
    fn verify_persisted_certificate_rejects_missing_proof() {
        let (profile, base, mut out) = persisted_fixture();
        out.certificate.steps.pop();
        out.certificate.certificate_sha256 = certificate_digest(&canonical_certificate_material(
            profile,
            &out.certificate.steps,
            &out.certificate.disjointness_violations,
            out.certificate.truncated,
        ));
        assert!(
            verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base).is_err()
        );
    }

    #[test]
    fn verify_persisted_certificate_rejects_reordered_step() {
        // Transitive chain where a later step consumes an earlier inferred
        // conclusion; reversing the DAG must break premise availability.
        let profile = ReasoningProfile::OwlRl;
        let p = "http://ex.org/tp";
        let base = vec![
            ex_tb(p, RDF_TYPE, EX_TRP),
            ex_tb("http://ex.org/a", p, "http://ex.org/b"),
            ex_tb("http://ex.org/b", p, "http://ex.org/c"),
            ex_tb("http://ex.org/c", p, "http://ex.org/d"),
        ];
        let mut out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, profile)
            .expect("valid certificate required");
        assert!(out.certificate.steps.len() >= 3);
        out.certificate.steps.reverse();
        out.certificate.certificate_sha256 = certificate_digest(&canonical_certificate_material(
            profile,
            &out.certificate.steps,
            &out.certificate.disjointness_violations,
            out.certificate.truncated,
        ));
        assert!(
            verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base).is_err()
        );
    }

    #[test]
    fn verify_persisted_certificate_rejects_fabricated_conclusion_with_valid_digest() {
        // P1: an attacker swaps one step's conclusion for an arbitrary triple
        // and recomputes the UNKEYED SHA-256 over the canonical material. Rule
        // tag / premise count / availability / coverage / digest all still pass
        // on the current verifier, so only an independent re-derivation catches
        // it.
        let (profile, base, mut out) = persisted_fixture();
        let idx = out
            .certificate
            .steps
            .iter()
            .position(|s| s.rule == Owl2RlRuleId::CaxSco)
            .expect("fixture must contain a cax-sco step");
        let fake = ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/FAKE");
        let fake_nt = nt_triple(&fake);
        let old_nt = out.certificate.steps[idx].conclusion.clone();
        out.certificate.steps[idx].conclusion = fake_nt;
        let iidx = out
            .inferred_triples
            .iter()
            .position(|t| nt_triple(t) == old_nt)
            .expect("inferred triple for cax-sco step must exist");
        out.inferred_triples[iidx] = fake;
        out.certificate.certificate_sha256 = certificate_digest(&canonical_certificate_material(
            profile,
            &out.certificate.steps,
            &out.certificate.disjointness_violations,
            out.certificate.truncated,
        ));
        assert!(
            verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base).is_err(),
            "fabricated conclusion with a recomputed unkeyed digest must be rejected"
        );
    }

    #[test]
    fn verify_step_schema_shared_arms_accept_cross_rule_shapes() {
        // #694: shared arms intentionally accept cross-family shapes; this contract
        // pins that behavior so a refactor doesn't silently split them incorrectly.
        let mk = |rule, premises: Vec<String>, conclusion: String| DerivationStep {
            rule,
            premises,
            conclusion,
        };
        let eqp = nt_triple(&ex_tb(
            "http://ex.org/p1",
            OWL_EQUIV_PROP,
            "http://ex.org/p2",
        ));
        let sco = nt_triple(&ex_tb(
            "http://ex.org/a",
            RDFS_SUBCLASS_OF,
            "http://ex.org/b",
        ));
        let same = nt_triple(&ex_tb("http://ex.org/a", OWL_SAME_AS, "http://ex.org/b"));
        let type_c = nt_triple(&ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/c"));
        let spo = nt_triple(&ex_tb(
            "http://ex.org/p1",
            RDFS_SUBPROP_OF,
            "http://ex.org/p2",
        ));

        let sco2 = nt_triple(&ex_tb(
            "http://ex.org/a2",
            RDFS_SUBCLASS_OF,
            "http://ex.org/b2",
        ));
        let eqp2 = nt_triple(&ex_tb(
            "http://ex.org/p1b",
            OWL_EQUIV_PROP,
            "http://ex.org/p2b",
        ));
        let spo2 = nt_triple(&ex_tb(
            "http://ex.org/p1b",
            RDFS_SUBPROP_OF,
            "http://ex.org/p2b",
        ));
        let same2 = nt_triple(&ex_tb("http://ex.org/a2", OWL_SAME_AS, "http://ex.org/b2"));

        // PrpEqp/CaxSco/CaxEqc share one arm (cross-family premise accepted).
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::PrpEqp,
            vec![sco.clone(), sco2.clone()],
            sco.clone()
        )));
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::CaxSco,
            vec![eqp.clone(), eqp2.clone()],
            eqp.clone()
        )));
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::CaxEqc,
            vec![sco.clone(), sco2.clone()],
            sco.clone()
        )));

        // RdfsScoTrans/ScmSpo share one arm.
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::RdfsScoTrans,
            vec![spo.clone(), spo2.clone()],
            spo.clone()
        )));
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::ScmSpo,
            vec![sco.clone(), sco2.clone()],
            sco.clone()
        )));

        // EqSym/EqTrans share predicate arm.
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::EqSym,
            vec![same.clone()],
            same.clone()
        )));
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::EqTrans,
            vec![same.clone(), same2.clone()],
            same.clone()
        )));

        // EqRepS/P/O share has_pred(OWL_SAME_AS).
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::EqRepS,
            vec![same.clone(), type_c.clone()],
            type_c.clone()
        )));
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::EqRepP,
            vec![same.clone(), type_c.clone()],
            type_c.clone()
        )));
        assert!(verify_step_schema(&mk(
            Owl2RlRuleId::EqRepO,
            vec![same.clone(), type_c.clone()],
            type_c
        )));
    }

    #[test]
    fn verify_step_schema_rejects_mismatched_rule_shapes() {
        // #692/#718: every fixture must clear the minimum-premise gate, so the
        // rejection comes from the rule-arm shape check and not from arity.
        // Each case names the exact arm condition it violates.
        #[derive(Debug)]
        enum ArmBreak {
            /// Arm requires a premise with this predicate; none is present.
            MissingPremisePred(&'static str),
            /// Arm requires a premise with this object; none is present.
            MissingPremiseObject(&'static str),
            /// Arm requires the conclusion predicate; it differs.
            ConclusionPredNot(&'static str),
            /// Arm requires one of these conclusion predicates; none matches.
            ConclusionPredNotAny(&'static [&'static str]),
            /// Arm requires the conclusion object; it differs.
            ConclusionObjectNot(&'static str),
            /// Arm requires one of these conclusion objects; none matches.
            ConclusionObjectNotAny(&'static [&'static str]),
        }

        fn arm_break_holds(
            br: &ArmBreak,
            premises: &[oxrdf::Triple],
            conclusion: &oxrdf::Triple,
        ) -> bool {
            match br {
                ArmBreak::MissingPremisePred(p) => {
                    premises.iter().all(|t| t.predicate.as_str() != *p)
                }
                ArmBreak::MissingPremiseObject(o) => {
                    premises.iter().all(|t| t.object != named_term(o))
                }
                ArmBreak::ConclusionPredNot(p) => conclusion.predicate.as_str() != *p,
                ArmBreak::ConclusionPredNotAny(ps) => {
                    ps.iter().all(|p| conclusion.predicate.as_str() != *p)
                }
                ArmBreak::ConclusionObjectNot(o) => conclusion.object != named_term(o),
                ArmBreak::ConclusionObjectNotAny(os) => {
                    os.iter().all(|o| conclusion.object != named_term(o))
                }
            }
        }

        // #746 F0050: neuter the named arm condition and assert the fixture
        // flips to accepted, proving rejection came from that arm (not some
        // other schema condition).
        fn neuter_step(step: &DerivationStep, br: &ArmBreak) -> DerivationStep {
            let mut premises: Vec<oxrdf::Triple> = step
                .premises
                .iter()
                .map(|p| parse_nt_triple(p).expect("premise"))
                .collect();
            let mut conclusion = parse_nt_triple(&step.conclusion).expect("conclusion");
            match br {
                ArmBreak::MissingPremisePred(p) => {
                    // Replace a neutral fill premise (keeps other required
                    // premises intact) with one carrying the required predicate
                    // and bound to the conclusion subject for F0074 binding.
                    let fixed = oxrdf::Triple::new(
                        conclusion.subject.clone(),
                        iri(p),
                        named_term("http://ex.org/fixedo"),
                    );
                    if let Some(pos) = premises
                        .iter()
                        .position(|t| t.predicate.as_str() == "http://ex.org/fillp")
                    {
                        premises[pos] = fixed;
                    } else {
                        premises.push(fixed);
                    }
                }
                ArmBreak::MissingPremiseObject(o) => {
                    let pred = premises[0].predicate.clone();
                    let s = premises[0].subject.clone();
                    premises[0] = oxrdf::Triple::new(s, pred, named_term(o));
                }
                ArmBreak::ConclusionPredNot(p) => {
                    conclusion = oxrdf::Triple::new(
                        conclusion.subject.clone(),
                        iri(p),
                        conclusion.object.clone(),
                    );
                }
                ArmBreak::ConclusionPredNotAny(ps) => {
                    conclusion = oxrdf::Triple::new(
                        conclusion.subject.clone(),
                        iri(ps[0]),
                        conclusion.object.clone(),
                    );
                }
                ArmBreak::ConclusionObjectNot(o) => {
                    conclusion = oxrdf::Triple::new(
                        conclusion.subject.clone(),
                        conclusion.predicate.clone(),
                        named_term(o),
                    );
                }
                ArmBreak::ConclusionObjectNotAny(os) => {
                    conclusion = oxrdf::Triple::new(
                        conclusion.subject.clone(),
                        conclusion.predicate.clone(),
                        named_term(os[0]),
                    );
                }
            }
            // Ensure F0074 binding (subject/object): if conclusion shares no
            // subject/object term with premises, add a binding premise.
            let concl_terms = [nt_subject(&conclusion.subject), nt_term(&conclusion.object)];
            let mut premise_terms: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for pr in &premises {
                premise_terms.insert(nt_subject(&pr.subject));
                premise_terms.insert(nt_term(&pr.object));
            }
            if !concl_terms.iter().any(|t| premise_terms.contains(t)) {
                premises.push(oxrdf::Triple::new(
                    conclusion.subject.clone(),
                    iri("http://ex.org/bind"),
                    named_term("http://ex.org/bind"),
                ));
            }
            DerivationStep {
                rule: step.rule,
                premises: premises.iter().map(nt_triple).collect(),
                conclusion: nt_triple(&conclusion),
            }
        }

        let nt = |s: &str, p: &str, o: &str| nt_triple(&ex_tb(s, p, o));
        // Neutral premise: no rdf:type and no OWL/RDFS vocabulary predicate, so
        // it never satisfies an arm by accident. Distinct per call (F0054).
        let fill = {
            let n = std::cell::Cell::new(0u32);
            move || {
                let i = n.get();
                n.set(i + 1);
                nt(
                    &format!("http://ex.org/fill{i}"),
                    "http://ex.org/fillp",
                    &format!("http://ex.org/fillo{i}"),
                )
            }
        };
        let other = "http://ex.org/other";
        let concl = |p: &str| nt("http://ex.org/x", p, "http://ex.org/C");

        let cases: Vec<(Owl2RlRuleId, Vec<String>, String, ArmBreak)> = vec![
            // prp-dom / prp-rng: rdf:type conclusion, axiom premise absent.
            (
                Owl2RlRuleId::PrpDom,
                vec![fill(), fill()],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(RDFS_DOMAIN),
            ),
            (
                Owl2RlRuleId::PrpRng,
                vec![fill(), fill()],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(RDFS_RANGE),
            ),
            // prp-spo1: requires a subPropertyOf premise.
            (
                Owl2RlRuleId::PrpSpo1,
                vec![fill(), fill()],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremisePred(RDFS_SUBPROP_OF),
            ),
            // prp-trp: rdf:type premise present but the wrong property class.
            (
                Owl2RlRuleId::PrpTrp,
                vec![
                    nt("http://ex.org/p", RDF_TYPE, OWL_SYMMETRIC),
                    fill(),
                    fill(),
                ],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremiseObject(OWL_TRANSITIVE),
            ),
            // prp-symp: requires an rdf:type premise.
            (
                Owl2RlRuleId::PrpSymp,
                vec![fill(), fill()],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremisePred(RDF_TYPE),
            ),
            // prp-inv: requires an inverseOf premise.
            (
                Owl2RlRuleId::PrpInv,
                vec![fill(), fill()],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremisePred(OWL_INVERSE_OF),
            ),
            // prp-spo2: requires a propertyChainAxiom premise.
            (
                Owl2RlRuleId::PrpSpo2,
                vec![fill(), fill(), fill()],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremisePred(OWL_CHAIN_AXIOM),
            ),
            // prp-eqp / cax-sco / cax-eqc share one arm: the conclusion
            // predicate is absent and no equivalence/subclass premise helps.
            (
                Owl2RlRuleId::PrpEqp,
                vec![fill(), fill()],
                concl(other),
                ArmBreak::MissingPremisePred(other),
            ),
            (
                Owl2RlRuleId::CaxSco,
                vec![fill(), fill()],
                concl(other),
                ArmBreak::MissingPremisePred(other),
            ),
            (
                Owl2RlRuleId::CaxEqc,
                vec![fill(), fill()],
                concl(other),
                ArmBreak::MissingPremisePred(other),
            ),
            // cls-hv / cls-svf / cls-avf: onProperty present, the restriction
            // predicate the arm also requires is absent.
            (
                Owl2RlRuleId::ClsHv,
                vec![
                    nt("http://ex.org/r", OWL_ON_PROPERTY, "http://ex.org/p"),
                    fill(),
                    fill(),
                ],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(OWL_HAS_VALUE),
            ),
            (
                Owl2RlRuleId::ClsSvf,
                vec![
                    nt("http://ex.org/r", OWL_ON_PROPERTY, "http://ex.org/p"),
                    fill(),
                    fill(),
                ],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(OWL_SOME_VALUES),
            ),
            (
                Owl2RlRuleId::ClsAvf,
                vec![
                    nt("http://ex.org/r", OWL_ON_PROPERTY, "http://ex.org/p"),
                    fill(),
                    fill(),
                    fill(),
                ],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(OWL_ALL_VALUES),
            ),
            // cax-dw: disjointWith present but the conclusion is not owl:Nothing.
            (
                Owl2RlRuleId::CaxDwViolation,
                vec![
                    nt("http://ex.org/A", OWL_DISJOINT_WITH, "http://ex.org/B"),
                    fill(),
                    fill(),
                ],
                concl(RDF_TYPE),
                ArmBreak::ConclusionObjectNot(OWL_NOTHING),
            ),
            // owl-universe: rdf:type conclusion whose object is neither
            // owl:Thing nor owl:Class.
            (
                Owl2RlRuleId::OwlUniverse,
                vec![],
                concl(RDF_TYPE),
                ArmBreak::ConclusionObjectNotAny(&[OWL_THING, OWL_CLASS]),
            ),
            // scm-eqc: subClassOf conclusion, no equivalentClass premise.
            (
                Owl2RlRuleId::ScmEqc,
                vec![fill()],
                nt("http://ex.org/a", RDFS_SUBCLASS_OF, "http://ex.org/b"),
                ArmBreak::MissingPremisePred(OWL_EQUIV_CLASS),
            ),
            // rdfs11 / scm-spo share one arm: conclusion predicate is neither
            // subPropertyOf nor subClassOf.
            (
                Owl2RlRuleId::RdfsScoTrans,
                vec![fill(), fill()],
                concl(other),
                ArmBreak::ConclusionPredNotAny(&[RDFS_SUBPROP_OF, RDFS_SUBCLASS_OF]),
            ),
            (
                Owl2RlRuleId::ScmSpo,
                vec![fill(), fill()],
                concl(other),
                ArmBreak::ConclusionPredNotAny(&[RDFS_SUBPROP_OF, RDFS_SUBCLASS_OF]),
            ),
            // eq-sym / eq-trans: conclusion predicate is not owl:sameAs.
            (
                Owl2RlRuleId::EqSym,
                vec![fill()],
                concl(other),
                ArmBreak::ConclusionPredNot(OWL_SAME_AS),
            ),
            (
                Owl2RlRuleId::EqTrans,
                vec![fill(), fill()],
                concl(other),
                ArmBreak::ConclusionPredNot(OWL_SAME_AS),
            ),
            // eq-rep-s/p/o: no owl:sameAs premise.
            (
                Owl2RlRuleId::EqRepS,
                vec![fill(), fill()],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremisePred(OWL_SAME_AS),
            ),
            (
                Owl2RlRuleId::EqRepP,
                vec![fill(), fill()],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremisePred(OWL_SAME_AS),
            ),
            (
                Owl2RlRuleId::EqRepO,
                vec![fill(), fill()],
                nt("http://ex.org/x", other, "http://ex.org/y"),
                ArmBreak::MissingPremisePred(OWL_SAME_AS),
            ),
            // cls-int1 / cls-int2 / cls-uni: rdf:type conclusion, the list
            // predicate is absent.
            (
                Owl2RlRuleId::ClsInt1,
                vec![fill(), fill(), fill(), fill()],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(OWL_INTERSECTION_OF),
            ),
            (
                Owl2RlRuleId::ClsInt2,
                vec![fill(), fill(), fill(), fill()],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(OWL_INTERSECTION_OF),
            ),
            (
                Owl2RlRuleId::ClsUni,
                vec![fill(), fill(), fill(), fill()],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(OWL_UNION_OF),
            ),
            // rdfs-container-membership: conclusion predicate is not a premise
            // predicate and no premise is a container membership property.
            (
                Owl2RlRuleId::RdfsContainer,
                vec![fill()],
                concl(other),
                ArmBreak::MissingPremisePred(other),
            ),
            // scm-eqp1/2: subPropertyOf conclusion, no equivalentProperty.
            (
                Owl2RlRuleId::ScmEqp1,
                vec![fill()],
                nt("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p2"),
                ArmBreak::MissingPremisePred(OWL_EQUIV_PROP),
            ),
            (
                Owl2RlRuleId::ScmEqp2,
                vec![fill()],
                nt("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p2"),
                ArmBreak::MissingPremisePred(OWL_EQUIV_PROP),
            ),
            // cls-oo: rdf:type conclusion, no oneOf premise.
            (
                Owl2RlRuleId::ClsOo,
                vec![fill(), fill(), fill()],
                concl(RDF_TYPE),
                ArmBreak::MissingPremisePred(OWL_ONE_OF),
            ),
            // prp-fp / prp-ifp: functional axiom present, conclusion is not
            // owl:sameAs.
            (
                Owl2RlRuleId::PrpFp,
                vec![
                    nt("http://ex.org/p", RDF_TYPE, OWL_FUNCTIONAL_PROPERTY),
                    fill(),
                    fill(),
                ],
                concl(other),
                ArmBreak::ConclusionPredNot(OWL_SAME_AS),
            ),
            (
                Owl2RlRuleId::PrpIfp,
                vec![
                    nt("http://ex.org/p", RDF_TYPE, OWL_INVERSE_FUNCTIONAL_PROPERTY),
                    fill(),
                    fill(),
                ],
                concl(other),
                ArmBreak::ConclusionPredNot(OWL_SAME_AS),
            ),
            // prp-irp / prp-asyp: rdf:type + owl:Nothing conclusion present, the
            // axiom names the wrong property class.
            (
                Owl2RlRuleId::PrpIrp,
                vec![
                    nt("http://ex.org/p", RDF_TYPE, OWL_ASYMMETRIC_PROPERTY),
                    fill(),
                ],
                nt("http://ex.org/x", RDF_TYPE, OWL_NOTHING),
                ArmBreak::MissingPremiseObject(OWL_IRREFLEXIVE_PROPERTY),
            ),
            (
                Owl2RlRuleId::PrpAsyp,
                vec![
                    nt("http://ex.org/p", RDF_TYPE, OWL_IRREFLEXIVE_PROPERTY),
                    fill(),
                    fill(),
                ],
                nt("http://ex.org/x", RDF_TYPE, OWL_NOTHING),
                ArmBreak::MissingPremiseObject(OWL_ASYMMETRIC_PROPERTY),
            ),
            // prp-pdw / cls-com: axiom premise present but the conclusion is not
            // owl:Nothing.
            (
                Owl2RlRuleId::PrpPdw,
                vec![
                    nt(
                        "http://ex.org/p",
                        OWL_PROPERTY_DISJOINT_WITH,
                        "http://ex.org/q",
                    ),
                    fill(),
                    fill(),
                ],
                concl(RDF_TYPE),
                ArmBreak::ConclusionObjectNot(OWL_NOTHING),
            ),
            (
                Owl2RlRuleId::ClsCom,
                vec![
                    nt("http://ex.org/A", OWL_COMPLEMENT_OF, "http://ex.org/B"),
                    fill(),
                    fill(),
                ],
                concl(RDF_TYPE),
                ArmBreak::ConclusionObjectNot(OWL_NOTHING),
            ),
        ];

        let mut covered: std::collections::BTreeSet<&'static str> = Default::default();
        for (rule, premises, conclusion, arm_break) in cases {
            assert!(
                covered.insert(rule.as_str()),
                "duplicate fixture for {}",
                rule.as_str()
            );
            let parsed: Vec<oxrdf::Triple> = premises
                .iter()
                .map(|p| parse_nt_triple(p).expect("fixture premise must parse"))
                .collect();
            let parsed_concl = parse_nt_triple(&conclusion).expect("fixture conclusion must parse");
            assert!(
                parsed.len() >= rule.min_premise_count(),
                "{}: fixture has {} premises but the gate needs {}; the arm would never run",
                rule.as_str(),
                parsed.len(),
                rule.min_premise_count()
            );
            assert!(
                arm_break_holds(&arm_break, &parsed, &parsed_concl),
                "{}: fixture does not violate the intended arm condition {arm_break:?}",
                rule.as_str()
            );
            let step = DerivationStep {
                rule,
                premises: premises.clone(),
                conclusion: conclusion.clone(),
            };
            assert!(
                !verify_step_schema(&step),
                "schema gate must reject mismatched shape for {}",
                step.rule.as_str()
            );
            // #746 F0050: neutering the named arm condition must flip this
            // fixture to accepted, proving the rejection came from that arm.
            let fixed = neuter_step(&step, &arm_break);
            assert!(
                verify_step_schema(&fixed),
                "{}: neutering {arm_break:?} must flip fixture to accepted (rejection was not caused by this arm)",
                rule.as_str()
            );
        }
        // No rule arm is left uncovered.
        for rule in Owl2RlRuleId::ALL {
            assert!(
                covered.contains(rule.as_str()),
                "missing fixture for {}",
                rule.as_str()
            );
        }
    }

    /// #746 F0054: duplicate premises must not satisfy arity when distinct < min.
    #[test]
    fn verify_step_schema_rejects_duplicate_premises_below_distinct_min() {
        let nt = |s: &str, p: &str, o: &str| nt_triple(&ex_tb(s, p, o));
        let dup = nt("http://ex.org/s", "http://ex.org/p", "http://ex.org/o");
        let step = DerivationStep {
            rule: Owl2RlRuleId::PrpDom,
            premises: vec![dup.clone(), dup],
            conclusion: nt("http://ex.org/s", RDF_TYPE, "http://ex.org/C"),
        };
        assert!(
            !verify_step_schema(&step),
            "duplicate premises must not satisfy arity when distinct < min"
        );
    }

    /// #746 F0074: well-formed but unrelated premises/conclusion must be rejected.
    #[test]
    fn verify_step_schema_rejects_unrelated_premises_and_conclusion() {
        let nt = |s: &str, p: &str, o: &str| nt_triple(&ex_tb(s, p, o));
        // Shape satisfies PrpSpo1 (has subPropertyOf premise, 2 premises) but
        // conclusion shares no term with any premise.
        let step = DerivationStep {
            rule: Owl2RlRuleId::PrpSpo1,
            premises: vec![
                nt("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p2"),
                nt("http://ex.org/a", "http://ex.org/p1", "http://ex.org/b"),
            ],
            conclusion: nt(
                "http://ex.org/unrelated",
                "http://ex.org/p9",
                "http://ex.org/other",
            ),
        };
        assert!(
            !verify_step_schema(&step),
            "unrelated conclusion must be rejected"
        );
    }

    /// #746 F0053: every grouped OR arm in the schema table must have one
    /// fixture per alternative, and neutering that alternative must flip the
    /// fixture to rejected.
    #[test]
    fn verify_step_schema_grouped_or_arm_alternatives_are_individually_exercised() {
        let nt = |s: &str, p: &str, o: &str| nt_triple(&ex_tb(s, p, o));
        let check = |rule: Owl2RlRuleId,
                     accepted: Vec<String>,
                     accepted_concl: String,
                     rejected: Vec<(Vec<String>, String, &str)>| {
            let step = DerivationStep {
                rule,
                premises: accepted,
                conclusion: accepted_concl,
            };
            assert!(
                verify_step_schema(&step),
                "{rule:?} fixture must be accepted"
            );
            for (premises, conclusion, label) in rejected {
                let bad = DerivationStep {
                    rule,
                    premises,
                    conclusion,
                };
                assert!(
                    !verify_step_schema(&bad),
                    "{rule:?} neutered alternative {label} must reject"
                );
            }
        };
        let bind = |suffix: &str| {
            nt(
                "http://ex.org/x",
                &format!("http://ex.org/bindp{suffix}"),
                "http://ex.org/y",
            )
        };
        let other = "http://ex.org/other";

        // Group 1: PrpEqp | CaxSco | CaxEqc. Alternatives:
        // has_pred(pred) OR OWL_EQUIV_PROP OR RDFS_SUBCLASS_OF OR OWL_EQUIV_CLASS.
        for rule in [
            Owl2RlRuleId::PrpEqp,
            Owl2RlRuleId::CaxSco,
            Owl2RlRuleId::CaxEqc,
        ] {
            let concl = nt("http://ex.org/x", other, "http://ex.org/y");
            let alt_pred = vec![nt("http://ex.org/x", other, "http://ex.org/y"), bind("a")];
            let bad_pred = vec![bind("b"), bind("a")];
            check(
                rule,
                alt_pred,
                concl.clone(),
                vec![(bad_pred, concl.clone(), "pred")],
            );

            for (vocab, label) in [
                (OWL_EQUIV_PROP, "equivProp"),
                (RDFS_SUBCLASS_OF, "subClassOf"),
                (OWL_EQUIV_CLASS, "equivClass"),
            ] {
                let accepted = vec![nt("http://ex.org/x", vocab, "http://ex.org/b"), bind("c")];
                let broken = vec![
                    nt(
                        "http://ex.org/x",
                        "http://ex.org/neutralp",
                        "http://ex.org/b",
                    ),
                    bind("c"),
                ];
                check(
                    rule,
                    accepted,
                    concl.clone(),
                    vec![(broken, concl.clone(), label)],
                );
            }
        }

        // Group 2: RdfsScoTrans | ScmSpo. Alternatives:
        // conclusion predicate RDFS_SUBPROP_OF OR RDFS_SUBCLASS_OF.
        for rule in [Owl2RlRuleId::RdfsScoTrans, Owl2RlRuleId::ScmSpo] {
            for pred in [RDFS_SUBPROP_OF, RDFS_SUBCLASS_OF] {
                let accepted = vec![
                    nt("http://ex.org/a", pred, "http://ex.org/b"),
                    nt("http://ex.org/b", pred, "http://ex.org/c"),
                ];
                let concl = nt("http://ex.org/a", pred, "http://ex.org/c");
                let bad_concl = nt("http://ex.org/a", other, "http://ex.org/c");
                check(
                    rule,
                    accepted.clone(),
                    concl,
                    vec![(accepted, bad_concl, "conclusion-pred")],
                );
            }
        }

        // Group 3: EqSym | EqTrans. Alternative: conclusion predicate OWL_SAME_AS.
        let same_ab = nt("http://ex.org/a", OWL_SAME_AS, "http://ex.org/b");
        let same_bc = nt("http://ex.org/b", OWL_SAME_AS, "http://ex.org/c");
        for (rule, premises, concl) in [
            (
                Owl2RlRuleId::EqSym,
                vec![same_ab.clone()],
                nt("http://ex.org/a", OWL_SAME_AS, "http://ex.org/b"),
            ),
            (
                Owl2RlRuleId::EqTrans,
                vec![same_ab.clone(), same_bc.clone()],
                nt("http://ex.org/a", OWL_SAME_AS, "http://ex.org/c"),
            ),
        ] {
            let bad_concl = nt("http://ex.org/a", other, "http://ex.org/c");
            check(
                rule,
                premises.clone(),
                concl,
                vec![(premises, bad_concl, "sameAs-pred")],
            );
        }

        // Group 4: EqRepS | EqRepP | EqRepO. Alternative: premise has OWL_SAME_AS.
        let eq_premises = vec![
            same_ab.clone(),
            nt("http://ex.org/a", "http://ex.org/p", "http://ex.org/v"),
        ];
        let rep_concl = nt("http://ex.org/b", "http://ex.org/p", "http://ex.org/v");
        let rep_bad = vec![
            nt("http://ex.org/a", "http://ex.org/q", "http://ex.org/b"),
            nt("http://ex.org/a", "http://ex.org/q2", "http://ex.org/v"),
        ];
        for rule in [
            Owl2RlRuleId::EqRepS,
            Owl2RlRuleId::EqRepP,
            Owl2RlRuleId::EqRepO,
        ] {
            check(
                rule,
                eq_premises.clone(),
                rep_concl.clone(),
                vec![(rep_bad.clone(), rep_concl.clone(), "has-sameAs")],
            );
        }

        // Group 5: ClsInt1 | ClsInt2. Conditions: conclusion RDF_TYPE AND
        // premise OWL_INTERSECTION_OF.
        let int_premises = vec![
            nt("http://ex.org/C", OWL_INTERSECTION_OF, "http://ex.org/L"),
            nt("http://ex.org/L", RDF_FIRST, "http://ex.org/A"),
            nt("http://ex.org/L", RDF_REST, "http://ex.org/nil"),
            nt("http://ex.org/x", "http://ex.org/fillp", "http://ex.org/A"),
        ];
        let int_concl = nt("http://ex.org/x", RDF_TYPE, "http://ex.org/C");
        let mut int_no_vocab = int_premises.clone();
        int_no_vocab[0] = nt("http://ex.org/C", "http://ex.org/q", "http://ex.org/L");
        let int_bad_concl = nt("http://ex.org/x", other, "http://ex.org/C");
        for rule in [Owl2RlRuleId::ClsInt1, Owl2RlRuleId::ClsInt2] {
            check(
                rule,
                int_premises.clone(),
                int_concl.clone(),
                vec![
                    (int_no_vocab.clone(), int_concl.clone(), "intersectionOf"),
                    (int_premises.clone(), int_bad_concl.clone(), "rdf:type"),
                ],
            );
        }

        // Group 6: ScmEqp1 | ScmEqp2. Conditions: conclusion RDFS_SUBPROP_OF AND
        // premise OWL_EQUIV_PROP.
        let eqp_premise = vec![nt("http://ex.org/p1", OWL_EQUIV_PROP, "http://ex.org/p2")];
        let eqp_concl = nt("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p2");
        let eqp_no_vocab = vec![nt(
            "http://ex.org/p1",
            "http://ex.org/q",
            "http://ex.org/p2",
        )];
        let eqp_bad_concl = nt("http://ex.org/p1", other, "http://ex.org/p2");
        for rule in [Owl2RlRuleId::ScmEqp1, Owl2RlRuleId::ScmEqp2] {
            check(
                rule,
                eqp_premise.clone(),
                eqp_concl.clone(),
                vec![
                    (eqp_no_vocab.clone(), eqp_concl.clone(), "equivProp"),
                    (eqp_premise.clone(), eqp_bad_concl.clone(), "subPropertyOf"),
                ],
            );
        }

        // Group 7: RdfsContainer. Alternatives: has_pred(conclusion predicate)
        // OR a premise uses a container-membership IRI (rdf:_n).
        let container_concl = nt("http://ex.org/x", "http://ex.org/cp", "http://ex.org/y");
        let container_same_pred = vec![container_concl.clone()];
        let container_bad_pred = vec![nt(
            "http://ex.org/x",
            "http://ex.org/otherp",
            "http://ex.org/y",
        )];
        check(
            Owl2RlRuleId::RdfsContainer,
            container_same_pred,
            container_concl.clone(),
            vec![(
                container_bad_pred.clone(),
                container_concl.clone(),
                "same-pred",
            )],
        );
        let rdf_1 = "http://www.w3.org/1999/02/22-rdf-syntax-ns#_1";
        let container_premise = vec![nt("http://ex.org/x", rdf_1, "http://ex.org/y")];
        let container_not_membership = vec![nt(
            "http://ex.org/x",
            "http://ex.org/not_membership",
            "http://ex.org/y",
        )];
        check(
            Owl2RlRuleId::RdfsContainer,
            container_premise,
            container_concl.clone(),
            vec![(
                container_not_membership,
                container_concl,
                "container-membership-iri",
            )],
        );
    }

    #[test]
    fn verify_persisted_certificate_rejects_wrong_rule_with_valid_digest() {
        // P1: genuine premise set + genuine conclusion, but the rule tag is a
        // different (valid) OWL-RL rule whose premise pattern does not match.
        let (profile, base, mut out) = persisted_fixture();
        let idx = out
            .certificate
            .steps
            .iter()
            .position(|s| s.rule == Owl2RlRuleId::CaxSco)
            .expect("fixture must contain a cax-sco step");
        out.certificate.steps[idx].rule = Owl2RlRuleId::PrpDom;
        out.certificate.certificate_sha256 = certificate_digest(&canonical_certificate_material(
            profile,
            &out.certificate.steps,
            &out.certificate.disjointness_violations,
            out.certificate.truncated,
        ));
        assert!(
            verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base).is_err(),
            "a step whose rule does not entail its conclusion must be rejected"
        );
    }

    #[test]
    fn same_as_global_work_budget_fails_closed_across_fixpoint_rounds() {
        // #648 P1-2 / #672 / #718 P1-2: e2e materialize→certify fail-closed.
        // A pathological graph that exhausts the global sameAs work budget must
        // fail closed as WorkBudgetExceeded (no partial certificate returned).
        // Keep base under the 50k base limit so the work-budget (not base-limit)
        // is the exercised fail-closed path.
        let mut base: Vec<oxrdf::Triple> = Vec::new();
        for i in 0..15_000usize {
            let p = format!("http://ex.org/p{i}");
            let x = format!("http://ex.org/x{i}");
            let a = format!("http://ex.org/a{i}");
            let b = format!("http://ex.org/b{i}");
            base.push(ex_tb(&p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY));
            base.push(ex_tb(&x, &p, &a));
            base.push(ex_tb(&x, &p, &b));
        }
        // One pass alone fits the budget; materialize must still fail closed
        // once the shared global budget charges driver rebuild/clone work,
        // eq-rep scans, and fixpoint rounds (#707 P1-2).
        let graph = AuditGraph::new_with_base(base.clone(), base.clone());
        let existing: HashSet<oxrdf::Triple> = base.iter().cloned().collect();
        let mut first_pass_work = 0usize;
        same_as_post_pass(
            &graph,
            &existing,
            500_000,
            &REASONING_LIMITS,
            &mut first_pass_work,
        )
        .expect("one sameAs pass over the fixture stays in budget");
        assert!(
            0 < first_pass_work && first_pass_work <= REASONING_LIMITS.max_work_ops,
            "first pass work {first_pass_work}"
        );
        let err = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 500_000, ReasoningProfile::OwlRl)
            .expect_err("exhausted global work budget must fail closed through materialize");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => {
                assert_eq!(max_ops, REASONING_LIMITS.max_work_ops);
                assert!(actual_ops > REASONING_LIMITS.max_work_ops);
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }
    }

    #[test]
    fn same_as_dedup_scan_charges_work_budget() {
        // #707 P1-2: dedup membership scans must charge global work budget.
        // Every graph below has the same type-triple count and the same number
        // of property rows, so the only measured difference is dedup work.
        let rows = 4usize;
        let axiom = || ex_tb("http://ex.org/p", RDF_TYPE, OWL_FUNCTIONAL_PROPERTY);
        let duplicates: Vec<oxrdf::Triple> = std::iter::once(axiom())
            .chain(
                (0..rows).map(|_| ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/a")),
            )
            .collect();
        // Same row count, but each row is its own subject: no group ever holds
        // a second value, so there is neither a dedup comparison nor a pair.
        let singles: Vec<oxrdf::Triple> = std::iter::once(axiom())
            .chain((0..rows).map(|i| {
                ex_tb(
                    &format!("http://ex.org/x{i}"),
                    "http://ex.org/p",
                    "http://ex.org/a",
                )
            }))
            .collect();
        let run = |base: &[oxrdf::Triple]| -> usize {
            let graph = AuditGraph::new_with_base(base.to_vec(), base.to_vec());
            let existing: HashSet<oxrdf::Triple> = base.iter().cloned().collect();
            let mut work = 0usize;
            same_as_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
                .expect("small graph is in budget");
            work
        };
        let singles_work = run(&singles);
        let duplicate_work = run(&duplicates);
        // Four identical rows: row 2 scans the one stored value and matches,
        // rows 3 and 4 do the same, so exactly three comparisons are charged.
        // This is measured against the equal-row-count control, not inferred
        // from a scan-count assumption.
        let dedup_charges = duplicate_work - singles_work;
        assert_eq!(
            dedup_charges,
            rows - 1,
            "each repeated row must charge one dedup comparison: singles {singles_work}, duplicates {duplicate_work}"
        );

        // Pin the exact total charge in both directions: starting one below the
        // measured total leaves work exactly at the cap, one more fails at the
        // first over-budget charge. No assumed slack is involved.
        let graph = AuditGraph::new_with_base(duplicates.clone(), duplicates.clone());
        let existing: HashSet<oxrdf::Triple> = duplicates.iter().cloned().collect();
        let mut work = REASONING_LIMITS.max_work_ops - duplicate_work;
        same_as_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
            .expect("the exact measured work fits the budget");
        assert_eq!(work, REASONING_LIMITS.max_work_ops);

        let mut work = REASONING_LIMITS.max_work_ops - duplicate_work + 1;
        let err = same_as_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
            .expect_err("dedup scan work must be charged and fail closed at budget");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => {
                assert_eq!(max_ops, REASONING_LIMITS.max_work_ops);
                assert_eq!(actual_ops, REASONING_LIMITS.max_work_ops + 1);
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }
    }

    #[test]
    fn same_as_eq_rep_o_scan_charges_budget() {
        // #707 P1-2: eq-rep-o must charge every scanned matching triple and
        // the one-time object-index build instead of rescanning all of `g.all`
        // for each equality pair. An 8-member class is 28 pairs x 2 directions
        // = 56 scans; dense duplicate matches (4,700 per member) plus the
        // index build exceed the 250k global cap rather than running unbounded.
        let mut base = Vec::with_capacity(8 * 4_700);
        for member in 0..8usize {
            let object = format!("http://ex.org/m{member}");
            for _ in 0..4_700usize {
                base.push(ex_tb("http://ex.org/s", "http://ex.org/q", &object));
            }
        }
        let same: Vec<oxrdf::Triple> = (0..7)
            .map(|i| {
                ex_tb(
                    &format!("http://ex.org/m{i}"),
                    OWL_SAME_AS,
                    &format!("http://ex.org/m{}", i + 1),
                )
            })
            .collect();
        let mut all = base.clone();
        all.extend(same);
        let graph = AuditGraph::new_with_base(all, base.clone());
        let existing: HashSet<oxrdf::Triple> = base.iter().cloned().collect();
        let mut work = 0usize;
        let err =
            equality_closure_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
                .expect_err("eq-rep-o heavy scans must exhaust the global budget");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => {
                assert_eq!(max_ops, REASONING_LIMITS.max_work_ops);
                assert!(actual_ops > REASONING_LIMITS.max_work_ops);
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }
    }

    #[test]
    fn same_as_per_round_rebuild_and_clone_charges_budget() {
        // #707 P1-2: the driver's per-round vector clones, AuditGraph
        // rebuilds, and existing-set rebuilds must charge the global budget.
        // This graph carries a sameAs signal (unused InverseFunctionalProperty
        // declaration) so the post-pass loop runs, but no sameAs-producing
        // instances exist; scan plus rebuild/clone charges trip the cap.
        let mut base = Vec::with_capacity(40_001);
        base.push(ex_tb(
            "http://ex.org/unused",
            RDF_TYPE,
            OWL_INVERSE_FUNCTIONAL_PROPERTY,
        ));
        for i in 0..40_000usize {
            base.push(ex_tb(
                &format!("http://ex.org/s{i}"),
                "http://ex.org/q",
                &format!("http://ex.org/o{i}"),
            ));
        }
        let graph = AuditGraph::new_with_base(base.clone(), base.clone());
        let existing: HashSet<oxrdf::Triple> = base.iter().cloned().collect();
        let mut work = 0usize;
        let (produced, truncated) =
            same_as_post_pass(&graph, &existing, 50_000, &REASONING_LIMITS, &mut work)
                .expect("no sameAs rules apply to this graph");
        assert!(produced.is_empty(), "no sameAs inferences expected");
        assert!(!truncated, "no sameAs truncation expected");
        assert!(
            work > 0,
            "sameAs signal graph should charge scan work (regression guard)"
        );
        let err = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect_err("per-round rebuild/clone charges must fail closed");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => {
                assert_eq!(max_ops, REASONING_LIMITS.max_work_ops);
                assert!(actual_ops > REASONING_LIMITS.max_work_ops);
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }
    }

    #[test]
    fn zero_sameas_graph_at_max_base_triples_cap_materializes() {
        // #841 item 12 / neurostrata-ouqa: a zero-sameAs base at the documented
        // MAX_BASE_TRIPLES cap must materialize (the sameAs post-pass is a proven
        // no-op without a sameAs/FP/IFP signal), while sameAs-signal graphs remain
        // DoS-bounded.
        assert_eq!(MAX_BASE_TRIPLES, 50_000);
        // One subject keeps OWL RL's inferred `owl:Thing` type to a single
        // triple; 50,000 distinct objects still fill the base cap without
        // turning the audit into a 50,000-step scan.
        let mut base = Vec::with_capacity(MAX_BASE_TRIPLES);
        for i in 0..MAX_BASE_TRIPLES {
            base.push(ex_tb(
                "http://ex.org/s",
                "http://ex.org/p",
                &format!("http://ex.org/o{i}"),
            ));
        }
        let outcome = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(
                &base,
                "test/ns",
                MAX_BASE_TRIPLES * 4,
                ReasoningProfile::OwlRl,
            )
            .expect("zero-sameAs graph at MAX_BASE_TRIPLES cap must materialize");
        assert!(
            !outcome.truncated,
            "zero-sameAs base at MAX_BASE_TRIPLES must not truncate"
        );
    }

    #[test]
    fn same_as_global_work_budget_allows_in_budget_graph() {
        // In-budget graph still fully materializes (no false positive).
        let base = vec![
            ex_tb("http://ex.org/p", RDF_TYPE, OWL_FUNCTIONAL_PROPERTY),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/a"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/b"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("in-budget graph must materialize");
        assert!(!out.truncated);
        assert!(out.inferred_triples.contains(&ex_tb(
            "http://ex.org/a",
            OWL_SAME_AS,
            "http://ex.org/b"
        )));
        all_inferred_are_certified(&out);
    }
    #[test]
    fn post_pass_limit_truncates_instead_of_error() {
        // #686/#718: a post-pass limit hit must truncate to the in-budget
        // certified prefix, not fail the whole materialization and not silently
        // return a partial closure as complete.
        let p = "http://ex.org/p";
        let base = vec![
            ex_tb(
                p,
                RDF_TYPE,
                "http://www.w3.org/2002/07/owl#FunctionalProperty",
            ),
            ex_tb("http://ex.org/x", p, "http://ex.org/y"),
            ex_tb("http://ex.org/x", p, "http://ex.org/z"),
        ];
        let adapter = ReasoningAdapter::new();
        let full = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("full materialization must succeed");
        assert!(
            !full.truncated,
            "unbounded materialization must not be truncated"
        );
        let full_len = full.inferred_triples.len();
        assert!(
            full_len >= 2,
            "fixture must generate post-pass sameAs inferences"
        );

        // Cap at the full closure: everything fits and nothing is truncated.
        let exact = adapter
            .materialize_owl2_rl_with_proofs(&base, "test/ns", full_len, ReasoningProfile::OwlRl)
            .expect("cap at the full closure must succeed");
        assert!(!exact.truncated);
        assert_eq!(exact.inferred_triples.len(), full_len);

        // One below the full closure: the upstream reasoner already emits the
        // whole closure, so this fails closed in the main phase instead of
        // returning a partial closure. If a future dependency leaves post-pass
        // work, the bounded result must instead be an explicit in-budget
        // truncation.
        match adapter.materialize_owl2_rl_with_proofs(
            &base,
            "test/ns",
            full_len - 1,
            ReasoningProfile::OwlRl,
        ) {
            Err(ReasoningMaterializeError::InferredLimitExceeded { max, actual }) => {
                assert_eq!(max, full_len - 1);
                assert_eq!(actual, full_len);
            }
            Ok(out) => {
                assert!(out.truncated, "a short cap must never look complete");
                assert!(out.inferred_triples.len() < full_len);
                all_inferred_are_certified(&out);
            }
            Err(other) => panic!("unexpected error below the full closure: {other:?}"),
        }

        // The post-pass limit itself is unreachable end-to-end above, so drive
        // both bounded passes over budget directly and require the in-budget
        // prefix plus the truncation signal.
        assert_post_pass_limit_truncates();
    }

    #[test]
    fn inferred_limit_rejected_before_certificate_allocation() {
        // P2/#718/#746: cap enforced on the borrowed full view before proof/nquad
        // allocation. Over-budget main phase returns a deterministic proof-closed
        // truncated prefix (fail-closed) so callers bail on truncated flag.
        let p = "http://ex.org/tp";
        let mut base = vec![ex_tb(p, RDF_TYPE, EX_TRP)];
        for i in 0..40 {
            base.push(ex_tb(
                &format!("http://ex.org/n{i}"),
                p,
                &format!("http://ex.org/n{}", i + 1),
            ));
        }
        let full = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("full closure must certify");
        let full_count = full.certificate.inferred_triple_count;
        assert!(full_count > 500, "fixture must produce a large closure");

        let capped = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 8, ReasoningProfile::OwlRl)
            .expect("over-budget main phase must truncate (fail-closed), not error");
        assert!(
            capped.truncated,
            "over-budget result must be marked truncated"
        );
        assert!(
            capped.inferred_triples.len() <= 8,
            "truncated prefix must respect cap"
        );
        assert!(
            !capped.inferred_triples.is_empty(),
            "proof-closed prefix should retain certifiable inferences"
        );
        assert_eq!(
            capped.certificate.inferred_triple_count,
            capped.inferred_triples.len()
        );
        all_inferred_are_certified(&capped);
    }

    // ---- I4: exact reasonable 0.5.0-a2 supported-behavior matrix ----
    // These RDFS/OWL rules emit NO characteristic entailment in this engine;
    // only the universe axioms + universal owl:Thing typing are produced, and
    // those are certified by audit_owl_universe. Tests pin the real behavior
    // so no caller mistakes a no-op for a silently filtered normal path.
    fn assert_no_characteristic_entailment(
        name: &str,
        base: Vec<oxrdf::Triple>,
        forbidden: Vec<oxrdf::Triple>,
    ) {
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .unwrap_or_else(|e| panic!("{name}: materialization must certify: {e}"));
        all_inferred_are_certified(&out);
        for f in forbidden {
            assert!(
                !out.inferred_triples.contains(&f),
                "{name}: unexpected entailment {}",
                nt_triple(&f)
            );
        }
    }

    #[test]
    fn i4_cls_com_is_diagnostic_only() {
        assert_no_characteristic_entailment(
            "cls-com",
            vec![
                ex_tb(
                    "http://ex.org/A",
                    "http://www.w3.org/2002/07/owl#complementOf",
                    "http://ex.org/B",
                ),
                ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
            ],
            vec![ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/B")],
        );
    }

    #[test]
    fn i4_rdfs1_arbitrary_predicate_emits_no_property_typing() {
        assert_no_characteristic_entailment(
            "rdfs1",
            vec![ex_tb(
                "http://ex.org/x",
                "http://ex.org/p",
                "http://ex.org/y",
            )],
            vec![ex_tb("http://ex.org/p", RDF_TYPE, RDF_PROPERTY)],
        );
    }

    #[test]
    fn i4_rdfs4a4b_emit_no_resource_typing() {
        let resource = "http://www.w3.org/2000/01/rdf-schema#Resource";
        assert_no_characteristic_entailment(
            "rdfs4a/rdfs4b",
            vec![ex_tb(
                "http://ex.org/x",
                "http://ex.org/p",
                "http://ex.org/y",
            )],
            vec![
                ex_tb("http://ex.org/x", RDF_TYPE, resource),
                ex_tb("http://ex.org/y", RDF_TYPE, resource),
            ],
        );
    }

    #[test]
    fn i4_rdfs5_subproperty_transitivity_is_certified() {
        // reasonable 0.5.0-a2 (scm-spo) entails transitive subPropertyOf; the
        // derived schema link must be certified, not rejected as unavailable.
        let base = vec![
            ex_tb("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p2"),
            ex_tb("http://ex.org/p2", RDFS_SUBPROP_OF, "http://ex.org/p3"),
        ];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p3"),
            Owl2RlRuleId::ScmSpo,
        );
    }

    #[test]
    fn i4_rdfs6_emits_no_property_typing() {
        assert_no_characteristic_entailment(
            "rdfs6",
            vec![ex_tb(
                "http://ex.org/p1",
                RDFS_SUBPROP_OF,
                "http://ex.org/p2",
            )],
            vec![ex_tb("http://ex.org/p1", RDF_TYPE, RDF_PROPERTY)],
        );
    }

    #[test]
    fn i4_rdfs8_10_emit_no_class_typing() {
        let class = "http://www.w3.org/2000/01/rdf-schema#Class";
        assert_no_characteristic_entailment(
            "rdfs8/rdfs10",
            vec![ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B")],
            vec![
                ex_tb("http://ex.org/A", RDF_TYPE, class),
                ex_tb("http://ex.org/B", RDF_TYPE, class),
            ],
        );
    }

    // ---- I5: per-extension end-to-end certification ----
    fn assert_certified_rule(base: &[oxrdf::Triple], triple: &oxrdf::Triple, rule: Owl2RlRuleId) {
        let nt = nt_triple(triple);
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .unwrap_or_else(|e| panic!("materialization must certify: {e}"));
        all_inferred_are_certified(&out);
        let found = out
            .certificate
            .steps
            .iter()
            .find(|st| st.conclusion == nt)
            .unwrap_or_else(|| panic!("missing inferred triple {nt}"));
        assert_eq!(found.rule, rule, "wrong rule for {nt}");
    }

    fn list_triples(list: &str, members: &[&str]) -> Vec<oxrdf::Triple> {
        let mut out = Vec::new();
        for (i, m) in members.iter().enumerate() {
            let cell = format!("{list}_c{i}");
            let next = if i + 1 == members.len() {
                RDF_NIL.to_string()
            } else {
                format!("{list}_c{}", i + 1)
            };
            out.push(ex_tb(&cell, EX_FIRST, m));
            out.push(ex_tb(&cell, EX_REST, &next));
        }
        out
    }

    #[test]
    fn i5_scm_eqc_certifies_bidirectional_subclass() {
        let base = vec![ex_tb("http://ex.org/A", OWL_EQUIV_CLASS, "http://ex.org/B")];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B"),
            Owl2RlRuleId::ScmEqc,
        );
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/B", EX_SCO, "http://ex.org/A"),
            Owl2RlRuleId::ScmEqc,
        );
    }

    #[test]
    fn i5_scm_eqp1_certifies_bidirectional_subproperty() {
        let base = vec![ex_tb(
            "http://ex.org/p1",
            OWL_EQUIV_PROP,
            "http://ex.org/p2",
        )];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p2"),
            Owl2RlRuleId::ScmEqp1,
        );
        // Reverse link is OWL 2 RL scm-eqp2 (#585).
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/p2", RDFS_SUBPROP_OF, "http://ex.org/p1"),
            Owl2RlRuleId::ScmEqp2,
        );
    }

    #[test]
    fn i5_eq_sym_certifies_reversed_same_as() {
        let base = vec![ex_tb("http://ex.org/x", OWL_SAME_AS, "http://ex.org/y")];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/y", OWL_SAME_AS, "http://ex.org/x"),
            Owl2RlRuleId::EqSym,
        );
    }

    /// #746 F0428: chain-level negative fixture - intermediate outside span.
    #[test]
    fn i5_eq_trans_out_of_span_chain_has_no_eq_trans_certificate() {
        // a < b < c in NT term order. Base gives c->a and c->b; eq-sym yields a->c
        // (inferred, not base), so transitive a->c + c->b has non-grounded premise and
        // intermediate c outside span of (a,b). No certified eq-trans for a sameAs b.
        let base = vec![
            ex_tb("http://ex.org/c", OWL_SAME_AS, "http://ex.org/a"),
            ex_tb("http://ex.org/c", OWL_SAME_AS, "http://ex.org/b"),
        ];
        let out = ReasoningAdapter::new().materialize_owl2_rl_with_proofs(
            &base,
            "test/ns",
            50_000,
            ReasoningProfile::OwlRl,
        );
        match out {
            Ok(out) => {
                let conclusion =
                    nt_triple(&ex_tb("http://ex.org/a", OWL_SAME_AS, "http://ex.org/b"));
                assert!(
                    !out.certificate
                        .steps
                        .iter()
                        .any(|s| s.rule == Owl2RlRuleId::EqTrans && s.conclusion == conclusion),
                    "out-of-span non-grounded chain must not produce eq-trans certificate for {conclusion}"
                );
            }
            Err(ReasoningMaterializeError::KernelVerificationFailed { reason }) => {
                // Fail-closed: no certifiable eq-trans chain was produced.
                assert!(!reason.is_empty(), "empty reason");
                let _ = reason;
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn i5_eq_trans_certifies_composed_same_as() {
        let base = vec![
            ex_tb("http://ex.org/x", OWL_SAME_AS, "http://ex.org/y"),
            ex_tb("http://ex.org/y", OWL_SAME_AS, "http://ex.org/z"),
        ];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/x", OWL_SAME_AS, "http://ex.org/z"),
            Owl2RlRuleId::EqTrans,
        );
    }

    #[test]
    fn i5_eq_rep_s_certifies_subject_substitution() {
        let base = vec![
            ex_tb("http://ex.org/x", OWL_SAME_AS, "http://ex.org/y"),
            ex_tb("http://ex.org/x", "http://ex.org/p", "http://ex.org/o"),
        ];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/y", "http://ex.org/p", "http://ex.org/o"),
            Owl2RlRuleId::EqRepS,
        );
    }

    #[test]
    fn i5_eq_rep_p_certifies_predicate_substitution() {
        let base = vec![
            ex_tb("http://ex.org/p1", OWL_SAME_AS, "http://ex.org/p2"),
            ex_tb("http://ex.org/s", "http://ex.org/p1", "http://ex.org/o"),
        ];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/s", "http://ex.org/p2", "http://ex.org/o"),
            Owl2RlRuleId::EqRepP,
        );
    }

    #[test]
    fn i5_eq_rep_o_certifies_object_substitution() {
        let base = vec![
            ex_tb("http://ex.org/o1", OWL_SAME_AS, "http://ex.org/o2"),
            ex_tb("http://ex.org/s", "http://ex.org/p", "http://ex.org/o1"),
        ];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/s", "http://ex.org/p", "http://ex.org/o2"),
            Owl2RlRuleId::EqRepO,
        );
    }

    #[test]
    fn i5_rdfs_sco_trans_certifies_transitive_subclass() {
        let base = vec![
            ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/B"),
            ex_tb("http://ex.org/B", EX_SCO, "http://ex.org/C"),
            ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
        ];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/A", EX_SCO, "http://ex.org/C"),
            Owl2RlRuleId::RdfsScoTrans,
        );
    }

    #[test]
    fn i5_cls_int1_certifies_intersection_membership() {
        let mut base = list_triples("http://ex.org/L", &["http://ex.org/A", "http://ex.org/B"]);
        base.push(ex_tb(
            "http://ex.org/I",
            OWL_INTERSECTION_OF,
            "http://ex.org/L_c0",
        ));
        base.push(ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"));
        base.push(ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/B"));
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/I"),
            Owl2RlRuleId::ClsInt1,
        );
    }

    #[test]
    fn i5_cls_int2_certifies_intersection_decomposition() {
        let mut base = list_triples("http://ex.org/L", &["http://ex.org/A", "http://ex.org/B"]);
        base.push(ex_tb(
            "http://ex.org/I",
            OWL_INTERSECTION_OF,
            "http://ex.org/L_c0",
        ));
        base.push(ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/I"));
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
            Owl2RlRuleId::ClsInt2,
        );
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/B"),
            Owl2RlRuleId::ClsInt2,
        );
    }

    #[test]
    fn i5_cls_uni_certifies_union_membership() {
        let mut base = list_triples("http://ex.org/L", &["http://ex.org/A", "http://ex.org/B"]);
        base.push(ex_tb("http://ex.org/U", OWL_UNION_OF, "http://ex.org/L_c0"));
        base.push(ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"));
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/U"),
            Owl2RlRuleId::ClsUni,
        );
    }

    #[test]
    fn i5_cls_oo_certifies_one_of_membership() {
        let mut base = list_triples("http://ex.org/L", &["http://ex.org/a", "http://ex.org/b"]);
        base.push(ex_tb("http://ex.org/C", OWL_ONE_OF, "http://ex.org/L_c0"));
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/a", RDF_TYPE, "http://ex.org/C"),
            Owl2RlRuleId::ClsOo,
        );
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/b", RDF_TYPE, "http://ex.org/C"),
            Owl2RlRuleId::ClsOo,
        );
    }

    #[test]
    fn cls_oo_prefix_proof_omits_tail_cells() {
        // 10-member list; proving membership of 2nd element must not require all tail cells.
        let members: Vec<String> = (0..10).map(|i| format!("http://ex.org/m{i}")).collect();
        let member_refs: Vec<&str> = members.iter().map(|s| s.as_str()).collect();
        let mut base = list_triples("http://ex.org/L", &member_refs);
        base.push(ex_tb("http://ex.org/C", OWL_ONE_OF, "http://ex.org/L_c0"));
        let target = ex_tb("http://ex.org/m1", RDF_TYPE, "http://ex.org/C");
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("cls_oo prefix proof must certify");
        let nt = nt_triple(&target);
        let step = out
            .certificate
            .steps
            .iter()
            .find(|st| st.conclusion == nt)
            .expect("membership proof present");
        assert_eq!(step.rule, Owl2RlRuleId::ClsOo);
        // axiom + 2 cells for m0 + 2 cells for m1 = 5 premises (no tail).
        assert!(
            step.premises.len() <= 6,
            "expected prefix-only premises, got {}: {:?}",
            step.premises.len(),
            step.premises
        );
    }

    #[test]
    fn cls_oo_multi_first_arc_still_certifies_member() {
        // Malformed list node with two rdf:first arcs; member reachable via non-selected arc.
        let base = vec![
            ex_tb("http://ex.org/C", OWL_ONE_OF, "http://ex.org/L0"),
            ex_tb("http://ex.org/L0", EX_FIRST, "http://ex.org/wrong"),
            ex_tb("http://ex.org/L0", EX_FIRST, "http://ex.org/right"),
            ex_tb("http://ex.org/L0", EX_REST, RDF_NIL),
        ];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/right", RDF_TYPE, "http://ex.org/C"),
            Owl2RlRuleId::ClsOo,
        );
    }

    #[test]
    fn scm_spo_cycle_with_grounded_alternative_certifies() {
        // Cycle p1->p2->p1 but grounded base path p1->p3->p2 exists for p1->p2.
        let base = vec![
            ex_tb("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p2"),
            ex_tb("http://ex.org/p2", RDFS_SUBPROP_OF, "http://ex.org/p1"),
            ex_tb("http://ex.org/p1", RDFS_SUBPROP_OF, "http://ex.org/p3"),
            ex_tb("http://ex.org/p3", RDFS_SUBPROP_OF, "http://ex.org/p2"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("grounded alternative should avoid cyclic proof rejection");
        all_inferred_are_certified(&out);
    }

    #[test]
    fn scm_spo_prefers_grounded_base_path_over_cyclic_codex_case() {
        // Codex #602: C lexically before D. Base: A->C, C->A, A->D, D->E, E->B.
        // Witness via C (A->C base, C->B inferred through C->A + A->B cycle) must not
        // be chosen over grounded witness via D (A->D base, D->B grounded via D->E,E->B).
        let base = vec![
            ex_tb("http://ex.org/A", RDFS_SUBPROP_OF, "http://ex.org/C"),
            ex_tb("http://ex.org/C", RDFS_SUBPROP_OF, "http://ex.org/A"),
            ex_tb("http://ex.org/A", RDFS_SUBPROP_OF, "http://ex.org/D"),
            ex_tb("http://ex.org/D", RDFS_SUBPROP_OF, "http://ex.org/E"),
            ex_tb("http://ex.org/E", RDFS_SUBPROP_OF, "http://ex.org/B"),
        ];
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("grounded base-path witness must avoid cyclic scm-spo proof");
        all_inferred_are_certified(&out);
    }

    #[test]
    fn i5_owl_universe_certifies_universal_membership() {
        let base = vec![ex_tb(
            "http://ex.org/x",
            "http://ex.org/p",
            "http://ex.org/y",
        )];
        assert_certified_rule(
            &base,
            &ex_tb("http://ex.org/x", RDF_TYPE, OWL_THING),
            Owl2RlRuleId::OwlUniverse,
        );
    }

    #[test]
    fn i5_cls_int1_without_all_members_entails_nothing() {
        let mut base = list_triples("http://ex.org/L", &["http://ex.org/A", "http://ex.org/B"]);
        base.push(ex_tb(
            "http://ex.org/I",
            OWL_INTERSECTION_OF,
            "http://ex.org/L_c0",
        ));
        base.push(ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"));
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("partial intersection still certifies its emitted closure");
        assert!(!out.inferred_triples.contains(&ex_tb(
            "http://ex.org/x",
            RDF_TYPE,
            "http://ex.org/I"
        )));
    }

    #[test]
    fn cls_int1_malformed_or_cyclic_list_does_not_panic_or_entail() {
        let adapter = ReasoningAdapter::new();
        let want = ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/I");

        let assert_no_false_entailment = |base: Vec<oxrdf::Triple>, case: &str| {
            // No panic. If the forward reasoner infers from malformed list data,
            // certification must fail closed (no uncertified output returned).
            let res = adapter.materialize_owl2_rl_with_proofs(
                &base,
                "test/ns",
                50_000,
                ReasoningProfile::OwlRl,
            );
            match res {
                Ok(out) => assert!(
                    !out.inferred_triples.contains(&want),
                    "{case}: malformed intersection list must not produce a false entailment"
                ),
                Err(ReasoningMaterializeError::ProofUnavailable { triple, .. }) => {
                    assert_eq!(
                        triple,
                        nt_triple(&want),
                        "{case}: fail-closed proof miss must reject the malformed cls-int1 entailment itself"
                    );
                }
                Err(e) => panic!("{case}: unexpected error (not fail-closed proof miss): {e:?}"),
            }
        };

        // Cyclic intersection list: l1 rest points back to l1.
        assert_no_false_entailment(
            vec![
                ex_tb("http://ex.org/I", OWL_INTERSECTION_OF, "http://ex.org/l1"),
                ex_tb("http://ex.org/l1", EX_FIRST, "http://ex.org/A"),
                ex_tb("http://ex.org/l1", EX_REST, "http://ex.org/l1"),
                ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
            ],
            "cyclic",
        );

        // Unterminated list: missing rdf:rest for the last cell.
        assert_no_false_entailment(
            vec![
                ex_tb("http://ex.org/I", OWL_INTERSECTION_OF, "http://ex.org/l1"),
                ex_tb("http://ex.org/l1", EX_FIRST, "http://ex.org/A"),
                ex_tb("http://ex.org/l1", EX_REST, "http://ex.org/l2"),
                ex_tb("http://ex.org/l2", EX_FIRST, "http://ex.org/B"),
                // no rdf:rest for l2
                ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
                ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/B"),
            ],
            "unterminated",
        );

        // Missing rdf:first: list cell has rest but no first.
        assert_no_false_entailment(
            vec![
                ex_tb("http://ex.org/I", OWL_INTERSECTION_OF, "http://ex.org/l1"),
                ex_tb("http://ex.org/l1", EX_REST, EX_NIL),
                ex_tb("http://ex.org/x", RDF_TYPE, "http://ex.org/A"),
            ],
            "missing-first",
        );
    }

    #[test]
    fn audit_cls_oo_charges_fuel_per_expansion_pair_on_multi_arc_cell() {
        // Single list node with 20 rdf:first and 20 rdf:rest arcs => 400 pairs.
        // Fuel budget is g.all.len()*4+16; with ~42 triples this is < 200.
        // The walk must stop at fuel budget, not after visiting the node once.
        let mut base = vec![ex_tb("http://ex.org/C", OWL_ONE_OF, "http://ex.org/L0")];
        for i in 0..20 {
            base.push(ex_tb(
                "http://ex.org/L0",
                EX_FIRST,
                &format!("http://ex.org/m{i}"),
            ));
            base.push(ex_tb(
                "http://ex.org/L0",
                EX_REST,
                &format!("http://ex.org/n{i}"),
            ));
        }
        let target = ex_tb("http://ex.org/m0", RDF_TYPE, "http://ex.org/C");
        let g = AuditGraph::new(base.clone());
        let fuel_budget = base.len().saturating_mul(4).saturating_add(16);
        // Direct audit: should not loop/panic and should be bounded by fuel.
        // With fuel < 400, the walk is truncated (fail-closed) for unexplored
        // branches.
        let (step, max_arena, exhausted) = audit_cls_oo_with_stats(&g, &target);
        assert!(fuel_budget < 20 * 20);
        assert!(
            max_arena <= fuel_budget,
            "arena entries {} exceeded fuel budget {} (fuel must be charged per expansion pair)",
            max_arena,
            fuel_budget
        );
        assert!(exhausted, "this setup must exhaust cls-oo fuel");
        // A proof found before exhaustion is still a sound positive witness
        // (truncation only hides alternatives, it cannot invalidate one): every
        // premise must be a real graph triple and the conclusion must be `target`.
        let step = step.expect(
            "early valid witness must be retained even when later expansion pairs exhaust fuel",
        );
        assert_eq!(step.rule, Owl2RlRuleId::ClsOo);
        assert_eq!(step.conclusion, nt_triple(&target));
        let base_nt: HashSet<String> = base.iter().map(nt_triple).collect();
        assert!(
            step.premises.iter().all(|p| base_nt.contains(p)),
            "certified cls-oo proof must be grounded in graph triples"
        );
        // Fail-closed on truncation: a member the walk cannot reach within the
        // fuel budget yields no proof. m19 is the last of 20 firsts, i.e. pair
        // 381+, beyond the 180-pair budget.
        let unreachable = ex_tb("http://ex.org/m19", RDF_TYPE, "http://ex.org/C");
        let (late_step, _, exhausted2) = audit_cls_oo_with_stats(&g, &unreachable);
        assert!(
            late_step.is_none(),
            "fuel-exhausted search must not claim a proof it never reached"
        );
        assert!(
            exhausted2,
            "unreachable member search must report fuel exhaustion"
        );

        // #746 F0073: a complete empty result is distinguishable from exhaustion.
        let empty_g = AuditGraph::new(vec![ex_tb("http://ex.org/s", RDF_TYPE, "http://ex.org/X")]);
        let (no_step, _, exhausted_empty) = audit_cls_oo_with_stats(
            &empty_g,
            &ex_tb("http://ex.org/s", RDF_TYPE, "http://ex.org/X"),
        );
        assert!(no_step.is_none());
        assert!(
            !exhausted_empty,
            "complete empty result must not be reported as exhausted"
        );
    }

    /// #746 F0073: cls-oo fuel exhaustion is part of the audit result, not a
    /// discarded side channel. A caller must be able to tell a truncated search
    /// from a complete one that found no proof, and materialization names it.
    #[test]
    fn audit_step_surfaces_cls_oo_fuel_exhaustion() {
        // Same multi-arc cell shape as the fuel-charging test: 20 firsts and
        // 20 rests force 400 expansion pairs against a budget below 200. The
        // shared tail makes every branch a complete list, so the upstream
        // reasoner actually derives the late member types the audit must chase.
        let mut base = vec![ex_tb("http://ex.org/C", OWL_ONE_OF, "http://ex.org/L0")];
        base.push(ex_tb("http://ex.org/L1", EX_FIRST, "http://ex.org/m-tail"));
        base.push(ex_tb("http://ex.org/L1", EX_REST, EX_NIL));
        for i in 0..20 {
            base.push(ex_tb(
                "http://ex.org/L0",
                EX_FIRST,
                &format!("http://ex.org/m{i}"),
            ));
            base.push(ex_tb("http://ex.org/L0", EX_REST, "http://ex.org/L1"));
        }
        let g = AuditGraph::new(base.clone());
        // m19 is beyond the fuel budget: no proof is reachable, and the search
        // says it was truncated instead of claiming there is no proof.
        let target = ex_tb("http://ex.org/m19", RDF_TYPE, "http://ex.org/C");
        let truncated = audit_step_outcome(&g, &target);
        assert!(truncated.step.is_none());
        assert!(
            truncated.exhausted,
            "cls-oo fuel exhaustion must not be discarded by audit_step"
        );

        // A complete search reports the same absence without exhaustion.
        let empty = AuditGraph::new(vec![ex_tb("http://ex.org/s", RDF_TYPE, "http://ex.org/X")]);
        let complete = audit_step_outcome(
            &empty,
            &ex_tb("http://ex.org/s", RDF_TYPE, "http://ex.org/X"),
        );
        assert!(complete.step.is_none());
        assert!(
            !complete.exhausted,
            "a complete empty search is not exhaustion"
        );

        // Materialization propagates exhaustion as an explicit reason.
        let err = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 200_000, ReasoningProfile::OwlRl)
            .expect_err("fuel exhaustion must fail closed");
        match err {
            ReasoningMaterializeError::ProofUnavailable { reason, .. } => assert!(
                reason.contains("exhausted"),
                "the reason must name exhaustion, got: {reason}"
            ),
            other => panic!("expected ProofUnavailable, got {other:?}"),
        }
    }

    #[test]
    fn owl2rl_rule_tag_round_trip_matches_kernel() {
        // The rule set is a hand-duplicated table (Rust enum, kernel tags, Lean
        // mirror): pin its cardinality and name uniqueness so an insertion or
        // copy/paste can never drift silently (#672 P2-9).
        assert_eq!(Owl2RlRuleId::ALL.len(), 36, "W3C OWL 2 RL rule cardinality");
        let mut names: Vec<&str> = Owl2RlRuleId::ALL.iter().map(|r| r.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 36, "rule names must be unique");
        for (idx, rule) in Owl2RlRuleId::ALL.iter().enumerate() {
            let tag = rule.to_kernel_tag() as usize;
            assert_eq!(tag, idx, "tag index drift for {}", rule.as_str());
            let round = Owl2RlRuleId::from_kernel_tag(tag as u8).expect("round trip");
            assert_eq!(&round, rule);
            let k = crate::formal_kernel::kernel_rule_from_tag(tag as u8).expect("kernel tag");
            assert_eq!(k.as_str(), rule.as_str(), "kernel/rust name drift");
            assert!(
                rule.min_premise_count() >= 1 || matches!(rule, Owl2RlRuleId::OwlUniverse),
                "only owl-universe may have zero premises: {}",
                rule.as_str()
            );
        }
    }

    #[test]
    fn prp_spo2_chain_depth_boundary_256_ok_257_capped() {
        // #694: boundary at MAX_PRP_SPO2_CHAIN_DEPTH (256).
        fn build_chain(n: usize) -> (Vec<oxrdf::Triple>, oxrdf::Triple) {
            let props: Vec<String> = (0..n).map(|i| format!("http://ex.org/p{i}")).collect();
            let prop_refs: Vec<&str> = props.iter().map(|s| s.as_str()).collect();
            let mut base = list_triples("http://ex.org/L", &prop_refs);
            base.push(ex_tb(
                "http://ex.org/super",
                OWL_CHAIN_AXIOM,
                "http://ex.org/L_c0",
            ));
            // chain instance: x -p0-> n0 -p1-> n1 ... -p{n-1}-> y
            let mut cur = "http://ex.org/x".to_string();
            for (i, prop) in props.iter().enumerate() {
                let next = if i + 1 == n {
                    "http://ex.org/y".to_string()
                } else {
                    format!("http://ex.org/n{i}")
                };
                base.push(ex_tb(&cur, prop, &next));
                cur = next;
            }
            let conclusion = ex_tb("http://ex.org/x", "http://ex.org/super", "http://ex.org/y");
            (base, conclusion)
        }

        assert_eq!(MAX_PRP_SPO2_CHAIN_DEPTH, 256, "boundary constant");
        let (base256, concl256) = build_chain(256);
        let out256 = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base256, "test/ns", 200_000, ReasoningProfile::OwlRl)
            .expect("256-hop chain should materialize");
        let nt256 = nt_triple(&concl256);
        assert!(
            out256
                .inferred_triples
                .iter()
                .any(|t| nt_triple(t) == nt256),
            "256-hop prp-spo2 conclusion must be inferred"
        );

        let (base257, concl257) = build_chain(257);
        let err257 = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base257, "test/ns", 200_000, ReasoningProfile::OwlRl)
            .expect_err("257-hop chain exceeds audit depth cap and must fail closed");
        let nt257 = nt_triple(&concl257);
        match err257 {
            ReasoningMaterializeError::ProofUnavailable { triple, .. } => {
                assert_eq!(
                    triple, nt257,
                    "capped proof gap must name the 257-hop conclusion"
                );
            }
            other => panic!("expected ProofUnavailable for 257-hop cap, got {other:?}"),
        }
    }

    #[test]
    fn derivation_certificate_truncated_field_round_trips_via_serde() {
        // F0032: truncated must be persisted in the certificate.
        let cert = DerivationCertificate {
            namespace: "test/ns".to_string(),
            profile: ReasoningProfile::OwlRl,
            base_triple_count: 1,
            inferred_triple_count: 0,
            steps: vec![],
            disjointness_violations: vec![],
            certificate_sha256: "abc".to_string(),
            truncated: true,
        };
        let json = serde_json::to_string(&cert).expect("serialize");
        assert!(json.contains("\"truncated\":true"));
        let back: DerivationCertificate = serde_json::from_str(&json).expect("deserialize");
        assert!(back.truncated);
        // Backward compat: missing truncated defaults to false.
        let legacy = r#"{"namespace":"test/ns","profile":"owl-rl","base_triple_count":1,"inferred_triple_count":0,"steps":[],"disjointness_violations":[],"certificate_sha256":"abc"}"#;
        let back2: DerivationCertificate =
            serde_json::from_str(legacy).expect("legacy deserialize");
        assert!(!back2.truncated);
    }

    #[test]
    fn topo_order_steps_cycle_fallback_is_deterministic() {
        // #694/#718 F0046: cycle fallback deterministic across all 6 permutations.
        let base_nt: HashSet<String> = HashSet::new();
        let mk = |conclusion: &str, premises: &[&str]| DerivationStep {
            rule: Owl2RlRuleId::EqTrans,
            premises: premises.iter().map(|s| s.to_string()).collect(),
            conclusion: conclusion.to_string(),
        };
        let s0 = mk("http://ex.org/c", &["http://ex.org/a"]);
        let s1 = mk("http://ex.org/a", &["http://ex.org/b"]);
        let s2 = mk("http://ex.org/b", &["http://ex.org/a"]);
        let expected = vec!["http://ex.org/a", "http://ex.org/b", "http://ex.org/c"];
        let perms: Vec<[usize; 3]> = vec![
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let all = [s0, s1, s2];
        for p in perms {
            let steps = vec![all[p[0]].clone(), all[p[1]].clone(), all[p[2]].clone()];
            let ordered = topo_order_steps(steps, &base_nt).expect("cycle fallback must not error");
            let conclusions: Vec<&str> = ordered.iter().map(|s| s.conclusion.as_str()).collect();
            assert_eq!(
                conclusions, expected,
                "permutation {:?} produced different order",
                p
            );
        }
    }

    #[test]
    fn certify_owl_one_of_enumeration_with_130_members() {
        // Regression #622: >u8::MAX premises (130 members => 1 axiom + 2*130 list triples = 261 premises)
        // must be certifiable with u16 premise_count.
        let members: Vec<String> = (0..130).map(|i| format!("http://ex.org/m{i}")).collect();
        let member_refs: Vec<&str> = members.iter().map(|s| s.as_str()).collect();
        let mut base = list_triples("http://ex.org/L", &member_refs);
        base.push(ex_tb("http://ex.org/C", OWL_ONE_OF, "http://ex.org/L_c0"));
        let target = ex_tb("http://ex.org/m129", RDF_TYPE, "http://ex.org/C");
        let out = ReasoningAdapter::new()
            .materialize_owl2_rl_with_proofs(&base, "test/ns", 200_000, ReasoningProfile::OwlRl)
            .expect("130-member oneOf must certify with widened premise_count");
        let nt = nt_triple(&target);
        let step = out
            .certificate
            .steps
            .iter()
            .find(|st| st.conclusion == nt)
            .expect("membership proof present");
        assert_eq!(step.rule, Owl2RlRuleId::ClsOo);
        assert!(
            step.premises.len() > u8::MAX as usize,
            "regression requires >255 premises, got {}",
            step.premises.len()
        );
        // Persisted certificate must verify independently.
        verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base)
            .expect("persisted cert must verify for 130-member oneOf");
    }

    #[test]
    fn bounded_work_large_over_budget_closure_terminates_promptly_with_proof_closed_prefix() {
        // P1 #746 / neurostrata-5a5g: an over-budget closure must terminate
        // promptly and return a deterministic, proof-closed truncated prefix.
        //
        // Symmetric property yields one directly-certifiable inferred triple per
        // base edge (all certifiable on the first pass), so a forced-small audit
        // budget is guaranteed to exhaust before the cap is filled. This makes the
        // test discriminate the budget guard itself: removing the guard would keep
        // selecting until cap/exhaustion and never set `audit_work_budget_exhausted`.
        let n: usize = 120;
        let p = oxrdf::NamedNode::new_unchecked("http://ex.org/p");
        let rdf_type =
            oxrdf::NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let owl_sym =
            oxrdf::NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#SymmetricProperty");
        let mut base: Vec<oxrdf::Triple> = Vec::with_capacity(n + 1);
        base.push(oxrdf::Triple::new(p.clone(), rdf_type, owl_sym));
        for i in 0..n {
            base.push(oxrdf::Triple::new(
                oxrdf::NamedNode::new_unchecked(format!("http://ex.org/s{i}")),
                p.clone(),
                oxrdf::NamedNode::new_unchecked(format!("http://ex.org/o{i}")),
            ));
        }
        let adapter = ReasoningAdapter::new();
        let start = std::time::Instant::now();
        let out = adapter
            .materialize_owl2_rl_with_proofs_with_audit_budget(
                &base,
                "urn:test:bounded",
                32,
                ReasoningProfile::OwlRl,
                Some(10),
            )
            .expect("over-budget closure must return certified truncated prefix");
        let elapsed = start.elapsed();
        assert!(out.truncated, "over-budget closure must be truncated");
        assert!(
            out.audit_work_budget_exhausted,
            "forced-small audit budget must be the truncation cause"
        );
        assert!(
            out.inferred_triples.len() <= 32,
            "prefix must respect cap: {}",
            out.inferred_triples.len()
        );
        assert!(
            !out.certificate.steps.is_empty(),
            "expected some certifiable prefix triples"
        );
        verify_persisted_certificate(&out.certificate, &out.inferred_triples, &base)
            .expect("truncated prefix must be proof-closed");
        assert!(
            elapsed.as_secs() < 10,
            "bounded work must terminate promptly, took {elapsed:?}"
        );
    }

    #[test]
    fn reasoning_limit_boundary_table_covers_each_default_cap_at_and_above() {
        // #746 F0014: boundary table per ReasoningLimits cap at the actual
        // default value and default+1.
        let fp_group = |values: usize| {
            let p = "http://ex.org/p";
            let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
            for i in 0..values {
                triples.push(ex_tb(
                    "http://ex.org/x",
                    p,
                    &format!("http://ex.org/v{i:04}"),
                ));
            }
            let graph = AuditGraph::new_with_base(triples.clone(), triples.clone());
            let existing: HashSet<oxrdf::Triple> = triples.into_iter().collect();
            (graph, existing)
        };

        // max_group_values: 4096 at cap is processed, 4097 is skipped.
        // Override only the global work budget: the default group cap still
        // applies, and the tiny remaining output budget keeps the fixture small.
        let group_policy = ReasoningLimits {
            max_work_ops: usize::MAX,
            ..REASONING_LIMITS
        };
        let (graph, existing) = fp_group(REASONING_LIMITS.max_group_values);
        let mut work = 0usize;
        let (out, truncated) = same_as_post_pass(&graph, &existing, 2, &group_policy, &mut work)
            .expect("group at cap must be processed");
        assert!(
            truncated,
            "remaining output budget truncates after first pair"
        );
        assert_eq!(out.len(), 2, "at-cap group must emit the in-budget prefix");
        let (graph, existing) = fp_group(REASONING_LIMITS.max_group_values + 1);
        let mut work = 0usize;
        let (out, truncated) = same_as_post_pass(&graph, &existing, 2, &group_policy, &mut work)
            .expect("group above cap is a truncation, not an error");
        assert!(truncated, "over-cap group must flag truncation");
        assert!(out.is_empty(), "over-cap group must be skipped: {out:?}");

        // max_pairs_per_property: 65_536 pairs fit, 65_537 truncate. Use groups
        // whose cumulative pair count is exactly the cap and cap+1.
        let fp_groups = |group_sizes: &[usize]| {
            let p = "http://ex.org/p";
            let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
            for (g, &size) in group_sizes.iter().enumerate() {
                for i in 0..size {
                    triples.push(ex_tb(
                        &format!("http://ex.org/s{g}"),
                        p,
                        &format!("http://ex.org/g{g}v{i}"),
                    ));
                }
            }
            let graph = AuditGraph::new_with_base(triples.clone(), triples.clone());
            let existing: HashSet<oxrdf::Triple> = triples.into_iter().collect();
            (graph, existing)
        };
        let sizes = [362usize, 20, 3, 2, 2];
        let pairs: usize = sizes.iter().map(|n| n * (n - 1) / 2).sum();
        assert_eq!(pairs, REASONING_LIMITS.max_pairs_per_property);
        let (graph, existing) = fp_groups(&sizes);
        let mut work = 0usize;
        let (out, truncated) =
            same_as_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
                .expect("pair count at cap is in budget");
        assert!(!truncated, "pairs exactly at cap must not truncate");
        assert_eq!(
            out.len(),
            2 * REASONING_LIMITS.max_pairs_per_property,
            "at-cap property must emit every directed pair"
        );
        let mut sizes_over = sizes.to_vec();
        sizes_over.push(2);
        let (graph, existing) = fp_groups(&sizes_over);
        let mut work = 0usize;
        let (out, truncated) =
            same_as_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
                .expect("pair count above cap truncates, not errors");
        assert!(truncated, "cap+1 pairs must truncate the property");
        assert_eq!(
            out.len(),
            2 * REASONING_LIMITS.max_pairs_per_property,
            "truncated property keeps the in-cap pairs"
        );

        // max_class_size: 256-member active class is processed, 257 is skipped.
        let class_graph = |members: usize| {
            let mut triples = Vec::new();
            for i in 0..members - 1 {
                triples.push(ex_tb(
                    &format!("http://ex.org/m{i:03}"),
                    OWL_SAME_AS,
                    &format!("http://ex.org/m{:03}", i + 1),
                ));
            }
            // Generated (non-base) reverse edge activates the class.
            triples.push(ex_tb(
                &format!("http://ex.org/m{:03}", members - 1),
                OWL_SAME_AS,
                "http://ex.org/m000",
            ));
            let base = triples[..members - 1].to_vec();
            let graph = AuditGraph::new_with_base(triples.clone(), base);
            let existing: HashSet<oxrdf::Triple> = triples.into_iter().collect();
            (graph, existing)
        };
        let (graph, existing) = class_graph(REASONING_LIMITS.max_class_size);
        let mut work = 0usize;
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 2, &REASONING_LIMITS, &mut work)
                .expect("class at cap must be processed");
        assert!(truncated, "remaining output budget truncates the class");
        assert_eq!(out.len(), 2, "at-cap class emits the in-budget prefix");
        let (graph, existing) = class_graph(REASONING_LIMITS.max_class_size + 1);
        let mut work = 0usize;
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 2, &REASONING_LIMITS, &mut work)
                .expect("class above cap is a truncation, not an error");
        assert!(truncated, "over-cap class must flag truncation");
        assert!(out.is_empty(), "over-cap class must be skipped: {out:?}");

        // max_pairs_per_class: exactly 16_384 missing canonical pairs fit;
        // 16_385 truncate. The 183-member class has C(183,2)=16_653 pairs;
        // existing canonical pairs are chosen so the missing count is exact.
        let class_with_missing = |missing: usize| {
            let members = 183usize;
            let mut triples = Vec::new();
            for i in 0..members - 1 {
                triples.push(ex_tb(
                    &format!("http://ex.org/m{i:03}"),
                    OWL_SAME_AS,
                    &format!("http://ex.org/m{:03}", i + 1),
                ));
            }
            triples.push(ex_tb(
                &format!("http://ex.org/m{:03}", members - 1),
                OWL_SAME_AS,
                "http://ex.org/m000",
            ));
            let base = triples[..members - 1].to_vec();
            let graph = AuditGraph::new_with_base(triples.clone(), base);
            let mut existing: HashSet<oxrdf::Triple> = triples.into_iter().collect();
            let total = members * (members - 1) / 2;
            let present_canonical = (0..members - 1).count();
            let mut to_add = total - present_canonical - missing;
            'add: for i in 0..members {
                for j in i + 1..members {
                    let t = ex_tb(
                        &format!("http://ex.org/m{i:03}"),
                        OWL_SAME_AS,
                        &format!("http://ex.org/m{j:03}"),
                    );
                    if !existing.contains(&t) {
                        existing.insert(t);
                        to_add -= 1;
                        if to_add == 0 {
                            break 'add;
                        }
                    }
                }
            }
            assert_eq!(to_add, 0, "fixture must add exactly the planned pairs");
            (graph, existing)
        };
        let (graph, existing) = class_with_missing(REASONING_LIMITS.max_pairs_per_class);
        let mut work = 0usize;
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
                .expect("pairs at class cap are in budget");
        assert!(!truncated, "pairs exactly at class cap must not truncate");
        let same_as = out
            .iter()
            .filter(|t| t.predicate.as_str() == OWL_SAME_AS)
            .count();
        assert_eq!(same_as, REASONING_LIMITS.max_pairs_per_class);
        let (graph, existing) = class_with_missing(REASONING_LIMITS.max_pairs_per_class + 1);
        let mut work = 0usize;
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 500_000, &REASONING_LIMITS, &mut work)
                .expect("pairs above class cap truncate, not error");
        assert!(truncated, "cap+1 class pairs must truncate");
        let same_as = out
            .iter()
            .filter(|t| t.predicate.as_str() == OWL_SAME_AS)
            .count();
        assert_eq!(same_as, REASONING_LIMITS.max_pairs_per_class);

        // max_work_ops: exact cap succeeds, one more fails with the real cap.
        let mut work = 0usize;
        WorkUnit::Scan
            .charge(&REASONING_LIMITS, &mut work, REASONING_LIMITS.max_work_ops)
            .expect("exactly max_work_ops must succeed");
        let err = WorkUnit::Scan
            .charge(&REASONING_LIMITS, &mut work, 1)
            .expect_err("max_work_ops + 1 must fail closed");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => {
                assert_eq!(max_ops, REASONING_LIMITS.max_work_ops);
                assert_eq!(actual_ops, REASONING_LIMITS.max_work_ops + 1);
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }
    }

    #[test]
    fn already_present_triple_performs_no_nt_formatting() {
        // #746 F0022: existing/out hits are checked structurally before any
        // N-Triples formatting.
        let triple = ex_tb("http://ex.org/a", OWL_SAME_AS, "http://ex.org/b");
        let existing: HashSet<oxrdf::Triple> = [triple.clone()].into_iter().collect();
        reset_nt_calls();
        let mut out = CandidateOut::new();
        assert!(push_bounded_candidate(
            &mut out,
            &existing,
            triple.clone(),
            10
        ));
        assert_eq!(nt_calls(), 0, "existing hit must not format N-Triples");
        assert!(out.len() == 0);
        let mut out = CandidateOut::new();
        out.insert("preformatted".to_string(), triple.clone());
        reset_nt_calls();
        assert!(push_bounded_candidate(
            &mut out,
            &HashSet::new(),
            triple.clone(),
            10
        ));
        assert_eq!(nt_calls(), 0, "out hit must not format N-Triples");
        assert_eq!(out.len(), 1);

        // Equality closure: a fully closed class formats N-Triples only for the
        // edge scan, never per skipped pair.
        let members = [
            "http://ex.org/m0",
            "http://ex.org/m1",
            "http://ex.org/m2",
            "http://ex.org/m3",
        ];
        let mut triples = Vec::new();
        for pair in members.windows(2) {
            triples.push(ex_tb(pair[0], OWL_SAME_AS, pair[1]));
        }
        triples.push(ex_tb(members[3], OWL_SAME_AS, members[0]));
        let base = triples[..3].to_vec();
        let graph = AuditGraph::new_with_base(triples, base);
        let mut existing: HashSet<oxrdf::Triple> = HashSet::new();
        for i in 0..members.len() {
            for j in i + 1..members.len() {
                existing.insert(ex_tb(members[i], OWL_SAME_AS, members[j]));
                existing.insert(ex_tb(members[j], OWL_SAME_AS, members[i]));
            }
        }
        let edge_count = graph.triples_with_pred(OWL_SAME_AS).count();
        reset_nt_calls();
        let mut work = 0usize;
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 50_000, &REASONING_LIMITS, &mut work)
                .expect("closed class is in budget");
        assert!(!truncated);
        assert!(out.is_empty(), "closed class must emit nothing: {out:?}");
        assert_eq!(
            nt_calls(),
            edge_count,
            "closed class must format only one NT string per scanned edge, not per skipped pair"
        );
    }

    #[test]
    fn every_work_unit_charges_the_single_shared_budget() {
        // #746 F0056: every named unit charges one shared work counter.
        assert_eq!(WorkUnit::ALL.len(), 8);
        let limits = ReasoningLimits {
            max_work_ops: 5,
            ..REASONING_LIMITS
        };
        for unit in WorkUnit::ALL {
            let mut work = 0usize;
            unit.charge(&limits, &mut work, 5)
                .expect("charge exactly at cap");
            assert_eq!(work, 5, "{unit:?}");
            let err = unit
                .charge(&limits, &mut work, 1)
                .expect_err("one over cap must fail");
            match err {
                ReasoningMaterializeError::WorkBudgetExceeded {
                    max_ops,
                    actual_ops,
                } => {
                    assert_eq!(max_ops, 5);
                    assert_eq!(actual_ops, 6);
                }
                other => panic!("expected WorkBudgetExceeded, got {other:?}"),
            }
        }
        let mut work = 0usize;
        WorkUnit::Scan.charge(&limits, &mut work, 2).unwrap();
        WorkUnit::Pair.charge(&limits, &mut work, 2).unwrap();
        let err = WorkUnit::Clone
            .charge(&limits, &mut work, 2)
            .expect_err("mixed units share the same counter");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => {
                assert_eq!(max_ops, 5);
                assert_eq!(actual_ops, 6);
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }
    }

    #[test]
    fn materialize_reads_every_reasoning_limits_field() {
        // #746 F0033: every cap site reads the configured ReasoningLimits.
        let adapter = ReasoningAdapter::new();
        let fp_base = |values: &[&str]| {
            let p = "http://ex.org/p";
            let mut triples = vec![ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY)];
            for value in values {
                triples.push(ex_tb("http://ex.org/x", p, value));
            }
            triples
        };
        let base2 = fp_base(&["http://ex.org/a", "http://ex.org/b"]);
        let base3 = fp_base(&["http://ex.org/a", "http://ex.org/b", "http://ex.org/c"]);
        let default_out = adapter
            .materialize_owl2_rl_with_proofs(&base3, "test/ns", 50_000, ReasoningProfile::OwlRl)
            .expect("default limits materialize");
        assert!(!default_out.truncated);

        // max_work_ops is read by the materialization driver.
        let err = adapter
            .materialize_owl2_rl_with_proofs_with_limits(
                &base2,
                "test/ns",
                50_000,
                ReasoningProfile::OwlRl,
                ReasoningLimits {
                    max_work_ops: 1,
                    ..REASONING_LIMITS
                },
                None,
            )
            .expect_err("tiny work budget must fail closed");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded {
                max_ops,
                actual_ops,
            } => {
                assert_eq!(max_ops, 1);
                assert!(actual_ops > 1);
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }

        // The materializer threads the overridden policy into the post-pass:
        // a small budget fails inside the post-pass reporting the overridden
        // cap, not the default.
        let err = adapter
            .materialize_owl2_rl_with_proofs_with_limits(
                &base2,
                "test/ns",
                50_000,
                ReasoningProfile::OwlRl,
                ReasoningLimits {
                    max_work_ops: 5,
                    ..REASONING_LIMITS
                },
                None,
            )
            .expect_err("post-pass must observe the overridden work cap");
        match err {
            ReasoningMaterializeError::WorkBudgetExceeded { max_ops, .. } => {
                assert_eq!(max_ops, 5, "post-pass must use overridden max_work_ops");
            }
            other => panic!("expected WorkBudgetExceeded, got {other:?}"),
        }

        // max_group_values is read by same_as_post_pass.
        let p = "http://ex.org/p";
        let base3 = vec![
            ex_tb(p, RDF_TYPE, OWL_FUNCTIONAL_PROPERTY),
            ex_tb("http://ex.org/x", p, "http://ex.org/a"),
            ex_tb("http://ex.org/x", p, "http://ex.org/b"),
            ex_tb("http://ex.org/x", p, "http://ex.org/c"),
        ];
        let graph = AuditGraph::new_with_base(base3.clone(), base3.clone());
        let existing: HashSet<oxrdf::Triple> = base3.iter().cloned().collect();
        let mut work = 0usize;
        let policy = ReasoningLimits {
            max_work_ops: usize::MAX,
            max_group_values: 2,
            ..REASONING_LIMITS
        };
        let (out, truncated) = same_as_post_pass(&graph, &existing, 50_000, &policy, &mut work)
            .expect("group cap truncates, not errors");
        assert!(truncated, "overridden group cap must be observed");
        assert!(out.is_empty(), "over-cap group must be skipped: {out:?}");

        // max_pairs_per_property is read by same_as_post_pass.
        let mut work = 0usize;
        let policy = ReasoningLimits {
            max_work_ops: usize::MAX,
            max_pairs_per_property: 1,
            ..REASONING_LIMITS
        };
        let (out, truncated) = same_as_post_pass(&graph, &existing, 50_000, &policy, &mut work)
            .expect("property pair cap truncates, not errors");
        assert!(truncated, "overridden property pair cap must be observed");
        assert_eq!(out.len(), 2, "one pair (two directions) fits cap 1");

        // max_class_size is read by equality_closure_post_pass.
        let active_graph = |members: usize| {
            let mut triples = Vec::new();
            for i in 0..members - 1 {
                triples.push(ex_tb(
                    &format!("http://ex.org/m{i:03}"),
                    OWL_SAME_AS,
                    &format!("http://ex.org/m{:03}", i + 1),
                ));
            }
            triples.push(ex_tb(
                &format!("http://ex.org/m{:03}", members - 1),
                OWL_SAME_AS,
                "http://ex.org/m000",
            ));
            let base = triples[..members - 1].to_vec();
            let graph = AuditGraph::new_with_base(triples.clone(), base);
            let existing: HashSet<oxrdf::Triple> = triples.into_iter().collect();
            (graph, existing)
        };
        let (graph, existing) = active_graph(2);
        let mut work = 0usize;
        let policy = ReasoningLimits {
            max_work_ops: usize::MAX,
            max_class_size: 1,
            ..REASONING_LIMITS
        };
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 50_000, &policy, &mut work)
                .expect("class size cap truncates, not errors");
        assert!(truncated, "overridden class size cap must be observed");
        assert!(out.is_empty(), "over-cap class must be skipped: {out:?}");

        // max_pairs_per_class is read by equality_closure_post_pass.
        let (graph, existing) = active_graph(4);
        let mut work = 0usize;
        let policy = ReasoningLimits {
            max_work_ops: usize::MAX,
            max_pairs_per_class: 1,
            ..REASONING_LIMITS
        };
        let (out, truncated) =
            equality_closure_post_pass(&graph, &existing, 50_000, &policy, &mut work)
                .expect("class pair cap truncates, not errors");
        assert!(truncated, "overridden class pair cap must be observed");
        let same_as: Vec<_> = out
            .iter()
            .filter(|t| t.predicate.as_str() == OWL_SAME_AS)
            .collect();
        assert_eq!(same_as.len(), 1, "cap 1 keeps only the first missing pair");
        assert!(same_as.contains(&&ex_tb(
            "http://ex.org/m000",
            OWL_SAME_AS,
            "http://ex.org/m002"
        )));
        assert!(!out.contains(&ex_tb(
            "http://ex.org/m000",
            OWL_SAME_AS,
            "http://ex.org/m003"
        )));

        // max_audit_work_per_inferred and min_audit_work size the audit budget.
        let p = "http://ex.org/p";
        let mut sym = vec![ex_tb(p, RDF_TYPE, OWL_SYMMETRIC)];
        for i in 0..120 {
            sym.push(ex_tb(
                &format!("http://ex.org/s{i}"),
                p,
                &format!("http://ex.org/o{i}"),
            ));
        }
        let default_audit = adapter
            .materialize_owl2_rl_with_proofs(&sym, "test/ns", 32, ReasoningProfile::OwlRl)
            .expect("default audit budget materializes truncated prefix");
        assert!(default_audit.truncated);
        assert!(
            !default_audit.audit_work_budget_exhausted,
            "default audit budget is large enough for the capped prefix"
        );
        let min_read = adapter
            .materialize_owl2_rl_with_proofs_with_limits(
                &sym,
                "test/ns",
                32,
                ReasoningProfile::OwlRl,
                ReasoningLimits {
                    max_audit_work_per_inferred: 0,
                    min_audit_work: 10,
                    ..REASONING_LIMITS
                },
                None,
            )
            .expect("small audit budget returns truncated prefix");
        assert!(min_read.audit_work_budget_exhausted, "min_audit_work read");
        let per_read = adapter
            .materialize_owl2_rl_with_proofs_with_limits(
                &sym,
                "test/ns",
                32,
                ReasoningProfile::OwlRl,
                ReasoningLimits {
                    max_audit_work_per_inferred: 0,
                    min_audit_work: 0,
                    ..REASONING_LIMITS
                },
                None,
            )
            .expect("zero audit budget returns empty truncated prefix");
        assert!(
            per_read.audit_work_budget_exhausted,
            "max_audit_work_per_inferred read"
        );
    }

    #[test]
    fn owl2rl_rule_table_matches_canonical_source_and_mutation_fails() {
        // #746 F0426: src/schemas/owl2rl-rules.v1.json is the single source;
        // the generated Rust table must match it exactly.
        let source: serde_json::Value =
            serde_json::from_str(include_str!("../schemas/owl2rl-rules.v1.json"))
                .expect("canonical rule table JSON parses");
        let rows: Vec<(u8, String, String, usize)> = source["rules"]
            .as_array()
            .expect("rules array")
            .iter()
            .map(|r| {
                (
                    r["tag"].as_u64().expect("tag") as u8,
                    r["variant"].as_str().expect("variant").to_string(),
                    r["name"].as_str().expect("name").to_string(),
                    r["minPremises"].as_u64().expect("minPremises") as usize,
                )
            })
            .collect();
        let actual: Vec<(u8, String, String, usize)> = Owl2RlRuleId::ALL
            .iter()
            .map(|rule| {
                (
                    rule.to_kernel_tag(),
                    format!("{rule:?}"),
                    rule.as_str().to_string(),
                    rule.min_premise_count(),
                )
            })
            .collect();
        assert_eq!(
            actual, rows,
            "generated Owl2RlRuleId table drifted from source"
        );
        for rule in Owl2RlRuleId::ALL {
            assert_eq!(
                Owl2RlRuleId::from_kernel_tag(rule.to_kernel_tag()),
                Some(rule)
            );
        }
        // Mutation sensitivity: changing one source entry must break parity.
        let mut mutated = rows.clone();
        mutated[0].2.push_str("-mutated");
        assert_ne!(actual, mutated, "mutated table entry must fail comparison");
        let mut mutated = rows.clone();
        mutated[3].3 += 1;
        assert_ne!(
            actual, mutated,
            "mutated premise count must fail comparison"
        );
    }

    #[test]
    fn audit_budget_override_zero_is_normalized_to_production_default() {
        // Contract: a zero audit-work override can never certify a triple and
        // would silently mark every closure truncated, so it is normalized to
        // the production default. The small candidate set below keeps the
        // default budget far from exhaustion, while a literal budget of 1 is
        // guaranteed to exhaust: the two cases discriminate normalization from
        // a literal zero.
        let n: usize = 8;
        let p = oxrdf::NamedNode::new_unchecked("http://ex.org/p");
        let rdf_type =
            oxrdf::NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let owl_sym =
            oxrdf::NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#SymmetricProperty");
        let mut base: Vec<oxrdf::Triple> = Vec::with_capacity(n + 1);
        base.push(oxrdf::Triple::new(p.clone(), rdf_type, owl_sym));
        for i in 0..n {
            base.push(oxrdf::Triple::new(
                oxrdf::NamedNode::new_unchecked(format!("http://ex.org/s{i}")),
                p.clone(),
                oxrdf::NamedNode::new_unchecked(format!("http://ex.org/o{i}")),
            ));
        }
        let adapter = ReasoningAdapter::new();
        let normalized = adapter
            .materialize_owl2_rl_with_proofs_with_audit_budget(
                &base,
                "urn:test:zero-budget",
                4,
                ReasoningProfile::OwlRl,
                Some(0),
            )
            .expect("zero override must be normalized, not fail");
        let default = adapter
            .materialize_owl2_rl_with_proofs(
                &base,
                "urn:test:zero-budget",
                4,
                ReasoningProfile::OwlRl,
            )
            .expect("default materialization");
        assert!(normalized.truncated, "small cap must truncate the closure");
        assert!(
            !normalized.audit_work_budget_exhausted,
            "Some(0) must normalize to the production default, not exhaust immediately"
        );
        assert_eq!(
            normalized.inferred_triples, default.inferred_triples,
            "normalized zero override must match the production default exactly"
        );
        assert!(!normalized.inferred_triples.is_empty());

        let literal_one = adapter
            .materialize_owl2_rl_with_proofs_with_audit_budget(
                &base,
                "urn:test:zero-budget",
                4,
                ReasoningProfile::OwlRl,
                Some(1),
            )
            .expect("positive override is honored");
        assert!(
            literal_one.audit_work_budget_exhausted,
            "a literal budget of 1 must exhaust, proving positive overrides still apply"
        );
    }
}
