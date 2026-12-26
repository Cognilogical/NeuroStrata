//! Store-side ontology catalog domain (persistent ontology catalog, Task 5).
//!
//! Owns the managed-graph identities, the `metadata.ontology` memory contract,
//! source bounds and the local-only sharing policy for first-class `ontology`
//! memory rows.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::domain::validate_namespace;
use crate::rdf::shacl::embedded_ttl_shapes;
use crate::registry::registry_row_id;
use crate::traits::MemoryPayload;

pub use ontobug::ladybug::NamespaceProjectionScope;

/// Maximum Turtle source bytes for one managed ontology/registry document.
pub const MAX_ONTOLOGY_BYTES: usize = 262_144;
/// Maximum triples accepted from one managed document parse/projection input.
pub const MAX_ONTOLOGY_TRIPLES: usize = 10_000;
/// The first-class memory type carrying a managed ontology or SHACL document.
pub const ONTOLOGY_MEMORY_TYPE: &str = "ontology";
/// Shared read-only embedded SHACL graph prefix.
pub const EMBEDDED_GRAPH_PREFIX: &str = NamespaceProjectionScope::EMBEDDED_PREFIX;
/// The internal storage scope of the shared embedded SHACL graphs. It is never
/// a tenant namespace: tenant projection and Memory writes refuse it.
pub const EMBEDDED_NAMESPACE: &str = "_embedded";
/// Prefix shared by every managed ontology graph IRI.
pub const MANAGED_GRAPH_PREFIX: &str = NamespaceProjectionScope::GRAPH_PREFIX;

/// A typed, actionable refusal from the ontology catalog domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OntologyCatalogError {
    pub code: &'static str,
    pub message: String,
}

impl OntologyCatalogError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for OntologyCatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for OntologyCatalogError {}

impl From<crate::domain::ValidationError> for OntologyCatalogError {
    fn from(err: crate::domain::ValidationError) -> Self {
        Self::new("INVALID_NAMESPACE", err.to_string())
    }
}

/// The three authoritative sources a managed ontology graph can project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManagedOntologySourceKind {
    EmbeddedShacl,
    RegistryShacl,
    OntologyMemory,
}

/// A managed ontology graph IRI and the source identity behind it.
///
/// Equality and hashing are the graph identity (its IRI) only: the same graph
/// built from a row id and parsed from its IRI must not split a set or defeat
/// a `contains`, even though `parse` cannot recover the row id.
#[derive(Debug, Clone)]
pub struct ManagedOntologyGraphId {
    graph_iri: String,
    source_kind: ManagedOntologySourceKind,
    namespace_key: String,
    graph_key: String,
    source_id: String,
}

impl PartialEq for ManagedOntologyGraphId {
    fn eq(&self, other: &Self) -> bool {
        self.graph_iri == other.graph_iri
    }
}

impl Eq for ManagedOntologyGraphId {}

impl std::hash::Hash for ManagedOntologyGraphId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.graph_iri, state);
    }
}

impl ManagedOntologyGraphId {
    /// The shared embedded SHACL graph for one shipped document.
    pub fn embedded(doc_name: &str) -> Result<Self, OntologyCatalogError> {
        let canonical = embedded_ttl_shapes()
            .iter()
            .map(|(name, _)| *name)
            .find(|name| name.eq_ignore_ascii_case(doc_name))
            .ok_or_else(|| {
                OntologyCatalogError::new(
                    "UNKNOWN_EMBEDDED_SHACL",
                    format!("'{doc_name}' is not an embedded SHACL document"),
                )
            })?;
        let basename = canonical.strip_suffix(".ttl").unwrap_or(canonical);
        let slug = embedded_doc_slug(basename);
        Ok(Self {
            graph_iri: format!("{EMBEDDED_GRAPH_PREFIX}{slug}"),
            source_kind: ManagedOntologySourceKind::EmbeddedShacl,
            namespace_key: EMBEDDED_NAMESPACE.to_string(),
            // Spec §6.2: the embedded source id is the document's canonical
            // name, not the lowercased graph slug.
            source_id: canonical.to_string(),
            graph_key: slug,
        })
    }

    /// The namespace-scoped singleton registry SHACL graph.
    pub fn registry(namespace: &str) -> Result<Self, OntologyCatalogError> {
        let scope = namespace_projection_scope(namespace)?;
        let graph_iri = format!("{}registry:shacl", scope.graph_prefix);
        Self::parse(&graph_iri).ok_or_else(|| {
            OntologyCatalogError::new(
                "INVALID_NAMESPACE",
                format!("'{namespace}' cannot address a registry SHACL graph"),
            )
        })
    }

    /// The namespace-scoped registry graph carrying the registry row's actual
    /// effective id as its source identity.
    ///
    /// The graph stays keyed by namespace (the row keeps its id when it
    /// moves), but `SchemaEntry.sourceId` must name the row that was really
    /// written, not the namespace-derived formula (§6.2).
    pub fn registry_with_source(
        namespace: &str,
        effective_id: &str,
    ) -> Result<Self, OntologyCatalogError> {
        if effective_id.trim().is_empty() {
            return Err(OntologyCatalogError::new(
                "INVALID_ONTOLOGY_SOURCE_ID",
                "a registry graph id requires a non-empty effective row id",
            ));
        }
        let mut id = Self::registry(namespace)?;
        id.source_id = effective_id.to_string();
        Ok(id)
    }

    /// The namespace-scoped graph for one stored ontology memory row.
    ///
    /// `effective_id` is the id the row actually stores inside the write
    /// transaction, never the caller's pre-turn spelling.
    pub fn memory(namespace: &str, effective_id: &str) -> Result<Self, OntologyCatalogError> {
        if effective_id.trim().is_empty() {
            return Err(OntologyCatalogError::new(
                "INVALID_ONTOLOGY_SOURCE_ID",
                "an ontology memory graph id requires a non-empty effective row id",
            ));
        }
        let scope = namespace_projection_scope(namespace)?;
        let hash = sha256_hex(effective_id.as_bytes());
        let graph_iri = format!("{}memory:{hash}", scope.graph_prefix);
        let mut id = Self::parse(&graph_iri).ok_or_else(|| {
            OntologyCatalogError::new(
                "INVALID_NAMESPACE",
                format!("'{namespace}' cannot address an ontology memory graph"),
            )
        })?;
        // The IRI only carries the hash, so `parse` cannot recover the row id.
        // The effective id is the real source identity (§6.2) and is known
        // here: keep it instead of the hash.
        id.source_id = effective_id.to_string();
        Ok(id)
    }

    /// Parse a managed graph IRI back into its identity, or `None` when the IRI
    /// is not a managed ontology graph.
    pub fn parse(graph_iri: &str) -> Option<Self> {
        let rest = graph_iri.strip_prefix(MANAGED_GRAPH_PREFIX)?;
        if let Some(slug) = rest.strip_prefix("_embedded:") {
            let canonical = embedded_ttl_shapes()
                .iter()
                .map(|(name, _)| *name)
                .find(|name| {
                    embedded_doc_slug(name.strip_suffix(".ttl").unwrap_or(name)) == slug
                })?;
            let id = Self::embedded(canonical).ok()?;
            return (id.graph_iri == graph_iri).then_some(id);
        }
        let (namespace_key, graph_key) = rest.split_once(':')?;
        if namespace_key.is_empty() {
            return None;
        }
        // A managed IRI for a reserved namespace must not parse back into a
        // usable identity: projection never targets migration quarantine, and
        // the encoded spelling can hide the reserved literal.
        let namespace = percent_decode(namespace_key)?;
        if is_reserved_projection_namespace(&namespace) {
            return None;
        }
        if graph_key == "registry:shacl" {
            return Some(Self {
                graph_iri: graph_iri.to_string(),
                source_kind: ManagedOntologySourceKind::RegistryShacl,
                namespace_key: namespace_key.to_string(),
                graph_key: graph_key.to_string(),
                source_id: registry_row_id(&namespace),
            });
        }
        if let Some(hash) = graph_key.strip_prefix("memory:") {
            if is_sha256_hex(hash) {
                return Some(Self {
                    graph_iri: graph_iri.to_string(),
                    source_kind: ManagedOntologySourceKind::OntologyMemory,
                    namespace_key: namespace_key.to_string(),
                    graph_key: graph_key.to_string(),
                    source_id: hash.to_string(),
                });
            }
        }
        None
    }

