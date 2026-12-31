use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

pub use crate::graph_read::memories_for_file::{GraphMatchKind, MemoryHit};
pub use crate::graph_read::related::{
    Cursor as RelatedCursor, Direction as RelatedDirection, RelatedResult,
};

/// Trait for downcasting VectorStore to concrete implementations.
pub trait AsAny {
    fn as_any(&self) -> &dyn std::any::Any;
}

/// The shipped vocabulary schema, embedded at compile time. v2 adds the
/// `task` memory type and the EXTRACTED_FROM relation that carries the
/// extraction edge behind the completion gate (Lock 2).
pub const MEMORY_VOCABULARY_JSON: &str = include_str!("schemas/memory-vocabulary.v3.json");

/// Parsed vocabulary, loaded once on first access.
pub fn memory_vocabulary() -> &'static serde_json::Value {
    static VOCAB: OnceLock<serde_json::Value> = OnceLock::new();
    VOCAB.get_or_init(|| {
        serde_json::from_str(MEMORY_VOCABULARY_JSON).expect("shipped memory vocabulary parses")
    })
}

/// Namespaces beginning with this prefix belong to the internal staging
/// machinery, not to an operator's project. They are reserved so an ingest can
/// never treat scratch space as a destination.
pub const INTERNAL_INGEST_STAGE_PREFIX: &str = "__neurostrata_ingest_stage__";

/// Whether `namespace` is reserved for internal ingest staging.
///
/// Prefix matching covers both the bare staging namespace and every
/// generation-suffixed variant the store creates from it.
pub fn is_reserved_ingest_destination(namespace: &str) -> bool {
    namespace
        .trim()
        .to_ascii_lowercase()
        .starts_with(INTERNAL_INGEST_STAGE_PREFIX)
}

/// Represents a stored memory payload
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MemoryPayload {
    pub content: String,
    pub user_id: String,
    pub memory_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    pub location: String,
    pub location_lines: String,
    #[serde(default)]
    pub metadata: Value,
}

/// One row of the task ledger as the executive port sees it: the task's id and
/// its stored payload, without the surrounding vector or evidence paths.
///
/// Part of the documented executive-port surface (spec §3.2.2,
/// `docs/features-api/agent-kernel-and-data-connectors.md`). Its only in-crate
/// consumers today are the task-store round-trip tests, so the production bin
/// sees it as unused; the port is kept because it is the kernel's task ledger
/// contract, not test scaffolding.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSummaryRow {
    pub id: String,
    pub payload: MemoryPayload,
}

/// Read-side task ledger surface (spec §3.1). Separate from `VectorStore` so
/// the central kernel's executive port can read tasks and count extractions
/// without reaching into the concrete `LadybugStore`.
///
/// Part of the documented executive-port surface (spec §3.2.2,
/// `docs/features-api/agent-kernel-and-data-connectors.md`). The bin has no
/// production caller yet (the daemon exposes tasks through its task tools), and
/// the task-store round-trip tests are the only consumers; the port stays
/// because it is the kernel's task ledger contract, not test scaffolding.
#[allow(dead_code)]
#[async_trait]
pub trait TaskStore: Send + Sync {
    /// Load one task row's payload by id, or `None` when it does not exist.
    async fn load_task_row(&self, namespace: &str, task_id: &str) -> Result<Option<MemoryPayload>>;

    /// List every task row in the namespace.
    async fn list_task_rows(&self, namespace: &str) -> Result<Vec<TaskSummaryRow>>;

    /// Count the live memories that name `task_id` in `metadata.extracted_from`,
    /// excluding the task row itself (the Lock 2 extraction count).
    async fn count_extracted_memories_for_task(
        &self,
        namespace: &str,
        task_id: &str,
    ) -> Result<usize>;
}

/// Read/write ontology surface (spec §3.1): typed memory listing and scoped
/// writes used by the central kernel's ontology port.
#[async_trait]
pub trait OntologyStore: Send + Sync {
    /// List memories whose `memory_type` is one of `memory_types`, as `(id, payload)`.
    async fn list_memories_by_types(
        &self,
        namespace: &str,
        memory_types: &[&str],
    ) -> Result<Vec<(String, MemoryPayload)>>;

    /// Load one memory's payload by id.
    async fn get_memory_by_id(&self, namespace: &str, id: &str) -> Result<Option<MemoryPayload>>;

    /// Upsert one memory under the given scoped id.
    async fn put_scoped_memory(
        &self,
        namespace: &str,
        id: &str,
        payload: &MemoryPayload,
    ) -> Result<()>;
}

/// FEATURE-4: does this memory say where it came from?
///
/// A memory is an assertion until it names its origin, so `source` is the
/// difference between a claim you can audit and one you can only take on
/// faith. It is deliberately total over every shape the field legitimately
/// takes: absent, JSON null, and a blank string all read as unsourced, while
/// a non-empty string ("owner 2026-10-08") or a non-empty JSON object
/// ({kind, ref, captured_at}) read as sourced. Numbers, booleans, and arrays
/// carry no provenance semantics, so they read as unsourced too (`{"source":
/// 42}` is not an origin).
///
/// The task gate fails rules without one and the search ranker rewards them.
/// They must agree on that line, so both call this rather than each carrying a
/// copy -- a gate that demands provenance the ranker cannot see is a rule nobody
/// can satisfy.
pub fn has_source(metadata: &Value) -> bool {
    metadata
        .get("source")
        .map(|s| {
            s.as_str().is_some_and(|x| !x.trim().is_empty())
                || s.as_object().is_some_and(|o| !o.is_empty())
        })
        .unwrap_or(false)
}

/// The part of one generation row that ingest reads: enough to compare file
/// hashes, check the version stamp and carry the row forward by id. Never the
/// row's content or the rest of its metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationRow {
    pub id: String,
    pub memory_type: String,
    /// The file the row came from.
    pub location: String,
    pub file_sha256: Option<String>,
    /// `metadata.ingest_version`, or empty when the row has none.
    pub ingest_version: String,
}

impl GenerationRow {
    pub fn from_payload(id: String, payload: &MemoryPayload) -> Self {
        Self::from_parts(
            id,
            payload.memory_type.clone(),
            payload.location.clone(),
            &payload.metadata,
        )
    }

    pub fn from_parts(id: String, memory_type: String, location: String, metadata: &Value) -> Self {
        Self {
            id,
            memory_type,
            location,
            file_sha256: metadata
                .get("file_sha256")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            ingest_version: metadata
                .get("ingest_version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        }
    }
}

/// Represents a search result from the vector database
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SearchResult {
    pub id: String,
    pub score: f32,
    pub payload: MemoryPayload,
    /// Transient evidence paths attached during graph expansion. Never persisted,
    /// never in metadata — only added as text lines to search results.
    #[serde(skip)]
    pub evidence: Option<Vec<SearchEvidence>>,
}

/// One listing from [`VectorStore::list_typed_pairs`]: the rows
/// `list(namespace, None, Some(memory_type))` would return.
#[derive(Debug, Clone)]
pub struct TypedListing {
    pub namespace: String,
    pub memory_type: String,
    pub rows: Vec<SearchResult>,
}

/// How a search result was discovered relative to the direct matches.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    DirectMatch,
    OneHop,
    #[serde(rename = "governs_2hop")]
    Governs2hop,
    #[serde(rename = "episode_sibling")]
    EpisodeSibling,
}

/// One directed edge in an evidence path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct EvidenceEdge {
    pub source: String,
    pub relation: String,
    pub target: String,
}

/// A complete evidence path explaining why an expanded result surfaced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchEvidence {
    pub kind: EvidenceKind,
    pub path: Vec<EvidenceEdge>,
    pub explanation: String,
    #[serde(default)]
    pub derivation: Vec<String>,
}

/// How many direct matches closest by meaning always keep a place in a hybrid
/// result. Rank fusion gives a row found by both the meaning and the keyword
/// list extra credit, so without this a row that is middling on both lists can
/// push out a rule that is 1st-3rd by meaning and absent from the keyword list.
pub const MEANING_KEPT: usize = 2;

/// Derivation tag on the DirectMatch of a row that slot reservation kept for
/// being among the `MEANING_KEPT` closest by meaning. Internal to ranking.
pub const MEANING_TOP_DERIVATION: &str = "meaning-top";

/// Derivation prefix carrying a DirectMatch's vector rank (`meaning-rank:3`),
/// written by the Ladybug hybrid search so that every later reservation, after
/// any filter, keeps the best-ranked rows that are still there. Internal.
pub const MEANING_RANK_PREFIX: &str = "meaning-rank:";

/// Whether a derivation only steers ranking and is left out wherever
/// derivations are shown.
pub fn is_ranking_derivation(d: &str) -> bool {
    d == MEANING_TOP_DERIVATION || d.starts_with(MEANING_RANK_PREFIX)
}

/// A copy of `evidence` without ranking derivations, for replies that
/// serialize evidence whole.
pub fn evidence_without_ranking(
    evidence: &Option<Vec<SearchEvidence>>,
) -> Option<Vec<SearchEvidence>> {
    evidence.as_ref().map(|evs| {
        evs.iter()
            .map(|e| {
                let mut e = e.clone();
                e.derivation.retain(|d| !is_ranking_derivation(d));
                e
            })
            .collect()
    })
}

