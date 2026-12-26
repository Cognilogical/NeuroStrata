use super::RowResult;
use super::escape_ladybug_string;
use super::inspect_memory_embedding_and_count;
use super::reconcile_empty_locked_unknown_width;
use super::split_scoped_id;
use super::store_has_real_vector;
use anyhow::Result;
use lbug::Connection;
use std::path::PathBuf;
use std::sync::Arc;

/// The store-state sidecar as this process knows it.
#[derive(Clone)]
pub(super) enum CachedStoreState {
    /// A sidecar exists on disk (written by us or a previous process):
    /// its content is authoritative. Boxed so the enum stays small: the
    /// other variants carry no payload and this one is copied around a lot.
    Recorded(Box<crate::model_choice::StoreState>),
    /// No sidecar, and this process must not create a pristine one: the
    /// store predates the sidecar (or its sidecar is unreadable), so it
    /// is treated as data-bearing with an unknown descriptor.
    LockedUnknown,
    /// A fresh store whose pristine sidecar could not be written yet
    /// (the configured model did not resolve); retried on later calls.
    FreshUnrecorded,
    /// A sidecar is present but unparseable (corrupt, unreadable, or a
    /// version this build does not understand): a recorded identity
    /// exists but cannot be verified, so identity-consulting opens
    /// refuse. Distinct from `LockedUnknown`, which is absence — a
    /// corrupt sidecar must never be attested over or cured silently.
    Unparseable(String),
}

/// Process-local identity for a database file, independent of the spelling
/// used to open it. A symlinked directory, a `..` segment or a relative
/// spelling all name one database, so they must key one writer turn and one
/// sidecar cache. A file that does not exist yet is anchored through its
/// nearest existing ancestor.
pub(super) fn db_alias_key(path: &std::path::Path) -> PathBuf {
    // A bare relative path, `./db` and the absolute form name one file. Anchor
    // relative spellings at the current directory before canonicalizing their
    // existing ancestors, so they cannot get separate writer locks or sidecars.
    let anchored;
    let path = if path.is_relative() {
        anchored = std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf());
        anchored.as_path()
    } else {
        path
    };
    if let Ok(canonical) = dunce::canonicalize(path) {
        return canonical;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path;
    loop {
        let Some(parent) = cursor.parent() else {
            return path.to_path_buf();
        };
        if let Ok(canonical) = dunce::canonicalize(parent) {
            let mut anchored = canonical;
            for part in missing.iter().rev() {
                anchored.push(part);
            }
            return anchored;
        }
        if let Some(name) = cursor.file_name() {
            missing.push(name.to_os_string());
        }
        cursor = parent;
    }
}

/// The database path as the caller spelled it, anchored at the current
/// directory for relative spellings but not canonicalized. A sidecar written
/// beside a symlink alias lives here; canonical identity lives at
/// `db_alias_key`.
pub(super) fn db_supplied_path(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    }
}

/// Read the recorded store identity from the canonical sidecar, falling back to
/// a sidecar beside the supplied alias path only when the canonical one is
/// absent. A present-but-unparseable canonical sidecar stays authoritative: an
/// alias must not launder an untrustworthy identity into absence.
pub(super) fn read_store_state_for_path(
    path: &std::path::Path,
) -> crate::model_choice::StoreStateRead {
    let canonical = db_alias_key(path);
    let state = crate::model_choice::read_store_state(&canonical);
    if !matches!(state, crate::model_choice::StoreStateRead::Absent) {
        return state;
    }
    let supplied = db_supplied_path(path);
    if supplied == canonical {
        return state;
    }
    crate::model_choice::read_store_state(&supplied)
}

/// The first-write guard's restart-to-apply refusal.
///
/// `guard_first_write` returns this typed error — never a bare string —
/// so a caller can tell the refusal apart from an ordinary store
/// failure without matching on the message text. The distinction is
/// load-bearing: the refusal is actionable operator guidance (a
/// setup-time model choice was persisted while this process was
/// running, and a restart applies it), so user-facing surfaces must
/// show it verbatim instead of mapping it to their generic store-error
/// message the way every other upsert failure is mapped. Use
/// [`restart_to_apply_message`] to pull the refusal text out of an
/// `anyhow::Error` chain.
#[derive(Debug)]
pub struct RestartToApplyError {
    message: String,
}

impl RestartToApplyError {
    pub(super) fn new(message: String) -> Self {
        Self { message }
    }

    /// The full refusal text, exactly as it should reach the operator.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for RestartToApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RestartToApplyError {}

/// The restart-to-apply refusal's text, if `err` is (or wraps) the
/// first-write guard's refusal; `None` for every other error.
pub fn restart_to_apply_message(err: &anyhow::Error) -> Option<String> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<RestartToApplyError>())
        .map(|refusal| refusal.message().to_string())
}

/// The data-bearing identity refusal.
///
/// A store that has recorded data under one embedding model must never
/// be searched or written under another: the vectors would silently
/// mix two embedding spaces. Unlike [`RestartToApplyError`] — whose
/// refusal a restart resolves — this refusal survives a restart with
/// the same configuration; the operator must restore the recorded
/// model (or start from a new store; migrating a data-bearing store
/// is Phase B). The two errors are deliberately distinct types so
/// callers surface each verbatim and never confuse their remedies.
/// Use [`embedding_identity_refusal_message`] to pull the refusal text
/// out of an `anyhow::Error` chain.
#[derive(Debug)]
pub struct EmbeddingIdentityRefusal {
    message: String,
}

impl EmbeddingIdentityRefusal {
    pub(crate) fn new(message: String) -> Self {
        Self { message }
    }

    /// The refusal between a store's recorded descriptor and the
    /// descriptor a process would serve instead.
    pub(crate) fn between(
        recorded: &crate::traits::EmbeddingDescriptor,
        serving: &crate::traits::EmbeddingDescriptor,
    ) -> Self {
        Self::new(format!(
            "refusing to open a store that has recorded data: its recorded embedding model is '{}' (provider '{}', {} dims), but this process serves '{}' (provider '{}', {} dims). Searching or storing under a different model would silently mix embedding spaces. Restore the recorded model in embedders.json (or via NEUROSTRATA_MODEL), or start from a new store; migrating a data-bearing store to a new model is Phase B.",
            recorded.model,
            recorded.provider,
            recorded.dims,
            serving.model,
            serving.provider,
            serving.dims
        ))
    }

    /// The full refusal text, exactly as it should reach the operator.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for EmbeddingIdentityRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EmbeddingIdentityRefusal {}

/// The data-bearing identity refusal's text, if `err` is (or wraps)
/// one; `None` for every other error.
pub fn embedding_identity_refusal_message(err: &anyhow::Error) -> Option<String> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<EmbeddingIdentityRefusal>())
        .map(|refusal| refusal.message().to_string())
}