    pub fn graph_iri(&self) -> &str {
        &self.graph_iri
    }

    pub fn source_kind(&self) -> ManagedOntologySourceKind {
        self.source_kind
    }

    /// The percent-encoded namespace key (`_embedded` for shared graphs).
    pub fn namespace_key(&self) -> &str {
        &self.namespace_key
    }

    /// The tenant namespace this graph belongs to, decoded; `None` for the
    /// shared embedded graphs, which belong to no tenant.
    pub fn namespace(&self) -> Option<String> {
        if self.source_kind == ManagedOntologySourceKind::EmbeddedShacl {
            return None;
        }
        percent_decode(&self.namespace_key)
    }

    /// The graph-local key: embedded slug, `registry:shacl`, or `memory:<hash>`.
    pub fn graph_key(&self) -> &str {
        &self.graph_key
    }

    /// The addressable source identity: embedded document name, registry row
    /// id, or the ontology memory id. An id parsed from a memory graph IRI can
    /// only carry the graph hash; [`Self::memory`] keeps the effective row id
    /// instead, and [`Self::registry_with_source`] the actual registry row id.
    pub fn source_id(&self) -> &str {
        &self.source_id
    }
}

/// Store-side adapter over the shared managed-graph scope.
pub fn namespace_projection_scope(
    namespace: &str,
) -> Result<NamespaceProjectionScope, OntologyCatalogError> {
    validate_projection_namespace(namespace)?;
    Ok(NamespaceProjectionScope::new(namespace))
}

/// Validate a namespace as a projection target: a real tenant namespace,
/// never a store-internal one (the migration quarantine or the shared
/// embedded storage scope). Quarantine rows are recovery evidence and are
/// readable only through the explicit recovery path; `_embedded` belongs to
/// the shared embedded SHACL graphs, which every tenant sees but none owns.
///
/// Compatibility boundary: this refuses PROJECTION only. General legacy rows
/// in a tenant literally named `_quarantine` stay readable through the
/// ordinary store paths (`a_tenant_named_like_the_old_quarantine_literal_keeps_its_rows`);
/// what they cannot do is own or refresh a managed ontology graph.
fn validate_projection_namespace(namespace: &str) -> Result<(), OntologyCatalogError> {
    validate_namespace(namespace)?;
    if is_reserved_projection_namespace(namespace) {
        return Err(OntologyCatalogError::new(
            "QUARANTINE_NAMESPACE_REFUSED",
            format!(
                "namespace '{namespace}' is reserved for store-internal use; ontology projection is refused"
            ),
        ));
    }
    Ok(())
}

/// Namespaces reserved for store-internal use: the canonical quarantine, the
/// legacy literal `_quarantine` (§13/§14 refuse `_quarantine` across
/// projection/reconcile/API), and `_embedded`, which is the storage scope of
/// the shared embedded SHACL graphs. A tenant may not own any of them. One
/// predicate so `parse` and the scope agree.
pub(crate) fn is_reserved_projection_namespace(namespace: &str) -> bool {
    namespace == crate::store::ladybug::QUARANTINE_NAMESPACE
        || namespace == "_quarantine"
        || namespace == EMBEDDED_NAMESPACE
}

/// Every managed graph a memory row can own a projection for.
///
/// The registry graph is keyed by the row's namespace, not by the row id: a
/// registry row keeps its UUID when it moves, so a relocate must drop the
/// source namespace's graph and add the destination's. Registry identity is
/// strict: metadata-marked rows and legacy exact canonical-content rows count;
/// a canonical id alone with arbitrary content does not.
pub fn managed_source_graphs(
    namespace: &str,
    effective_id: &str,
    payload: &MemoryPayload,
) -> Result<Vec<ManagedOntologyGraphId>, OntologyCatalogError> {
    let mut graphs = Vec::new();
    if payload.memory_type == ONTOLOGY_MEMORY_TYPE {
        graphs.push(ManagedOntologyGraphId::memory(namespace, effective_id)?);
    }
    if crate::registry::is_registry_row_payload(effective_id, namespace, payload) {
        let registry = ManagedOntologyGraphId::registry_with_source(namespace, effective_id)?;
        if !graphs.contains(&registry) {
            graphs.push(registry);
        }
    }
    Ok(graphs)
}

/// One managed graph to (re)project from its authoritative source document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedProjectionWrite {
    pub graph: ManagedOntologyGraphId,
    pub document: Vec<u8>,
    /// Parsed ontology contract for a memory row; `None` for the registry
    /// SHACL graph, which is always projected in the SHACL role with defaults.
    pub ontology: Option<OntologyMetadata>,
}

/// The managed graph changes one memory-row upsert implies, from its
/// pre-image to its post-image. A graph in both images is replaced rather than
/// dropped first: replacement must not trip the import-dependency refusal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedProjectionTransition {
    pub drops: Vec<ManagedOntologyGraphId>,
    pub writes: Vec<ManagedProjectionWrite>,
}

impl ManagedProjectionTransition {
    pub fn is_empty(&self) -> bool {
        self.drops.is_empty() && self.writes.is_empty()
    }
}

/// Parse/validate the managed ontology and registry payloads of one upsert
/// before it takes the write lock or mutates anything (§8.2).
pub fn validate_managed_payload(
    namespace: &str,
    effective_id: &str,
    payload: &MemoryPayload,
) -> Result<(), OntologyCatalogError> {
    if payload.memory_type == ONTOLOGY_MEMORY_TYPE {
        validate_ontology_memory_source(namespace, effective_id, payload)?;
    }
    if crate::registry::is_registry_row_payload(effective_id, namespace, payload) {
        validate_registry_shacl_source(namespace, effective_id, &payload.metadata)?;
    }
    Ok(())
}

/// Graphs a row projects in one image: an ontology row owns its memory graph,
/// a registry row owns the registry graph while it carries a SHACL document.
/// Unlike [`managed_source_graphs`] (which answers "what may exist for
/// delete"), this answers "what must exist for this image", so an image
/// without a shapes document schedules no write and a removed one a drop.
/// Registry identity is strict (`is_registry_row_payload`).
fn projection_source_graphs(
    namespace: &str,
    effective_id: &str,
    payload: &MemoryPayload,
) -> Result<Vec<ManagedOntologyGraphId>, OntologyCatalogError> {
    let mut graphs = Vec::new();
    if payload.memory_type == ONTOLOGY_MEMORY_TYPE {
        graphs.push(ManagedOntologyGraphId::memory(namespace, effective_id)?);
    }
    if crate::registry::is_registry_row_payload(effective_id, namespace, payload)
        && payload
            .metadata
            .get("shacl_shapes")
            .and_then(Value::as_str)
            .is_some()
    {
        graphs.push(ManagedOntologyGraphId::registry_with_source(
            namespace,
            effective_id,
        )?);
    }
    Ok(graphs)
}

