use super::escape_ladybug_string;
use super::exact_target_exists;
use super::explain_engine_error;
use super::is_valid_relation_name;
use super::non_quarantine_predicate;
use super::resolve_target_on_write;
use super::RowResult;
use crate::parser::ingest::is_unpinned_own_target;
use anyhow::Result;
use lbug::Connection;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// One shape warning produced during vocabulary validation of a write.
#[derive(Debug, Clone)]
pub(super) struct WriteShapeWarning {
    pub(super) field: String,
    pub(super) why: String,
    pub(super) skipped: String,
}

/// The five keys `fact.fields.topology` declares (vocabulary v5). Extra keys
/// are ignored; a missing key or a present key that is not a string is a
/// defect.
pub(super) const TOPOLOGY_KEYS: [&str; 5] = [
    "component",
    "target_system",
    "channel",
    "credential_boundary",
    "reason",
];

/// The metadata keys that declare edges, in declaration order: the key, the
/// relation it makes, and whether the edge points from the row at the target.
pub(super) const RELATION_KEYS: [(&str, &str, bool); 5] = [
    ("related_to", "RELATES_TO", true),
    ("contained_by", "CONTAINS", false),
    ("governs", "GOVERNS", true),
    // Vocabulary v10: a memory extracted from a completed task declares it,
    // and the edge points memory -> task (self_to_target).
    ("extracted_from", "EXTRACTED_FROM", true),
    ("depends_on", "DEPENDS_ON", true),
];

/// The metadata key that declares `rel_type`.
pub(super) fn relation_key(rel_type: &str) -> Option<&'static str> {
    RELATION_KEYS
        .iter()
        .find(|(_, rel, _)| *rel == rel_type)
        .map(|(key, _, _)| *key)
}

/// Validates a memory payload's metadata shape and extracts edge specs.
/// Returns the valid edge specs and any shape warnings (never rejects the write).
pub(super) fn parse_edge_specs(
    payload: &crate::traits::MemoryPayload,
) -> (Vec<EdgeSpec>, Vec<WriteShapeWarning>) {
    let mut specs = Vec::new();
    let mut warnings = Vec::new();

    // (A) memory_type check
    if payload.memory_type.trim().is_empty() {
        warnings.push(WriteShapeWarning {
            field: "memory_type".to_string(),
            why: "memory_type must contain a non-whitespace character".to_string(),
            skipped: "nothing; payload retained unchanged".to_string(),
        });
    }
    // Any other string accepted silently, never normalized.

    // (B) metadata root
    match &payload.metadata {
        Value::Null => { /* ok */ }
        Value::Object(_) => { /* ok, inspect below */ }
        _ => {
            warnings.push(WriteShapeWarning {
                field: "metadata".to_string(),
                why: "metadata must be an object or null".to_string(),
                skipped: "all relationship declarations".to_string(),
            });
            return (specs, warnings);
        }
    }

    // (C) relation keys in existing order
    for (key, rel_type, points_at_target) in RELATION_KEYS {
        match payload.metadata.get(key) {
            None => { /* absent: ok */ }
            Some(Value::Array(arr)) if arr.is_empty() => { /* empty: ok */ }
            Some(Value::Array(arr)) => {
                for (i, item) in arr.iter().enumerate() {
                    match item {
                        Value::String(s) if s.trim().is_empty() => {
                            warnings.push(WriteShapeWarning {
                                field: format!("{}.{}", key, i),
                                why: "relation target must contain a non-whitespace character"
                                    .to_string(),
                                skipped: "this edge declaration".to_string(),
                            });
                        }
                        Value::String(s) => {
                            // (D) qualified syntax check
                            if let Some(pos) = s.find(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                                let ns_part = &s[..pos];
                                let id_part =
                                    &s[pos + crate::parser::ingest::NAMESPACE_SEPARATOR.len()..];
                                if ns_part.trim().is_empty() || id_part.trim().is_empty() {
                                    warnings.push(WriteShapeWarning {
                                        field: format!("{}.{}", key, i),
                                        why: "qualified target needs a namespace and local ID"
                                            .to_string(),
                                        skipped: "this edge declaration".to_string(),
                                    });
                                    continue;
                                }
                            }
                            specs.push(EdgeSpec {
                                rel_type,
                                target_id: s.clone(),
                                points_at_target,
                                declaration_index: i,
                            });
                        }
                        _ => {
                            warnings.push(WriteShapeWarning {
                                field: format!("{}.{}", key, i),
                                why: "relation target must be a string".to_string(),
                                skipped: "this edge declaration".to_string(),
                            });
                        }
                    }
                }
            }
            _ => {
                warnings.push(WriteShapeWarning {
                    field: key.to_string(),
                    why: "relation declaration must be an array".to_string(),
                    skipped: "declarations in this field".to_string(),
                });
            }
        }
    }

    // (E) access topology shape. The field is declared on a `fact`, so the
    // check keys off the memory type: on any other type `topology` is an
    // undeclared metadata key and is accepted unchanged.
    //
    // The check is soft. A malformed claim warns and is still written, because
    // a rejected write would lose the claim entirely.
    if payload.memory_type.trim() == "fact" {
        if let Some(topology) = payload.metadata.get("topology") {
            let mut defects: Vec<String> = Vec::new();
            match topology {
                Value::Object(fields) => {
                    for key in TOPOLOGY_KEYS {
                        match fields.get(key) {
                            None => defects.push(format!("is missing the required key {:?}", key)),
                            Some(Value::String(_)) => { /* a string: as declared */ }
                            Some(_) => defects.push(format!("key {:?} must be a string", key)),
                        }
                    }
                }
                _ => defects.push("must be an object".to_string()),
            }
            if !defects.is_empty() {
                warnings.push(WriteShapeWarning {
                    field: "metadata.topology".to_string(),
                    why: format!("metadata.topology {}", defects.join("; ")),
                    skipped: "the topology shape check; the fact is still written".to_string(),
                });
            }
        }
    }

    // (F) attempt shape. Declared on a `fact` (a failed episode recorded on a
    // fact). Soft check: a malformed attempt warns and the fact is still
    // written.
    if payload.memory_type.trim() == "fact" {
        let defects = crate::attempt::attempt_defects(&payload.metadata);
        if payload.metadata.get("attempt").is_some() && !defects.is_empty() {
            warnings.push(WriteShapeWarning {
                field: "metadata.attempt".to_string(),
                why: format!("metadata.attempt {}", defects.join("; ")),
                skipped: "the attempt shape check; the fact is still written".to_string(),
            });
        }
    }

    (specs, warnings)
}