/// The configured model's embedding-space descriptor, synthesized from
/// the config directory and the store's width alone: the factored form
/// of [`LadybugStore::configured_embedding_descriptor`], so callers that
/// cannot borrow the store (the first-write flip handle below) reproduce
/// the identical descriptor.
pub(super) fn configured_embedding_descriptor_in(
    embed_config_dir: &std::path::Path,
    dimensions: usize,
) -> Result<crate::traits::EmbeddingDescriptor> {
    let configured = crate::embed::configured_model_in(embed_config_dir)?;
    if configured.base_url.is_some() && configured.api_key_env.is_some() {
        // The entry is one `build_embedder` serves through a
        // RemoteEmbedder (it branches on exactly this predicate):
        // synthesize that embedder's descriptor shape, resolving
        // api_model exactly as `build_embedder` does, so a process
        // serving the configured remote entry can satisfy S == C.
        return Ok(crate::traits::EmbeddingDescriptor {
            provider: "openai-compatible".into(),
            model: configured
                .api_model
                .clone()
                .unwrap_or_else(|| crate::embed::DEFAULT_REMOTE_API_MODEL.to_string()),
            revision: "unknown".into(),
            dims: dimensions,
            normalization: "unknown".into(),
            preprocessing: "unknown".into(),
            distance_metric: "cosine".into(),
        });
    }
    // Local entries: synthesize the name the loader actually serves. An
    // unresolvable configured name falls back inside `FastEmbedder::new`,
    // so comparing a verbatim name against the serving descriptor left every
    // pristine comparison false (issue #391): no birth record on a fresh
    // store, no adoption of a recorded-pristine one, and a first-write
    // refusal in every process. Resolving the name here keeps #98's strict
    // full-descriptor equality intact -- C is still compared field-wise to
    // S, it is just derived by the same resolution the loader performs.
    // `dims` stays the store's width on purpose: a config width that
    // disagrees with the loaded model is a real mismatch and must refuse.
    let loaded_model_name = crate::embed::resolved_local_model_name(&configured.model_name);
    Ok(crate::traits::EmbeddingDescriptor {
        provider: "fastembed".into(),
        model: loaded_model_name,
        revision: "onnx".into(),
        dims: dimensions,
        normalization: "unknown".into(),
        preprocessing: "unknown".into(),
        distance_metric: "cosine".into(),
    })
}

/// The primary key of the single `StoreIdentity` row: the store's own,
/// durable record of the embedder that produced its vectors (#409).
pub const STORE_IDENTITY_ID: &str = "embedding-identity";

/// The schema version of the persisted marker this build writes and reads.
/// A marker from a future version is refused on the vector paths rather
/// than read optimistically.
pub const STORE_IDENTITY_MARKER_VERSION: i64 = 1;

/// The single-row identity table. The seven descriptor columns mirror
/// [`crate::traits::EmbeddingDescriptor`] exactly, so the marker has no
/// column-order coupling to any other record; `adopted_from_*` / `adopted_at`
/// name an identity this build did not observe being written (a legacy store
/// adopted on open), and are `NULL` when no provenance was available.
pub(super) const STORE_IDENTITY_DDL: &str = "CREATE NODE TABLE StoreIdentity (id STRING, marker_version INT64, provider STRING, model STRING, revision STRING, dims INT64, normalization STRING, preprocessing STRING, distance_metric STRING, recorded_at STRING, adopted_from_provider STRING, adopted_from_model STRING, adopted_from_dims INT64, adopted_at STRING, PRIMARY KEY (id))";

/// The store's persisted embedding identity (#409): which embedder produced
/// the vectors in this store, and — when the record was inferred from a
/// legacy store rather than written with the first vector — which identity was
/// adopted and when.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreIdentityMarker {
    pub marker_version: i64,
    pub provider: String,
    pub model: String,
    pub revision: String,
    pub dims: usize,
    pub normalization: String,
    pub preprocessing: String,
    pub distance_metric: String,
    pub recorded_at: String,
    pub adopted_from_provider: Option<String>,
    pub adopted_from_model: Option<String>,
    pub adopted_from_dims: Option<usize>,
    pub adopted_at: Option<String>,
}

impl StoreIdentityMarker {
    /// The marker written inside the first vector's writer turn: the serving
    /// descriptor is the identity that produced the vector, and no adoption
    /// provenance applies.
    fn written_with_first_vector(descriptor: &crate::traits::EmbeddingDescriptor) -> Self {
        Self::from_descriptor(descriptor)
    }

    /// A legacy store's identity, adopted from its parseable store-state
    /// sidecar: the provenance names the record that was adopted.
    fn adopted_from_sidecar(
        descriptor: &crate::traits::EmbeddingDescriptor,
        adopted_at: String,
    ) -> Self {
        let mut marker = Self::from_descriptor(descriptor);
        marker.adopted_from_provider = Some(descriptor.provider.clone());
        marker.adopted_from_model = Some(descriptor.model.clone());
        marker.adopted_from_dims = Some(descriptor.dims);
        marker.adopted_at = Some(adopted_at);
        marker
    }

    fn from_descriptor(descriptor: &crate::traits::EmbeddingDescriptor) -> Self {
        Self {
            marker_version: STORE_IDENTITY_MARKER_VERSION,
            provider: descriptor.provider.clone(),
            model: descriptor.model.clone(),
            revision: descriptor.revision.clone(),
            dims: descriptor.dims,
            normalization: descriptor.normalization.clone(),
            preprocessing: descriptor.preprocessing.clone(),
            distance_metric: descriptor.distance_metric.clone(),
            recorded_at: chrono::Utc::now().to_rfc3339(),
            adopted_from_provider: None,
            adopted_from_model: None,
            adopted_from_dims: None,
            adopted_at: None,
        }
    }

    /// The persisted identity as the descriptor type the rest of the store
    /// compares against.
    pub fn descriptor(&self) -> crate::traits::EmbeddingDescriptor {
        crate::traits::EmbeddingDescriptor {
            provider: self.provider.clone(),
            model: self.model.clone(),
            revision: self.revision.clone(),
            dims: self.dims,
            normalization: self.normalization.clone(),
            preprocessing: self.preprocessing.clone(),
            distance_metric: self.distance_metric.clone(),
        }
    }
}

/// The audit budget: a whole-store survey that would not fit is cut short
/// rather than allowed to delay an open (#409).
pub const ROW_IDENTITY_AUDIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Rows per audit page.
pub const ROW_IDENTITY_AUDIT_PAGE_SIZE: usize = 500;

/// How many mismatching ids of each kind an audit log line shows, and how
/// many findings of a kind the audit retains. Total counts are kept
/// separately, so a fast scan of a badly broken store cannot grow the
/// returned vector without bound (#409 re-review).
pub const ROW_IDENTITY_AUDIT_LOG_SAMPLE: usize = 3;

/// The three ways a `Memory` row's id can contradict the namespace the row
/// claims (#409).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowIdentityMismatchKind {
    /// A generation-scoped id (`<namespace>::<generation>::<path>`) whose
    /// namespace segment is not the row's namespace.
    ScopedNamespace,
    /// A namespace-qualified id (`<namespace>::<path>`) whose namespace
    /// segment is not the row's namespace.
    ForeignQualified,
    /// An ingested row (`user_id = auto-ingestor`) with no namespace
    /// qualifier at all: the id cannot be attributed to the row's namespace.
    UnqualifiedIngested,
}