/// The managed graph changes an upsert from `pre` to `post` must apply in the
/// same transaction as the row write.
pub fn managed_projection_transition(
    namespace: &str,
    effective_id: &str,
    pre: Option<&MemoryPayload>,
    post: &MemoryPayload,
) -> Result<ManagedProjectionTransition, OntologyCatalogError> {
    let pre_graphs = match pre {
        Some(payload) => projection_source_graphs(namespace, effective_id, payload)?,
        None => Vec::new(),
    };
    let post_graphs = projection_source_graphs(namespace, effective_id, post)?;
    let mut transition = ManagedProjectionTransition::default();
    for graph in &pre_graphs {
        if !post_graphs.contains(graph) {
            transition.drops.push(graph.clone());
        }
    }
    for graph in post_graphs {
        let write = match graph.source_kind() {
            ManagedOntologySourceKind::OntologyMemory => {
                let source = validate_ontology_memory_source(namespace, effective_id, post)?;
                ManagedProjectionWrite {
                    document: source_bytes(post).to_vec(),
                    ontology: Some(source.metadata),
                    graph,
                }
            }
            ManagedOntologySourceKind::RegistryShacl => {
                let (_, document) = registry_projection_document(namespace, effective_id, post)?
                    .ok_or_else(|| {
                        OntologyCatalogError::new(
                            "INVALID_REGISTRY_SOURCE",
                            "the registry graph is projected only from metadata.shacl_shapes",
                        )
                    })?;
                ManagedProjectionWrite {
                    graph,
                    document,
                    ontology: None,
                }
            }
            ManagedOntologySourceKind::EmbeddedShacl => continue,
        };
        transition.writes.push(write);
    }
    Ok(transition)
}

/// The managed-graph transition for one row write inside a batch.
///
/// Differs from [`managed_projection_transition`] in one way: a post-image
/// that is no longer active (retired, superseded, archived, conflicting) owns
/// no projection. Re-projecting the retired document would resurrect a graph
/// the row no longer authorizes, so the pre-image's graphs are removed
/// instead. An active post-image keeps the plain replacement semantics.
pub fn managed_batch_row_transition(
    namespace: &str,
    effective_id: &str,
    pre: Option<&MemoryPayload>,
    post: &MemoryPayload,
    active_post: bool,
) -> Result<ManagedProjectionTransition, OntologyCatalogError> {
    if active_post {
        return managed_projection_transition(namespace, effective_id, pre, post);
    }
    let drops = match pre {
        Some(pre) => managed_source_graphs(namespace, effective_id, pre)?,
        None => Vec::new(),
    };
    Ok(ManagedProjectionTransition {
        drops,
        writes: Vec::new(),
    })
}

/// The final managed-graph changes of a multi-row batch: graphs to remove and
/// graphs to project, the latter in dependency order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedBatchProjection {
    pub drops: Vec<ManagedOntologyGraphId>,
    pub writes: Vec<ManagedProjectionWrite>,
}

/// Folds row transitions into one batch plan.
///
/// Rows are applied in write order, so the last row that names a graph wins:
/// a graph written and then retired is dropped, one retired and then recreated
/// is written with its newest document. One graph therefore never appears in
/// both the drop and the write set.
#[derive(Debug, Default)]
pub struct ManagedBatchAccumulator {
    slots: BTreeMap<String, (ManagedOntologyGraphId, Option<ManagedProjectionWrite>)>,
}