/// Collects shape warnings from a payload for emit_write_shape_warning calls.
pub(super) fn write_shape_warnings(
    payload: &crate::traits::MemoryPayload,
) -> Vec<WriteShapeWarning> {
    parse_edge_specs(payload).1
}

/// Emits one shape warning to stderr in the required JSON format.
pub(super) fn emit_write_shape_warning(namespace: &str, id: &str, warning: &WriteShapeWarning) {
    crate::util::stderr_line(format_args!(
        "[neurostrata:write-shape] {}",
        serde_json::json!({
            "namespace": namespace,
            "id": id,
            "field": warning.field,
            "why": warning.why,
            "skipped": warning.skipped,
        })
    ));
}

/// The node an own-namespace `ns::path` target (never a pinned `ns::G::path`)
/// binds on write: the node the write-time rewrite resolved it to, else the
/// active generation's node for that path. Only a generation node of that same
/// path is accepted; `None` leaves the caller's exact-id lookup, which a store
/// from before generations answers with its legacy row.
pub(super) fn bind_unpinned_own_target(
    conn: &Connection,
    namespace: &str,
    declared: &str,
    rewritten: &std::collections::HashMap<String, String>,
) -> Option<String> {
    if !is_unpinned_own_target(namespace, declared) {
        return None;
    }
    // A suffix match or a bare id elsewhere is not this target: it must be
    // the same logical path in some generation.
    let same_path = |candidate: &str| {
        crate::parser::ingest::unpinned_target(candidate).as_deref() == Some(declared)
    };
    let path = crate::parser::ingest::own_namespace_path(namespace, declared)?;
    if let Some(resolved) = rewritten.get(declared) {
        if same_path(resolved) && matches!(exact_target_exists(conn, resolved), Ok(true)) {
            return Some(resolved.clone());
        }
    }
    match resolve_target_on_write(conn, namespace, path) {
        crate::traits::TargetResolution::Resolved(found) if same_path(&found) => Some(found),
        _ => None,
    }
}

/// A caller-guaranteed exact target is looked up verbatim in this namespace.
/// Path/suffix inference could bind a different node that shares the logical
/// path, which is exactly what `exact_edge_targets` asks to avoid.
pub(super) fn exact_target_in_namespace_exists(
    conn: &Connection,
    namespace: &str,
    id: &str,
) -> Result<bool> {
    let query = format!(
        "MATCH (b:Memory) WHERE b.namespace = '{}' AND b.id = '{}' RETURN b.id LIMIT 1",
        escape_ladybug_string(namespace),
        escape_ladybug_string(id)
    );
    let mut rows = conn.query(&query)?;
    Ok(rows.next().map(|r| r.row_result()).transpose()?.is_some())
}

/// One edge a memory asks for, read off its metadata.
#[derive(Debug, PartialEq, Clone)]
pub struct EdgeSpec {
    pub rel_type: &'static str,
    pub target_id: String,
    pub declaration_index: usize,
    /// true for `self -> target`, false for `target -> self`. Containment reads
    /// the other way round: the parent contains the child, not the reverse.
    pub points_at_target: bool,
}

/// Maps metadata arrays onto the three edge tables. `related_to` is a semantic
/// link, `contained_by` is structure (directory to file to symbol), and
/// `governs` connects a rule to the code it constrains -- the edge that lets an
/// architectural memory be found from the file it applies to.
pub fn edge_specs(metadata: &serde_json::Value) -> Vec<EdgeSpec> {
    let payload = crate::traits::MemoryPayload {
        content: String::new(),
        user_id: String::new(),
        memory_type: String::new(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: metadata.clone(),
    };
    parse_edge_specs(&payload).0
}

/// Whether a row's edges bind only literal ids (`exact_edge_targets`) AND the
/// row carries verified vault/system provenance (`vault_source == true`).
/// Provenance is required so caller-supplied metadata cannot opt out of AC4
/// resolution; only trusted vault-sync rows get exact-target semantics.
pub fn has_exact_edge_targets(metadata: &serde_json::Value) -> bool {
    let exact = metadata
        .get("exact_edge_targets")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let vault = metadata
        .get("vault_source")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    exact && vault
}

/// F0549: legacy exact-only vault row shape (exact_edge_targets=true but no
/// verified vault_source provenance). Explicitly defined so sync/normalize legs
/// do not confuse it with trusted vault-provenance exact rows.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_legacy_exact_only_vault_row(metadata: &serde_json::Value) -> bool {
    metadata
        .get("exact_edge_targets")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        && metadata
            .get("vault_source")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
}

/// Agent name label used by the VaultLD importer path (informational, NOT trust).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const VAULT_IMPORTER_AGENT: &str = "NeuroStrata-VaultLD";

/// Internal-only capability marker proving a write came from the trusted vault
/// importer path. Public entry points strip it; only internal vault-sync code
/// may set it. Store trust is based on this marker, not the spoofable
/// `agent_name` string (F0547/F0548/F0556).
pub(crate) const TRUSTED_VAULT_IMPORT_MARKER: &str = "_ns_trusted_vault_import";

