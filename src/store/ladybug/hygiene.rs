use serde_json::Value;

/// Parse hygiene-row metadata. Empty, blank and JSON `null` read as an empty
/// public object; unreadable or non-object metadata returns `None` so the
/// caller leaves the row untouched and does not erase its access list.
pub(crate) fn hygiene_meta(meta_str: &str) -> Option<Value> {
    match meta_str.trim() {
        "" => Some(serde_json::json!({})),
        s => match serde_json::from_str::<Value>(s) {
            Ok(Value::Null) => Some(serde_json::json!({})),
            Ok(v) if v.is_object() => Some(v),
            _ => None,
        },
    }
}

/// Whether row metadata marks the row archived.
pub(crate) fn hygiene_meta_archived_inner(meta_str: &str) -> bool {
    serde_json::from_str::<Value>(meta_str)
        .ok()
        .and_then(|m| m.get("archived").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

use super::escape_ladybug_string;
use super::exact_target_exists;
use super::hygiene_meta_archived;
use super::resolve_target_on_write;
use super::Connection;
use super::HashMap;
use super::HashSet;
use super::Result;
use super::RowResult;
use super::QUARANTINE_NAMESPACE;

impl<'a, 'db> LiveView<'a, 'db> {
    pub(super) fn new(conn: &'a Connection<'db>, namespace: &'a str) -> Self {
        Self {
            conn,
            namespace,
            known: Default::default(),
            targets: Default::default(),
            failed: Default::default(),
        }
    }
    fn fail(&self, what: &str, e: impl std::fmt::Display) {
        let mut failed = self.failed.borrow_mut();
        if failed.is_none() {
            *failed = Some(format!("{what}: {e}"));
        }
    }
}

/// Edge-array metadata keys the namespace hygiene repair checks.
pub(super) const HYGIENE_EDGE_KEYS: [&str; 6] = [
    "governs",
    "related_to",
    "relates_to",
    "contained_by",
    "extracted_from",
    "depends_on",
];

/// What `repair_namespace_hygiene` needs to know about one row. Content is
/// reduced to "is it blank", the only thing the repair asks of it.
pub(super) struct HygieneRow {
    pub(super) id: String,
    pub(super) mtype: String,
    pub(super) loc: String,
    /// The content as read, so a backfill can be conditional on it.
    pub(super) content: String,
    pub(super) content_empty: bool,
    pub(super) meta_str: String,
}

/// What the database said about an edge target that is not a known row id.
#[derive(Clone, Copy, Default)]
pub(super) struct HygieneTarget {
    /// A row with exactly this id exists (any namespace).
    pub(super) exact: bool,
    /// The target resolves to a row in this namespace's active generation.
    pub(super) resolved: bool,
}

/// What the planner needs to know about the rest of the namespace. The
/// candidate pass answers from data it prefetched; the write turn answers from
/// keyed lookups made in that turn, so the answer is never older than the turn.
pub(super) trait HygieneView {
    /// A live (not archived) row of this namespace has exactly this id.
    fn is_known(&self, id: &str) -> bool;
    /// What the database says about a target that is not a live row here.
    fn target(&self, t: &str) -> HygieneTarget;
    /// A short id that names exactly one live row of this namespace, by the
    /// short-id rule (`short_id_names_one_by`).
    fn unique_prefix(&self, t: &str) -> bool;
    /// The relationship `from -[rel]-> to` is already stored.
    fn edge_exists(&self, from: &str, to: &str, rel: &'static str) -> bool;
}

impl HygieneView for LiveView<'_, '_> {
    fn is_known(&self, id: &str) -> bool {
        if let Some(known) = self.known.borrow().get(id) {
            return *known;
        }
        let q = format!(
            "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.metadata",
            escape_ladybug_string(id),
            escape_ladybug_string(self.namespace)
        );
        let live = match self.conn.query(&q) {
            Ok(mut res) => match res.next() {
                Some(row) => match row.row_result() {
                    Ok(row) => !hygiene_meta_archived(&format!("{}", row[0])),
                    Err(e) => {
                        // Disposition: mirror this query's failure handling (record the failure).
                        self.fail("reading a target row", e);
                        false
                    }
                },
                None => false,
            },
            Err(e) => {
                self.fail("reading a target row", e);
                false
            }
        };
        self.known.borrow_mut().insert(id.to_string(), live);
        live
    }

    fn target(&self, t: &str) -> HygieneTarget {
        if self.is_known(t) {
            return HygieneTarget::default();
        }
        if let Some(info) = self.targets.borrow().get(t) {
            return *info;
        }
        let exact = match exact_target_exists(self.conn, t) {
            Ok(exact) => exact,
            Err(e) => {
                self.fail("looking up a target id", e);
                false
            }
        };
        let resolved = !exact
            && match hygiene_target_resolves(self.conn, self.namespace, t) {
                Ok(resolved) => resolved,
                Err(e) => {
                    self.fail("resolving a target", e);
                    false
                }
            };
        let info = HygieneTarget { exact, resolved };
        self.targets.borrow_mut().insert(t.to_string(), info);
        info
    }

    fn unique_prefix(&self, t: &str) -> bool {
        short_id_names_one_by(t, |t| {
            let q = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id STARTS WITH '{}' RETURN m.metadata",
                escape_ladybug_string(self.namespace),
                escape_ladybug_string(t)
            );
            // A failed read counts no id, so the short id names nothing.
            match self.conn.query(&q) {
                Ok(res) => {
                    let mut live = 0usize;
                    for row in res {
                        let row = match row.row_result() {
                            Ok(row) => row,
                            Err(e) => {
                                // Disposition: mirror this query's failure handling (record the failure).
                                self.fail("looking up ids by prefix", e);
                                return 0;
                            }
                        };
                        if !hygiene_meta_archived(&format!("{}", row[0])) {
                            live += 1;
                            if live > 1 {
                                break;
                            }
                        }
                    }
                    live
                }
                Err(e) => {
                    self.fail("looking up ids by prefix", e);
                    0
                }
            }
        })
    }

    fn edge_exists(&self, from: &str, to: &str, rel: &'static str) -> bool {
        let q = format!(
            "MATCH (a:Memory {{id: '{}'}})-[r:{rel}]->(b:Memory {{id: '{}'}}) RETURN a.id LIMIT 1",
            escape_ladybug_string(from),
            escape_ladybug_string(to)
        );
        match self.conn.query(&q) {
            Ok(mut res) => match res.next() {
                // A row that fails to materialize is not proof the edge exists:
                // fail closed the same way a failed query does.
                Some(row) => row.row_result().map(|_| true).unwrap_or_else(|e| {
                    self.fail("looking up an edge", e);
                    true
                }),
                None => false,
            },
            Err(e) => {
                self.fail("looking up an edge", e);
                true
            }
        }
    }
}

impl HygieneView for PrefetchedView {
    fn is_known(&self, id: &str) -> bool {
        self.known_ids.contains(id)
    }
    fn target(&self, t: &str) -> HygieneTarget {
        self.targets.get(t).copied().unwrap_or_default()
    }
    fn unique_prefix(&self, t: &str) -> bool {
        short_id_names_one(&self.known_ids, t)
    }
    fn edge_exists(&self, from: &str, to: &str, rel: &'static str) -> bool {
        self.existing
            .contains(&(from.to_string(), to.to_string(), rel))
    }
}

/// One statement the hygiene repair will run.
#[derive(Clone)]
pub(super) enum HygieneWrite {
    Edge(String),
    Row {
        id: String,
        /// Sets the metadata only while it is still what the plan was made
        /// from. The repair plans inside the write turn from rows it has just
        /// read, so this always holds there; it stays as a guard on the
        /// statement itself.
        meta_q: String,
        content_q: Option<String>,
        shape: bool,
        dangling: bool,
    },
}

/// Answers from keyed lookups made now, on the connection of the write turn.
/// A read that fails is remembered in `failed`: the view can no longer vouch
/// for what it says, so the caller must not write from the plan.
struct LiveView<'a, 'db> {
    pub(super) conn: &'a Connection<'db>,
    pub(super) namespace: &'a str,
    pub(super) known: std::cell::RefCell<HashMap<String, bool>>,
    pub(super) targets: std::cell::RefCell<HashMap<String, HygieneTarget>>,
    pub(super) failed: std::cell::RefCell<Option<String>>,
}

/// Answers from data read ahead of time, for the candidate pass.
#[derive(Default)]
pub(super) struct PrefetchedView {
    pub(super) known_ids: std::collections::BTreeSet<String>,
    pub(super) targets: HashMap<String, HygieneTarget>,
    pub(super) existing: HashSet<(String, String, &'static str)>,
}

/// The error a partially-completed repair returns. It carries the committed
/// counts so the caller can report what landed while still refusing to mark
/// the run complete.
pub(super) fn hygiene_partial_error(
    namespace: &str,
    shape: usize,
    dangling: usize,
    failed_chunks: usize,
) -> anyhow::Error {
    anyhow::anyhow!(
        "hygiene repair for '{namespace}' completed partially: {shape} shape and {dangling} dangling updates committed, {failed_chunks} chunk(s) failed; the run is not complete"
    )
}

/// Repairs `ids` from what the database holds now, inside the caller's single
/// write turn.
///
/// The turn holds the store's one lock (`with_conn` and `write_with_deadline`
/// share it) and the database file lock keeps every other process out, so
/// nothing can change between the reads and the writes here. Every input to the
/// plan is read in the turn, from keyed lookups: the rows, which of their edge
/// targets exist, which resolve, and which edges are already stored. That makes
/// the repair correct without trusting any earlier read: a row that stopped
/// needing repair is skipped, one edited or archived since is judged as it is
/// now, and one that started needing repair is left for the next run. If any
/// read fails the plan is discarded and nothing is written.
pub(super) fn hygiene_repair_chunk(
    conn: &Connection,
    namespace: &str,
    ids: &[String],
) -> Result<(usize, usize)> {
    let safe_ns = escape_ladybug_string(namespace);

    // 1. The rows as they are now, one keyed read each. Archived rows are not
    // repaired.
    let mut rows: Vec<HygieneRow> = Vec::new();
    for id in ids {
        let res = conn.query(&format!(
            "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{safe_ns}' RETURN m.id, m.memory_type, m.location, m.content, m.metadata",
            escape_ladybug_string(id)
        ))?;
        for row in res {
            let row = row.row_result()?;
            let meta_str = format!("{}", row[4]);
            if hygiene_meta_archived(&meta_str) {
                continue;
            }
            rows.push(HygieneRow {
                id: format!("{}", row[0]),
                mtype: format!("{}", row[1]),
                loc: format!("{}", row[2]),
                content: format!("{}", row[3]),
                content_empty: format!("{}", row[3]).trim().is_empty(),
                meta_str,
            });
        }
    }

    // 2. Plan from the live view.
    let view = LiveView::new(conn, namespace);
    let mut writes: Vec<HygieneWrite> = Vec::new();
    for row in &rows {
        plan_hygiene_row(row, namespace, &view, &mut writes);
    }
    if let Some(failure) = view.failed.borrow().clone() {
        return Err(anyhow::anyhow!(
            "hygiene repair could not read what it plans from; nothing was written: {failure}"
        ));
    }

    // 3. Write it.
    let (mut shape_n, mut dangling_n) = (0usize, 0usize);
    for w in &writes {
        match w {
            HygieneWrite::Edge(q) => {
                if let Err(e) = conn.query(q) {
                    tracing::debug!("hygiene edge merge note: {e}");
                }
            }
            HygieneWrite::Row {
                id,
                meta_q,
                content_q,
                shape,
                dangling,
            } => {
                if let Some(q) = content_q {
                    match conn.query(q) {
                        Err(e) => {
                            tracing::warn!("hygiene repair: content write failed for {id}: {e}");
                            continue;
                        }
                        Ok(mut res) => {
                            if res.next().map(|r| r.row_result()).transpose()?.is_none() {
                                continue;
                            }
                        }
                    }
                }
                match conn.query(meta_q) {
                    Err(e) => {
                        tracing::warn!("hygiene repair: metadata write failed for {id}: {e}");
                        continue;
                    }
                    Ok(mut res) => {
                        if res.next().map(|r| r.row_result()).transpose()?.is_none() {
                            continue;
                        }
                    }
                }
                shape_n += *shape as usize;
                dangling_n += *dangling as usize;
            }
        }
    }
    Ok((shape_n, dangling_n))
}

/// Whether a declared target resolves to a row in `ns` the way a write would
/// resolve it (active generation, suffix forms), not only by its literal id.
/// The hygiene repair uses it in its candidate pass and again, from fresh data,
/// in the write turn.
pub(super) fn hygiene_target_resolves(conn: &Connection, ns: &str, t: &str) -> Result<bool> {
    let ns_prefix = format!("{}{}", ns, crate::parser::ingest::NAMESPACE_SEPARATOR);
    let declared = if let Some(stripped) = t.strip_prefix(&ns_prefix) {
        stripped
    } else if !t.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
        t
    } else {
        return Ok(false);
    };
    match resolve_target_on_write(conn, ns, declared) {
        crate::traits::TargetResolution::Resolved(_) => Ok(true),
        crate::traits::TargetResolution::Failed(e) => Err(anyhow::anyhow!("resolving {t}: {e}")),
        _ => Ok(false),
    }
}

/// SQL predicate excluding the reserved recovery namespace for one row
/// variable. Every target-resolution and edge-creation site applies this same
/// boundary, so a quarantined row is never an ordinary graph endpoint (#7).
pub(super) fn non_quarantine_predicate(var: &str) -> String {
    format!(
        "({var}.namespace IS NULL OR {var}.namespace <> '{}')",
        escape_ladybug_string(QUARANTINE_NAMESPACE)
    )
}

/// Plans the repair of one row from data already in memory, and appends the
/// statements it needs to `out`. Nothing here touches the database.
pub(super) fn plan_hygiene_row(
    row: &HygieneRow,
    namespace: &str,
    view: &dyn HygieneView,
    out: &mut Vec<HygieneWrite>,
) {
    let (id, mtype, loc) = (&row.id, &row.mtype, &row.loc);
    let safe = escape_ladybug_string(namespace);
    // Unreadable/non-object metadata stays as-is so access lists are not erased.
    let Some(mut meta) = hygiene_meta(&row.meta_str) else {
        return;
    };
    let mut shape_changed = false;
    let mut dangling_changed = false;
    // (a) rule source. A usable source is a non-empty string or object
    // (`crate::traits::has_source`); "N/A" is a placeholder. Reading it as a
    // string alone used to overwrite structured origins with the location.
    if mtype == "rule" {
        let src = meta.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let usable = crate::traits::has_source(&meta) && src != "N/A";
        if !usable {
            // `source` is published to mesh peers and exported, so an
            // absolute location (the author's machine) is not copied there.
            let val = if !loc.is_empty() && loc != "N/A" && !crate::paths::is_absolute_any(loc) {
                loc.clone()
            } else {
                "legacy-rule".to_string()
            };
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("source".to_string(), Value::String(val));
                shape_changed = true;
            }
        }
    }
    // (a2) procedure trigger repair
    if mtype == "procedure" {
        let trigger = meta.get("trigger").and_then(|v| v.as_str()).unwrap_or("");
        let is_valid = !trigger.is_empty()
            && (trigger == "session-start"
                || trigger == "before-edit"
                || trigger == "after-mutation"
                || trigger.starts_with("every-n-sessions:")
                || trigger.starts_with("every-n-days:"));
        if !is_valid {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert(
                    "trigger".to_string(),
                    Value::String("session-start".to_string()),
                );
                shape_changed = true;
            }
        }
        if meta
            .get("remaining_fires")
            .and_then(|v| v.as_u64())
            .is_none()
        {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert(
                    "remaining_fires".to_string(),
                    Value::Number(serde_json::Number::from(5)),
                );
                shape_changed = true;
            }
        }
    }
    // (a3) task memory repair: backfill metadata.task defaults
    if mtype == "task" {
        let task_meta = meta.get("task").cloned();
        let mut task_obj = if let Some(Value::Object(obj)) = task_meta {
            obj.clone()
        } else {
            serde_json::Map::new()
        };
        let mut task_changed = false;
        if !task_obj.contains_key("status")
            || task_obj
                .get("status")
                .and_then(|v| v.as_str())
                .is_none_or(|s| {
                    !(s == "open" || s == "in_progress" || s == "blocked" || s == "done")
                })
        {
            task_obj.insert("status".to_string(), Value::String("open".to_string()));
            task_changed = true;
        }
        if task_obj.get("priority").is_none()
            || !task_obj
                .get("priority")
                .is_some_and(|v| v.as_u64().is_some_and(|_| true))
        {
            task_obj.insert(
                "priority".to_string(),
                Value::Number(serde_json::Number::from(2)),
            );
            task_changed = true;
        }
        if !task_obj.contains_key("task_type") {
            task_obj.insert("task_type".to_string(), Value::String("task".to_string()));
            task_changed = true;
        }
        if task_changed
            || meta.get("task").is_none()
            || !meta.get("task").is_some_and(|v| v.is_object())
        {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("task".to_string(), Value::Object(task_obj));
                shape_changed = true;
            }
        }
    }
    // (a4) blank content: backfill from title, then location, then "legacy"
    let mut content_backfill: Option<String> = None;
    let structural = matches!(
        mtype.as_str(),
        "file"
            | "directory"
            | "markdown"
            | "symbol"
            | "code_ast"
            | "doc_section"
            | "freshness_flag"
            | "guard_event"
    );
    let backfill_text = |meta: &Value| {
        meta.get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                meta.get("location")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "N/A")
            })
            .unwrap_or_else(|| "legacy".to_string())
    };
    if row.content_empty && !structural {
        content_backfill = Some(backfill_text(&meta));
    }
    if (row.content_empty && mtype == "fact")
        || (row.content_empty
            && !mtype.is_empty()
            && mtype != "rule"
            && mtype != "procedure"
            && mtype != "task")
    {
        content_backfill = Some(backfill_text(&meta));
    }
    // (b) dangling refs in edge arrays, and edges that should exist
    let mut archived_refs: Vec<String> = meta
        .get("archived_refs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut unresolvable = Vec::new();
    let mut edges: Vec<String> = Vec::new();
    for k in &HYGIENE_EDGE_KEYS {
        let Some(arr) = meta.get(*k).and_then(|v| v.as_array()).cloned() else {
            continue;
        };
        let mut kept = Vec::new();
        for item in &arr {
            let Some(t) = item.as_str() else {
                kept.push(item.clone());
                continue;
            };
            if t == "samples" || t == "total" {
                unresolvable.push(t.to_string());
                continue;
            }
            let known = view.is_known(t);
            let info = view.target(t);
            let exists = known || info.exact || info.resolved || view.unique_prefix(t);
            if !exists {
                unresolvable.push(t.to_string());
                continue;
            }
            kept.push(item.clone());
            if known || info.exact {
                let rel_table = match *k {
                    "governs" => "GOVERNS",
                    "related_to" | "relates_to" => "RELATES_TO",
                    "contained_by" => "CONTAINS",
                    "extracted_from" => "EXTRACTED_FROM",
                    "depends_on" => "DEPENDS_ON",
                    _ => "RELATES_TO",
                };
                let (from_id, to_id) = if *k == "contained_by" {
                    (t, id.as_str())
                } else {
                    (id.as_str(), t)
                };
                if !view.edge_exists(from_id, to_id, rel_table) {
                    let safe_self = escape_ladybug_string(id);
                    edges.push(format!(
                        "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{}', r.valid_from = 0, r.valid_to = 0, r.generation = 0, r.extractor = 'upsert', r.confidence = 1.0, r.evidence_id = '{}', r.origin = 'local'",
                        escape_ladybug_string(from_id),
                        escape_ladybug_string(to_id),
                        non_quarantine_predicate("a"),
                        non_quarantine_predicate("b"),
                        rel_table,
                        safe,
                        safe_self
                    ));
                }
            }
        }
        if kept.len() != arr.len() {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert(k.to_string(), Value::Array(kept));
                dangling_changed = true;
            }
        }
    }
    if !unresolvable.is_empty() {
        archived_refs.extend(unresolvable);
        if let Some(obj) = meta.as_object_mut() {
            obj.insert(
                "archived_refs".to_string(),
                Value::Array(
                    archived_refs
                        .iter()
                        .map(|s| Value::String(s.clone()))
                        .collect(),
                ),
            );
        }
        dangling_changed = true;
    }
    out.extend(edges.into_iter().map(HygieneWrite::Edge));
    if shape_changed || dangling_changed || content_backfill.is_some() {
        let has_backfill = content_backfill.is_some();
        out.push(HygieneWrite::Row {
            id: id.clone(),
            meta_q: format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' AND m.metadata = '{}' SET m.metadata = '{}' RETURN m.id",
                safe, escape_ladybug_string(id), escape_ladybug_string(&row.meta_str), escape_ladybug_string(&meta.to_string())
            ),
            // Conditional on the blank content that was read: an edit made
            // since then must not be overwritten by the placeholder.
            content_q: content_backfill.map(|text| format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' AND m.content = '{}' SET m.content = '{}' RETURN m.id",
                safe, escape_ladybug_string(id), escape_ladybug_string(&row.content), escape_ladybug_string(&text)
            )),
            shape: shape_changed || has_backfill,
            dangling: dangling_changed,
        });
    }
}

/// The fewest bytes a short id needs to name a row.
pub(super) const SHORT_ID_MIN_BYTES: usize = 7;

/// The short-id rule: a short id names a row when it is at least
/// `SHORT_ID_MIN_BYTES` long and exactly one known id starts with it.
/// `count_starting_with` counts the known ids that start with it; a count
/// stopped at 2 is enough. It is not called for a short id that is too short.
pub(super) fn short_id_names_one_by(
    short_id: &str,
    count_starting_with: impl FnOnce(&str) -> usize,
) -> bool {
    short_id.len() >= SHORT_ID_MIN_BYTES && count_starting_with(short_id) == 1
}

/// `short_id_names_one_by` over a set of known ids. The ids that start with
/// the short id sort together right after it, so two looks are enough.
pub(super) fn short_id_names_one(
    known_ids: &std::collections::BTreeSet<String>,
    short_id: &str,
) -> bool {
    short_id_names_one_by(short_id, |short_id| {
        known_ids
            .range(short_id.to_string()..)
            .take_while(|id| id.starts_with(short_id))
            .take(2)
            .count()
    })
}