impl ManagedBatchAccumulator {
    pub fn apply(&mut self, transition: ManagedProjectionTransition) {
        for graph in transition.drops {
            self.slots
                .insert(graph.graph_iri().to_string(), (graph, None));
        }
        for write in transition.writes {
            self.slots.insert(
                write.graph.graph_iri().to_string(),
                (write.graph.clone(), Some(write)),
            );
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Finish the plan: split last-wins slots into drops and writes, then order
    /// the writes so every intra-batch import comes after the graph it names.
    ///
    /// `registered` maps every catalog identity (graph IRI and ontology IRI) to
    /// the graph IRI that owns it. An import satisfied only by a graph this
    /// same plan removes fails closed instead of projecting a dangling import.
    pub fn finish(
        self,
        registered: &BTreeMap<String, String>,
    ) -> Result<ManagedBatchProjection, OntologyCatalogError> {
        let mut drops = Vec::new();
        let mut writes = Vec::new();
        for (_, (graph, slot)) in self.slots {
            match slot {
                Some(write) => writes.push(write),
                None => drops.push(graph),
            }
        }
        let dropped_graphs: BTreeSet<String> = drops
            .iter()
            .map(|graph| graph.graph_iri().to_string())
            .collect();
        let dropped: BTreeSet<String> = registered
            .iter()
            .filter(|(_, owner)| dropped_graphs.contains(*owner))
            .map(|(identity, _)| identity.clone())
            .chain(dropped_graphs.iter().cloned())
            .collect();
        let writes = order_batch_projection_writes(writes, registered, &dropped)?;
        Ok(ManagedBatchProjection { drops, writes })
    }
}

/// Order batch ontology writes dependency-first after proving every import
/// resolves inside the batch or the catalog.
///
/// Fails closed on an ambiguous identity (two graphs projecting the same
/// ontology IRI), a missing import, or an import cycle. Deterministic: ready
/// graphs are emitted in graph-IRI order.
fn order_batch_projection_writes(
    writes: Vec<ManagedProjectionWrite>,
    registered: &BTreeMap<String, String>,
    dropped: &BTreeSet<String>,
) -> Result<Vec<ManagedProjectionWrite>, OntologyCatalogError> {
    struct Node {
        write: ManagedProjectionWrite,
        imports: Vec<String>,
    }

    // Identity -> graph IRI. An identity is anything an `owl:imports` object
    // may name and `SchemaGraph::is_named` would match: the graph IRI, the
    // declared ontology IRI and every `a owl:Ontology` subject.
    let mut identity_owner: BTreeMap<String, String> = BTreeMap::new();
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    for write in writes {
        let graph = write.graph.graph_iri().to_string();
        let mut identities = vec![graph.clone()];
        let mut imports = Vec::new();
        if let Some(metadata) = &write.ontology {
            let triples = parse_ontology_source(&write.document)?;
            imports = effective_imports(metadata, &triples);
            if let Some(iri) = &metadata.ontology_iri {
                identities.push(iri.clone());
            }
            for triple in &triples {
                if triple.predicate.as_str() == ontobug::registry::RDF_TYPE {
                    if let oxrdf::Term::NamedNode(object) = &triple.object {
                        if object.as_str() == ontobug::registry::owl::ONTOLOGY {
                            if let oxrdf::NamedOrBlankNode::NamedNode(subject) = &triple.subject {
                                identities.push(subject.as_str().to_string());
                            }
                        }
                    }
                }
            }
        }
        for identity in identities {
            if let Some(previous) = identity_owner.insert(identity.clone(), graph.clone()) {
                if previous != graph {
                    return Err(OntologyCatalogError::new(
                        "DUPLICATE_ONTOLOGY_IDENTITY",
                        format!(
                            "duplicate ontology identity '{identity}' in one batch: graphs <{previous}> and <{graph}> would project the same ontology"
                        ),
                    ));
                }
            }
        }
        nodes.insert(graph, Node { write, imports });
    }

    let mut dependencies: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (graph, node) in &nodes {
        let mut required = BTreeSet::new();
        for import in &node.imports {
            if let Some(target) = identity_owner.get(import) {
                required.insert(target.clone());
            } else if dropped.contains(import)
                || registered
                    .get(import)
                    .is_some_and(|owner| dropped.contains(owner))
            {
                return Err(OntologyCatalogError::new(
                    "MISSING_ONTOLOGY_IMPORT",
                    format!(
                        "missing import: ontology graph <{graph}> imports <{import}>, which this batch removes"
                    ),
                ));
            } else if !registered.contains_key(import) {
                return Err(OntologyCatalogError::new(
                    "MISSING_ONTOLOGY_IMPORT",
                    format!(
                        "missing import: ontology graph <{graph}> imports <{import}>, which is neither registered nor part of this batch"
                    ),
                ));
            }
        }
        dependencies.insert(graph.clone(), required);
    }

    let mut ordered = Vec::with_capacity(nodes.len());
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    loop {
        let ready: Vec<String> = dependencies
            .iter()
            .filter(|(_, required)| required.iter().all(|dep| emitted.contains(dep)))
            .map(|(graph, _)| graph.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for graph in ready {
            dependencies.remove(&graph);
            emitted.insert(graph.clone());
            ordered.push(nodes.remove(&graph).expect("ready node exists").write);
        }
    }
    if !dependencies.is_empty() {
        return Err(OntologyCatalogError::new(
            "ONTOLOGY_IMPORT_CYCLE",
            format!(
                "import cycle among ontology graphs {}",
                dependencies
                    .keys()
                    .map(|graph| format!("<{graph}>"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    Ok(ordered)
}

/// The authoritative projection document for an ontology memory row, if the
/// row is one. `None` means the row owns no managed ontology projection.
pub fn ontology_projection_document(
    namespace: &str,
    effective_id: &str,
    payload: &MemoryPayload,
) -> Result<Option<(ManagedOntologyGraphId, Vec<u8>, OntologyMetadata)>, OntologyCatalogError> {
    if payload.memory_type != ONTOLOGY_MEMORY_TYPE {
        return Ok(None);
    }
    let source = validate_ontology_memory_source(namespace, effective_id, payload)?;
    Ok(Some((
        source.graph,
        source_bytes(payload).to_vec(),
        source.metadata,
    )))
}

/// The authoritative projection document for a registry row's SHACL source.
/// `None` means the row is not a registry row for this namespace/id or carries
/// no shapes document to project.
pub fn registry_projection_document(
    namespace: &str,
    effective_id: &str,
    payload: &MemoryPayload,
) -> Result<Option<(ManagedOntologyGraphId, Vec<u8>)>, OntologyCatalogError> {
    if !crate::registry::is_registry_row_payload(effective_id, namespace, payload) {
        return Ok(None);
    }
    let Some(source) = payload.metadata.get("shacl_shapes").and_then(Value::as_str) else {
        return Ok(None);
    };
    let graph = ManagedOntologyGraphId::registry_with_source(namespace, effective_id)?;
    Ok(Some((graph, source.as_bytes().to_vec())))
}

fn embedded_doc_slug(basename: &str) -> String {
    let lower = basename.to_ascii_lowercase();
    let mut out = String::with_capacity(lower.len());
    for byte in lower.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn percent_decode(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_value(bytes[i + 1])?;
            let lo = hex_value(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Deterministic SHA-256 hex digest (lowercase, 64 characters).
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;

    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        write!(out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

/// The Turtle source bytes of an ontology row: `payload.content`.
pub fn source_bytes(payload: &MemoryPayload) -> &[u8] {
    payload.content.as_bytes()
}

/// Parse ontology source as Turtle, rejecting invalid UTF-8/syntax.
/// Enforces the triple-count bound during parsing to avoid unbounded allocation.
pub fn parse_ontology_source(source: &[u8]) -> Result<Vec<oxrdf::Triple>, OntologyCatalogError> {
    let mut triples = Vec::with_capacity(32);
    for triple in oxttl::TurtleParser::new().for_slice(source) {
        let triple = triple.map_err(|err| {
            OntologyCatalogError::new(
                "INVALID_ONTOLOGY_SYNTAX",
                format!("invalid Turtle ontology source: {err}"),
            )
        })?;
        triples.push(triple);
        if triples.len() > MAX_ONTOLOGY_TRIPLES {
            return Err(OntologyCatalogError::new(
                "ONTOLOGY_TOO_MANY_TRIPLES",
                format!("ontology source exceeds {MAX_ONTOLOGY_TRIPLES} triples during parsing"),
            ));
        }
    }
    Ok(triples)
}

/// The number of lossless `Statement` rows one Turtle document projects into
/// its managed graph.
///
/// The parser is configured exactly like the projection: the graph IRI is the
/// base IRI, so relative IRIs resolve to the same terms `add_on` stores. Rows
/// are deduplicated by the projection's own `(subject, predicate, object)`
/// identity, so a document that repeats a triple expects one row, not two.
/// Zero is a legitimate answer for a document with no triples.
pub fn projected_statement_count(
    graph_iri: &str,
    source: &[u8],
) -> Result<usize, OntologyCatalogError> {
    let parser = oxttl::TurtleParser::new()
        .with_base_iri(graph_iri)
        .map_err(|error| {
            OntologyCatalogError::new(
                "INVALID_ONTOLOGY_GRAPH",
                format!("invalid ontology graph IRI '{graph_iri}': {error}"),
            )
        })?;
    let mut statements = BTreeSet::new();
    for triple in parser.for_slice(source) {
        let triple = triple.map_err(|err| {
            OntologyCatalogError::new(
                "INVALID_ONTOLOGY_SYNTAX",
                format!("invalid Turtle ontology source: {err}"),
            )
        })?;
        statements.insert((
            triple.subject.to_string(),
            triple.predicate.to_string(),
            triple.object.to_string(),
        ));
        if statements.len() > MAX_ONTOLOGY_TRIPLES {
            return Err(OntologyCatalogError::new(
                "ONTOLOGY_TOO_MANY_TRIPLES",
                format!("ontology source exceeds {MAX_ONTOLOGY_TRIPLES} triples during parsing"),
            ));
        }
    }
    Ok(statements.len())
}

/// Fail-closed size/triple-count bounds for one managed document.
pub fn check_ontology_source_bounds(
    source: &[u8],
    triple_count: usize,
) -> Result<(), OntologyCatalogError> {
    if source.len() > MAX_ONTOLOGY_BYTES {
        return Err(OntologyCatalogError::new(
            "ONTOLOGY_TOO_LARGE",
            format!(
                "ontology source is {} bytes; the maximum is {MAX_ONTOLOGY_BYTES} (256 KiB)",
                source.len()
            ),
        ));
    }
    if triple_count > MAX_ONTOLOGY_TRIPLES {
        return Err(OntologyCatalogError::new(
            "ONTOLOGY_TOO_MANY_TRIPLES",
            format!(
                "ontology source has {triple_count} triples; the maximum is {MAX_ONTOLOGY_TRIPLES}"
            ),
        ));
    }
    Ok(())
}

/// The effective import set: `metadata.ontology.imports` unioned with parsed
/// `owl:imports` IRIs, deduplicated in deterministic sorted order.
pub fn effective_imports(metadata: &OntologyMetadata, triples: &[oxrdf::Triple]) -> Vec<String> {
    let mut imports: BTreeSet<String> = metadata.imports.iter().cloned().collect();
    for triple in triples {
        if triple.predicate.as_str() == OWL_IMPORTS {
            if let oxrdf::Term::NamedNode(node) = &triple.object {
                imports.insert(node.as_str().to_string());
            }
        }
    }
    imports.into_iter().collect()
}

const OWL_IMPORTS: &str = "http://www.w3.org/2002/07/owl#imports";

impl ManagedOntologySourceKind {
    /// The stable wire name used by catalog reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmbeddedShacl => "embedded_shacl",
            Self::RegistryShacl => "registry_shacl",
            Self::OntologyMemory => "ontology_memory",
        }
    }
}

/// Supported source formats for an ontology memory row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OntologyFormat {
    Turtle,
}

impl OntologyFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turtle => "turtle",
        }
    }
}

/// Whether the row contributes OWL/RDFS assertions or SHACL shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OntologySchemaRole {
    Ontology,
    Shacl,
}

impl OntologySchemaRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ontology => "ontology",
            Self::Shacl => "shacl",
        }
    }
}

/// Parsed `metadata.ontology` contract. Unknown extra keys are ignored (and
/// left untouched in the stored metadata) for forward compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OntologyMetadata {
    pub format: OntologyFormat,
    pub schema_role: OntologySchemaRole,
    pub ontology_iri: Option<String>,
    pub version: Option<String>,
    pub imports: Vec<String>,
    pub applies_to: Vec<String>,
}

impl Default for OntologyMetadata {
    fn default() -> Self {
        Self {
            format: OntologyFormat::Turtle,
            schema_role: OntologySchemaRole::Ontology,
            ontology_iri: None,
            version: None,
            imports: Vec::new(),
            applies_to: Vec::new(),
        }
    }
}

impl OntologyMetadata {
    /// Parse and validate `metadata.ontology`; absent means all defaults.
    pub fn from_metadata(metadata: &Value) -> Result<Self, OntologyCatalogError> {
        let Some(envelope) = metadata.get("ontology") else {
            return Ok(Self::default());
        };
        let envelope = envelope.as_object().ok_or_else(|| {
            OntologyCatalogError::new(
                "INVALID_ONTOLOGY_METADATA",
                "metadata.ontology must be an object",
            )
        })?;
        let mut out = Self::default();
        if let Some(value) = envelope.get("format") {
            let raw = value.as_str().ok_or_else(|| {
                OntologyCatalogError::new(
                    "INVALID_ONTOLOGY_FORMAT",
                    "metadata.ontology.format must be a string",
                )
            })?;
            if !raw.eq_ignore_ascii_case("turtle") && !raw.eq_ignore_ascii_case("ttl") {
                return Err(OntologyCatalogError::new(
                    "INVALID_ONTOLOGY_FORMAT",
                    format!("unsupported ontology format '{raw}'; supported: turtle, ttl"),
                ));
            }
            out.format = OntologyFormat::Turtle;
        }
        if let Some(value) = envelope.get("schema_role") {
            let raw = value.as_str().ok_or_else(|| {
                OntologyCatalogError::new(
                    "INVALID_ONTOLOGY_SCHEMA_ROLE",
                    "metadata.ontology.schema_role must be a string",
                )
            })?;
            out.schema_role = match raw {
                "ontology" => OntologySchemaRole::Ontology,
                "shacl" => OntologySchemaRole::Shacl,
                other => {
                    return Err(OntologyCatalogError::new(
                        "INVALID_ONTOLOGY_SCHEMA_ROLE",
                        format!(
                            "unsupported ontology schema_role '{other}'; supported: ontology, shacl"
                        ),
                    ));
                }
            };
        }
        out.ontology_iri = optional_string(envelope, "ontology_iri")?;
        out.version = optional_string(envelope, "version")?;
        out.imports = string_array(envelope, "imports")?;
        out.applies_to = string_array(envelope, "applies_to")?;
        Ok(out)
    }
}

fn optional_string(
    envelope: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, OntologyCatalogError> {
    match envelope.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(OntologyCatalogError::new(
            "INVALID_ONTOLOGY_METADATA",
            format!("metadata.ontology.{key} must be a string"),
        )),
    }
}

fn string_array(
    envelope: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, OntologyCatalogError> {
    match envelope.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    OntologyCatalogError::new(
                        "INVALID_ONTOLOGY_METADATA",
                        format!("metadata.ontology.{key} must be an array of strings"),
                    )
                })
            })
            .collect(),
        Some(_) => Err(OntologyCatalogError::new(
            "INVALID_ONTOLOGY_METADATA",
            format!("metadata.ontology.{key} must be an array of strings"),
        )),
    }
}