impl RowIdentityMismatchKind {
    fn label(self) -> &'static str {
        match self {
            Self::ScopedNamespace => "a generation-scoped id under another namespace",
            Self::ForeignQualified => "an id qualified by another namespace",
            Self::UnqualifiedIngested => "an unqualified ingested id",
        }
    }
}

/// One row the audit found contradicting its own namespace claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowIdentityMismatch {
    pub id: String,
    pub namespace: String,
    pub kind: RowIdentityMismatchKind,
}

/// The outcome of one bounded row-identity audit (#409). The audit always
/// reports; it never blocks an open and never repairs a row.
#[derive(Clone, Debug, PartialEq)]
pub struct RowIdentityAudit {
    pub started_at: String,
    pub elapsed_ms: u64,
    pub budget_ms: u64,
    pub scanned: usize,
    /// The budget ran out before the whole table was paged through.
    pub truncated: bool,
    /// Bounded per-kind samples, never one entry per bad row.
    pub mismatches: Vec<RowIdentityMismatch>,
    /// Exact count of findings per kind, including ones not retained.
    pub mismatch_counts: std::collections::BTreeMap<RowIdentityMismatchKind, usize>,
    /// Some findings were counted but not retained.
    pub mismatches_truncated: bool,
    /// Concurrent writes were observed during the keyset walk: rows inserted
    /// at or before the cursor may have been missed.
    pub concurrent_writes: bool,
}

/// Clears the audit's in-flight flag when the async function is cancelled at
/// an await. A plain `AtomicBool` latch set before the awaits would strand the
/// store with no audit result forever (#457 re-review).
pub(super) struct AuditInFlight<'a>(pub(super) &'a std::sync::atomic::AtomicBool);

impl Drop for AuditInFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Read the single persisted marker, or `None` when the table does not exist
/// yet (a store from before this build's first `init`, or a store that never
/// reached `init`).
pub(super) fn read_store_identity_marker(conn: &Connection) -> Result<Option<StoreIdentityMarker>> {
    let query = "MATCH (s:StoreIdentity {id: 'embedding-identity'}) \
                 RETURN s.marker_version, s.provider, s.model, s.revision, s.dims, \
                 s.normalization, s.preprocessing, s.distance_metric, s.recorded_at, \
                 s.adopted_from_provider, s.adopted_from_model, s.adopted_from_dims, s.adopted_at";
    let mut rows = match conn.query(query) {
        Ok(rows) => rows,
        Err(e) if store_identity_table_is_absent(&e.to_string()) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
        return Ok(None);
    };
    let marker_version = match row.first() {
        Some(lbug::Value::Int64(version)) => *version,
        _ => {
            anyhow::bail!(
                "the persisted embedding marker is unreadable: its marker_version is not an integer"
            )
        }
    };
    let dims = match row.get(4) {
        Some(lbug::Value::Int64(dims)) if *dims >= 0 => *dims as usize,
        _ => {
            anyhow::bail!(
                "the persisted embedding marker is unreadable: its dims is not a non-negative integer"
            )
        }
    };
    // Every descriptor field is required. Coercing a missing or wrongly
    // typed field to "" would present a half-marker as a usable identity
    // and let an unbound store vector-work with no trustworthy producer
    // (#457 re-review).
    let required_string = |index: usize, field: &'static str| -> Result<String> {
        match row.get(index) {
            Some(lbug::Value::String(value)) => Ok(value.clone()),
            _ => anyhow::bail!(
                "the persisted embedding marker is unreadable: {field} is missing or not a string"
            ),
        }
    };
    let optional_string = |index: usize| match row.get(index) {
        Some(lbug::Value::String(value)) => Some(value.clone()),
        _ => None,
    };
    Ok(Some(StoreIdentityMarker {
        marker_version,
        provider: required_string(1, "provider")?,
        model: required_string(2, "model")?,
        revision: required_string(3, "revision")?,
        dims,
        normalization: required_string(5, "normalization")?,
        preprocessing: required_string(6, "preprocessing")?,
        distance_metric: required_string(7, "distance_metric")?,
        recorded_at: required_string(8, "recorded_at")?,
        adopted_from_provider: optional_string(9),
        adopted_from_model: optional_string(10),
        adopted_from_dims: match row.get(11) {
            Some(lbug::Value::Int64(dims)) if *dims >= 0 => Some(*dims as usize),
            _ => None,
        },
        adopted_at: optional_string(12),
    }))
}

/// Write the marker row. Idempotent: `MERGE ... ON CREATE` never rewrites the
/// identity already recorded (callers compare before writing).
pub(super) fn write_store_identity_marker(
    conn: &Connection,
    marker: &StoreIdentityMarker,
) -> Result<()> {
    let optional_string = |value: &Option<String>| match value {
        Some(value) => format!("'{}'", escape_ladybug_string(value)),
        None => "NULL".to_string(),
    };
    let optional_dims = match marker.adopted_from_dims {
        Some(dims) => dims.to_string(),
        None => "NULL".to_string(),
    };
    let query = format!(
        "MERGE (s:StoreIdentity {{id: '{id}'}})
         ON CREATE SET s.marker_version = {version}, s.provider = '{provider}', \
         s.model = '{model}', s.revision = '{revision}', s.dims = {dims}, \
         s.normalization = '{normalization}', s.preprocessing = '{preprocessing}', \
         s.distance_metric = '{distance_metric}', s.recorded_at = '{recorded_at}', \
         s.adopted_from_provider = {adopted_from_provider}, \
         s.adopted_from_model = {adopted_from_model}, \
         s.adopted_from_dims = {adopted_from_dims}, s.adopted_at = {adopted_at}",
        id = escape_ladybug_string(STORE_IDENTITY_ID),
        version = marker.marker_version,
        provider = escape_ladybug_string(&marker.provider),
        model = escape_ladybug_string(&marker.model),
        revision = escape_ladybug_string(&marker.revision),
        dims = marker.dims,
        normalization = escape_ladybug_string(&marker.normalization),
        preprocessing = escape_ladybug_string(&marker.preprocessing),
        distance_metric = escape_ladybug_string(&marker.distance_metric),
        recorded_at = escape_ladybug_string(&marker.recorded_at),
        adopted_from_provider = optional_string(&marker.adopted_from_provider),
        adopted_from_model = optional_string(&marker.adopted_from_model),
        adopted_from_dims = optional_dims,
        adopted_at = optional_string(&marker.adopted_at),
    );
    conn.query(&query)?;
    Ok(())
}

fn store_identity_table_is_absent(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("storeidentity")
        && (lower.contains("does not exist") || lower.contains("not found"))
}

/// Whether a row's id contradicts the namespace the row claims (#409).
pub(super) fn classify_row_identity(
    id: &str,
    namespace: &str,
    user_id: &str,
) -> Option<RowIdentityMismatchKind> {
    if let Some((id_namespace, _, _)) = split_scoped_id(id) {
        if id_namespace != namespace {
            return Some(RowIdentityMismatchKind::ScopedNamespace);
        }
        return None;
    }
    if let Some((id_namespace, _)) = id.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR) {
        if id_namespace != namespace {
            return Some(RowIdentityMismatchKind::ForeignQualified);
        }
        return None;
    }
    if user_id == "auto-ingestor" {
        return Some(RowIdentityMismatchKind::UnqualifiedIngested);
    }
    None
}