pub(super) fn is_trusted_vault_import(metadata: &serde_json::Value) -> bool {
    metadata
        .get(TRUSTED_VAULT_IMPORT_MARKER)
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Whether metadata claims trusted vault provenance (either stamp).
pub(super) fn metadata_claims_vault_provenance(metadata: &serde_json::Value) -> bool {
    metadata
        .get("vault_source")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        || metadata
            .get("exact_edge_targets")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

/// Strip caller-controlled vault provenance/capability markers in place.
///
/// F0555 write-path census (metadata-writing entry points that accept caller
/// payload metadata): `upsert()` honors only the trusted importer marker inside
/// the write transaction (F0553); `commit_action_batch()` unconditionally strips
/// all vault provenance and the marker because no kinetic action batch is a
/// trusted vault importer path; `write_machine_record()` (append/put) enforces
/// it before its write turn. `increment_metadata_counter()` mutates a single
/// counter key and does not accept caller vault provenance stamps.
/// Relocate/migration rewrites preserve existing row metadata rather than
/// minting new caller-supplied vault stamps.
pub(super) fn strip_vault_provenance(metadata: &mut serde_json::Value) {
    if let Some(obj) = metadata.as_object_mut() {
        obj.remove("exact_edge_targets");
        obj.remove("vault_source");
        obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
    }
}

/// Source coordinates shared by every declaration on one row.
///
/// `upsert` reads them from the payload being written; a rebind reads the same
/// fields back from the stored row, so both paths compute the same evidence id
/// for the same declaration.
/// A graph edge with its source, validity window, generation, extractor and
/// optional provenance, as read from a relationship table.
pub(super) type ProvenancedEdge = (String, String, String, Option<crate::rdf::EdgeProvenance>);

pub(super) struct EdgeProvenanceSource {
    pub(super) file: Option<String>,
    pub(super) content_hash: Option<String>,
    pub(super) line_start: Option<i64>,
    pub(super) line_end: Option<i64>,
    /// The location's original line text, kept for the evidence id so it
    /// round-trips a non-range spelling unchanged.
    pub(super) line_label: String,
}

impl EdgeProvenanceSource {
    pub(super) fn from_row(
        metadata: &Value,
        location: &str,
        location_lines: &str,
        content: &str,
    ) -> Self {
        let file = metadata
            .get("absolute_path")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                if location.trim().is_empty() {
                    None
                } else {
                    Some(location.to_string())
                }
            });
        let content_hash = metadata
            .get("file_sha256")
            .or_else(|| metadata.get("span_sha256"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                use sha2::{Digest, Sha256};
                let mut hasher = Sha256::new();
                hasher.update(content.as_bytes());
                Some(hex::encode(hasher.finalize()))
            });
        let lines = (if location_lines.trim().is_empty() {
            None
        } else {
            Some(location_lines)
        })
        .or_else(|| metadata.get("location_lines").and_then(Value::as_str));
        let (line_start, line_end) = match lines {
            Some(s) if !s.trim().is_empty() => {
                let parts: Vec<&str> = s.split('-').collect();
                let start = parts.first().and_then(|p| p.trim().parse::<i64>().ok());
                let end = parts
                    .get(1)
                    .and_then(|p| p.trim().parse::<i64>().ok())
                    .or(start);
                (start, end)
            }
            _ => (None, None),
        };
        Self {
            file,
            content_hash,
            line_start,
            line_end,
            line_label: location_lines.trim().to_string(),
        }
    }
}

/// How many edges go into one relinking statement. The pairs are written into
/// the query text, so this is what bounds how large that text can get.
pub(super) const RELINK_BATCH: usize = 500;

/// Citations are keyed by relationship type first: one head may declare two
/// relationships to the same target, and each binding has its own citation.
pub(super) type EdgeCitations = std::collections::HashMap<
    &'static str,
    std::collections::HashMap<(String, String), (String, Value)>,
>;

pub(super) struct EdgeReplay<'a> {
    pub(super) namespace: &'a str,
    pub(super) generation: u64,
    pub(super) now: i64,
    pub(super) extractor: &'a str,
    /// Present for a vault declaration: the binding and its citation share an
    /// evidence id and the extractor reconciliation owns.
    pub(super) citations: Option<&'a EdgeCitations>,
}