/// A managed ontology document that passed the memory contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedOntologySource {
    pub graph: ManagedOntologyGraphId,
    pub metadata: OntologyMetadata,
    pub sha256: String,
    pub triple_count: usize,
    pub imports: Vec<String>,
}

/// Validate one ontology memory row end to end and return its managed graph
/// identity plus the parsed document facts.
pub fn validate_ontology_memory_source(
    namespace: &str,
    effective_id: &str,
    payload: &MemoryPayload,
) -> Result<ManagedOntologySource, OntologyCatalogError> {
    let metadata = OntologyMetadata::from_metadata(&payload.metadata)?;
    let source = source_bytes(payload);
    // Enforce byte-bound before parsing: avoid allocating arbitrary-size input
    // for oversize sources.
    check_ontology_source_bounds(source, 0)?;
    let triples = parse_ontology_source(source)?;
    check_ontology_source_bounds(source, triples.len())?;
    let imports = effective_imports(&metadata, &triples);
    Ok(ManagedOntologySource {
        graph: ManagedOntologyGraphId::memory(namespace, effective_id)?,
        metadata,
        sha256: sha256_hex(source),
        triple_count: triples.len(),
        imports,
    })
}

/// Validate the registry's SHACL document when the registry row carries one.
pub fn validate_registry_shacl_source(
    namespace: &str,
    effective_id: &str,
    registry_metadata: &Value,
) -> Result<Option<ManagedOntologySource>, OntologyCatalogError> {
    let graph = ManagedOntologyGraphId::registry_with_source(namespace, effective_id)?;
    let Some(source) = registry_metadata
        .get("shacl_shapes")
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let source = source.as_bytes();
    // Enforce byte-bound before parsing: avoid allocating arbitrary-size input
    // for oversize sources.
    check_ontology_source_bounds(source, 0)?;
    let triples = parse_ontology_source(source)?;
    check_ontology_source_bounds(source, triples.len())?;
    let metadata = OntologyMetadata::from_metadata(registry_metadata)?;
    Ok(Some(ManagedOntologySource {
        graph,
        imports: effective_imports(&metadata, &triples),
        metadata,
        sha256: sha256_hex(source),
        triple_count: triples.len(),
    }))
}

/// Error code for every catalog read answered before the catalog exists.
pub const CATALOG_UNINITIALIZED: &str = "CATALOG_UNINITIALIZED";
/// The authoritative source exists but no `SchemaEntry`/projection does.
pub const DRIFT_MISSING_PROJECTION: &str = "missing_projection";
/// The stored digest differs from the authoritative source's digest.
pub const DRIFT_STALE_HASH: &str = "stale_hash";
/// A projection is registered but its authoritative source is gone.
pub const DRIFT_MISSING_SOURCE: &str = "missing_source";
/// The authoritative source exists but cannot be projected (bad syntax/bounds).
pub const DRIFT_INVALID_SOURCE: &str = "invalid_source";

/// Default and maximum page size for `graphs` and `status.include_graphs`.
pub const DEFAULT_CATALOG_GRAPH_LIMIT: u32 = 100;
pub const MAX_CATALOG_GRAPH_LIMIT: u32 = 1000;

/// One of the four unified catalog actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogAction {
    Status,
    Verify,
    Project,
    Graphs,
}

impl CatalogAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Verify => "verify",
            Self::Project => "project",
            Self::Graphs => "graphs",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "status" => Some(Self::Status),
            "verify" => Some(Self::Verify),
            "project" => Some(Self::Project),
            "graphs" => Some(Self::Graphs),
            _ => None,
        }
    }
}

/// How an explicit `project` treats already-matching managed graphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogProjectMode {
    /// Skip matching SHA-256/projector versions, repair drift only.
    Reconcile,
    /// Drop the selected managed graphs before rebuilding them.
    Rebuild,
}

impl CatalogProjectMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reconcile => "reconcile",
            Self::Rebuild => "rebuild",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "reconcile" => Some(Self::Reconcile),
            "rebuild" => Some(Self::Rebuild),
            _ => None,
        }
    }
}

/// The authoritative inputs an explicit `project` reconciles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogProjectSource {
    All,
    Embedded,
    Registry,
    OntologyMemory,
}

impl CatalogProjectSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Embedded => "embedded",
            Self::Registry => "registry",
            Self::OntologyMemory => "ontology_memory",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "embedded" => Some(Self::Embedded),
            "registry" => Some(Self::Registry),
            "ontology_memory" => Some(Self::OntologyMemory),
            _ => None,
        }
    }

    pub fn includes(self, kind: ManagedOntologySourceKind) -> bool {
        match self {
            Self::All => true,
            Self::Embedded => kind == ManagedOntologySourceKind::EmbeddedShacl,
            Self::Registry => kind == ManagedOntologySourceKind::RegistryShacl,
            Self::OntologyMemory => kind == ManagedOntologySourceKind::OntologyMemory,
        }
    }
}