/// One keyset page of the row-identity audit. Each page is a separate store
/// turn: a page that outlives its deadline releases the writer lock when its
/// blocking task finishes, instead of holding it for the rest of the survey.
/// Keyset, not SKIP: a concurrent insert or delete before an offset would
/// shift later pages and silently skip or repeat rows.
pub(super) fn audit_row_identity_page(
    conn: &Connection,
    after_id: Option<&str>,
) -> Result<Vec<(String, String, String)>> {
    let query = match after_id {
        Some(after) => format!(
            "MATCH (m:Memory) WHERE m.id > '{}' RETURN m.id, m.namespace, m.user_id \
             ORDER BY m.id LIMIT {}",
            escape_ladybug_string(after),
            ROW_IDENTITY_AUDIT_PAGE_SIZE
        ),
        None => format!(
            "MATCH (m:Memory) RETURN m.id, m.namespace, m.user_id \
             ORDER BY m.id LIMIT {}",
            ROW_IDENTITY_AUDIT_PAGE_SIZE
        ),
    };
    let mut page = Vec::with_capacity(ROW_IDENTITY_AUDIT_PAGE_SIZE);
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        page.push((
            row_text(row.first()),
            row_text(row.get(1)),
            row_text(row.get(2)),
        ));
    }
    Ok(page)
}

/// Total `Memory` row count, used as a witness for concurrent writes during
/// the keyset audit. `None` when the count query yields no row.
pub(super) fn memory_row_count(conn: &Connection) -> Result<Option<i64>> {
    let mut rows = conn.query("MATCH (m:Memory) RETURN count(m)")?;
    Ok(rows
        .next()
        .map(|row| row.row_result())
        .transpose()?
        .and_then(|row| match row.first() {
            Some(lbug::Value::Int64(count)) => Some(*count),
            _ => None,
        }))
}

/// A string cell (or `None` for a `NULL`/missing cell).
fn row_text(value: Option<&lbug::Value>) -> String {
    match value {
        Some(lbug::Value::String(value)) => value.clone(),
        Some(lbug::Value::Null(_)) | None => String::new(),
        Some(other) => format!("{other}"),
    }
}

/// The refusal for vector work under a descriptor that disagrees with the
/// store's own persisted marker (#409).
fn persisted_marker_refusal(
    persisted: &crate::traits::EmbeddingDescriptor,
    serving: &crate::traits::EmbeddingDescriptor,
) -> anyhow::Error {
    EmbeddingIdentityRefusal::new(format!(
        "refusing to use this store: its persisted embedding marker records model '{}' (provider '{}', {} dims), but this process serves '{}' (provider '{}', {} dims). The stored vectors were produced in a different embedding space, so searching or storing this model's vectors would silently mix them. Open the store with the recorded model, or start from a new store; migrating a data-bearing store to a new model is Phase B.",
        persisted.model,
        persisted.provider,
        persisted.dims,
        serving.model,
        serving.provider,
        serving.dims
    ))
    .into()
}

/// The refusal when the marker and the store-state sidecar both name an
/// identity and the two disagree: neither record can be preferred, so the
/// vector paths fail closed (#409).
fn marker_sidecar_disagreement_refusal(
    path: &std::path::Path,
    marker: &crate::traits::EmbeddingDescriptor,
    sidecar: &crate::traits::EmbeddingDescriptor,
) -> anyhow::Error {
    EmbeddingIdentityRefusal::new(format!(
        "refusing to use the store at {}: its persisted embedding marker records model '{}' (provider '{}', {} dims), but its store-state sidecar records model '{}' (provider '{}', {} dims). The two recorded embedding identities disagree, so the store's vectors cannot be attributed to one embedding space; repair the marker or the sidecar, or start from a new store. The open itself is not blocked.",
        path.display(),
        marker.model,
        marker.provider,
        marker.dims,
        sidecar.model,
        sidecar.provider,
        sidecar.dims
    ))
    .into()
}

/// The identity gate run inside the *same* store turn as a vector query.
/// Checking the marker in one turn and querying in another lets a concurrent
/// first write change the embedding space between the two (#457 re-review),
/// so callers clone this handle into the query closure.
#[derive(Clone)]
pub(super) struct VectorIdentityGate {
    pub(super) store_state: Arc<std::sync::Mutex<Option<CachedStoreState>>>,
    pub(super) local_path: PathBuf,
    pub(super) serving: Option<crate::traits::EmbeddingDescriptor>,
    pub(super) embed_config_dir: PathBuf,
    pub(super) dimensions: usize,
}

impl VectorIdentityGate {
    pub(super) fn check(&self, conn: &Connection, embeds_query: bool) -> Result<()> {
        let cached = {
            let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
            if cache.is_none() {
                let state = match crate::model_choice::read_store_state(&self.local_path) {
                    crate::model_choice::StoreStateRead::Recorded(recorded) => {
                        CachedStoreState::Recorded(recorded)
                    }
                    crate::model_choice::StoreStateRead::Unparseable(reason) => {
                        CachedStoreState::Unparseable(reason)
                    }
                    crate::model_choice::StoreStateRead::Absent => CachedStoreState::LockedUnknown,
                };
                *cache = Some(state);
            }
            cache.clone()
        };
        if let Some(CachedStoreState::Unparseable(reason)) = &cached {
            return Err(crate::model_choice::store_state_unparseable_error(
                &self.local_path,
                reason,
            ));
        }
        let marker = read_store_identity_marker(conn)?;
        if let Some(existing) = &marker {
            if existing.marker_version != STORE_IDENTITY_MARKER_VERSION {
                anyhow::bail!(
                    "refusing to use this store: its persisted embedding marker has version {}, but this build understands version {}. Upgrade or repair the marker before searching or writing; the open itself is not blocked.",
                    existing.marker_version,
                    STORE_IDENTITY_MARKER_VERSION
                );
            }
        }
        let persisted = marker.as_ref().map(|existing| existing.descriptor());
        let recorded = match &cached {
            Some(CachedStoreState::Recorded(recorded)) => Some(recorded),
            _ => None,
        };
        if let Some(persisted) = &persisted {
            if let Some(recorded) = recorded {
                if !persisted.compatible(&recorded.descriptor) {
                    return Err(marker_sidecar_disagreement_refusal(
                        &self.local_path,
                        persisted,
                        &recorded.descriptor,
                    ));
                }
            }
        }

        // A current descriptor is trustworthy only when a serving embedder is
        // bound, or — for an operation that embeds a fresh query under this
        // process's model — when an explicit configuration resolves. A write
        // that recycles a store-read vector embeds nothing, so an unbound
        // write must not be refused on configured-model drift alone.
        let current = match &self.serving {
            Some(serving) => Some(serving.clone()),
            None if embeds_query && self.embed_config_dir.join("embedders.json").is_file() => Some(
                configured_embedding_descriptor_in(&self.embed_config_dir, self.dimensions)?,
            ),
            None => None,
        };

        match (persisted, recorded) {
            (Some(persisted), _) => {
                // The marker is authoritative. A bound serving descriptor, or
                // a search under a drifted config, may contradict it; an
                // unbound write recycling a store-read vector may not.
                if let Some(current) = current.as_ref() {
                    if !persisted.compatible(current) {
                        return Err(persisted_marker_refusal(&persisted, current));
                    }
                } else if embeds_query {
                    anyhow::bail!(
                        "refusing to use this store: its persisted embedding marker cannot be compared to a current descriptor (no serving embedder and no resolvable configuration)"
                    );
                }
            }
            (None, Some(recorded)) => {
                // No marker: the sidecar is the only recorded identity. A
                // bound serving descriptor or a search under a drifted config
                // may contradict it; an unbound write recycling a store-read
                // vector may not.
                if let Some(current) = current.as_ref() {
                    if !recorded.descriptor.compatible(current) {
                        return Err(EmbeddingIdentityRefusal::between(
                            &recorded.descriptor,
                            current,
                        )
                        .into());
                    }
                } else if embeds_query && store_has_real_vector(conn)? {
                    anyhow::bail!(
                        "refusing to search vectors in a data-bearing store: no current descriptor is available to compare with its recorded identity"
                    );
                }
            }
            (None, None) => {
                // No marker and no sidecar: only a store with no real vectors
                // may be used. Rows of unknown provenance must not be searched
                // under this process's model (#457 re-review).
                if store_has_real_vector(conn)? {
                    anyhow::bail!(
                        "refusing to search vectors in a data-bearing store with no persisted embedding marker and no trustworthy sidecar identity"
                    );
                }
            }
        }
        Ok(())
    }
}