/// The vector rank recorded on a result's DirectMatch, if any.
pub fn meaning_rank(evidence: &Option<Vec<SearchEvidence>>) -> Option<usize> {
    evidence.as_ref()?.iter().find_map(|e| {
        (e.kind == EvidenceKind::DirectMatch)
            .then(|| {
                e.derivation
                    .iter()
                    .find_map(|d| d.strip_prefix(MEANING_RANK_PREFIX)?.parse().ok())
            })
            .flatten()
    })
}

/// Moves the `MEANING_KEPT` results with the best meaning rank to the front,
/// best first; the other results keep their relative order behind them.
pub fn put_meaning_kept_first(items: &mut Vec<SearchResult>) {
    let mut ranked: Vec<(usize, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, r)| meaning_rank(&r.evidence).map(|rank| (rank, i)))
        .collect();
    ranked.sort();
    let front: Vec<usize> = ranked
        .into_iter()
        .take(MEANING_KEPT)
        .map(|(_, i)| i)
        .collect();
    if front.is_empty() {
        return;
    }
    let mut slots: Vec<Option<SearchResult>> =
        std::mem::take(items).into_iter().map(Some).collect();
    let mut out: Vec<SearchResult> = front.iter().filter_map(|&i| slots[i].take()).collect();
    out.extend(slots.into_iter().flatten());
    *items = out;
}

/// Whether slot reservation kept this result for its meaning rank.
pub fn is_meaning_top(evidence: &Option<Vec<SearchEvidence>>) -> bool {
    evidence.as_ref().is_some_and(|evs| {
        evs.iter().any(|e| {
            e.kind == EvidenceKind::DirectMatch
                && e.derivation.iter().any(|d| d == MEANING_TOP_DERIVATION)
        })
    })
}

/// Returns true when the evidence carries a DirectMatch — the shared
/// predicate used by both the recall path (buffer.rs) and the search
/// handler's access-count bump (server.rs). One definition, two callers,
/// so they cannot drift.
pub fn is_direct_match(evidence: &Option<Vec<SearchEvidence>>) -> bool {
    evidence
        .as_ref()
        .is_some_and(|evs| evs.iter().any(|e| e.kind == EvidenceKind::DirectMatch))
}

/// How the domain filter affected the search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainMatchMode {
    /// The rows were chosen by the domain filter.
    Domain,
    /// The rows were chosen without the domain filter: no key set was given,
    /// or the filter found nothing and was skipped.
    Vector,
}

/// Search mode: Default (existing pipeline) or Hybrid (normalized distances).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Default,
    Hybrid,
}

/// The outcome of a domain-filtered search.
#[derive(Debug, Clone)]
pub struct DomainSearchOutcome {
    pub results: Vec<SearchResult>,
    pub mode: DomainMatchMode,
    /// Set true when the page may be short of rows the caller can use: a
    /// scan widened past rows the caller may not read reached its bound
    /// before it held a full page of them, or a row the search picked
    /// changed before the reply. Drives the reply's `search_scan` line.
    pub incomplete: bool,
    /// Set true when the last scan window came back full, so rows past it
    /// were never read: rows filtered out after the engine's LIMIT (retired,
    /// archived, other classes) may have left a short page that a wider
    /// fetch would fill. A caller that widens its own fetch reads this.
    pub window_filled: bool,
}

/// The request one domain-filtered search carries. Borrowed so a caller keeps
/// ownership of the vector and the domain keys, and grouped so the store port
/// stays readable as it grows.
#[derive(Debug)]
pub struct DomainSearchRequest<'a> {
    pub namespace: &'a str,
    pub vector: Vec<f32>,
    pub limit: usize,
    pub include_tasks: bool,
    pub include_archived: bool,
    pub domains: &'a [String],
    pub query_text: Option<&'a str>,
    pub exact: bool,
    /// The principal the search reads for. A store must leave out rows this
    /// principal may not read (`crate::rebac::can_read_memory`) before it cuts
    /// the page. Internal callers that see every row pass `"admin"`.
    pub principal: &'a str,
}

/// The outcome of an in-house lexical search.
///
/// `incomplete` and `next_offset` were added to make bounded scans honest.
/// This is an intentional source-breaking addition to a binary-internal type;
/// downstream constructors and exhaustive matches must migrate to
/// [`LexicalSearchOutcome::new`] and a wildcard arm.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LexicalSearchOutcome {
    pub results: Vec<SearchResult>,
    /// True when a requested domain filter actually selected the rows.
    /// False covers both "no filter asked for" and the documented fallback.
    pub domain_filter_applied: bool,
    /// True only when the candidate fetch filled its window, so the index may
    /// still hold matches below this page. A short fetch is exhausted.
    pub incomplete: bool,
    /// Backend-specific diagnostic position for this page. On Tantivy the
    /// backend scanned and consumed candidates up to this position; on fallback
    /// stores it is the number of candidates returned. This is a diagnostic
    /// count/position only — the MCP-side continuation uses the opaque
    /// `snapshot` token plus `offset`, which freezes page boundaries against
    /// concurrent writes and never advances past a candidate the caller did
    /// not receive.
    pub next_offset: usize,
}

impl LexicalSearchOutcome {
    /// Construct a complete, first-page outcome. Callers that detect a bounded
    /// scan set [`Self::incomplete`] and [`Self::next_offset`] explicitly.
    pub fn new(results: Vec<SearchResult>, domain_filter_applied: bool) -> Self {
        Self {
            results,
            domain_filter_applied,
            incomplete: false,
            next_offset: 0,
        }
    }
}

/// The request one in-house lexical search carries. Borrowed so the caller
/// keeps ownership of the query, the domain keys and the principal.
#[derive(Debug)]
pub struct LexicalSearchRequest<'a> {
    pub namespace: &'a str,
    pub query: &'a str,
    pub limit: usize,
    pub include_tasks: bool,
    pub include_archived: bool,
    pub domains: &'a [String],
    pub principal: &'a str,
    pub fuzzy_max_distance: usize,
}

/// What an attempt to move a memory between namespaces found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RelocateOutcome {
    Moved,
    NotFound,
    /// Written by directory ingestion. Its id carries the namespace that owns
    /// it, so the move is refused: ingest the directory into the other
    /// namespace instead.
    Ingested,
    /// Source and target are the same namespace, so there is nothing to do.
    SameNamespace,
}

/// Embedding-space identity persisted on namespace metadata. Enforcement on
/// every vector path ensures incompatible spaces are never mixed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct EmbeddingDescriptor {
    pub provider: String,
    pub model: String,
    pub revision: String,
    pub dims: usize,
    pub normalization: String,
    pub preprocessing: String,
    pub distance_metric: String,
}

impl EmbeddingDescriptor {
    pub fn unknown() -> Self {
        Self {
            provider: "unknown".into(),
            model: "unknown".into(),
            revision: "unknown".into(),
            dims: 0,
            normalization: "unknown".into(),
            preprocessing: "unknown".into(),
            distance_metric: "unknown".into(),
        }
    }

    pub fn compatible(&self, other: &Self) -> bool {
        self == other
    }
}

/// The outcome of a batch embed that is allowed to degrade item by item.
///
/// A provider that refuses one item of a batch (a `400`/`413` on an
/// oversized or malformed input) must not cost the whole generation: the
/// refused item is reported as `None` and the rest of the batch still lands.
/// The reasons travel with the outcome so the caller can put a count and a
/// few samples into its summary instead of losing the fact that something
/// was dropped.
#[derive(Debug, Clone, Default)]
pub struct BatchEmbedOutcome {
    /// One entry per input, in input order. `None` marks an item the
    /// provider refused: no vector exists for it, and the caller must not
    /// store a placeholder (a zero vector would poison cosine distances).
    pub embeddings: Vec<Option<Vec<f32>>>,
    /// Why items were refused, in the order the refusals happened. The
    /// embedder caps how many samples it keeps; the count of refusals is
    /// `embeddings.iter().filter(|e| e.is_none()).count()`.
    pub warnings: Vec<String>,
}