/// Replays one relationship type in a couple of statements instead of one per
/// edge.
///
/// The obvious spelling is a single UNWIND driving MERGE, which would say "link
/// these unless they are linked already" in one statement. lbug 0.15.3 cannot
/// run it: MERGE inside an UNWIND pipeline fails with an internal
/// `invalid unordered_map<K, T> key`, while the same UNWIND with MATCH, or the
/// same MERGE without UNWIND, both succeed. So the pairs that already exist are
/// read back and subtracted here, which makes CREATE safe and keeps the
/// statement count independent of the number of edges.
///
/// It also reports the truth. The loop this replaces counted statements that
/// did not error -- including every one whose MATCH found nothing -- so an
/// ingest that linked nothing still announced hundreds of relinked edges.
pub(super) fn create_missing_edges(
    conn: &Connection,
    rel_type: &str,
    pairs: &[(String, String)],
    replay: &EdgeReplay<'_>,
) -> Result<usize> {
    let safe_extractor = escape_ladybug_string(replay.extractor);
    if !is_valid_relation_name(rel_type) {
        anyhow::bail!(
            "invalid relation name for Cypher interpolation: {:?}",
            rel_type
        );
    }
    let existing = conn.query(&format!(
        "MATCH (x:Memory)-[:{}]->(y:Memory) RETURN x.id, y.id",
        rel_type
    ))?;

    let mut present = std::collections::HashSet::new();
    for row in existing {
        let row = row.row_result()?;
        present.insert((format!("{}", row[0]), format!("{}", row[1])));
    }

    // The same edge can be declared by both ends, and CREATE would honour each
    // declaration separately, so the batch is deduplicated as well.
    let mut missing = Vec::new();
    for pair in pairs {
        if !present.contains(pair) {
            present.insert(pair.clone());
            missing.push(pair);
        }
    }

    let citations = replay.citations.and_then(|by_rel| by_rel.get(rel_type));
    let mut created = 0usize;
    // The bindings this statement actually materialised. Provenance may be
    // stamped only for these: a quarantined (or otherwise absent) endpoint
    // makes the row produce nothing, and claiming the citation anyway would
    // record an edge that does not exist (#7).
    let mut actually_created: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for chunk in missing.chunks(RELINK_BATCH) {
        // A cited chunk is the vault replay path: every endpoint was already
        // checked against the namespace id set, so the edge carries the same
        // evidence id as the citation written below.
        let cited =
            citations.is_some_and(|by_pair| chunk.iter().all(|pair| by_pair.contains_key(*pair)));
        let list = chunk
            .iter()
            .map(|pair| {
                if cited {
                    let entry = &citations
                        .and_then(|by_pair| by_pair.get(*pair))
                        .expect("cited chunk")
                        .1;
                    format!(
                        "{{f: '{}', t: '{}', e: '{}'}}",
                        escape_ladybug_string(&pair.0),
                        escape_ladybug_string(&pair.1),
                        escape_ladybug_string(
                            entry
                                .get("evidence_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                        )
                    )
                } else {
                    format!(
                        "{{f: '{}', t: '{}'}}",
                        escape_ladybug_string(&pair.0),
                        escape_ladybug_string(&pair.1)
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(", ");

        // Both ends must exist and be ordinary rows; a rule naming a file the
        // ingester never reached still produces nothing, exactly as before.
        // `#7`: a quarantined endpoint is not an ordinary row either, so the
        // non-quarantine predicate belongs in the same MATCH that binds them.
        let safe_ns = escape_ladybug_string(replay.namespace);
        let evidence = if cited { ", evidence_id: e.e" } else { "" };
        let query = format!(
            "UNWIND [{}] AS e MATCH (a:Memory {{id: e.f}}), (b:Memory {{id: e.t}}) WHERE {} AND {} CREATE (a)-[:{} {{source: '{}', valid_from: {}, valid_to: 0, generation: {}, extractor: '{}', confidence: 1.0, origin: 'local'{}}} ]->(b) RETURN a.id, b.id",
            list,
            non_quarantine_predicate("a"),
            non_quarantine_predicate("b"),
            rel_type, safe_ns, replay.now, replay.generation, safe_extractor, evidence
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let pair = (format!("{}", row[0]), format!("{}", row[1]));
            if actually_created.insert(pair) {
                created += 1;
            }
        }
    }

    if let Some(by_pair) = citations {
        // The edge and its citation are one fact: only a replay that actually
        // created the binding stamps its provenance.
        let mut by_declarer: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        for pair in &missing {
            if !actually_created.contains(*pair) {
                continue;
            }
            if let Some((declaring_id, entry)) = by_pair.get(*pair) {
                by_declarer
                    .entry(declaring_id.clone())
                    .or_default()
                    .push(entry.clone());
            }
        }
        let safe_ns = escape_ladybug_string(replay.namespace);
        for (declaring_id, entries) in by_declarer {
            let safe_id = escape_ladybug_string(&declaring_id);
            let read = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' RETURN m.metadata"
            );
            let mut rows = conn.query(&read)?;
            let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
                continue;
            };
            let lbug::Value::String(meta_str) = &row[0] else {
                continue;
            };
            let Ok(mut meta) = serde_json::from_str::<Value>(meta_str) else {
                continue;
            };
            let Some(obj) = meta.as_object_mut() else {
                continue;
            };
            let sources = obj
                .entry("edge_sources".to_string())
                .or_insert_with(|| serde_json::json!([]));
            if !sources.is_array() {
                *sources = serde_json::json!([]);
            }
            let sources = sources.as_array_mut().expect("array");
            let before = sources.len();
            for entry in entries {
                let cited = sources.iter().any(|existing| {
                    existing.get("rel_type") == entry.get("rel_type")
                        && existing.get("extractor") == entry.get("extractor")
                        && existing.get("resolved_target") == entry.get("resolved_target")
                });
                if !cited {
                    sources.push(entry);
                }
            }
            if sources.len() != before {
                if let Ok(new_meta) = serde_json::to_string(&meta) {
                    let update = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' SET m.metadata = '{}'",
                        escape_ladybug_string(&new_meta)
                    );
                    conn.query(&update)?;
                }
            }
        }
    }

    Ok(created)
}

/// Deletes the `upsert`-owned edges and citations of one declaration that its
/// current keep set no longer names. Shared with replay so the reconciliation
/// runs inside the caller's write turn instead of opening a nested one.
pub(super) fn reconcile_declared_edges_on(
    conn: &Connection,
    namespace: &str,
    id: &str,
    rel_type: &str,
    keep: &[String],
) -> Result<usize> {
    // A caller that cannot name a real relation could interpolate arbitrary
    // Cypher into the label position.
    if !is_valid_relation_name(rel_type) {
        anyhow::bail!("invalid relation name for edge reconciliation: {rel_type}");
    }
    let safe_ns = escape_ladybug_string(namespace);
    let safe_id = escape_ladybug_string(id);
    // `upsert` is the only provenance this reconciler owns: mention
    // links are refreshed by their own pass, and hand-authored edges
    // have no declaration to reconcile against.
    let mut stale_query = format!(
        "MATCH (a:Memory {{id: '{safe_id}'}})-[r:{rel_type}]->(b:Memory) \
         WHERE a.namespace = '{safe_ns}' AND r.extractor = 'upsert'"
    );
    if !keep.is_empty() {
        let keep_list = keep
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        stale_query.push_str(&format!(" AND NOT b.id IN [{keep_list}]"));
    }
    stale_query.push_str(" RETURN b.id");
    let mut stale = Vec::new();
    for row in conn.query(&stale_query)? {
        let row = row.row_result()?;
        stale.push(format!("{}", row[0]));
    }
    if !stale.is_empty() {
        let stale_list = stale
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        let delete_query = format!(
            "MATCH (a:Memory {{id: '{safe_id}'}})-[r:{rel_type}]->(b:Memory) \
             WHERE a.namespace = '{safe_ns}' AND r.extractor = 'upsert' \
             AND b.id IN [{stale_list}] AND {} DELETE r",
            non_quarantine_predicate("b")
        );
        conn.query(&delete_query)?;
    }
    // Import preserves `edge_sources`, and `upsert` replaces it only
    // for a nonempty declaration, so a removed link leaves provenance
    // that cites a deleted edge. Retire that entry with the edge.
    let keep_set: std::collections::HashSet<&str> = keep.iter().map(String::as_str).collect();
    let meta_query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
         RETURN m.metadata"
    );
    let mut rows = conn.query(&meta_query)?;
    if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
        if let lbug::Value::String(meta_str) = &row[0] {
            if let Ok(mut meta) = serde_json::from_str::<serde_json::Value>(meta_str) {
                let mut changed = false;
                if let Some(sources) = meta.get_mut("edge_sources").and_then(|v| v.as_array_mut()) {
                    let before = sources.len();
                    sources.retain(|source| {
                        let owns_edge = source.get("rel_type").and_then(|v| v.as_str())
                            == Some(rel_type)
                            && source.get("extractor").and_then(|v| v.as_str()) == Some("upsert")
                            && source.get("orientation").and_then(|v| v.as_str())
                                == Some("self_to_target");
                        if !owns_edge {
                            return true;
                        }
                        source
                            .get("resolved_target")
                            .and_then(|v| v.as_str())
                            .map(|target| keep_set.contains(target))
                            .unwrap_or(true)
                    });
                    changed = sources.len() != before;
                }
                if changed {
                    if let Ok(new_meta) = serde_json::to_string(&meta) {
                        let update_query = format!(
                            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                             SET m.metadata = '{}'",
                            escape_ladybug_string(&new_meta)
                        );
                        conn.query(&update_query)?;
                    }
                }
            }
        }
    }
    Ok(stale.len())
}

/// Removes one parent -> child `CONTAINS` edge, with both endpoints scoped to
/// `namespace`, and retires the child's `edge_sources` citation for it.
///
/// A task move rewrites the child's `contained_by`, and `upsert` only replaces
/// `edge_sources` for a nonempty declaration -- so clearing a parent would
/// leave both the edge and its provenance behind. The delete names the old
/// parent and the child together, so the parent's other edges (and another
/// namespace's rows) are never touched.
pub(super) fn reconcile_contains_parents_on(
    conn: &Connection,
    namespace: &str,
    child: &str,
    keep: &[String],
) -> Result<usize> {
    let safe_ns = escape_ladybug_string(namespace);
    let safe_child = escape_ladybug_string(child);
    // Find upsert-owned CONTAINS edges into this child within the same
    // namespace; parents not in `keep` are stale after a parent move/retry.
    let mut stale_query = format!(
        "MATCH (a:Memory {{namespace: '{safe_ns}'}})-[r:CONTAINS]->(b:Memory {{id: '{safe_child}', namespace: '{safe_ns}'}}) \
         WHERE r.extractor = 'upsert'"
    );
    if !keep.is_empty() {
        let keep_list = keep
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        stale_query.push_str(&format!(" AND NOT a.id IN [{keep_list}]"));
    }
    stale_query.push_str(" RETURN a.id");
    let mut stale = Vec::new();
    for row in conn.query(&stale_query)? {
        let row = row.row_result()?;
        stale.push(format!("{}", row[0]).trim_matches('"').to_string());
    }
    if stale.is_empty() {
        return Ok(0);
    }

    let stale_list = stale
        .iter()
        .map(|t| format!("'{}'", escape_ladybug_string(t)))
        .collect::<Vec<_>>()
        .join(", ");
    let endpoints = format!(
        "(a:Memory {{namespace: '{safe_ns}'}})-[r:CONTAINS]->(b:Memory {{id: '{safe_child}', namespace: '{safe_ns}'}})"
    );
    let mut rows = conn.query(&format!(
        "MATCH {endpoints} WHERE r.extractor = 'upsert' AND a.id IN [{stale_list}] RETURN count(r)"
    ))?;
    let removed = rows
        .next()
        .map(|row| row.row_result())
        .transpose()?
        .map(|row| format!("{}", row[0]).parse::<usize>().unwrap_or(0))
        .unwrap_or(0);
    if removed > 0 {
        conn.query(&format!(
            "MATCH {endpoints} WHERE r.extractor = 'upsert' AND a.id IN [{stale_list}] DELETE r"
        ))?;
    }

    // The entry `upsert` writes for a `contained_by` declaration lives on the
    // declaring (child) row: CONTAINS, upsert, target_to_self, resolved to the
    // parent. Retire entries whose resolved target is no longer kept.
    let meta_query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_child}' RETURN m.metadata"
    );
    let mut rows = conn.query(&meta_query)?;
    if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
        if let lbug::Value::String(meta_str) = &row[0] {
            if let Ok(mut meta) = serde_json::from_str::<Value>(meta_str) {
                let mut changed = false;
                if let Some(sources) = meta.get_mut("edge_sources").and_then(|v| v.as_array_mut()) {
                    let before = sources.len();
                    let keep_set: std::collections::HashSet<&str> =
                        keep.iter().map(String::as_str).collect();
                    sources.retain(|source| {
                        let owns_edge = source.get("rel_type").and_then(Value::as_str)
                            == Some("CONTAINS")
                            && source.get("extractor").and_then(Value::as_str) == Some("upsert")
                            && source.get("orientation").and_then(Value::as_str)
                                == Some("target_to_self");
                        if !owns_edge {
                            return true;
                        }
                        match source.get("resolved_target").and_then(Value::as_str) {
                            Some(target) => keep_set.contains(target),
                            None => true,
                        }
                    });
                    changed = sources.len() != before;
                }
                if changed {
                    if let Ok(new_meta) = serde_json::to_string(&meta) {
                        let update_query = format!(
                            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_child}' SET m.metadata = '{}'",
                            escape_ladybug_string(&new_meta)
                        );
                        conn.query(&update_query)?;
                    }
                }
            }
        }
    }
    Ok(removed)
}