/// A clonable handle to the marker write that must land inside the first
/// vector's writer turn (#409), built at upsert entry.
#[derive(Clone)]
pub(super) struct FirstWriteMarker {
    pub(super) serving: Option<crate::traits::EmbeddingDescriptor>,
    pub(super) embed_config_dir: PathBuf,
    pub(super) dimensions: usize,
    /// The only trustworthy evidence a pre-existing row's producer can
    /// have: a parseable store-state sidecar. Width alone is not provenance.
    pub(super) provenance: Option<crate::traits::EmbeddingDescriptor>,
    /// Metadata-only synthetic vectors must not name an embedding model.
    pub(super) skip_identity: bool,
    #[cfg(test)]
    pub(super) fail_write: Arc<std::sync::atomic::AtomicBool>,
}

impl FirstWriteMarker {
    /// The identity this write will record: the serving descriptor when the
    /// process built an embedder, else the configured one (the same
    /// precedence the first-data flip uses).
    fn descriptor(&self) -> Option<crate::traits::EmbeddingDescriptor> {
        match &self.serving {
            Some(serving) => Some(serving.clone()),
            None => {
                configured_embedding_descriptor_in(&self.embed_config_dir, self.dimensions).ok()
            }
        }
    }

    /// Ensure the store's marker exists and agrees *before* the first vector
    /// is written. A marker write failure propagates, so the upsert refuses
    /// with zero vectors landed.
    ///
    /// `preserves_real_vector` means this write carries a metadata-only vector
    /// but leaves a real embedding on the target row: it still touches a
    /// data-bearing store, so the identity checks apply even though the
    /// incoming vector is not embedder output (#632).
    pub(super) fn ensure_written_before_first_vector(
        &self,
        conn: &Connection,
        preserves_real_vector: bool,
    ) -> Result<()> {
        // Metadata-only zero vectors embed nothing, and a row with no real
        // vector to preserve bypasses every identity check and writes no
        // marker at all (#457 re-review).
        if self.skip_identity && !preserves_real_vector {
            return Ok(());
        }
        // A direct upsert can target a store that predates this build and
        // never ran `init`: its `Memory` table exists but `StoreIdentity`
        // does not. Create the table before reading or MERGE-ing the marker
        // so the write path works on older stores too (#409).
        conn.query(&STORE_IDENTITY_DDL.replacen(
            "CREATE NODE TABLE",
            "CREATE NODE TABLE IF NOT EXISTS",
            1,
        ))?;
        if let Some(existing) = read_store_identity_marker(conn)? {
            if existing.marker_version != STORE_IDENTITY_MARKER_VERSION {
                anyhow::bail!(
                    "refusing to write vectors: the store's persisted embedding marker has version {}, but this build understands version {}; upgrade or repair the marker before writing more vectors.",
                    existing.marker_version,
                    STORE_IDENTITY_MARKER_VERSION
                );
            }
            let persisted = existing.descriptor();
            // Only a bound serving descriptor can establish that this write's
            // vectors belong to the persisted space. An unbound process can
            // recycle a store-read vector (which is already in the recorded
            // space) without embedding anything, so comparing it against the
            // *configured* model would refuse a write that mixes no spaces.
            if let Some(descriptor) = &self.serving {
                if !persisted.compatible(descriptor) {
                    return Err(persisted_marker_refusal(&persisted, descriptor));
                }
            }
            return Ok(());
        }
        // No marker yet and no identity to record means the write cannot name
        // the embedding space its vectors live in. Fail closed rather than
        // land vectors nobody can later attribute (#409).
        let Some(descriptor) = self.descriptor() else {
            anyhow::bail!(
                "refusing to write vectors: the store has no persisted embedding marker and this process can resolve no embedding identity (no serving or configured descriptor)"
            );
        };
        // Pre-existing rows belong to a legacy store. Their producer can
        // only be named by a trustworthy record (the parseable sidecar),
        // never by a matching width or by an unavailable catalog (#409
        // re-review). Fail closed instead of fabricating an identity.
        let facts = inspect_memory_embedding_and_count(conn).map_err(|e| {
            anyhow::anyhow!(
                "refusing to write vectors: cannot attest whether the store is empty ({e})"
            )
        })?;
        let marker = if facts.row_count().unwrap_or(0) > 0 && store_has_real_vector(conn)? {
            let Some(prov) = &self.provenance else {
                anyhow::bail!(
                    "refusing to write vectors: this data-bearing store has no persisted embedding marker and no trustworthy producer record (store-state sidecar); a matching embedding width is not identity. Open under the model that produced the rows or start a new store."
                );
            };
            if facts.physical_width() != Some(prov.dims) {
                anyhow::bail!(
                    "refusing to write vectors: the store's {} FLOAT rows contradict the recorded identity's {} dimensions",
                    facts.physical_width().unwrap_or(0),
                    prov.dims
                );
            }
            StoreIdentityMarker::adopted_from_sidecar(prov, chrono::Utc::now().to_rfc3339())
        } else {
            StoreIdentityMarker::written_with_first_vector(&descriptor)
        };
        #[cfg(test)]
        if self.fail_write.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("injected StoreIdentity marker write failure");
        }
        write_store_identity_marker(conn, &marker)
    }
}

