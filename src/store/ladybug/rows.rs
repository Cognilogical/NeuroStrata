use crate::parser::ingest::split_scoped_id;
use anyhow::Result;
use serde_json::Value;

/// Seam over lbug's `QueryResult` item type: 0.22.3 yields `Vec<Value>`
/// directly, 0.23.1 yields a `Result` over the row, whose error type
/// 0.22.3 does not export, so it is never named here. Normalizing both
/// shapes through this trait lets every row-consumption site compile
/// unchanged against either version; an already-materialized row (from a
/// collected `Vec`) passes through untouched.
pub(crate) trait RowResult {
    fn row_result(self) -> Result<Vec<lbug::Value>>;
}

impl RowResult for Vec<lbug::Value> {
    fn row_result(self) -> Result<Vec<lbug::Value>> {
        Ok(self)
    }
}

impl<E> RowResult for std::result::Result<Vec<lbug::Value>, E>
where
    E: std::error::Error + Send + Sync + 'static,
{
    fn row_result(self) -> Result<Vec<lbug::Value>> {
        self.map_err(anyhow::Error::from)
    }
}

/// Parse metadata JSON string with error handling and logging.
///
/// Damaged non-empty metadata fails closed for visibility: it becomes a
/// synthetic restricted sentinel so callers never treat it as public.
/// Non-empty JSON that parses to a non-null non-object is also fail-closed;
/// JSON `null` is valid empty metadata and stays `Value::Null` (public).
pub(super) fn parse_metadata_or_warn(raw: &str, context: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Null;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v) if v.is_object() || v.is_null() => v,
        Ok(_) => {
            tracing::warn!("{} JSON is not an object; failing closed", context);
            crate::rebac::damaged_metadata_sentinel()
        }
        Err(e) => {
            tracing::warn!("failed to parse {} JSON: {}", context, e);
            crate::rebac::damaged_metadata_sentinel()
        }
    }
}

/// The epoch-seconds `updated_at` a row carries, under the one extraction
/// rule every CAS site shares: the task clock first (`metadata.task.updated_at`,
/// integer or RFC3339 string), then the root stamp (`metadata.updated_at`,
/// integer or RFC3339 string). A malformed stamp yields `None` -- callers fall
/// back to a row fingerprint rather than forging a check on garbage. Keeping
/// this in one place is what stops the comparator and the completion call
/// sites from drifting apart: a parsed expectation must always be one the
/// comparator can reproduce.
pub(crate) fn extract_row_updated_at_epoch(meta: &Value) -> Option<i64> {
    fn epoch(value: &Value) -> Option<i64> {
        match value {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|dt| dt.timestamp()),
            _ => None,
        }
    }
    meta.get("task")
        .and_then(|t| t.get("updated_at"))
        .and_then(epoch)
        .or_else(|| meta.get("updated_at").and_then(epoch))
}

/// Read a boolean column out of a query row.
///
/// The value has to be read as a typed boolean, never as its rendered form:
/// lbug renders `Value::Bool(true)` as "True", so comparing the rendering
/// against "true" is never true and the flag silently reads false.
///
/// The debug assert turns a future column-type drift into a loud failure in
/// test builds instead of another silent inversion.
pub(super) fn row_flag_true(value: &lbug::Value) -> bool {
    debug_assert!(
        matches!(value, lbug::Value::Bool(_)),
        "the direction flag must be a typed boolean"
    );
    matches!(value, lbug::Value::Bool(true))
}

/// A publication stamp is a monotonic counter on the pointer row. `0` is only
/// an absent or unreadable legacy value: the schema migration explicitly
/// backfills pre-column rows to `1`, and the row-pinned snapshot reader fails
/// closed on a nonpositive version rather than accepting it as a stamp.
pub(super) fn publication_version_of(value: &lbug::Value) -> u64 {
    match value {
        lbug::Value::Null(_) => 0,
        other => format!("{other}").parse::<i64>().unwrap_or(0).max(0) as u64,
    }
}

/// The bare (logical) id inside a generation-scoped id, or `None` for unscoped
/// rows. Used to deduplicate the same logical target across generations.
pub(super) fn bare_id_of(id: &str) -> Option<String> {
    split_scoped_id(id).map(|(_, _, bare)| bare)
}

/// Namespace prefix of a qualified id (`ns::path` / `ns::G::path`).
pub(super) fn known_id_namespace(id: &str) -> &str {
    id.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
        .map(|(namespace, _)| namespace)
        .unwrap_or(id)
}

/// Deterministic candidate for several ids sharing one (namespace, path):
/// prefer a generation-scoped id, then the lowest generation, then the
/// lexicographically smallest id. Row-return order never decides the target.
pub(super) fn known_path_candidate<'a>(current: &'a str, candidate: &'a str) -> &'a str {
    fn rank(id: &str) -> (u8, u64, &str) {
        match crate::parser::ingest::split_scoped_id(id) {
            Some((_, generation, _)) => (0, generation, id),
            None => (1, u64::MAX, id),
        }
    }
    if rank(candidate) < rank(current) {
        candidate
    } else {
        current
    }
}