/// The core interface for generating vector embeddings from text.
/// By making this a trait, we can swap between Local (FastEmbed/ONNX),
/// Remote (Ollama), or Cloud (OpenAI) implementations.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// Convert text into a dense vector representation.
    async fn embed(&self, text: &str) -> Result<Vec<f32>>;

    /// Convert many texts into dense vectors, preserving order. The default
    /// loops the single-text path so embedders without a native batch mode
    /// still get batch-shaped callers without changing their behaviour.
    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for text in texts {
            out.push(self.embed(text).await?);
        }
        Ok(out)
    }

    /// Batch embedding that may degrade item by item.
    ///
    /// The default is all-or-nothing: it delegates to `embed_batch`, so an
    /// embedder that never refuses an individual input needs no change and
    /// keeps its exact semantics. An embedder that can refuse a single
    /// input (the remote one, whose provider caps the request) overrides
    /// this to report the refusal instead of failing the whole batch.
    async fn embed_batch_degradable(&self, texts: &[String]) -> Result<BatchEmbedOutcome> {
        let vectors = self.embed_batch(texts).await?;
        Ok(BatchEmbedOutcome {
            embeddings: vectors.into_iter().map(Some).collect(),
            warnings: Vec::new(),
        })
    }

    /// Get the expected dimension of the embeddings (e.g., 768 for nomic-embed-text)
    fn dimensions(&self) -> usize;

    /// Stable identity of the embedder (model + provider). Used to scope
    /// raw-distance dedup candidates and observations. Defaults to "unknown"
    /// for test stubs; production embedders override with a real id.
    fn embedder_id(&self) -> &str {
        "unknown"
    }

    /// Stable identity of the embedding space this embedder produces.
    fn embedding_descriptor(&self) -> EmbeddingDescriptor {
        EmbeddingDescriptor {
            provider: "unknown".into(),
            model: self.embedder_id().to_string(),
            revision: "unknown".into(),
            dims: self.dimensions(),
            normalization: "unknown".into(),
            preprocessing: "unknown".into(),
            distance_metric: "cosine".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum TargetResolution {
    Resolved(String),
    Missing,
    Ambiguous(Vec<String>),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct EdgeResolutionStatus {
    pub rel_type: String,
    pub declared_target: String,
    pub declaration_index: usize,
    pub resolution: TargetResolution,
}

#[derive(Debug, Clone)]
pub struct UpsertReport {
    pub id: String,
    pub deferred_edges: Vec<EdgeResolutionStatus>,
}

/// A candidate returned by the unboosted raw-distance dedup query.
#[derive(Debug, Clone)]
pub struct RawDistanceCandidate {
    pub id: String,
    /// Euclidean (L2, not squared) distance between the query and the stored
    /// vector, as `array_distance` returns it.
    pub raw_distance: f32,
    pub payload: MemoryPayload,
    /// The stored vector's length. A row stored with an all-zero vector (a
    /// metadata-only write) comes back with 0, so a caller that divides by it
    /// must skip such rows. Filled for `Task` scope only; `None` for
    /// `Domain` and `Procedure`.
    // Read only by tests until a caller uses the Task scope.
    #[cfg_attr(not(test), allow(dead_code))]
    pub stored_norm: Option<f32>,
}

/// One page of the raw-distance lookup. `exhausted` is true only when the
/// store has nothing further to give for the query: the SQL fetch came back
/// short of its cap and the row limit did not cut the page.
#[derive(Debug, Clone)]
pub struct RawDistancePage {
    pub rows: Vec<RawDistanceCandidate>,
    // Read only by tests until a caller pages the Task scope.
    #[cfg_attr(not(test), allow(dead_code))]
    pub exhausted: bool,
}

/// The error text of a store without the `Task` scope lookup (the trait
/// defaults). A caller tells it from other lookup failures by this text.
pub const TASK_LOOKUP_UNSUPPORTED: &str = "task similarity lookup is not supported by this store";

/// The trait defaults' answer to the `Task` scope: a store that has not
/// implemented the task lookup says so instead of returning no rows.
pub(crate) fn refuse_task_scope(scope: &DedupCandidateScope) -> Result<()> {
    if matches!(scope, DedupCandidateScope::Task) {
        return Err(anyhow::anyhow!(TASK_LOOKUP_UNSUPPORTED));
    }
    Ok(())
}

/// A candidate returned by the exact-content dedup lookup.
#[derive(Debug, Clone)]
pub struct ExactContentCandidate {
    pub id: String,
    pub payload: MemoryPayload,
}

/// Scope for a dedup candidate query.
#[derive(Debug, Clone)]
pub enum DedupCandidateScope {
    Domain,
    Procedure {
        trigger: String,
    },
    /// Live task rows (`memory_type = 'task'`).
    // Built only by tests until a caller uses the Task scope.
    #[cfg_attr(not(test), allow(dead_code))]
    Task,
}

/// Query parameters for `nearest_by_raw_distance`.
#[derive(Debug, Clone)]
pub struct RawDistanceQuery {
    pub limit: usize,
    pub scope: DedupCandidateScope,
}

/// The core interface for vector storage and retrieval.
/// By making this a trait, we can swap between Embedded Qdrant,
/// Remote Qdrant, LadybugDB, or SQLite-VSS.
#[async_trait]
pub trait VectorStore: Send + Sync + AsAny {
    /// Ensure the necessary collections/tables exist.
    async fn init(&self, namespace: &str) -> Result<()>;

    /// Downcast support for store-specific capabilities (e.g., IntakeStore).
    ///
    /// Delegates through `AsAny` so implementors declare the cast once; the
    /// supertrait method is the single definition the calls resolve into.
    fn as_any(&self) -> &dyn std::any::Any {
        crate::traits::AsAny::as_any(self)
    }

    /// Access store-specific intake capabilities without downcasting to a
    /// concrete type. Returns `None` for stores that do not support intake.
    fn as_intake_store(&self) -> Option<&dyn IntakeStore> {
        None
    }

    /// The task-ledger port when this store implements one. Callers that need
    /// task rows read them through this port instead of listing a namespace
    /// and filtering by memory type themselves; `None` keeps a store without
    /// a task ledger on its ordinary `list` path.
    fn task_store(&self) -> Option<&dyn TaskStore> {
        None
    }

    /// Insert or update a memory with its associated vector and metadata.
    async fn upsert(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<UpsertReport>;

    /// Write one new machine-made record, such as a `guard_event` audit row.
    ///
    /// The caller mints a fresh id, and the metadata declares no edges,
    /// topology or domain. Such a row has nothing for `upsert`'s pre-write
    /// reads to resolve, so a store may write it in one statement, without
    /// mention detection on its text. An existing id is refused, never
    /// overwritten: a replayed delivery under a fixed id must find the
    /// committed row as it was.
    ///
    /// The default is a `get`, then an `upsert`. That refusal is best-effort,
    /// not atomic: two concurrent appends under one id can both pass the
    /// existence check and the second silently overwrites the first. A store
    /// that must uphold the refusal under concurrency overrides it with a
    /// single `CREATE` turn (as `LadybugStore` does). If the existence check
    /// itself fails, the default fails closed -- it cannot prove the id free,
    /// so it writes nothing rather than risk overwriting a row.
    async fn append_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<()> {
        let existing = self.get(namespace, id).await.map_err(|error| {
            anyhow::anyhow!(
                "append_record: cannot prove id '{id}' is free -- the existence check failed ({error:#}); no write was attempted"
            )
        })?;
        if existing.is_some() {
            anyhow::bail!("append_record: a row with id {id} already exists");
        }
        self.upsert(namespace, id, vector, payload)
            .await
            .map(|_| ())
    }

    /// Write a machine-made record under a fixed id, such as the export
    /// freshness flag: update it in place when this namespace owns it, create
    /// it when no row has the id, and never touch a row another namespace
    /// owns. Same limits as `append_record`, and one write turn with no store
    /// reads before it. The default is a plain `upsert`.
    async fn put_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<()> {
        self.upsert(namespace, id, vector, payload)
            .await
            .map(|_| ())
    }

    /// Atomically increment an integer metadata counter on one row.
    ///
    /// The default is a read-modify-write, which is only safe when callers
    /// cannot overlap. Stores with a single-writer lock override it with one
    /// turn, so concurrent increments serialize instead of losing updates.
    async fn increment_metadata_counter(&self, namespace: &str, id: &str, key: &str) -> Result<()> {
        let Some((vector, mut payload)) = self.get(namespace, id).await? else {
            return Ok(());
        };
        if !payload.metadata.is_object() {
            anyhow::bail!("memory '{id}' carries metadata that is not an object");
        }
        let hits = payload
            .metadata
            .get(key)
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
            .unwrap_or(0);
        payload.metadata[key] = serde_json::json!(hits + 1);
        self.upsert(namespace, id, vector, payload).await?;
        Ok(())
    }

    /// Search for the closest memories to a given vector.
    ///
    /// Returns up to `limit` recall-eligible primary matches PLUS their bounded
    /// graph expansions. Row-class filtering (tasks, archived, mesh conflicts)
    /// is applied BEFORE the candidate budget is spent.
    async fn search(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_tasks: bool,
        include_archived: bool,
    ) -> Result<Vec<SearchResult>>;

    /// Unboosted raw-distance dedup candidate query. Returns up to `query.limit`
    /// active domain-memory candidates ordered by the unboosted distance metric.
    /// Default: empty (stores that cannot filter stay honest); the `Task`
    /// scope errors with `TASK_LOOKUP_UNSUPPORTED`.
    async fn nearest_by_raw_distance(
        &self,
        _namespace: &str,
        _vector: Vec<f32>,
        query: RawDistanceQuery,
    ) -> Result<Vec<RawDistanceCandidate>> {
        refuse_task_scope(&query.scope)?;
        Ok(Vec::new())
    }

    /// The raw-distance lookup with a statement of whether the store ran out
    /// of rows. Default: `Task` scope is unsupported; other scopes answer
    /// through `nearest_by_raw_distance` as a non-exhausted page, so a store
    /// that overrides only that method keeps its candidates. A store that
    /// overrides this method must not delegate back to a
    /// `nearest_by_raw_distance` that calls it.
    async fn nearest_page_by_raw_distance(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        query: RawDistanceQuery,
    ) -> Result<RawDistancePage> {
        refuse_task_scope(&query.scope)?;
        let rows = self
            .nearest_by_raw_distance(namespace, vector, query)
            .await?;
        Ok(RawDistancePage {
            rows,
            exhausted: false,
        })
    }

    /// Re-read one task row by exact id, in one store turn, under the same
    /// store filters as the `Task` scope lookup. `None` when the row is
    /// missing or filtered out.
    // Called only by tests until a caller re-reads task rows.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn task_row_still_eligible(
        &self,
        _namespace: &str,
        _id: &str,
    ) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        Err(anyhow::anyhow!(TASK_LOOKUP_UNSUPPORTED))
    }

    /// Exact UTF-8 content lookup over eligible active rows, independent of
    /// vector rank. Default: empty; the `Task` scope errors with
    /// `TASK_LOOKUP_UNSUPPORTED`.
    async fn find_active_exact_content(
        &self,
        _namespace: &str,
        _exact_content: &str,
        scope: DedupCandidateScope,
    ) -> Result<Vec<ExactContentCandidate>> {
        refuse_task_scope(&scope)?;
        Ok(Vec::new())
    }

    /// Delete a specific memory by its ID.
    async fn delete(&self, namespace: &str, id: &str) -> Result<()>;

    /// Remove every row owned by the directory ingester in a namespace: the AST
    /// symbols and the directory/file nodes, which ingestion then rebuilds.
    async fn clear_ingested(&self, namespace: &str) -> Result<()>;

    /// Rebuilds the edges a namespace's memories declare, and reports how many
    /// were materialised.
    ///
    /// An edge is written when the memory that declares it is written, so a
    /// target that did not exist yet simply produced nothing. Ingestion deletes
    /// and re-creates every code node, taking those edges with it -- and the
    /// rules pointing at that code are not rewritten, so the links stay lost
    /// until something replays them (bead neurostrata-sij).
    async fn relink_edges(&self, namespace: &str, source_key: &str) -> Result<usize>;

    /// List all graph edges `(from_id, relation, to_id, provenance)` in `namespace`.
    async fn list_edges(
        &self,
        _namespace: &str,
    ) -> Result<Vec<(String, String, String, Option<crate::rdf::EdgeProvenance>)>> {
        Ok(Vec::new())
    }

    /// Reconcile `CONTAINS` edges into one child row so only the declared
    /// parent set remains, with both endpoints scoped to `namespace`.
    ///
    /// A task move rewrites the child's `contained_by`; any existing
    /// `extractor = 'upsert'` `CONTAINS` edge from a parent not in `keep` is
    /// deleted, and the child's stale `edge_sources` citations for those
    /// removed parents (`CONTAINS`, `upsert`, `target_to_self`) are retired.
    /// Scoping both endpoints keeps each parent's other edges -- including
    /// ones declared by rows in another namespace -- untouched, and never
    /// touches cross-namespace edges. Returns the number of edges deleted;
    /// stores without a graph projection keep the no-op default.
    async fn reconcile_contains_parents(
        &self,
        _namespace: &str,
        _child: &str,
        _keep: &[String],
    ) -> Result<usize> {
        Ok(0)
    }

    /// Reconcile the edges materialised from a previous declaration of
    /// `rel_type` against the caller's current declared target set.
    ///
    /// Only edges this store stamped `extractor = 'upsert'` are candidates;
    /// mention-detector and hand-authored provenance are never touched. An
    /// empty `keep` retires every such edge. Stores without a graph
    /// projection keep the no-op default.
    async fn reconcile_declared_edges(
        &self,
        _namespace: &str,
        _id: &str,
        _rel_type: &str,
        _keep: &[String],
    ) -> Result<usize> {
        Ok(0)
    }

    /// Rebind one head's outgoing `rel_type` edges to `keep` without rewriting
    /// the head row.
    ///
    /// Import skips declarations whose fingerprint is unchanged, so a preferred
    /// target that appears in a later turn cannot reach them through `upsert`.
    /// This materialises the missing edges and retires the stale ones, leaving
    /// content, history and version metadata untouched. `declared` is the
    /// importing note's declaration list, positionally aligned with `keep`, so
    /// a replacement edge can carry the same provenance shape `upsert` writes.
    /// Stores without a graph projection keep the no-op default.
    async fn rebind_declared_edges(
        &self,
        _namespace: &str,
        _id: &str,
        _rel_type: &str,
        _declared: &[String],
        _keep: &[String],
    ) -> Result<usize> {
        Ok(0)
    }

    /// Begin a staged ingestion: allocate a fresh generation for this namespace
    /// and source and return it. Nodes written against it are invisible to edge
    /// resolution until `publish_generation` flips the active pointer onto it.
    ///
    /// The generation is keyed by `(namespace, source_key)`, so two concurrent
    /// worktrees of one repository (two sources) never overwrite each other's
    /// active pointer.
    ///
    /// Default `0` = a store without staged ingestion publishes as it writes.
    async fn begin_generation(&self, _namespace: &str, _source_key: &str) -> Result<u64> {
        Ok(0)
    }

    /// Atomically make `generation` the active generation for `namespace` and
    /// `source_key`. The previous active generation's nodes remain as history,
    /// unreachable through edge resolution. Ingest publication goes through
    /// `publish_generation_cas` now; this unconditional form remains part of
    /// the store API for fixtures and direct callers.
    #[allow(dead_code)]
    async fn publish_generation(
        &self,
        _namespace: &str,
        _source_key: &str,
        _generation: u64,
    ) -> Result<()> {
        tracing::warn!(
            "VectorStore::publish_generation default no-op called for '{_namespace}:{_source_key}' gen {_generation}"
        );
        Ok(())
    }

    /// Whether this store implements [`VectorStore::publish_generation_cas`]
    /// as one database-atomic conditional write. Stores that answer `false`
    /// ingest through the unconditional generation methods instead; that
    /// fallback is safe for a single writer but offers no protection against a
    /// concurrent publisher. A custom backend serving concurrent writers must
    /// override both this predicate and the CAS method.
    async fn supports_atomic_publication(&self) -> bool {
        false
    }

    /// Atomically flip the active pointer to `target` only while it still
    /// names `expected`. Return the generation actually displaced on success
    /// (`None` when a newer publication landed first, so the caller must not
    /// touch the newer pointer). The check and the flip must occupy one write
    /// turn: a check-then-publish default can overwrite a concurrent publish
    /// and is deliberately absent. `pending` selects the relink marker on the
    /// resulting pointer — set for `target` on a fresh publication or a
    /// rollback that must be retried, cleared on a normal rollback. Backends
    /// that cannot provide this operation leave [`Self::supports_atomic_publication`]
    /// at its default and are routed around this method by ingest.
    async fn publish_generation_cas(
        &self,
        namespace: &str,
        source_key: &str,
        _expected: u64,
        _target: u64,
        _pending: bool,
    ) -> Result<Option<u64>> {
        anyhow::bail!(
            "VectorStore must implement atomic conditional publication for '{namespace}:{source_key}'"
        )
    }

    /// Compare-and-swap on both the active generation and its publication
    /// version. `expected_version` of `0` means "no version constraint" for
    /// callers that only know the generation. Returns the displaced generation
    /// and the stamp of this publication, so a rollback can bind to this exact
    /// transition.
    ///
    /// The default routes stores without a versioned CAS through the
    /// generation-only method only when there is no version constraint. A
    /// non-zero `expected_version` fails closed instead of being silently
    /// dropped: accepting it would claim ABA protection the store cannot
    /// provide. A store that wants versioned callers must override this.
    async fn publish_generation_cas_versioned(
        &self,
        namespace: &str,
        source_key: &str,
        expected: u64,
        expected_version: u64,
        target: u64,
        pending: bool,
    ) -> Result<Option<(u64, u64)>> {
        if expected_version != 0 {
            anyhow::bail!(
                "VectorStore cannot honor publication version {expected_version} for \
                 '{namespace}:{source_key}': this store has no versioned publication CAS"
            );
        }
        let displaced = self
            .publish_generation_cas(namespace, source_key, expected, target, pending)
            .await?;
        Ok(displaced.map(|generation| (generation, 0)))
    }

    /// Whether a relink for `generation` committed: the pointer's pending
    /// marker is clear and its recorded lease belongs to that generation.
    /// A relink that timed out may still commit in its blocking worker, so
    /// callers use this after a timeout rather than assuming the rollback
    /// left the restored generation relinked. Stores without a lease marker
    /// answer `false`.
    async fn relink_committed_for(
        &self,
        _namespace: &str,
        _source_key: &str,
        _generation: u64,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Finish a relink left pending by a process crash between publication and
    /// relinking. Stores without a pending marker return `0`.
    async fn recover_pending_relink(&self, _namespace: &str, _source_key: &str) -> Result<usize> {
        Ok(0)
    }

    /// Discard a staged generation's nodes, leaving the previous active
    /// generation untouched. Used when a build fails midway so a half-built
    /// tree never becomes visible.
    async fn abort_generation(
        &self,
        _namespace: &str,
        _source_key: &str,
        _generation: u64,
    ) -> Result<()> {
        tracing::warn!(
            "VectorStore::abort_generation default no-op called for '{_namespace}:{_source_key}' gen {_generation}"
        );
        Ok(())
    }

    /// The generation currently active for `namespace` and `source_key`
    /// (`0` = none published).
    async fn active_generation(&self, _namespace: &str, _source_key: &str) -> Result<u64> {
        Ok(0)
    }

    /// Every generation currently active in `namespace`, across all sources.
    ///
    /// Target classification (AC4 pre-check, doctor) pins to this set: a row
    /// of any other generation is history and must not count as a live target,
    /// and a declaration whose generation is still active must never be
    /// rebound onto a newer row of another source. Stores without staged
    /// ingestion answer empty and write no generation-scoped ids, so there is
    /// nothing to pin.
    #[allow(dead_code)] // called from target-classification tests only
    async fn active_generations(&self, _namespace: &str) -> Result<std::collections::HashSet<u64>> {
        Ok(std::collections::HashSet::new())
    }

    /// Row-pinned active-generation snapshot for ABA-safe bracketing.
    ///
    /// Returns one sorted entry per published source
    /// `(source_key, active_generation, publication_version)`. Unlike
    /// [`active_generations`], the publication version distinguishes an
    /// A→B→A pointer flip that restores the same active generation number.
    ///
    /// Required, so every `VectorStore` implementor is a census entry the
    /// compiler checks: a store cannot silently inherit a bracket-disabling
    /// default. A store that cannot report a row-pinned snapshot must fail
    /// closed with an error, never synthesize version-0 rows. A store with no
    /// staged ingestion that genuinely has no generations returns an empty
    /// snapshot explicitly -- that is an applicable answer ("checked, none"),
    /// distinct from a store that cannot answer at all.
    async fn active_generation_snapshot(&self, namespace: &str) -> Result<Vec<(String, u64, u64)>>;

    /// The ids of every node in `generation`. A storage-level primitive for
    /// generation-scoped filtering and tests; the default returns nothing.
    async fn generation_nodes(&self, _namespace: &str, _generation: u64) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Atomically commit a staged kinetic action batch (rows + edge deltas +
    /// expected-head CAS) in one write turn. Default refuses so unsupported
    /// stores fail closed.
    async fn commit_action_batch(
        &self,
        _namespace: &str,
        _batch: crate::rdf::action::ActionWriteSet,
    ) -> std::result::Result<(), crate::rdf::action::ActionError> {
        Err(crate::rdf::action::ActionError::Storage(
            "action batch commit not supported by this store".to_string(),
        ))
    }

    /// List all memories, optionally filtered by user_id and/or memory_type.
    /// Pushing filters into the query (rather than filtering in Rust) avoids
    /// deserialising every row in large namespaces (R15).
    async fn list(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> Result<Vec<SearchResult>>;

    /// What `list(namespace, None, Some(memory_type))` returns for each
    /// `(namespace, memory_type)` pair, one listing per pair in the order
    /// given (a repeated pair is listed again). A store that can read them
    /// all in one turn should override this, so a caller that needs several
    /// listings waits for the store once. This default lists them one at a
    /// time.
    async fn list_typed_pairs(&self, pairs: &[(&str, &str)]) -> Result<Vec<TypedListing>> {
        let mut out = Vec::with_capacity(pairs.len());
        for &(namespace, memory_type) in pairs {
            let rows = self.list(namespace, None, Some(memory_type)).await?;
            out.push(TypedListing {
                namespace: namespace.to_string(),
                memory_type: memory_type.to_string(),
                rows,
            });
        }
        Ok(out)
    }

    /// What ingest needs to know about each row of one generation, without the
    /// row's content or full metadata.
    ///
    /// Ingest reads the previous generation twice (to decide whether anything
    /// changed, and to carry unchanged rows forward). It used to call `list`,
    /// which hands back every reachable row with its full text, and keep only
    /// the rows of one generation. That cost ~100 MB per call on a large
    /// namespace against ~10 MB for the part ingest uses.
    /// Stores that can narrow in the engine override this; the default lists
    /// the whole namespace, as ingest did before.
    async fn generation_summary(
        &self,
        namespace: &str,
        generation: u64,
    ) -> Result<Vec<GenerationRow>> {
        let rows = self.list(namespace, None, None).await?;
        Ok(rows
            .into_iter()
            .filter(|r| {
                crate::parser::ingest::split_scoped_id(&r.id)
                    .is_some_and(|(_, g, _)| g == generation)
            })
            .map(|r| GenerationRow::from_payload(r.id, &r.payload))
            .collect())
    }

    /// Rows whose metadata mentions `pinned`: a superset of the pinned rows,
    /// for callers that only want those and would discard the rest. Stores
    /// that can narrow in the engine override this; the default lists the
    /// whole namespace. Listing everything to find a few pinned rows cost
    /// ~100 MB per call on a large namespace.
    async fn list_pinned(&self, namespace: &str) -> Result<Vec<SearchResult>> {
        self.list(namespace, None, None).await
    }

    /// Rows whose stored metadata text contains `needle`: a superset of the
    /// rows that name `needle` in some metadata field, for callers that check
    /// the field themselves. Stores that can narrow in the engine override
    /// this; the default lists the whole namespace.
    async fn list_metadata_containing(
        &self,
        namespace: &str,
        _needle: &str,
    ) -> Result<Vec<SearchResult>> {
        self.list(namespace, None, None).await
    }

    /// Bounded, deterministic candidate lookup for relocated/marked registry rows.
    /// Production stores MUST override with a scoped bounded query; default errors
    /// (no silent full-namespace fallback, no silent empty mask).
    async fn list_marked_registry_rows(
        &self,
        _namespace: &str,
        _limit: usize,
    ) -> Result<Vec<SearchResult>> {
        Err(anyhow::anyhow!(
            "list_marked_registry_rows is not supported by this store"
        ))
    }

    /// Bounded task-row candidates for `related_rulings` (F0342): at most
    /// `limit` task rows of `namespace` besides `keep_id`, plus `keep_id`
    /// itself when it exists (returned first), so the caller can still tell a
    /// missing task from an empty ruling set.
    ///
    /// Production stores MUST override with a scoped bounded query; default
    /// errors (no silent full-namespace fallback). The rows are candidates
    /// only: the caller still applies retirement, archive and relevance
    /// filters, and never sees more than `limit + 1` rows.
    async fn list_task_row_candidates(
        &self,
        _namespace: &str,
        _keep_id: &str,
        _limit: usize,
    ) -> Result<Vec<SearchResult>> {
        Err(anyhow::anyhow!(
            "list_task_row_candidates is not supported by this store"
        ))
    }

    /// Whether any row in one of `namespaces`, with one of `memory_types`, has
    /// stored metadata text that contains `needle`.
    ///
    /// For a caller that lists those rows only to keep the ones carrying a
    /// metadata key: when this answers `Some(false)`, that listing would keep
    /// nothing, so the caller can skip it. The test ignores generations,
    /// retirement and every other row filter, so `Some(true)` is a superset
    /// answer, never a promise that a listing returns the row. `None` means
    /// the store cannot answer without listing, and the caller must list; that
    /// is the default.
    #[cfg(test)]
    async fn any_metadata_contains(
        &self,
        _namespaces: &[&str],
        _memory_types: &[&str],
        _needle: &str,
    ) -> Result<Option<bool>> {
        Ok(None)
    }

    /// `list` without the rows of the `exclude` memory types, except a row of
    /// those types whose metadata text mentions one of `unless_metadata_mentions`
    /// (a superset of the rows carrying that key). For callers that want the
    /// knowledge rows, not the ingested code graph and event log, which
    /// outnumber them many times over on an ingested project, plus the few
    /// ingested rows that carry a key the caller reads. Rows keep the relative
    /// order `list` gives them. Stores that can narrow in the engine override
    /// this; the default lists the whole namespace and filters here.
    async fn list_excluding_types(
        &self,
        namespace: &str,
        exclude: &[&str],
        unless_metadata_mentions: &[&str],
    ) -> Result<Vec<SearchResult>> {
        let rows = self.list(namespace, None, None).await?;
        Ok(rows
            .into_iter()
            .filter(|r| {
                if !exclude.contains(&r.payload.memory_type.as_str()) {
                    return true;
                }
                let text = r.payload.metadata.to_string();
                unless_metadata_mentions.iter().any(|n| text.contains(n))
            })
            .collect())
    }

    /// Ingested rows (`user_id` `auto-ingestor`) whose id does not name this
    /// namespace: ids written before ids were namespace-qualified (see
    /// `parser::ingest::is_qualified`). A migrated namespace has none, so a
    /// store that can narrow in the engine answers without reading the
    /// ingested graph. The default lists the ingested rows and filters here.
    async fn list_unqualified_ingested(&self, namespace: &str) -> Result<Vec<SearchResult>> {
        let rows = self.list(namespace, Some("auto-ingestor"), None).await?;
        Ok(rows
            .into_iter()
            .filter(|r| !crate::parser::ingest::is_qualified(namespace, &r.id))
            .collect())
    }

    /// Get a specific memory by its ID, returning its vector and payload
    async fn get(&self, namespace: &str, id: &str) -> Result<Option<(Vec<f32>, MemoryPayload)>>;

    /// The payloads of the rows in `namespaces` whose id is in `ids`, without
    /// their vectors; ids with no row are left out. The default reads them one
    /// by one; a store that can answer in one query should override it.
    async fn get_many(
        &self,
        namespaces: &[&str],
        ids: &[String],
    ) -> Result<Vec<(String, MemoryPayload)>> {
        let mut out = Vec::new();
        for namespace in namespaces {
            for id in ids {
                if let Some((_, payload)) = self.get(namespace, id).await? {
                    out.push((id.clone(), payload));
                }
            }
        }
        Ok(out)
    }

    /// Moves a memory to another namespace by changing that one field, so its
    /// id, vector and edges stay as they were and nothing is ever deleted.
    ///
    /// Not built from upsert and delete: upsert deliberately never rewrites a
    /// namespace, so that an ingest cannot pull another project's node into its
    /// own, which makes "write to the target, delete from the source" delete the
    /// only copy.
    async fn relocate(&self, id: &str, from: &str, to: &str) -> Result<RelocateOutcome>;

    /// List all existing namespaces (tables)
    async fn list_namespaces(&self) -> Result<Vec<String>>;

    /// Export the entire graph as a JSON object with `nodes` and `links`.
    /// When `include_retired` is false (the default), retired memories and
    /// their incident edges are excluded from the view. When
    /// `include_archived` is false (the default), tombstoned rows
    /// (`metadata.archived == true`) and their incident edges are excluded.
    async fn export_graph(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &HashMap<String, PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> Result<serde_json::Value>;

    /// Increment the access count of a specific memory by its ID.
    async fn increment_access_count(&self, namespace: &str, id: &str) -> Result<()>;

    /// Search with an optional domain key set. The default implementation ignores
    /// the key set and reports `Vector`, so a store that cannot filter stays honest.
    ///
    /// The knobs are orthogonal and every caller names them; the concrete store
    /// funnels them into one request struct. Same rationale as the documented
    /// allow on `LadybugStore::search_tantivy_lexical_paged`.
    #[allow(clippy::too_many_arguments)]
    async fn search_with_domain(
        &self,
        request: DomainSearchRequest<'_>,
    ) -> Result<DomainSearchOutcome> {
        // Over-fetch so rows the principal may not read do not crowd out
        // readable ones, then cut the page after the read check.
        let fetch = request
            .limit
            .saturating_mul(4)
            .min(request.limit.saturating_add(256));
        let mut results = self
            .search(
                request.namespace,
                request.vector,
                fetch,
                request.include_tasks,
                request.include_archived,
            )
            .await?;
        let filled = results.len() >= fetch;
        results.retain(|r| {
            crate::rebac::can_read_memory(
                request.principal,
                &r.payload.user_id,
                &r.payload.metadata,
            )
        });
        let incomplete = filled && results.len() < request.limit;
        results.truncate(request.limit);
        Ok(DomainSearchOutcome {
            results,
            mode: DomainMatchMode::Vector,
            incomplete,
            window_filled: filled,
        })
    }

    /// Search with the in-house multi-field lexical engine.
    ///
    /// The default implementation refuses instead of returning an empty list:
    /// a backend that cannot do lexical search must not look like a namespace
    /// with no matching memories.
    ///
    /// The knobs are orthogonal and every caller names them; the concrete store
    /// funnels them into one request struct. Same rationale as the documented
    /// allow on `LadybugStore::search_tantivy_lexical_paged`.
    #[allow(clippy::too_many_arguments)]
    async fn search_lexical(
        &self,
        _request: LexicalSearchRequest<'_>,
    ) -> Result<LexicalSearchOutcome> {
        anyhow::bail!("lexical-inhouse search is not supported by this store")
    }

    /// Rebuild the in-house lexical index from the store of record. Returns the
    /// number of documents indexed.
    async fn rebuild_lexical_index(&self, _namespace: Option<&str>) -> Result<usize> {
        anyhow::bail!("lexical-inhouse search is not supported by this store")
    }

    /// Write a self-contained snapshot of the store into `dir`.
    ///
    /// This is a checkpointed file copy, not the engine's EXPORT DATABASE:
    /// lbug 0.20.4 SIGSEGVd planning EXPORT DATABASE on every store (gdb:
    /// planExportTableData -> std::__format on a dangling string_view).
    /// Revalidated on lbug 0.22.3: EXPORT DATABASE of a fixture store
    /// succeeded (Linux x86_64), but the snapshot stays a file copy — the
    /// store is a single file whose only writer is one daemon, so a copy
    /// taken right after CHECKPOINT is a consistent snapshot.
    async fn export_database(&self, dir: &str) -> Result<()>;

    /// Flush everything written so far to durable storage. A long-running
    /// process must call this; writes that only reached the WAL are discarded
    /// if the process dies before the engine checkpoints on its own.
    async fn checkpoint(&self) -> Result<()>;

    /// True when a write has landed that no checkpoint has flushed yet.
    ///
    /// A checkpoint waits for every active transaction to drain, so it cannot
    /// get that window while queries keep arriving. Knowing there is nothing to
    /// flush lets the daemon skip the attempt entirely rather than block on one
    /// that would only time out. Conservative by default: assume there is.
    fn is_dirty(&self) -> bool {
        true
    }

    /// Whether this store was opened through a recovery fallback in
    /// `with_system_config` — the checksum-mismatch reopen, the
    /// unverified-WAL replay, or the WAL-discard reopen — rather than
    /// the normal verified open. A recovery open's view of the store is
    /// unauthenticated; callers and operators should treat recovered
    /// opens as degraded provenance. Conservative by default: assume a
    /// normal open.
    fn opened_via_recovery(&self) -> bool {
        false
    }
}

/// The request one file-scoped graph read carries: which node to resolve and
/// which rows to drop before the limit is applied.
#[derive(Debug)]
pub struct MemoriesForFileRequest<'a> {
    pub namespace: &'a str,
    pub source: Option<&'a str>,
    pub path: &'a str,
    pub symbol: Option<&'a str>,
    pub include_ancestors: bool,
    pub memory_types: &'a [String],
    pub exclude_ids: &'a [String],
    pub limit: usize,
}

/// The request one bounded graph traversal carries: seed, relation and type
/// filters, page controls, and the cross-namespace boundary policy.
#[derive(Debug)]
pub struct RelatedRequest<'a> {
    pub namespace: &'a str,
    pub seed: &'a str,
    pub relations: &'a [String],
    pub direction: RelatedDirection,
    pub max_hops: usize,
    pub memory_types: &'a [String],
    pub limit: usize,
    pub cursor: Option<&'a RelatedCursor>,
    pub cross_namespace: &'a crate::graph_read::traversal::CrossNamespacePolicy,
}

/// Graph-read capability, exposed beside `VectorStore` rather than folded into
/// it (spec §4.6): file nodes carry a zero vector, so any backend that only
/// knows vector search cannot answer these and must say so. A backend that
/// does not implement `GraphRead` is reached through `AsAny` and answered with
/// `unsupported`, never an empty result.
#[async_trait]
pub trait GraphRead: Send + Sync {
    /// Deterministic, zero-embedding lookup of the active `rule`/`fact`/
    /// `procedure` memories governing a file, symbol, or its ancestors; below
    /// them, the memories that cite the file (`refs`, `locations` or their
    /// `location`) without a link to it (`GraphMatchKind::CitesFile`).
    ///
    /// `source` (a source key) selects the active generation to resolve node
    /// ids against; `None` uses the most recently published generation.
    /// `memory_types` is empty meaning "no type filter"; `limit` is capped at
    /// `MAX_LIMIT` by the implementation. `exclude_ids` names memory ids to
    /// drop, and is applied *before* `limit` so an excluded hit never crowds
    /// out a live one.
    ///
    /// The knobs are orthogonal and every caller names them; the concrete store
    /// funnels them into one request struct. Same rationale as the documented
    /// allow on `LadybugStore::search_tantivy_lexical_paged`.
    #[allow(clippy::too_many_arguments)]
    async fn memories_for_file(
        &self,
        request: MemoriesForFileRequest<'_>,
    ) -> Result<Vec<MemoryHit>>;

    /// Bounded 1–2 hop traversal from a seed node (spec §4.2). `relations`
    /// empty means all four; `direction` controls orientation; `max_hops` is
    /// clamped to `[1, 2]`; `memory_types` empty means no type filter; `limit`
    /// is clamped to `[1, MAX_LIMIT]`. `cursor` resumes a page only when its
    /// fingerprint and generation still match the current query and store, so
    /// retirement/privacy are rechecked on every page. `cross_namespace` is
    /// the boundary policy: same-namespace hops are always allowed, and a
    /// cross-namespace hop requires an explicit opt-in (plus an optional
    /// target allowlist).
    async fn related(&self, request: RelatedRequest<'_>) -> Result<RelatedResult>;
}

/// Trait for durable task intake ledger operations (PQTH).
/// Separate from VectorStore because intake uses operational tables, not memory rows.
#[async_trait::async_trait]
pub trait IntakeStore: Send + Sync {
    /// Create intake receipt and candidate(s) atomically.
    async fn create_receipt(
        &self,
        request: crate::task::intake::CreateReceiptRequest,
    ) -> Result<crate::task::intake::CreateReceiptResult, String>;

    /// List receipts with pagination.
    async fn list_receipts(
        &self,
        request: crate::task::intake::ListReceiptsRequest,
    ) -> Result<crate::task::intake::IntakeListResponse<crate::task::intake::IntakeReceipt>, String>;

    /// List candidates with filters and pagination.
    async fn list_candidates(
        &self,
        request: crate::task::intake::ListCandidatesRequest,
    ) -> Result<crate::task::intake::IntakeListResponse<crate::task::intake::IntakeCandidate>, String>;

    /// Resolve a candidate with CAS (atomic compare-and-swap).
    async fn resolve_candidate(
        &self,
        request: crate::task::intake::ResolveCandidateRequest,
    ) -> Result<crate::task::intake::ResolveCandidateResult, String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The snapshot method is required, so every implementor states its answer:
    /// a store that cannot report the row-pinned snapshot must fail the bracket
    /// closed explicitly. Synthesizing version-0 rows would silently disable
    /// the A→B→A detection.
    #[tokio::test]
    async fn an_unsupported_store_fails_the_generation_bracket_closed() {
        struct SnapshotlessStore;
        impl AsAny for SnapshotlessStore {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        #[async_trait::async_trait]
        impl VectorStore for SnapshotlessStore {
            async fn active_generation_snapshot(
                &self,
                _namespace: &str,
            ) -> Result<Vec<(String, u64, u64)>> {
                Err(anyhow::anyhow!(
                    "active_generation_snapshot is not supported by this store: a \
                     generation-bracketed read fails closed instead of synthesizing version-0 rows"
                ))
            }
            async fn delete(&self, _namespace: &str, _id: &str) -> Result<()> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn clear_ingested(&self, _namespace: &str) -> Result<()> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn relink_edges(&self, _namespace: &str, _source_key: &str) -> Result<usize> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn get(
                &self,
                _namespace: &str,
                _id: &str,
            ) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn relocate(&self, _id: &str, _from: &str, _to: &str) -> Result<RelocateOutcome> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn list_namespaces(&self) -> Result<Vec<String>> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn increment_access_count(&self, _namespace: &str, _id: &str) -> Result<()> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn export_database(&self, _dir: &str) -> Result<()> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn checkpoint(&self) -> Result<()> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn init(&self, _namespace: &str) -> Result<()> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn upsert(
                &self,
                _namespace: &str,
                _id: &str,
                _vector: Vec<f32>,
                _payload: MemoryPayload,
            ) -> Result<UpsertReport> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn search(
                &self,
                _namespace: &str,
                _vector: Vec<f32>,
                _limit: usize,
                _include_tasks: bool,
                _include_archived: bool,
            ) -> Result<Vec<SearchResult>> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn list(
                &self,
                _namespace: &str,
                _user_id: Option<&str>,
                _memory_type: Option<&str>,
            ) -> Result<Vec<SearchResult>> {
                unreachable!("the snapshot must not touch the store")
            }
            async fn export_graph(
                &self,
                _include_retired: bool,
                _include_archived: bool,
                _project_contexts: &HashMap<String, PathBuf>,
                _anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
            ) -> Result<serde_json::Value> {
                unreachable!("the snapshot must not touch the store")
            }
        }

        let error = SnapshotlessStore
            .active_generation_snapshot("ns")
            .await
            .expect_err("a store without a row-pinned snapshot must fail the bracket");
        assert!(
            error
                .to_string()
                .contains("active_generation_snapshot is not supported"),
            "unexpected error: {error}"
        );
    }

    /// A store that inherits the versioned-CAS default must not silently
    /// ignore a version constraint: that would claim ABA protection it does
    /// not have. It fails closed before touching the store.
    #[tokio::test]
    async fn the_versioned_cas_default_refuses_a_version_constraint() {
        struct UnversionedStore;
        impl AsAny for UnversionedStore {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        #[async_trait::async_trait]
        impl VectorStore for UnversionedStore {
            async fn active_generation_snapshot(
                &self,
                _namespace: &str,
            ) -> Result<Vec<(String, u64, u64)>> {
                Ok(Vec::new())
            }
            async fn publish_generation_cas(
                &self,
                _namespace: &str,
                _source_key: &str,
                _expected: u64,
                _target: u64,
                _pending: bool,
            ) -> Result<Option<u64>> {
                unreachable!("a version constraint must fail before the generation-only CAS")
            }
            async fn delete(&self, _namespace: &str, _id: &str) -> Result<()> {
                unreachable!("the CAS must not touch the store")
            }
            async fn clear_ingested(&self, _namespace: &str) -> Result<()> {
                unreachable!("the CAS must not touch the store")
            }
            async fn relink_edges(&self, _namespace: &str, _source_key: &str) -> Result<usize> {
                unreachable!("the CAS must not touch the store")
            }
            async fn get(
                &self,
                _namespace: &str,
                _id: &str,
            ) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
                unreachable!("the CAS must not touch the store")
            }
            async fn relocate(&self, _id: &str, _from: &str, _to: &str) -> Result<RelocateOutcome> {
                unreachable!("the CAS must not touch the store")
            }
            async fn list_namespaces(&self) -> Result<Vec<String>> {
                unreachable!("the CAS must not touch the store")
            }
            async fn increment_access_count(&self, _namespace: &str, _id: &str) -> Result<()> {
                unreachable!("the CAS must not touch the store")
            }
            async fn export_database(&self, _dir: &str) -> Result<()> {
                unreachable!("the CAS must not touch the store")
            }
            async fn checkpoint(&self) -> Result<()> {
                unreachable!("the CAS must not touch the store")
            }
            async fn init(&self, _namespace: &str) -> Result<()> {
                unreachable!("the CAS must not touch the store")
            }
            async fn upsert(
                &self,
                _namespace: &str,
                _id: &str,
                _vector: Vec<f32>,
                _payload: MemoryPayload,
            ) -> Result<UpsertReport> {
                unreachable!("the CAS must not touch the store")
            }
            async fn search(
                &self,
                _namespace: &str,
                _vector: Vec<f32>,
                _limit: usize,
                _include_tasks: bool,
                _include_archived: bool,
            ) -> Result<Vec<SearchResult>> {
                unreachable!("the CAS must not touch the store")
            }
            async fn list(
                &self,
                _namespace: &str,
                _user_id: Option<&str>,
                _memory_type: Option<&str>,
            ) -> Result<Vec<SearchResult>> {
                unreachable!("the CAS must not touch the store")
            }
            async fn export_graph(
                &self,
                _include_retired: bool,
                _include_archived: bool,
                _project_contexts: &HashMap<String, PathBuf>,
                _anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
            ) -> Result<serde_json::Value> {
                unreachable!("the CAS must not touch the store")
            }
        }

        let error = UnversionedStore
            .publish_generation_cas_versioned("ns", "src", 0, 7, 1, false)
            .await
            .expect_err("a versioned CAS on an unversioned store must fail closed");
        assert!(
            error
                .to_string()
                .contains("cannot honor publication version 7"),
            "unexpected error: {error}"
        );
    }

    /// The relation-count assertion moved here from the v1 test: v2 declares
    /// exactly four relations, the fourth being the extraction edge. v3 keeps
    /// them and adds the rule-honesty fields (A6); v4 adds `procedure` and
    /// keeps every relation as it was; v5 adds the fact `topology` field,
    /// which is a field and not a relation; v6 adds the fact `attempt` and `domain_registry` fields.
    #[test]
    fn memory_vocabulary_v7_parses_and_has_exact_relations() {
        let v = memory_vocabulary();
        assert_eq!(v["vocabulary_version"], 12);
        let rels = v["relations"].as_object().unwrap();
        assert!(rels.contains_key("GOVERNS"));
        assert!(rels.contains_key("CONTAINS"));
        assert!(rels.contains_key("RELATES_TO"));
        assert!(rels.contains_key("EXTRACTED_FROM"));
        assert!(rels.contains_key("DEPENDS_ON"));
        assert_eq!(rels.len(), 5);
        assert_eq!(rels["GOVERNS"]["direction"], "directed");
        assert_eq!(rels["CONTAINS"]["direction"], "directed");
        assert_eq!(rels["RELATES_TO"]["direction"], "undirected");
        assert_eq!(rels["EXTRACTED_FROM"]["direction"], "directed");
        assert_eq!(rels["EXTRACTED_FROM"]["source_role"], "memory");
        assert_eq!(rels["EXTRACTED_FROM"]["target_role"], "task");
        assert_eq!(
            rels["EXTRACTED_FROM"]["declaration_direction"],
            "self_to_target"
        );
        assert_eq!(rels["EXTRACTED_FROM"]["metadata_key"], "extracted_from");
        let fact = &v["memory_types"]["fact"]["fields"];
        assert!(
            fact.get("attempt").is_some(),
            "the fact declares the attempt shape: {v}"
        );
        assert!(
            fact.get("domain_registry").is_some(),
            "the fact declares the registry shape: {v}"
        );
        assert_eq!(fact["attempt"]["type"], "object");
        assert_eq!(fact["domain_registry"]["type"], "object");
    }

    #[test]
    fn memory_vocabulary_declares_task_as_a_non_structural_type() {
        let v = memory_vocabulary();
        let types = v["memory_types"].as_object().unwrap();
        assert!(types.contains_key("task"));
        assert!(!types["task"]["structural"].as_bool().unwrap());
    }

    /// A6 rule honesty (v3): a rule declares whether any machine enforces it.
    #[test]
    fn memory_vocabulary_rule_declares_enforcement_fields() {
        let v = memory_vocabulary();
        let fields = &v["memory_types"]["rule"]["fields"];
        assert_eq!(
            fields["enforcement"]["enum"],
            serde_json::json!(["ENFORCED", "PARTIAL", "NOT_ENFORCED"])
        );
        assert!(fields["source"].is_object());
        assert!(fields["guard"].is_object());
    }

    /// v4 procedural memory: a non-structural type carrying all six of its
    /// fields. The trigger enum lives here, in the vocabulary, rather than in
    /// wiring.rs's closed `fires_on` registry -- a procedure is data an
    /// operator writes, not code.
    #[test]
    fn memory_vocabulary_declares_procedure_with_its_six_fields() {
        let v = memory_vocabulary();
        let procedure = &v["memory_types"]["procedure"];
        assert!(!procedure["structural"].as_bool().unwrap());
        let fields = procedure["fields"].as_object().unwrap();
        for field in [
            "trigger",
            "remaining_fires",
            "valid_to",
            "last_performed_at",
            "performance_count",
            "last_episodic_pointer",
        ] {
            assert!(fields.contains_key(field), "procedure declares {}", field);
        }
        assert_eq!(
            fields["trigger"]["enum"],
            json!([
                "session-start",
                "before-edit",
                "after-mutation",
                "every-n-sessions:N",
                "every-n-days:N"
            ])
        );
        for nullable in ["remaining_fires", "valid_to", "last_performed_at"] {
            assert_eq!(
                fields[nullable]["type"],
                json!(["integer", "null"]),
                "{} is nullable",
                nullable
            );
        }
        assert_eq!(fields["performance_count"]["type"], json!("integer"));
        assert_eq!(
            fields["last_episodic_pointer"]["type"],
            json!(["string", "null"])
        );
        // The memory_type summary is what tools/list shows an agent, so it has
        // to name the new type.
        assert!(
            v["tool_summaries"]["memory_type"]
                .as_str()
                .unwrap()
                .contains("procedure")
        );
    }

    /// v5 access topology: a fact declares the access path it describes, so a
    /// reader can see which component reaches which system over which
    /// channel, and which boundary that channel crosses.
    #[test]
    fn memory_vocabulary_declares_the_topology_field_on_a_fact() {
        let v = memory_vocabulary();
        let topology = &v["memory_types"]["fact"]["fields"]["topology"];
        assert_eq!(topology["type"], "object");
        let definition = topology["definition"]
            .as_str()
            .expect("the topology field carries a definition");
        for key in [
            "component",
            "target_system",
            "channel",
            "credential_boundary",
            "reason",
        ] {
            assert!(
                definition.contains(key),
                "the topology definition names {}",
                key
            );
        }
        assert!(
            definition.contains("Extra keys are ignored."),
            "the topology definition states what happens to an extra key"
        );
        // The summaries are how the agent discovers the shape, so both of
        // them have to carry it.
        for key in ["add", "memory_type"] {
            let summary = v["tool_summaries"][key].as_str().unwrap();
            assert!(
                summary.contains("metadata.topology"),
                "the {} summary mentions metadata.topology",
                key
            );
            assert!(
                summary.contains("component, target_system, channel, credential_boundary, reason"),
                "the {} summary names the five topology keys",
                key
            );
        }
    }

    #[test]
    fn memory_vocabulary_keeps_code_ast_as_symbol_alias() {
        let v = memory_vocabulary();
        assert_eq!(v["type_aliases"]["code_ast"], "symbol");
        // Structural types match STRUCTURAL_MEMORY_TYPES in ladybug.rs
        let types = v["memory_types"].as_object().unwrap();
        assert!(types["directory"]["structural"].as_bool().unwrap());
        assert!(types["file"]["structural"].as_bool().unwrap());
        assert!(types["markdown"]["structural"].as_bool().unwrap());
        assert!(!types["symbol"]["structural"].as_bool().unwrap());
    }

    #[test]
    fn search_result_serialization_never_exposes_evidence() {
        let sr = SearchResult {
            id: "test-id".to_string(),
            score: 1.0,
            payload: MemoryPayload {
                content: "c".into(),
                user_id: "u".into(),
                memory_type: "rule".into(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: serde_json::json!({}),
            },
            evidence: Some(vec![SearchEvidence {
                kind: EvidenceKind::DirectMatch,
                path: vec![],
                explanation: "test".into(),
                derivation: vec![],
            }]),
        };
        let json = serde_json::to_value(&sr).unwrap();
        assert!(
            json.get("evidence").is_none(),
            "evidence must be skip-serialized"
        );
    }

    #[test]
    fn search_result_deserialization_defaults_evidence_to_none() {
        let json_str = r#"{"id":"x","score":0.5,"payload":{"content":"c","user_id":"u","memory_type":"rule","location":"","location_lines":"","metadata":{}}}"#;
        let sr: SearchResult = serde_json::from_str(json_str).unwrap();
        assert_eq!(sr.id, "x");
        assert!(sr.evidence.is_none());
    }

    #[test]
    fn evidence_json_has_exact_kind_path_and_explanation() {
        let ev = SearchEvidence {
            kind: EvidenceKind::Governs2hop,
            path: vec![
                EvidenceEdge {
                    source: "a".into(),
                    relation: "CONTAINS".into(),
                    target: "b".into(),
                },
                EvidenceEdge {
                    source: "c".into(),
                    relation: "GOVERNS".into(),
                    target: "b".into(),
                },
            ],
            explanation: "explanation".into(),
            derivation: vec![],
        };
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["kind"], "governs_2hop");
        assert_eq!(json["path"][0]["source"], "a");
        assert_eq!(json["path"][0]["relation"], "CONTAINS");
        assert_eq!(json["path"][1]["target"], "b");
        assert_eq!(json["explanation"], "explanation");
    }

    /// The provenance line the gate enforces and the ranker rewards. Every shape
    /// the field legitimately takes has to land on the right side of it: a
    /// blank has to be indistinguishable from absent (padding with
    /// `"source": ""` must not satisfy the gate), and number/boolean/array
    /// sources carry no provenance.
    #[test]
    fn has_source_covers_every_shape_the_field_takes() {
        for absent in [json!({}), json!({ "kind": "rule" })] {
            assert!(
                !has_source(&absent),
                "absent source is not provenance: {}",
                absent
            );
        }
        for blank in [
            json!({ "source": null }),
            json!({ "source": {} }),
            json!({ "source": "" }),
            json!({ "source": "  " }),
            json!({ "source": 42 }),
            json!({ "source": true }),
            json!({ "source": [] }),
            json!({ "source": ["a"] }),
        ] {
            assert!(
                !has_source(&blank),
                "shapeless source is not provenance: {}",
                blank
            );
        }
        for real in [
            json!({ "source": "owner 2026-10-08" }),
            json!({ "source": { "kind": "derived", "ref": "task-wiot", "captured_at": "2026-10-09" } }),
        ] {
            assert!(has_source(&real), "real source is provenance: {}", real);
        }
    }

    /// The reserved prefix is matched after trimming surrounding whitespace and
    /// folding ASCII case, so padding or an upper-cased spelling cannot smuggle
    /// an operator ingest into the staging machinery (issue #417).
    #[test]
    fn reserved_ingest_destination_normalizes_whitespace_and_case() {
        assert!(is_reserved_ingest_destination(INTERNAL_INGEST_STAGE_PREFIX));
        assert!(is_reserved_ingest_destination(
            "__neurostrata_ingest_stage__probe"
        ));
        assert!(is_reserved_ingest_destination(
            " __neurostrata_ingest_stage__x"
        ));
        assert!(is_reserved_ingest_destination(
            "__NEUROSTRATA_INGEST_STAGE__x"
        ));
        assert!(is_reserved_ingest_destination(
            "\t__NeuroStrata_Ingest_Stage__x\n"
        ));
        assert!(!is_reserved_ingest_destination("__neurostrata_ingest_stag"));
        assert!(!is_reserved_ingest_destination("project__neurostrata"));
    }
}

#[cfg(test)]
mod search_with_domain_default_tests;