/// A clonable handle to the legacy-adoption step: the shared store-state
/// cache, the sidecar path, and the serving/configured inputs needed to
/// record an identity the store itself never wrote (#409).
#[derive(Clone)]
pub(super) struct StoreIdentityAdoption {
    pub(super) store_state: Arc<std::sync::Mutex<Option<CachedStoreState>>>,
    pub(super) local_path: PathBuf,
    #[cfg(test)]
    pub(super) fail_write: Arc<std::sync::atomic::AtomicBool>,
}

impl StoreIdentityAdoption {
    /// This handle's view of the sidecar, mirroring `FirstWriteFlip`: a cold
    /// cache is classified from the file, and an absent file reads as
    /// `LockedUnknown` (a pre-sidecar store), never as a pristine record.
    fn cached_store_state(&self) -> CachedStoreState {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = &*cache {
            return state.clone();
        }
        let state = match crate::model_choice::read_store_state(&self.local_path) {
            crate::model_choice::StoreStateRead::Recorded(recorded) => {
                CachedStoreState::Recorded(recorded)
            }
            crate::model_choice::StoreStateRead::Unparseable(reason) => {
                CachedStoreState::Unparseable(reason)
            }
            crate::model_choice::StoreStateRead::Absent => CachedStoreState::LockedUnknown,
        };
        *cache = Some(state.clone());
        state
    }

    /// Record an adoption marker iff the store has data and no marker yet.
    /// Returns whether a marker was written. Every gate is a skip, not a
    /// refusal: adoption is best effort and retried on the next open.
    pub(super) fn adopt(&self, conn: &Connection) -> Result<bool> {
        if read_store_identity_marker(conn)?.is_some() {
            return Ok(false);
        }
        let facts = match inspect_memory_embedding_and_count(conn) {
            Ok(facts) => facts,
            Err(e) => {
                tracing::debug!("embedding-marker adoption skipped: catalog unavailable ({e})");
                return Ok(false);
            }
        };
        let rows = facts.row_count().unwrap_or(0);
        if rows <= 0 || !store_has_real_vector(conn)? {
            // No embedder-produced vector has landed yet (rows may be
            // metadata-only zero vectors), so there is no producer to adopt:
            // the first real vector writes the marker.
            return Ok(false);
        }
        let Some(physical_width) = facts.physical_width() else {
            // No attested vector width means the store cannot prove which
            // space its rows came from. Recording a guess here would pin a
            // false marker and refuse the later correct model.
            tracing::debug!(
                "embedding-marker adoption skipped: the store attests no embedding width"
            );
            return Ok(false);
        };
        // Only a parseable store-state sidecar is trustworthy provenance for
        // rows this process did not write. Width matches and absent evidence
        // are not identity: guessing here would pin a false producer and
        // later refuse the model that actually made the vectors (#409
        // re-review).
        let marker = match self.cached_store_state() {
            CachedStoreState::Recorded(recorded) => StoreIdentityMarker::adopted_from_sidecar(
                &recorded.descriptor,
                chrono::Utc::now().to_rfc3339(),
            ),
            CachedStoreState::Unparseable(reason) => {
                tracing::warn!(
                    "embedding-marker adoption skipped: the store-state sidecar is unparseable: {reason}"
                );
                return Ok(false);
            }
            other => {
                tracing::debug!(
                    "embedding-marker adoption skipped: no trustworthy producer record for this data-bearing store ({})",
                    match other {
                        CachedStoreState::LockedUnknown => "sidecar absent",
                        CachedStoreState::FreshUnrecorded => "store unrecorded",
                        CachedStoreState::Recorded(_) => "recorded",
                        CachedStoreState::Unparseable(_) => "unparseable",
                    }
                );
                return Ok(false);
            }
        };
        if marker.dims != physical_width {
            tracing::debug!(
                "embedding-marker adoption skipped: the store's FLOAT[{}] rows do not match the recorded identity's {} dimensions",
                physical_width,
                marker.dims
            );
            return Ok(false);
        }
        #[cfg(test)]
        if self.fail_write.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("injected StoreIdentity marker write failure");
        }
        write_store_identity_marker(conn, &marker)?;
        tracing::info!(
            "adopted the store's embedding identity as model '{}' (provider '{}', {} dims); adopted_from_model={:?}",
            marker.model,
            marker.provider,
            marker.dims,
            marker.adopted_from_model
        );
        Ok(true)
    }
}

/// Log one audit result, with a capped sample per mismatch kind. The audit
/// reports; the caller never turns a finding into an error (#409). A budgeted
/// scan is logged as `partial: true` so a truncated walk is never mistaken for
/// a full-table survey.
pub(super) fn log_row_identity_audit(audit: &RowIdentityAudit) {
    if audit.concurrent_writes {
        // A keyset walk has no snapshot: an insert at or before the cursor
        // is invisible to later pages, so the result is not an all-clear.
        tracing::warn!(
            "row identity audit: concurrent writes observed — the result is potentially incomplete; rows inserted at or before the cursor were not surveyed"
        );
    }
    if audit.truncated {
        // A partial survey is a finding in its own right: rows after the
        // cursor were not visited, so "no mismatch" would be a false all-clear.
        tracing::warn!(
            "row identity audit: partial: true — the {}ms budget expired after {} row(s); the rest of the table was not surveyed",
            audit.budget_ms,
            audit.scanned
        );
    }
    if audit.mismatches.is_empty() {
        tracing::debug!(
            "row identity audit: {} row(s) scanned in {}ms, no namespace mismatches",
            audit.scanned,
            audit.elapsed_ms
        );
        return;
    }
    if audit.mismatches_truncated {
        tracing::warn!(
            "row identity audit: finding samples capped at {} per kind ({} finding(s) counted); full ids are not retained",
            ROW_IDENTITY_AUDIT_LOG_SAMPLE,
            audit.mismatch_counts.values().sum::<usize>()
        );
    }
    for kind in [
        RowIdentityMismatchKind::ScopedNamespace,
        RowIdentityMismatchKind::ForeignQualified,
        RowIdentityMismatchKind::UnqualifiedIngested,
    ] {
        let Some(count) = audit.mismatch_counts.get(&kind).copied() else {
            continue;
        };
        if count == 0 {
            continue;
        }
        // An id comes from a caller-supplied row and can contain newlines or
        // terminal control characters; escape them so a sampled id cannot
        // forge additional log lines (#409).
        let sample: Vec<String> = audit
            .mismatches
            .iter()
            .filter(|mismatch| mismatch.kind == kind)
            .take(ROW_IDENTITY_AUDIT_LOG_SAMPLE)
            .map(|mismatch| mismatch.id.escape_default().to_string())
            .collect();
        tracing::warn!(
            "row identity audit: {} row(s) report {} (sample of up to {}: {}). Reported only; the store opened unchanged.",
            count,
            kind.label(),
            ROW_IDENTITY_AUDIT_LOG_SAMPLE,
            sample.join(", ")
        );
    }
}