/// The ids a declared edge target could stand for when it is not already a
/// qualified id: the declaration generation-scoped into the active generation,
/// and every separator-anchored suffix of it, bare and scoped. A suffix is how a
/// legacy absolute path finds the file it meant.
pub(super) fn declared_target_candidates(
    namespace: &str,
    active_gen: u64,
    declared: &str,
) -> Vec<String> {
    let declared = declared.replace('\\', "/");
    let mut candidates = vec![crate::parser::ingest::generation_scoped_id(
        namespace, active_gen, &declared,
    )];
    for (cut, _) in declared.match_indices('/') {
        let suffix = &declared[cut + 1..];
        if !suffix.is_empty() {
            candidates.push(suffix.to_string());
            candidates.push(crate::parser::ingest::generation_scoped_id(
                namespace, active_gen, suffix,
            ));
        }
    }
    candidates
}

/// Chooses among the ids that exist: the memory's own namespace first (in the
/// active generation), then the id exactly as declared, then a suffix -- but
/// only one. An ambiguous suffix produces no edge, because a wrong edge is
/// worse than a missing one.
pub(super) fn pick_declared_target(
    namespace: &str,
    active_gen: u64,
    declared: &str,
    found: &[String],
) -> crate::traits::TargetResolution {
    let qualified = crate::parser::ingest::generation_scoped_id(
        namespace,
        active_gen,
        &declared.replace('\\', "/"),
    );
    if found.contains(&qualified) {
        return crate::traits::TargetResolution::Resolved(qualified);
    }
    if found.iter().any(|id| id == declared) {
        return crate::traits::TargetResolution::Resolved(declared.to_string());
    }
    let suffixes: Vec<String> = found
        .iter()
        .filter(|id| **id != qualified && id.as_str() != declared)
        .cloned()
        .collect();
    match suffixes.len() {
        0 => crate::traits::TargetResolution::Missing,
        1 => crate::traits::TargetResolution::Resolved(suffixes[0].clone()),
        _ => crate::traits::TargetResolution::Ambiguous(suffixes),
    }
}