/// Normalize an evidence path for dedup: a one-hop undirected relation's endpoints are sorted; a directed relation is order-sensitive.
pub(super) fn norm_path(
    edges: &[crate::traits::EvidenceEdge],
    kind: &crate::traits::EvidenceKind,
) -> Vec<(String, String, String)> {
    let relations = &crate::traits::memory_vocabulary()["relations"];
    edges
        .iter()
        .map(|e| {
            if *kind == crate::traits::EvidenceKind::OneHop
                && relations[e.relation.as_str()]["direction"] == "undirected"
            {
                let (a, b) = if e.source <= e.target {
                    (e.source.clone(), e.target.clone())
                } else {
                    (e.target.clone(), e.source.clone())
                };
                (a, e.relation.clone(), b)
            } else {
                (e.source.clone(), e.relation.clone(), e.target.clone())
            }
        })
        .collect()
}

/// A Cypher float-array literal for `vector`. There is no native bind in
/// lbug 0.20.4, so vectors are spelled into the query; every element is
/// written with a decimal point (0 as 0.0) because the ARRAY_DISTANCE binder
/// refuses a pure-integer array.
pub(super) fn cypher_float_array(vector: &[f32]) -> String {
    let elements: Vec<String> = vector
        .iter()
        .map(|f| {
            let s = format!("{}", f);
            if s.contains('.') || s.contains('e') || s.contains('E') {
                s
            } else {
                format!("{}.0", s)
            }
        })
        .collect();
    format!("[{}]", elements.join(","))
}

pub(crate) fn escape_ladybug_string(s: &str) -> String {
    s.replace("\\", "\\\\").replace("'", "\\'")
}

/// Validates a Cypher relation (edge) type name before it is interpolated
/// into a query string. Relation types are compile-time constants today, but
/// this guard prevents a future code path that accepts user-supplied relation
/// names from becoming a Cypher-injection vector. Returns `true` only for
/// names matching `^[A-Z][A-Z0-9_]*$`.
pub(super) fn is_valid_relation_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// The namespace a row with no recoverable owner is moved into (`#408`).
///
/// Quarantine is a namespace, not a separate table: the row keeps its id,
/// content and edges, and every ordinary read stays scoped away from it. No
/// row is ever deleted by the store-open migration.
/// Internal, collision-resistant namespace for rows whose owner could not be
/// proven. A plain `_quarantine` name used to be a legal tenant namespace, so
/// reserving it verbatim would hide pre-existing tenant data after an upgrade.
/// The long engine-internal name makes an accidental tenant collision
/// implausible while keeping quarantine rows queryable by an operator.
///
/// The name is syntactically valid under current namespace validation, but
/// [`reject_quarantine_namespace`] and the store's ordinary read and mutator
/// guards refuse it, so no caller can create or address it as tenant data. A
/// legacy store that already holds rows under a tenant literally named
/// `"_quarantine"` keeps those rows completely intact and accessible: they are
/// ordinary tenant rows and the migration never touches them (#19).
pub const QUARANTINE_NAMESPACE: &str = "__neurostrata_migration_quarantine_408_b76e9591";

/// Refuse an operation that would read or mutate the store-migration namespace
/// as if it were a tenant (`#7`, `#8`).
///
/// Quarantine rows are recoverable only through the explicit
/// [`LadybugStore::get_quarantined`] path. Every ordinary mutator and read
/// surface funnels its namespace through this check so a quarantined row's
/// content and edges can never be rewritten, deleted, archived or exposed by a
/// caller that happened to learn the reserved name.
pub(super) fn reject_quarantine_namespace(namespace: &str, operation: &str) -> Result<()> {
    if namespace == QUARANTINE_NAMESPACE {
        anyhow::bail!(
            "namespace '{}' is reserved for store migration; {} is refused",
            QUARANTINE_NAMESPACE,
            operation
        );
    }
    Ok(())
}

/// Refuse a Memory write into `_embedded`: that scope stores the shared
/// embedded SHACL graphs, so a tenant row there would share their storage
/// identity. The internal embedded projection writes RDF rows, never Memory
/// rows, and is unaffected.
pub(super) fn reject_embedded_namespace(namespace: &str, operation: &str) -> Result<()> {
    if namespace == crate::store::ontology_catalog::EMBEDDED_NAMESPACE {
        anyhow::bail!(
            "namespace '{}' is reserved for the shared embedded ontology projection; {} is refused",
            crate::store::ontology_catalog::EMBEDDED_NAMESPACE,
            operation
        );
    }
    Ok(())
}