/// A clonable handle to everything the first-data sidecar flip touches,
/// built from `&LadybugStore` at upsert entry so one clone can move into
/// the `'static` write closure: the flip is then performed by the same
/// blocking task that commits the write, immediately after the core
/// MERGE succeeds, whether or not the caller is still waiting (the
/// write deadline releases the caller, not the query). The flip is
/// monotonic and idempotent, so the collision-retry loop re-running the
/// closure is safe.
#[derive(Clone)]
pub(super) struct FirstWriteFlip {
    pub(super) store_state: Arc<std::sync::Mutex<Option<CachedStoreState>>>,
    pub(super) local_path: PathBuf,
    pub(super) serving: Option<crate::traits::EmbeddingDescriptor>,
    pub(super) embed_config_dir: PathBuf,
    pub(super) dimensions: usize,
    /// Metadata-only zero vectors are not embedder output: flipping the
    /// sidecar to data-bearing under this model would pin a producer that
    /// never produced a vector.
    pub(super) skip_identity: bool,
}

impl FirstWriteFlip {
    /// This handle's view of the store-state sidecar, mirroring
    /// `LadybugStore::cached_store_state`: the cache is shared with the
    /// store, and a state the store already loaded is authoritative. A
    /// cold cache is classified from the sidecar file alone — a
    /// parseable sidecar is `Recorded`; an absent one cannot be a
    /// pristine state this flip may move, so it reads as `LockedUnknown`
    /// and the flip no-ops; a present-but-unparseable one reads as
    /// `Unparseable`, which the flip likewise never rewrites. (The
    /// store's own first classification, with its fresh-store handling,
    /// has always run by upsert entry: `guard_first_write` and
    /// `check_data_bearing_identity` load it.)
    fn cached_store_state(&self) -> CachedStoreState {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = &*cache {
            return state.clone();
        }
        let state = match read_store_state_for_path(&self.local_path) {
            crate::model_choice::StoreStateRead::Recorded(recorded) => {
                CachedStoreState::Recorded(recorded)
            }
            crate::model_choice::StoreStateRead::Unparseable(reason) => {
                CachedStoreState::Unparseable(reason)
            }
            crate::model_choice::StoreStateRead::Absent => CachedStoreState::LockedUnknown,
        };
        *cache = Some(state.clone());
        state
    }

    fn set_cached_store_state(&self, state: CachedStoreState) {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        *cache = Some(state);
    }

    /// Flip the sidecar to data-bearing after the first successful
    /// write. Monotonic: only a pristine state flips, the recorded
    /// descriptor is kept, and nothing ever flips back. A failed sidecar
    /// write is logged loudly and the in-memory state still flips, so
    /// this process keeps treating the store as data-bearing.
    ///
    /// `preserves_real_vector` overrides `skip_identity`: a metadata-only
    /// write that leaves a real embedding in place is a data-bearing write for
    /// the sidecar's purposes (#632).
    pub(super) fn flip_store_state_to_data(&self, preserves_real_vector: bool) {
        if self.skip_identity && !preserves_real_vector {
            return;
        }
        match self.cached_store_state() {
            CachedStoreState::Recorded(mut recorded) if !recorded.has_data => {
                recorded.has_data = true;
                if let Err(e) = crate::model_choice::write_store_state_identity(
                    &db_alias_key(&self.local_path),
                    &recorded,
                ) {
                    tracing::error!(
                        "store-state sidecar flip failed after a successful write; the store has data but its sidecar still reads pristine: {e}"
                    );
                }
                self.set_cached_store_state(CachedStoreState::Recorded(recorded));
            }
            CachedStoreState::FreshUnrecorded => {
                // The pristine sidecar could not be written at init;
                // record the data flip directly. The descriptor is the
                // serving one when this process has an embedder (the
                // model that produced the vectors), else the configured
                // one. A recorded descriptor, once present, is never
                // rewritten by the flip — this branch runs only when
                // none exists yet. The serving preference is deliberate
                // and pinned by test: the flip records the model that
                // produced the vectors, never a config re-read.
                let descriptor = match &self.serving {
                    Some(serving) => Some(serving.clone()),
                    None => {
                        configured_embedding_descriptor_in(&self.embed_config_dir, self.dimensions)
                            .ok()
                    }
                };
                if let Some(descriptor) = descriptor {
                    let state = crate::model_choice::StoreState::new(true, descriptor);
                    if let Err(e) = crate::model_choice::write_store_state_identity(
                        &db_alias_key(&self.local_path),
                        &state,
                    ) {
                        tracing::error!(
                            "store-state sidecar flip failed after a successful write; the store has data but no sidecar records it: {e}"
                        );
                    }
                    self.set_cached_store_state(CachedStoreState::Recorded(Box::new(state)));
                }
            }
            _ => {}
        }
    }
}

/// A clonable handle to everything the LockedUnknown provenance
/// stamp touches, built from `&LadybugStore` at stamp-step entry so
/// one clone can move into the `'static` write closure: the
/// attestation and the stamp are then performed by the same blocking
/// task, inside the same writer's turn (see
/// `LadybugStore::reattest_and_upgrade_empty_locked_unknown_store_state`).
/// Mirrors [`FirstWriteFlip`], the handle that lets the committing
/// write task perform the first-data flip: a transition whose
/// decision is made under a writer's turn must be executed in that
/// turn, not by the caller after the turn has been released.
#[derive(Clone)]
pub(super) struct LockedUnknownStamp {
    pub(super) store_state: Arc<std::sync::Mutex<Option<CachedStoreState>>>,
    pub(super) local_path: PathBuf,
    pub(super) serving: Option<crate::traits::EmbeddingDescriptor>,
    pub(super) embed_config_dir: PathBuf,
    pub(super) dimensions: usize,
}

impl LockedUnknownStamp {
    /// This handle's view of the store-state sidecar, mirroring
    /// `FirstWriteFlip::cached_store_state`: the cache is shared
    /// with the store, and a state the store already loaded is
    /// authoritative. A present-but-unparseable sidecar classifies as
    /// `Unparseable`, never `LockedUnknown`, so the stamp's
    /// `LockedUnknown` gate can never attest over it. (The stamp
    /// step's callers have always loaded the cache by entry: `init`
    /// classifies the store to compute the upgrade candidacy before
    /// the stamp step runs.)
    fn cached_store_state(&self) -> CachedStoreState {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = &*cache {
            return state.clone();
        }
        let state = match read_store_state_for_path(&self.local_path) {
            crate::model_choice::StoreStateRead::Recorded(recorded) => {
                CachedStoreState::Recorded(recorded)
            }
            crate::model_choice::StoreStateRead::Unparseable(reason) => {
                CachedStoreState::Unparseable(reason)
            }
            crate::model_choice::StoreStateRead::Absent => CachedStoreState::LockedUnknown,
        };
        *cache = Some(state.clone());
        state
    }

    fn set_cached_store_state(&self, state: CachedStoreState) {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        *cache = Some(state);
    }

    /// Whether the serving descriptor equals the currently
    /// configured descriptor, mirroring
    /// `LadybugStore::serving_matches_configured` on this handle's
    /// snapshot of the configured-descriptor inputs. A resolution
    /// failure is logged and reads as "no match".
    fn serving_matches_configured(&self, serving: &crate::traits::EmbeddingDescriptor) -> bool {
        match configured_embedding_descriptor_in(&self.embed_config_dir, self.dimensions) {
            Ok(configured) => configured == *serving,
            Err(e) => {
                tracing::warn!("configured model did not resolve for the store-state sidecar: {e}");
                false
            }
        }
    }