/// Adds one to `access_count` and leaves the rest of the blob alone. Empty
/// metadata (raw empty/whitespace or JSON `null`) counts as a fresh object.
/// Damaged/unparseable or non-null non-object metadata is preserved unchanged
/// so a read never erases an access list or other metadata; reading must never
/// error.
pub(super) fn bump_access_count(metadata: &str) -> String {
    let mut value: Value = if metadata.trim().is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_str(metadata) {
            Ok(Value::Null) => serde_json::json!({}),
            Ok(v) => v,
            Err(_) => return metadata.to_string(),
        }
    };
    if !value.is_object() {
        return metadata.to_string();
    }
    if let Some(obj) = value.as_object_mut() {
        let count = obj
            .get("access_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        obj.insert(
            "access_count".to_string(),
            serde_json::json!(count.saturating_add(1)),
        );
    }
    value.to_string()
}

/// The most ids one keyed lookup names.
pub(super) const TARGET_LOOKUP_BATCH: usize = 500;

/// A row as far as the shape check judges a link to it: its memory type,
/// or, for a type that is not a string (such as NULL), the value it holds.
pub(super) struct LinkedNode {
    pub(super) memory_type: std::result::Result<String, String>,
}

/// A row's namespace. `None` for a row with no namespace: it matches no
/// namespace, not even the empty one, as `b.namespace = ''` would not.
fn namespace_cell(value: &lbug::Value) -> Option<String> {
    match value {
        lbug::Value::String(namespace) => Some(namespace.clone()),
        _ => None,
    }
}

/// The query that reads `returns` for each of `ids` that exists outside
/// quarantine. UNWIND names the ids, and each is matched on `b.id`, the
/// primary key.
pub(super) fn keyed_lookup_query(ids: &[&str], returns: &str) -> String {
    let quoted: Vec<String> = ids
        .iter()
        .map(|id| format!("'{}'", escape_ladybug_string(id)))
        .collect();
    format!(
        "UNWIND [{}] AS wanted MATCH (b:Memory) WHERE b.id = wanted AND {} RETURN b.id, {returns}",
        quoted.join(", "),
        non_quarantine_predicate("b")
    )
}

fn keyed_lookup(conn: &Connection, ids: &[&str], returns: &str) -> Result<Vec<Vec<lbug::Value>>> {
    let mut rows = Vec::new();
    for row in conn.query(&keyed_lookup_query(ids, returns))? {
        rows.push(row.row_result()?);
    }
    Ok(rows)
}