/// Bounded arguments of one `status`/`verify`/`graphs` read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogReadRequest {
    pub action: CatalogAction,
    pub include_graphs: bool,
    pub limit: Option<u32>,
    pub graph_iri: Option<String>,
    pub source_id: Option<String>,
    pub prefix: Option<String>,
}

impl CatalogReadRequest {
    pub fn status(include_graphs: bool, limit: Option<u32>) -> Self {
        Self {
            action: CatalogAction::Status,
            include_graphs,
            limit,
            graph_iri: None,
            source_id: None,
            prefix: None,
        }
    }

    pub fn verify(graph_iri: Option<String>, source_id: Option<String>) -> Self {
        Self {
            action: CatalogAction::Verify,
            include_graphs: false,
            limit: None,
            graph_iri,
            source_id,
            prefix: None,
        }
    }

    pub fn graphs(prefix: Option<String>, limit: Option<u32>) -> Self {
        Self {
            action: CatalogAction::Graphs,
            include_graphs: true,
            limit,
            graph_iri: None,
            source_id: None,
            prefix,
        }
    }

    /// Default 100, maximum 1000; a zero or oversize request is clamped so the
    /// page size is always bounded and never empty by accident.
    pub fn graph_limit(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_CATALOG_GRAPH_LIMIT)
            .clamp(1, MAX_CATALOG_GRAPH_LIMIT) as usize
    }
}

/// One managed graph as `status`/`graphs` report it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogGraphEntry {
    pub graph_iri: String,
    pub source_kind: String,
    pub source_id: String,
    pub projector_version: String,
    pub sha256: String,
    pub drift: Vec<String>,
}

impl CatalogGraphEntry {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "graph_iri": self.graph_iri,
            "sourceKind": self.source_kind,
            "sourceId": self.source_id,
            "projectorVersion": self.projector_version,
            "sha256": self.sha256,
            "drift": self.drift,
        })
    }
}

/// One `verify` finding: a graph and exactly one drift code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogDriftFinding {
    pub graph_iri: String,
    pub source_kind: String,
    pub source_id: String,
    pub code: String,
}

impl CatalogDriftFinding {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "graph_iri": self.graph_iri,
            "sourceKind": self.source_kind,
            "sourceId": self.source_id,
            "drift": self.code,
        })
    }
}

/// The exact absent-catalog reply for a read action (spec §11.5): the fresh
/// path answers truthfully and creates no database, lock, table or projection.
pub fn catalog_uninitialized_reply(action: CatalogAction, namespace: &str) -> Value {
    match action {
        CatalogAction::Verify => serde_json::json!({
            "action": action.as_str(),
            "namespace": namespace,
            "initialized": false,
            "ok": false,
            "drift": [],
            "error": {
                "code": CATALOG_UNINITIALIZED,
            },
        }),
        _ => serde_json::json!({
            "action": action.as_str(),
            "namespace": namespace,
            "initialized": false,
            "ok": true,
            "graphs": [],
        }),
    }
}

/// The initialized read reply shared by all three surfaces.
pub fn catalog_read_reply(
    action: CatalogAction,
    namespace: &str,
    entries: &[CatalogGraphEntry],
    drift: &[CatalogDriftFinding],
    include_graphs: bool,
) -> Value {
    let ok = action != CatalogAction::Verify || drift.is_empty();
    let mut reply = serde_json::json!({
        "action": action.as_str(),
        "namespace": namespace,
        "initialized": true,
        "ok": ok,
    });
    match action {
        CatalogAction::Status => {
            reply["graph_count"] = serde_json::json!(entries.len());
            // Present exactly when requested, even for an empty page: a
            // caller that asked for graphs must not have to tell "none" from
            // "field missing".
            if include_graphs {
                reply["graphs"] =
                    Value::Array(entries.iter().map(CatalogGraphEntry::to_json).collect());
            }
        }
        CatalogAction::Graphs => {
            reply["graphs"] =
                Value::Array(entries.iter().map(CatalogGraphEntry::to_json).collect());
        }
        CatalogAction::Verify => {
            reply["drift"] = Value::Array(drift.iter().map(CatalogDriftFinding::to_json).collect());
        }
        CatalogAction::Project => {}
    }
    reply
}