    /// Attest emptiness from the engine and, iff the engine attests
    /// the table empty, record the pristine sidecar — as one unit.
    /// This is the whole decision-and-transition of the #74
    /// LockedUnknown provenance upgrade, and it runs only inside the
    /// stamp step's writer turn: splitting the stamp out of the turn
    /// would reopen the window in which a write commits after the
    /// empty check but before the stamp, landing under a
    /// `has_data: false` record its first-write flip cannot move
    /// (the flip no-ops on `LockedUnknown`). Fail-closed: a false
    /// attestation stamps nothing, and an attestation
    /// query-execution error downgrades to that same `false`, so
    /// nothing is stamped; only the width leg's drop/recreate DDL
    /// errors propagate.
    pub(super) fn attest_and_stamp(
        &self,
        conn: &Connection,
        dimensions: usize,
        create_node_table: &str,
        create_rel_tables: &[&str],
    ) -> Result<()> {
        let attested_empty = reconcile_empty_locked_unknown_width(
            conn,
            dimensions,
            create_node_table,
            create_rel_tables,
        )?;
        if attested_empty {
            self.stamp_pristine_identity();
        }
        Ok(())
    }

    /// Record the pristine sidecar for a LockedUnknown store the
    /// engine attested empty in this same writer's turn (issue #74),
    /// under the serving descriptor bound when the stamp step was
    /// entered. This is the recovery for fresh-store provenance lost
    /// across a non-serving open (or a refused first write): the bare
    /// DB file such an open leaves behind makes the store classify
    /// LockedUnknown, which no other path upgrades. The gates are
    /// deliberately narrow — the cached state is still
    /// LockedUnknown, a serving descriptor is bound, and serving
    /// matches the configuration (the same positive equality the
    /// FreshUnrecorded arm of `maintain_store_state` requires) — and
    /// the caller attested emptiness from the engine in this same
    /// turn, so a genuine pre-sidecar store with data is never
    /// recorded here. Best effort, like `maintain_store_state`: a
    /// sidecar failure is logged, not propagated, and the cached
    /// state stays LockedUnknown. A later init can retry the
    /// upgrade only from a fresh process or instance, and only
    /// while no write has landed: within this instance the latch
    /// is already set when the stamp step runs, the schema-ready
    /// fast path never re-enters this step, and the first write
    /// seals the store under an unrecorded identity (#91).
    fn stamp_pristine_identity(&self) {
        if !matches!(self.cached_store_state(), CachedStoreState::LockedUnknown) {
            return;
        }
        let Some(serving) = &self.serving else {
            return;
        };
        if !self.serving_matches_configured(serving) {
            return;
        }
        let state = crate::model_choice::StoreState::new(false, serving.clone());
        match crate::model_choice::write_store_state_identity(
            &db_alias_key(&self.local_path),
            &state,
        ) {
            Ok(()) => self.set_cached_store_state(CachedStoreState::Recorded(Box::new(state))),
            Err(e) => {
                tracing::warn!("store-state sidecar write failed: {e}")
            }
        }
    }
}

/// The Phase B migration handle for a data-bearing LockedUnknown
/// store (#77): a snapshot of the migration's inputs taken at entry
/// — the shared store-state cache, the sidecar path, the serving
/// descriptor this process is bound to, and the store's width — so
/// the whole decision-and-transition (attest rows > 0 AND physical
/// width == dimensions from the engine, then record the
/// `has_data: true` identity) runs as one unit inside a single
/// writer's turn, exactly as [`LockedUnknownStamp`] does for the
/// pristine upgrade.
#[derive(Clone)]
pub(super) struct LockedUnknownMigration {
    pub(super) store_state: Arc<std::sync::Mutex<Option<CachedStoreState>>>,
    pub(super) local_path: PathBuf,
    pub(super) serving: crate::traits::EmbeddingDescriptor,
    pub(super) dimensions: usize,
}

impl LockedUnknownMigration {
    /// Attest data-bearing identity from the engine and, iff the
    /// engine attests `Memory` holds rows AND its physical embedding
    /// width equals the serving width, record the `has_data: true`
    /// sidecar and move the cache to `Recorded`. A zero-row table, a
    /// width mismatch, an unreadable catalog, or an unexecutable
    /// attestation reads as `false` (nothing recorded, store left
    /// exactly as found — the LockedUnknown classification persists
    /// for a later verified open or migration attempt); only the
    /// writer's turn itself fails outward. A sidecar write failure
    /// is logged and reads as `false`, like the stamp.
    pub(super) fn migrate_data_bearing(&self, conn: &Connection) -> Result<bool> {
        // An attestation query that fails to execute mints no identity:
        // downgrade to the same refusal as any other negative
        // attestation, with the failure logged (the stamp's policy).
        let facts = match inspect_memory_embedding_and_count(conn) {
            Ok(facts) => facts,
            Err(e) => {
                tracing::warn!(
                    "data-bearing attestation could not execute ({e}); leaving the store as found"
                );
                return Ok(false);
            }
        };
        let Some(physical) = facts.physical_width() else {
            return Ok(false);
        };
        let Some(rows) = facts.row_count() else {
            return Ok(false);
        };
        if rows == 0 || physical != self.dimensions {
            return Ok(false);
        }
        // #409: the store's own persisted marker outranks anything this
        // open could synthesize. If a marker already exists and disagrees
        // with the serving descriptor, writing a `has_data: true` sidecar
        // here would fabricate a false identity for the store — and the
        // next open would see a marker/sidecar disagreement that refuses
        // every vector operation. Leave the sidecar exactly as found and
        // keep the marker, so reopening with the model that actually
        // produced the vectors still identifies the store.
        // Width and a serving descriptor are not provenance. With no
        // persisted marker and no sidecar there is no trustworthy record of
        // who produced these rows, so recording one here would fabricate an
        // identity that later refuses the real model (#409 re-review).
        let Some(marker) = read_store_identity_marker(conn)? else {
            tracing::warn!(
                "not recording a data-bearing store-state sidecar: this store holds vectors but has no persisted embedding marker; width and the serving model are not identity"
            );
            return Ok(false);
        };
        let persisted = marker.descriptor();
        if !persisted.compatible(&self.serving) {
            tracing::warn!(
                "not recording a data-bearing store-state sidecar: the store's persisted embedding marker records model '{}' (provider '{}', {} dims), but this process serves model '{}' (provider '{}', {} dims); the marker is preserved so an open under the recorded model can still identify the store",
                persisted.model,
                persisted.provider,
                persisted.dims,
                self.serving.model,
                self.serving.provider,
                self.serving.dims
            );
            return Ok(false);
        }
        let state = crate::model_choice::StoreState::new(true, self.serving.clone());
        match crate::model_choice::write_store_state_identity(
            &db_alias_key(&self.local_path),
            &state,
        ) {
            Ok(()) => {
                let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
                *cache = Some(CachedStoreState::Recorded(Box::new(state)));
                Ok(true)
            }
            Err(e) => {
                tracing::warn!("store-state sidecar write failed: {e}");
                Ok(false)
            }
        }
    }
}