/// Which of `ids` exist, with their namespace. A link check reads no other
/// column.
fn existing_ids_batch(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, Option<String>>> {
    Ok(keyed_lookup(conn, ids, "b.namespace")?
        .into_iter()
        .map(|row| (format!("{}", row[0]), namespace_cell(&row[1])))
        .collect())
}

/// Which of `ids` exist, with their memory type. A row whose type is not a
/// string, such as NULL, is no read failure: it is returned as such, so the
/// read goes on and the caller reports that one row.
fn linked_nodes_batch(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, LinkedNode>> {
    Ok(keyed_lookup(conn, ids, "b.memory_type")?
        .into_iter()
        .map(|row| {
            let memory_type = match &row[1] {
                lbug::Value::String(memory_type) => Ok(memory_type.clone()),
                other => Err(format!("{other:?}")),
            };
            (format!("{}", row[0]), LinkedNode { memory_type })
        })
        .collect())
}

/// What `read_in_batches` read: the rows found, the error for each id not
/// read, and the error of the first failed batch of more than one id.
pub(super) type BatchReads<T> = (
    HashMap<String, T>,
    HashMap<String, anyhow::Error>,
    Option<anyhow::Error>,
);

/// Reads `ids` in batches of `TARGET_LOOKUP_BATCH`. A failed batch of more
/// than one id is read again one id at a time; a failed batch of one id is
/// not retried. With `keep_going` false it stops at the first id not read.
pub(super) fn read_in_batches<T>(
    conn: &Connection,
    ids: &[&str],
    read_batch: &impl Fn(&Connection, &[&str]) -> Result<HashMap<String, T>>,
    keep_going: bool,
) -> BatchReads<T> {
    let mut found = HashMap::new();
    let mut unread = HashMap::new();
    let mut batch_error = None;
    for batch in ids.chunks(TARGET_LOOKUP_BATCH) {
        let error = match read_batch(conn, batch) {
            Ok(rows) => {
                found.extend(rows);
                continue;
            }
            Err(error) => error,
        };
        if batch.len() == 1 {
            unread.insert(batch[0].to_string(), error);
        } else {
            batch_error.get_or_insert(error);
            for id in batch {
                match read_batch(conn, std::slice::from_ref(id)) {
                    Ok(rows) => found.extend(rows),
                    Err(error) => {
                        unread.insert(id.to_string(), error);
                        if !keep_going {
                            break;
                        }
                    }
                }
            }
        }
        if !keep_going && !unread.is_empty() {
            break;
        }
    }
    (found, unread, batch_error)
}

/// The memory type of each of `ids` that exists outside quarantine, and the
/// error for the first id that could not be read. Reading stops at that id;
/// the ids after it are in neither map, and the caller reports them as not
/// read after that failure. A failed batch of several ids is read again one
/// id at a time up to that id, so a failure costs one batch read plus up to
/// one single read per id of that batch: two reads when its first id fails,
/// one per id when only its last does. A failed batch of one id is final: one
/// read.
pub(super) fn linked_nodes(conn: &Connection, ids: &BTreeSet<String>) -> LinkedNodes {
    linked_nodes_with(conn, ids, &linked_nodes_batch)
}

/// What the type read found: the rows read, and the error for the id where
/// reading stopped. The ids after it are not read and appear in neither map.
pub(super) type LinkedNodes = (HashMap<String, LinkedNode>, HashMap<String, String>);

/// `linked_nodes` with the batch read as a seam.
pub(super) fn linked_nodes_with(
    conn: &Connection,
    ids: &BTreeSet<String>,
    read_batch: &impl Fn(&Connection, &[&str]) -> Result<HashMap<String, LinkedNode>>,
) -> LinkedNodes {
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (nodes, unread, batch_error) = read_in_batches(conn, &ids, read_batch, false);
    if let Some(error) = batch_error {
        tracing::warn!(
            "a batch of link target types failed, so it was read one id at a time: {error:#}"
        );
    }
    // The engine's message stays, with the advice `explain_engine_error`
    // adds, so a full buffer pool is still explained where it is reported.
    let unread = unread
        .into_iter()
        .map(|(id, error)| (id, format!("{:#}", explain_engine_error(error))))
        .collect();
    (nodes, unread)
}

/// What each declared target of a namespace resolves to, for a check that reads
/// every declaration at once. The rules are those of the single lookups: a
/// qualified target counts as written; one qualified with this namespace that
/// is not found counts as its path here, and one qualified with another
/// namespace that is not found is missing; any other follows
/// `resolve_target_on_write`. A qualified target found as written
/// was already a key lookup; resolving a path scanned the table once per
/// target. This looks every id up by key, the qualified targets first, so only
/// the ones not found have their paths expanded. Paths are expanded and read
/// about one batch at a time. A chunk holds about one batch of candidates plus
/// the full expansion of its last target, so a single very deep path can
/// exceed it.
///
/// Each id of a failed batch of more than one id is retried once on its own;
/// a failed batch of one id is final. Qualified answers,
/// ids found and ids that still failed are kept for the whole call and reused
/// by later chunks. Ids found missing are not kept, to bound memory, so a
/// later chunk may read one again; a target judged missing earlier stays
/// missing even if that later read finds the id. A failed id fails only the
/// targets judged after its failure that need it, with its error. As with
/// the single lookup, a target fails when any of its candidate reads fails,
/// even if a higher-priority candidate was found.
///
/// A target fails when one of its ids has failed by the time it is judged, or
/// when it needs the active generation and that cannot be read. Every
/// unqualified target needs it: a generation-scoped row outranks the row
/// stored under the path as written (`pick_declared_target`), so without the
/// generation no answer is safe. A qualified target found as written needs no
/// generation and still resolves. A single lookup reads generation 0 instead
/// and can report a wrong answer. The caller passes the namespace's active
/// generation, or the error from reading it.
///
/// A target qualified with this namespace and found as written resolves to
/// that row, while the write path, for an ordinary declaration (not an
/// exact-target or pinned one), binds the active generation's node for the
/// same path first, so where both rows exist the shape check reads the row as
/// written, not the one the stored edge points at.
pub(super) fn resolve_declared_targets<'a>(
    conn: &Connection,
    namespace: &str,
    active_gen: std::result::Result<u64, String>,
    targets: impl Iterator<Item = &'a str>,
) -> HashMap<&'a str, crate::traits::TargetResolution> {
    resolve_declared_targets_with(conn, namespace, active_gen, targets, existing_ids_batch)
}