/// The uniform refusal reply: every action answers it before touching the
/// catalog, so a refused request creates no `SchemaEntry` or projection row.
pub fn catalog_refused_reply(
    action: CatalogAction,
    namespace: &str,
    code: &str,
    message: &str,
) -> Value {
    serde_json::json!({
        "action": action.as_str(),
        "namespace": namespace,
        "initialized": false,
        "ok": false,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

/// Every shared embedded SHACL graph with its shipped document, in manifest
/// order. Embedded graphs are stored once and readable from every namespace.
pub fn embedded_manifest() -> Vec<(ManagedOntologyGraphId, Vec<u8>)> {
    embedded_ttl_shapes()
        .iter()
        .filter_map(|(name, ttl)| {
            ManagedOntologyGraphId::embedded(name)
                .ok()
                .map(|graph| (graph, ttl.as_bytes().to_vec()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ontology_graph_ids_are_deterministic_and_percent_encoded() {
        assert_eq!(
            NamespaceProjectionScope::new("team/alpha").namespace_key,
            "team%2Falpha"
        );

        let registry = ManagedOntologyGraphId::registry("team.alpha").expect("valid namespace");
        assert_eq!(
            registry.graph_iri(),
            "urn:neurostrata:ontology:team.alpha:registry:shacl"
        );
        assert_eq!(
            registry.source_kind(),
            ManagedOntologySourceKind::RegistryShacl
        );
        assert_eq!(registry.namespace_key(), "team.alpha");
        assert_eq!(registry.graph_key(), "registry:shacl");
        assert_eq!(registry.source_id(), registry_row_id("team.alpha"));
        assert_eq!(
            ManagedOntologyGraphId::registry("team.alpha").unwrap(),
            registry,
            "same input must build the same id"
        );

        let embedded =
            ManagedOntologyGraphId::embedded("Memory-Shapes.V1.TTL").expect("known embedded doc");
        assert_eq!(
            embedded.graph_iri(),
            "urn:neurostrata:ontology:_embedded:memory-shapes.v1"
        );
        assert_eq!(
            embedded.source_kind(),
            ManagedOntologySourceKind::EmbeddedShacl
        );
        assert_eq!(
            embedded.source_id(),
            "memory-shapes.v1.ttl",
            "the embedded source id is the canonical document name"
        );
        assert_eq!(
            embedded.graph_key(),
            "memory-shapes.v1",
            "the graph key stays the slug"
        );

        let memory =
            ManagedOntologyGraphId::memory("team.alpha", "row-effective-id").expect("valid id");
        let hash = sha256_hex(b"row-effective-id");
        assert_eq!(hash.len(), 64);
        assert_eq!(
            memory.graph_iri(),
            format!("urn:neurostrata:ontology:team.alpha:memory:{hash}")
        );
        assert_eq!(
            memory,
            ManagedOntologyGraphId::memory("team.alpha", "row-effective-id").unwrap()
        );
        assert_ne!(
            memory,
            ManagedOntologyGraphId::memory("team.alpha", "other-effective-id").unwrap()
        );

        for id in [&registry, &embedded, &memory] {
            let parsed = ManagedOntologyGraphId::parse(id.graph_iri()).expect("managed IRI parses");
            assert_eq!(parsed.graph_iri(), id.graph_iri());
            assert_eq!(parsed.source_kind(), id.source_kind());
            assert_eq!(parsed.namespace_key(), id.namespace_key());
            assert_eq!(parsed.graph_key(), id.graph_key());
        }
        // A memory graph IRI carries only the id hash, so parsing cannot
        // recover the effective row id; the writer that built it keeps the id
        // as the source identity (§6.2).
        assert_eq!(memory.source_id(), "row-effective-id");
        assert_eq!(
            ManagedOntologyGraphId::parse(memory.graph_iri())
                .expect("managed IRI parses")
                .source_id(),
            hash
        );
        assert_eq!(
            ManagedOntologyGraphId::parse("urn:neurostrata:ontology:team.alpha:other:x"),
            None
        );
        assert_eq!(ManagedOntologyGraphId::parse("https://example.org/"), None);

        let scope = namespace_projection_scope("team.alpha").expect("valid namespace");
        assert_eq!(scope.graph_prefix, "urn:neurostrata:ontology:team.alpha:");
        assert_eq!(scope.embedded_prefix, EMBEDDED_GRAPH_PREFIX);
    }

    #[test]
    fn managed_graph_parse_rejects_reserved_namespaces() {
        let hash = sha256_hex(b"row");
        for reserved in [
            crate::store::ladybug::QUARANTINE_NAMESPACE,
            "_quarantine",
            EMBEDDED_NAMESPACE,
        ] {
            assert!(
                ManagedOntologyGraphId::parse(&format!(
                    "urn:neurostrata:ontology:{reserved}:registry:shacl"
                ))
                .is_none(),
                "registry graph of reserved namespace '{reserved}' must not parse"
            );
            assert!(
                ManagedOntologyGraphId::parse(&format!(
                    "urn:neurostrata:ontology:{reserved}:memory:{hash}"
                ))
                .is_none(),
                "memory graph of reserved namespace '{reserved}' must not parse"
            );
        }
        // The percent-encoded spelling hides the same reserved literal.
        assert!(
            ManagedOntologyGraphId::parse("urn:neurostrata:ontology:_%71uarantine:registry:shacl")
                .is_none(),
            "percent-decoding exposes the reserved literal"
        );
    }

    #[test]
    fn managed_graph_identity_ignores_the_source_id() {
        use std::collections::HashSet;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        fn identity_hash(id: &ManagedOntologyGraphId) -> u64 {
            let mut hasher = DefaultHasher::new();
            id.hash(&mut hasher);
            hasher.finish()
        }

        let memory =
            ManagedOntologyGraphId::memory("team.alpha", "row-effective-id").expect("valid id");
        let parsed = ManagedOntologyGraphId::parse(memory.graph_iri()).expect("managed IRI parses");
        // One graph, two ways to know it: the IRI cannot carry the row id.
        assert_ne!(
            memory.source_id(),
            parsed.source_id(),
            "the parsed id can only carry the graph hash"
        );
        assert_eq!(
            memory, parsed,
            "equality is graph identity, never provenance"
        );
        assert_eq!(
            identity_hash(&memory),
            identity_hash(&parsed),
            "equal ids must hash equally"
        );
        let mut set = HashSet::new();
        set.insert(memory.clone());
        assert!(
            set.contains(&parsed),
            "a set must not split one graph by provenance"
        );
        assert_ne!(
            memory,
            ManagedOntologyGraphId::memory("team.alpha", "other-effective-id").unwrap(),
            "different graphs stay different"
        );
    }

    #[test]
    fn ontology_metadata_contract_defaults_and_rejects_invalid_known_fields() {
        let defaults = OntologyMetadata::from_metadata(&json!({})).expect("absent is defaulted");
        assert_eq!(defaults.format, OntologyFormat::Turtle);
        assert_eq!(defaults.schema_role, OntologySchemaRole::Ontology);
        assert!(defaults.imports.is_empty());
        assert!(defaults.applies_to.is_empty());
        assert_eq!(defaults.ontology_iri, None);
        assert_eq!(defaults.version, None);

        let alias =
            OntologyMetadata::from_metadata(&json!({"ontology": {"format": "TTL"}})).unwrap();
        assert_eq!(alias.format, OntologyFormat::Turtle);

        let full = OntologyMetadata::from_metadata(&json!({"ontology": {
            "format": "turtle",
            "schema_role": "shacl",
            "ontology_iri": "https://example.org/o",
            "version": "1.2",
            "imports": ["urn:a"],
            "applies_to": ["urn:g"],
            "future_key": {"kept": true}
        }}))
        .expect("unknown keys are ignored for forward compatibility");
        assert_eq!(full.schema_role, OntologySchemaRole::Shacl);
        assert_eq!(full.ontology_iri.as_deref(), Some("https://example.org/o"));
        assert_eq!(full.version.as_deref(), Some("1.2"));
        assert_eq!(full.imports, vec!["urn:a"]);
        assert_eq!(full.applies_to, vec!["urn:g"]);

        for bad in [
            json!({"ontology": "turtle"}),
            json!({"ontology": {"format": "jsonld"}}),
            json!({"ontology": {"schema_role": "data"}}),
            json!({"ontology": {"ontology_iri": 7}}),
            json!({"ontology": {"version": false}}),
            json!({"ontology": {"imports": "urn:a"}}),
            json!({"ontology": {"imports": ["urn:a", 1]}}),
            json!({"ontology": {"applies_to": {}}}),
        ] {
            let err = OntologyMetadata::from_metadata(&bad)
                .expect_err(&format!("{bad} must be rejected"));
            assert!(!err.message.is_empty(), "{bad}");
        }
        let format_err =
            OntologyMetadata::from_metadata(&json!({"ontology": {"format": "jsonld"}}))
                .unwrap_err();
        assert_eq!(format_err.code, "INVALID_ONTOLOGY_FORMAT");
    }

    #[test]
    fn ontology_source_bounds_reject_oversize_and_over_triple_count() {
        let ttl = b"@prefix ex: <https://example.org/> .\nex:a ex:b ex:c .\n";
        let triples = parse_ontology_source(ttl).expect("valid Turtle");
        assert_eq!(triples.len(), 1);
        check_ontology_source_bounds(ttl, triples.len()).expect("within bounds");

        let oversize = vec![b' '; MAX_ONTOLOGY_BYTES + 1];
        let err = check_ontology_source_bounds(&oversize, 0).unwrap_err();
        assert_eq!(err.code, "ONTOLOGY_TOO_LARGE");
        assert!(err.message.contains("262144"), "{}", err.message);

        let err = check_ontology_source_bounds(ttl, MAX_ONTOLOGY_TRIPLES + 1).unwrap_err();
        assert_eq!(err.code, "ONTOLOGY_TOO_MANY_TRIPLES");
        assert!(err.message.contains("10000"), "{}", err.message);

        check_ontology_source_bounds(&vec![b' '; MAX_ONTOLOGY_BYTES], MAX_ONTOLOGY_TRIPLES)
            .expect("a document exactly at both limits is allowed");

        let syntax = parse_ontology_source(b"not turtle @@@").unwrap_err();
        assert_eq!(syntax.code, "INVALID_ONTOLOGY_SYNTAX");

        let doc = |count: usize| {
            (0..count)
                .map(|i| format!("<urn:s{i}> <urn:p> <urn:o> .\n"))
                .collect::<String>()
        };
        let at_limit = doc(MAX_ONTOLOGY_TRIPLES);
        assert_eq!(
            parse_ontology_source(at_limit.as_bytes())
                .expect("a document exactly at the triple limit is allowed")
                .len(),
            MAX_ONTOLOGY_TRIPLES
        );
        let over_limit = doc(MAX_ONTOLOGY_TRIPLES + 1);
        let err = parse_ontology_source(over_limit.as_bytes()).unwrap_err();
        assert_eq!(err.code, "ONTOLOGY_TOO_MANY_TRIPLES");
        assert!(err.message.contains("10000"), "{}", err.message);

        let payload = MemoryPayload {
            content: String::from_utf8(ttl.to_vec()).unwrap(),
            user_id: "u".to_string(),
            memory_type: ONTOLOGY_MEMORY_TYPE.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({"ontology": {}}),
        };
        assert_eq!(source_bytes(&payload), ttl);
    }

    #[test]
    fn ontology_memory_source_validates_the_full_contract() {
        let metadata = json!({"ontology": {"imports": ["urn:c"], "schema_role": "shacl"}});
        let content = "@prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                       <urn:o> owl:imports <urn:b> .\n\
                       <urn:o> owl:imports <urn:a> .\n";
        let payload = payload_with_content(ONTOLOGY_MEMORY_TYPE, content, metadata.clone());

        let source =
            validate_ontology_memory_source("team.alpha", "row-1", &payload).expect("valid");
        assert_eq!(
            source.graph,
            ManagedOntologyGraphId::memory("team.alpha", "row-1").unwrap()
        );
        assert_eq!(
            source.graph.source_kind(),
            ManagedOntologySourceKind::OntologyMemory
        );
        assert_eq!(source.sha256, sha256_hex(content.as_bytes()));
        assert_eq!(source.triple_count, 2);
        assert_eq!(source.imports, vec!["urn:a", "urn:b", "urn:c"]);
        assert_eq!(source.metadata.schema_role, OntologySchemaRole::Shacl);

        let bad_syntax = payload_with_content(ONTOLOGY_MEMORY_TYPE, "not turtle @@@", json!({}));
        let err = validate_ontology_memory_source("team.alpha", "row-1", &bad_syntax).unwrap_err();
        assert_eq!(err.code, "INVALID_ONTOLOGY_SYNTAX");

        let oversize = payload_with_content(
            ONTOLOGY_MEMORY_TYPE,
            " ".repeat(MAX_ONTOLOGY_BYTES + 1),
            json!({}),
        );
        let err = validate_ontology_memory_source("team.alpha", "row-1", &oversize).unwrap_err();
        assert_eq!(err.code, "ONTOLOGY_TOO_LARGE");

        let bad_metadata =
            payload_with_content(ONTOLOGY_MEMORY_TYPE, "", json!({"ontology": "turtle"}));
        let err =
            validate_ontology_memory_source("team.alpha", "row-1", &bad_metadata).unwrap_err();
        assert_eq!(err.code, "INVALID_ONTOLOGY_METADATA");
    }

    #[test]
    fn registry_shacl_source_uses_the_registry_graph() {
        let metadata = json!({"domain_registry": {"domains": []}, "shacl_shapes": "@prefix ex: <https://example.org/> .\nex:a ex:b ex:c ."});
        let source = validate_registry_shacl_source("team.alpha", "actual-registry-id", &metadata)
            .expect("valid registry shapes")
            .expect("a document is present");
        assert_eq!(
            source.graph.graph_iri(),
            "urn:neurostrata:ontology:team.alpha:registry:shacl"
        );
        assert_eq!(
            source.graph.source_kind(),
            ManagedOntologySourceKind::RegistryShacl
        );
        assert_eq!(
            source.graph.source_id(),
            "actual-registry-id",
            "the source identity is the row id, not the namespace formula"
        );
        assert_eq!(source.triple_count, 1);

        assert_eq!(
            validate_registry_shacl_source("team.alpha", "actual-registry-id", &json!({})).unwrap(),
            None,
            "a registry row without a shapes document has nothing to project"
        );

        let err = validate_registry_shacl_source(
            "team.alpha",
            "actual-registry-id",
            &json!({"shacl_shapes": "not turtle @@@"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ONTOLOGY_SYNTAX");
    }

    fn payload_with_content(
        memory_type: &str,
        content: impl Into<String>,
        metadata: Value,
    ) -> MemoryPayload {
        MemoryPayload {
            content: content.into(),
            user_id: "u".to_string(),
            memory_type: memory_type.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        }
    }

    #[test]
    fn ontology_import_union_is_deterministic() {
        let ttl = b"@prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                    <urn:o> owl:imports <urn:b> .\n\
                    <urn:o> owl:imports <urn:a> .\n";
        let triples = parse_ontology_source(ttl).expect("valid Turtle");
        let metadata =
            OntologyMetadata::from_metadata(&json!({"ontology": {"imports": ["urn:c", "urn:a"]}}))
                .unwrap();
        assert_eq!(
            effective_imports(&metadata, &triples),
            vec!["urn:a", "urn:b", "urn:c"]
        );
    }

    #[test]
    fn registry_identity_is_strict_for_managed_projection() {
        let ns = "probe";
        let canonical = crate::registry::registry_row_id(ns);
        let shape = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n_:s a sh:NodeShape .\n";

        // Canonical id alone with arbitrary content and shacl_shapes is NOT managed/validated/projected.
        let arbitrary = payload_with_content(
            "fact",
            "not-registry-content",
            json!({"shacl_shapes": shape}),
        );
        assert!(
            managed_source_graphs(ns, &canonical, &arbitrary)
                .unwrap()
                .is_empty()
        );
        assert!(
            registry_projection_document(ns, &canonical, &arbitrary)
                .unwrap()
                .is_none()
        );
        // validate_managed_payload should not treat it as registry (so no registry validation error either).
        validate_managed_payload(ns, &canonical, &arbitrary).unwrap();
        let transition = managed_projection_transition(ns, &canonical, None, &arbitrary).unwrap();
        assert!(transition.is_empty());

        // Legacy exact content at canonical id is accepted.
        let legacy = payload_with_content(
            "fact",
            crate::registry::registry_content(ns),
            json!({"shacl_shapes": shape}),
        );
        let graphs = managed_source_graphs(ns, &canonical, &legacy).unwrap();
        assert_eq!(graphs, vec![ManagedOntologyGraphId::registry(ns).unwrap()]);
        let (graph, doc) = registry_projection_document(ns, &canonical, &legacy)
            .unwrap()
            .unwrap();
        assert_eq!(graph, ManagedOntologyGraphId::registry(ns).unwrap());
        assert_eq!(doc, shape.as_bytes());
        validate_managed_payload(ns, &canonical, &legacy).unwrap();
        let transition = managed_projection_transition(ns, &canonical, None, &legacy).unwrap();
        assert!(transition.drops.is_empty());
        assert_eq!(transition.writes.len(), 1);

        // Metadata-marked relocated id is accepted/projected.
        let relocated = payload_with_content(
            "fact",
            "arbitrary",
            json!({"domain_registry": {"version": 1, "domains": ["a"]}, "shacl_shapes": shape}),
        );
        let graphs = managed_source_graphs(ns, "relocated-id", &relocated).unwrap();
        assert_eq!(
            graphs,
            vec![ManagedOntologyGraphId::registry_with_source(ns, "relocated-id").unwrap()]
        );
        let (graph, _) = registry_projection_document(ns, "relocated-id", &relocated)
            .unwrap()
            .unwrap();
        assert_eq!(graph.source_id(), "relocated-id");
        validate_managed_payload(ns, "relocated-id", &relocated).unwrap();
        let transition =
            managed_projection_transition(ns, "relocated-id", None, &relocated).unwrap();
        assert_eq!(transition.writes.len(), 1);

        // Unmarked legacy content-only canonical row is recognized only at canonical id in its own namespace.
        let legacy_no_shapes =
            payload_with_content("fact", crate::registry::registry_content(ns), json!({}));
        assert_eq!(
            managed_source_graphs(ns, &canonical, &legacy_no_shapes)
                .unwrap()
                .len(),
            1
        );
        // After relocation such a row is not discoverable/projected unless metadata carries domain_registry mark.
        let relocated_legacy =
            payload_with_content("fact", crate::registry::registry_content(ns), json!({}));
        assert!(
            managed_source_graphs(ns, "other-id", &relocated_legacy)
                .unwrap()
                .is_empty()
        );
        assert!(
            registry_projection_document(ns, "other-id", &relocated_legacy)
                .unwrap()
                .is_none()
        );
    }
}