/// `resolve_declared_targets` with the batch read as a seam, so a test can
/// make it fail.
pub(super) fn resolve_declared_targets_with<'a>(
    conn: &Connection,
    namespace: &str,
    active_gen: std::result::Result<u64, String>,
    targets: impl Iterator<Item = &'a str>,
    read_batch: impl Fn(&Connection, &[&str]) -> Result<HashMap<String, Option<String>>>,
) -> HashMap<&'a str, crate::traits::TargetResolution> {
    use crate::traits::TargetResolution;
    let separator = crate::parser::ingest::NAMESPACE_SEPARATOR;
    let own_prefix = format!("{namespace}{separator}");
    let targets: BTreeSet<&str> = targets.collect();
    let mut out = HashMap::new();
    // Every id that could not be read on its own, with its error. Once an id
    // is found or has failed on its own, it is not read again in this call;
    // an id found missing may be read again by a later chunk.
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    let mut batch_error: Option<String> = None;
    let mut read = |ids: &[&str], failed: &mut BTreeMap<String, String>| {
        let (found, unread, error) = read_in_batches(conn, ids, &read_batch, true);
        if batch_error.is_none() {
            batch_error = error.map(|e| format!("{e:#}"));
        }
        for (id, error) in unread {
            failed.insert(id, format!("{:#}", explain_engine_error(error)));
        }
        found
    };

    // Qualified targets, looked up as written. Their answers, every id found
    // and every id that failed are reused by the path chunks below; an id
    // found missing in one chunk may be read again in a later one.
    let qualified: BTreeSet<&str> = targets
        .iter()
        .copied()
        .filter(|target| target.contains(separator))
        .collect();
    let mut found = read(&qualified.iter().copied().collect::<Vec<_>>(), &mut failed);
    // The rest, with the path each resolves as.
    let mut inferred: Vec<(&str, &str)> = Vec::new();
    for target in targets {
        if !target.contains(separator) {
            inferred.push((target, target));
        } else if let Some(error) = failed.get(target) {
            out.insert(target, TargetResolution::Failed(error.clone()));
        } else if found.contains_key(target) {
            out.insert(target, TargetResolution::Resolved(target.to_string()));
        } else if let Some(path) = target.strip_prefix(&own_prefix) {
            inferred.push((target, path));
        } else {
            out.insert(target, TargetResolution::Missing);
        }
    }
    let active_gen = match active_gen {
        Ok(active_gen) => active_gen,
        // Without the generation, no target left to infer can be settled: a
        // generation-scoped row would outrank the path as written.
        Err(error) => {
            if !inferred.is_empty() {
                tracing::warn!(
                    "link check could not read the active generation of {namespace}: {error}"
                );
            }
            // The first target carries the full error; the rest name it, so
            // one failed read is not repeated for every link.
            let mut first: Option<&str> = None;
            for (target, _) in inferred.drain(..) {
                let reason = match first {
                    None => {
                        first = Some(target);
                        error.clone()
                    }
                    Some(first) => format!("active generation read failed; see {first}"),
                };
                out.insert(target, TargetResolution::Failed(reason));
            }
            // Nothing is left to resolve with it.
            0
        }
    };

    let mut chunk: Vec<(&str, &str, Vec<String>)> = Vec::new();
    let mut chunk_ids = 0;
    let mut inferred = inferred.into_iter().peekable();
    while let Some((target, path)) = inferred.next() {
        let candidates = declared_target_candidates(namespace, active_gen, path);
        chunk_ids += 1 + candidates.len();
        chunk.push((target, path, candidates));
        if chunk_ids < TARGET_LOOKUP_BATCH && inferred.peek().is_some() {
            continue;
        }
        let ids: BTreeSet<&str> = chunk
            .iter()
            .flat_map(|(_, path, candidates)| {
                std::iter::once(*path).chain(candidates.iter().map(String::as_str))
            })
            .collect();
        let wanted: Vec<&str> = ids
            .into_iter()
            .filter(|id| {
                !qualified.contains(id) && !found.contains_key(*id) && !failed.contains_key(*id)
            })
            .collect();
        let more = read(&wanted, &mut failed);
        found.extend(more);
        for (target, path, candidates) in chunk.drain(..) {
            let resolution =
                resolve_inferred(namespace, active_gen, path, candidates, &found, &failed);
            out.insert(target, resolution);
        }
        chunk_ids = 0;
    }
    if let Some(error) = batch_error {
        tracing::warn!(
            "link check of {namespace}: a batch read failed, so its ids were read one at a time: {error}"
        );
    }
    if let Some((id, error)) = failed.iter().next() {
        tracing::warn!(
            "link check of {namespace} could not read {} link target ids, for example {id}: {error}",
            failed.len()
        );
    }
    out
}

/// What one unqualified path resolves to, from the ids read so far.
fn resolve_inferred(
    namespace: &str,
    active_gen: u64,
    path: &str,
    candidates: Vec<String>,
    found: &HashMap<String, Option<String>>,
    unread: &BTreeMap<String, String>,
) -> crate::traits::TargetResolution {
    use crate::traits::TargetResolution;
    let mut asked = std::iter::once(path).chain(candidates.iter().map(String::as_str));
    if let Some(error) = asked.find_map(|id| unread.get(id)) {
        return TargetResolution::Failed(error.clone());
    }
    // The exact id counts in any namespace, an inferred one only in this one.
    let mut found_ids: Vec<String> = candidates
        .into_iter()
        .filter(|id| {
            found
                .get(id.as_str())
                .is_some_and(|node_namespace| node_namespace.as_deref() == Some(namespace))
        })
        .collect();
    if found.contains_key(path) {
        found_ids.push(path.to_string());
    }
    found_ids.sort();
    found_ids.dedup();
    pick_declared_target(namespace, active_gen, path, &found_ids)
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
pub(super) fn short_id_names_one(known_ids: &BTreeSet<String>, short_id: &str) -> bool {
    short_id_names_one_by(short_id, |short_id| {
        known_ids
            .range(short_id.to_string()..)
            .take_while(|id| id.starts_with(short_id))
            .take(2)
            .count()
    })
}
