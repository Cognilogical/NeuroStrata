use sha2::{Digest, Sha256};

use crate::synaptic_mesh::record::AppliedOrigin;

pub const NS_PREFIX: &str = "urn:neurostrata:ns#";

/// Escape a namespace for use inside a URN graph token (K7).
///
/// `%` is escaped first-class so an already-escaped sequence in the input
/// cannot be confused with an escape this function emitted (injectivity).
fn escape_graph_token(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '%' | '>' | '<' | '"' | '{' | '}' | '|' | '^' | '\\' | '`' | ' ' | '\n' | '\r'
            | '\t' => {
                out.push_str(&format!("%{:02X}", ch as u32));
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Canonical named-graph IRI for a mesh record's namespace.
///
/// Uses the injective escaped graph token so builders and validators derive
/// the same IRI (issue #781 / K7).
fn mesh_graph_iri(namespace: &str) -> String {
    format!(
        "urn:neurostrata:graph:{}:domain:gen:0",
        escape_graph_token(namespace)
    )
}
/// Ordering metadata grouped to prevent positional `Option<u64>` transposition
/// (bus_generation vs bus_seq) at call sites (F0142/K13).
#[derive(Clone, Copy)]
pub struct MeshOrderingMeta<'a> {
    pub bus_generation: Option<u64>,
    pub bus_seq: Option<u64>,
    pub applied_origins: &'a std::collections::BTreeMap<u64, AppliedOrigin>,
}

/// The canonical N-Quad lines that bind a record's ordering metadata
/// (`bus_generation`, every applied-origin watermark, and the latest revision's
/// `bus_seq`) into the mesh wire payload.
///
/// The ordering fields decide which mesh revision wins, so a payload that
/// leaves them out authenticates nothing about them: an RDF-only signature
/// over such a payload would let a tampered generation, watermark, or
/// per-origin bus sequence ride along. Emitting them here makes them part of
/// the canonical projection, and [`rdf_authenticates_ordering`] is the
/// import-side check that a stored payload really carries them.
///
/// Format cutover (issue #672 / J2,J6): records signed only by the RDF payload
/// now also require the `busSeq` quad when `bus_seq` is present. Old 2-field
/// RDF-signed records that omitted `busSeq` no longer authenticate their
/// ordering metadata and are refused with `SignatureDisposition::Invalid` at
/// the import gate; there is no unsigned/legacy fallback for them (only a
/// full-record or legacy v1 JSON signature can still verify such a record).
/// This is intentional: a missing busSeq left replay/stale decisions
/// unauthenticated.
///
/// Graph-token cutover (K7): namespace graph tokens are percent-escaped, and
/// `%` itself is escaped to `%25`, so the mapping is injective. Before that, a
/// namespace containing a literal `%3E` collided with an escaped `>` from a
/// different namespace. The current namespace alphabet admits no escape-set
/// character, so no live namespace token changes today; if an escape-bearing
/// namespace were ever admitted, pre-change RDF-only signatures would fail the
/// exact-set compare and be refused as `SignatureDisposition::Invalid`, with no
/// migration path.
pub fn mesh_ordering_quad_lines(
    id: &str,
    namespace: &str,
    ordering: MeshOrderingMeta<'_>,
) -> Vec<String> {
    let MeshOrderingMeta {
        bus_generation,
        bus_seq,
        applied_origins,
    } = ordering;
    let graph = mesh_graph_iri(namespace);
    let str_dt = "http://www.w3.org/2001/XMLSchema#string";
    let int_dt = "http://www.w3.org/2001/XMLSchema#integer";
    let mut lines = Vec::new();
    if let Some(generation) = bus_generation {
        lines.push(format!(
            "<urn:neurostrata:memory:{}> <{}busGeneration> \"{}\"^^<{}> <{}> .",
            id, NS_PREFIX, generation, int_dt, graph
        ));
    }
    if let Some(seq) = bus_seq {
        lines.push(format!(
            "<urn:neurostrata:memory:{}> <{}busSeq> \"{}\"^^<{}> <{}> .",
            id, NS_PREFIX, seq, int_dt, graph
        ));
    }
    for (generation, watermark) in applied_origins {
        // The aggregate line binds both `seq` and `at` so `newest_applied_time`
        // cannot be steered by an unauthenticated aggregate timestamp, while
        // the per-origin lines below bind each origin's attribution.
        lines.push(format!(
            "<urn:neurostrata:memory:{}> <{}appliedOrigin> \"{}:{}:{}\"^^<{}> <{}> .",
            id, NS_PREFIX, generation, watermark.seq, watermark.at, str_dt, graph
        ));
        for (origin, delivered) in &watermark.origins {
            lines.push(format!(
                "<urn:neurostrata:memory:{}> <{}appliedOrigin> \"{}@{}:{}:{}\"^^<{}> <{}> .",
                id,
                NS_PREFIX,
                generation,
                escape_origin_segment(origin),
                delivered.seq,
                delivered.at,
                str_dt,
                graph
            ));
        }
    }
    lines
}

/// Percent-escape the per-origin segment's delimiters (`%`, `@`, `:`) so the
/// composite `generation@origin:seq:at` literal is unambiguous at the VALUE
/// level (K11): an origin containing `:` or `@` can no longer be re-split
/// into a different (generation, origin, seq, at) tuple by an external
/// parser. Percent sequences are literal characters in the parsed value,
/// unlike `\u` escapes which a parser decodes back to the delimiter.
fn escape_origin_segment(value: &str) -> String {
    let percent_escaped = value
        .replace('%', "%25")
        .replace('@', "%40")
        .replace(':', "%3A");
    escape_inline_literal(&percent_escaped)
}

/// Escape a value embedded in a quoted N-Quads literal: backslashes and quotes
/// would otherwise end or reinterpret the literal, and control characters are
/// not legal raw in N-Quads.
fn escape_inline_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Does `quads` authenticate exactly the ordering metadata `record` carries?
///
/// True when the ordering quads carried for this record are EXACTLY the set
/// derived from the record's own `bus_generation` / `bus_seq` /
/// `applied_origins` (both empty is a valid match: nothing to authenticate).
/// Used to gate RDF-only signature verification: that payload covers the
/// quads, and only the quads, so ordering fields it does not contain are
/// unauthenticated and must never be applied.
pub fn rdf_authenticates_ordering(
    record: &crate::synaptic_mesh::record::MeshRecord,
    quads: &str,
) -> bool {
    let expected = mesh_ordering_quad_lines(
        &record.id.to_string(),
        &record.namespace,
        MeshOrderingMeta {
            bus_generation: record.bus_generation,
            bus_seq: record.bus_seq,
            applied_origins: &record.applied_origins,
        },
    );
    let (present, present_errors) = canonical_quads(quads);
    let (expected_set, expected_errors) = canonical_quads(&expected.join("\n"));
    // Fail closed on any parse diagnostic (J1/K7): a quad the parser could
    // not read cannot be counted as authenticating anything, and discarding
    // the error would let a malformed payload pass on its well-formed lines.
    if !present_errors.is_empty() || !expected_errors.is_empty() {
        return false;
    }
    // Consistency, not mere presence (J1/K14): the ordering quads carried
    // for this record must be EXACTLY the expected set. A subset check
    // would authenticate a payload also carrying a conflicting second
    // `busGeneration`/`busSeq`/`appliedOrigin` quad for the same record.
    //
    // No empty-expected short circuit: a record that carries no ordering
    // metadata must still reject a payload that carries ordering quads for
    // it, otherwise those unauthenticated quads would be accepted.
    let subject = format!("<urn:neurostrata:memory:{}>", record.id);
    let ordering_predicates = [
        "<urn:neurostrata:ns#busGeneration>",
        "<urn:neurostrata:ns#busSeq>",
        "<urn:neurostrata:ns#appliedOrigin>",
    ];
    let present_ordering: std::collections::BTreeSet<&String> = present
        .iter()
        .filter(|quad| {
            // Match the parsed predicate term, not a substring: a literal
            // value may itself contain the text of an ordering predicate.
            let terms = split_nq_terms(quad);
            terms.first() == Some(&subject.as_str())
                && terms
                    .get(1)
                    .is_some_and(|predicate| ordering_predicates.contains(predicate))
        })
        .collect();
    let expected_refs: std::collections::BTreeSet<&String> = expected_set.iter().collect();
    present_ordering == expected_refs
}

/// Canonical mesh wire N-Quads builder (spec 770f: §5.2, §5.3 Phase 1).
/// Produces deterministic sorted N-Quads + sha256 digest.
#[allow(clippy::too_many_arguments)]
pub fn build_mesh_canonical_nquads(
    id: &str,
    namespace: &str,
    memory_type: &str,
    lifecycle_state: &str,
    created_at: &str,
    created_by: &str,
    superseded_by: Option<&str>,
    archived_at: Option<&str>,
    tombstoned_at: Option<&str>,
    content: &str,
    eligibility: Option<&str>,
    source: Option<&str>,
    tags: &[String],
    concept_iri: Option<&str>,
    relationships: &[(String, String)],
    update_id: &str,
    origin_mesh_epoch: u32,
    trust: &str,
    trigger: Option<&str>,
    initial_fires: Option<i64>,
    valid_to: Option<&str>,
    rehearsal_script: Option<&str>,
    ordering: MeshOrderingMeta<'_>,
) -> (String, String) {
    let MeshOrderingMeta {
        bus_generation,
        bus_seq,
        applied_origins,
    } = ordering;
    let graph = mesh_graph_iri(namespace);
    let str_dt = "http://www.w3.org/2001/XMLSchema#string";
    let dt_dt = "http://www.w3.org/2001/XMLSchema#dateTime";
    let int_dt = "http://www.w3.org/2001/XMLSchema#integer";
    let ns = |name: &str| format!("{NS_PREFIX}{name}");
    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t")
    };

    let mut lines: Vec<String> = Vec::new();
    let mut push = |line: String| {
        lines.push(line);
    };

    push(format!(
        "<urn:neurostrata:memory:{}> <{}> <urn:neurostrata:memory:{}> <{}> .",
        id,
        ns("id"),
        id,
        graph
    ));
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("namespace"),
        esc(namespace),
        str_dt,
        graph
    ));
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("memoryType"),
        esc(memory_type),
        str_dt,
        graph
    ));
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("lifecycleState"),
        esc(lifecycle_state),
        str_dt,
        graph
    ));
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("createdAt"),
        esc(created_at),
        dt_dt,
        graph
    ));
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("createdBy"),
        esc(created_by),
        str_dt,
        graph
    ));
    if let Some(s) = superseded_by {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> <urn:neurostrata:memory:{}> <{}> .",
            id,
            ns("supersededBy"),
            s,
            graph
        ));
    }
    if let Some(a) = archived_at {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("archivedAt"),
            esc(a),
            dt_dt,
            graph
        ));
    }
    if let Some(t) = tombstoned_at {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("tombstonedAt"),
            esc(t),
            dt_dt,
            graph
        ));
    }
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("content"),
        esc(content),
        str_dt,
        graph
    ));
    if let Some(tr) = trigger {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("trigger"),
            esc(tr),
            str_dt,
            graph
        ));
    }
    if let Some(f) = initial_fires {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("initialFires"),
            esc(&f.to_string()),
            int_dt,
            graph
        ));
    }
    if let Some(vt) = valid_to {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("validTo"),
            esc(vt),
            dt_dt,
            graph
        ));
    }
    if let Some(rs) = rehearsal_script {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("rehearsalScript"),
            esc(rs),
            str_dt,
            graph
        ));
    }
    if let Some(el) = eligibility {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("eligibility"),
            esc(el),
            str_dt,
            graph
        ));
    }
    if let Some(src) = source {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("source"),
            esc(src),
            str_dt,
            graph
        ));
    }
    for tag in tags.iter() {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
            id,
            ns("tag"),
            esc(tag),
            str_dt,
            graph
        ));
    }
    if let Some(ci) = concept_iri {
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> <{}> <{}> .",
            id,
            ns("conceptIri"),
            ci,
            graph
        ));
    }
    for (kind, target_uuid) in relationships.iter() {
        let pred_name = if kind == "supersedes" {
            "supersedes"
        } else if kind == "references" {
            "references"
        } else {
            continue;
        };
        push(format!(
            "<urn:neurostrata:memory:{}> <{}> <urn:neurostrata:memory:{}> <{}> .",
            id,
            ns(pred_name),
            target_uuid,
            graph
        ));
    }
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("updateId"),
        esc(update_id),
        str_dt,
        graph
    ));
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("originMeshEpoch"),
        esc(&origin_mesh_epoch.to_string()),
        int_dt,
        graph
    ));
    push(format!(
        "<urn:neurostrata:memory:{}> <{}> \"{}\"^^<{}> <{}> .",
        id,
        ns("trust"),
        esc(trust),
        str_dt,
        graph
    ));

    // Ordering metadata is part of the signed projection: the per-origin
    // watermarks decide which revision wins, so leaving them out would let a
    // tampered generation or sequence ride along under a valid RDF signature.
    for line in mesh_ordering_quad_lines(
        id,
        namespace,
        MeshOrderingMeta {
            bus_generation,
            bus_seq,
            applied_origins,
        },
    ) {
        push(line);
    }

    let mut set = std::collections::BTreeSet::new();
    for l in lines {
        set.insert(l);
    }
    let mut sorted: Vec<String> = set.into_iter().collect();
    sorted.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let nquads_text = if sorted.is_empty() {
        String::new()
    } else {
        sorted.join("\n") + "\n"
    };
    let mut h = Sha256::new();
    h.update(nquads_text.as_bytes());
    let digest = format!("sha256:{}", hex::encode(h.finalize()));
    (nquads_text, digest)
}

/// Rebuild the canonical mesh wire N-Quads for a MeshRecord (spec §5.2f
/// shadow reconstruction). Extracts all fields from the record's own
/// metadata + lifecycle + relationships so the reconstructed payload is
/// independent of any caller-side escaping or ordering.
fn rebuild_canonical_nquads(record: &crate::synaptic_mesh::record::MeshRecord) -> String {
    let meta = record.metadata.as_object().cloned().unwrap_or_default();
    // Content: match worker.rs pattern — string directly, else JSON serialize
    let content_str = match &record.content {
        serde_json::Value::String(s) => s.clone(),
        _ => serde_json::to_string(&record.content).unwrap_or_default(),
    };
    // Procedure fields: for "procedure" type, extract from content object (worker.rs pattern)
    let (trigger, initial_fires, valid_to, rehearsal_script) = if record.memory_type == "procedure"
    {
        if let Some(def) = record.content.as_object() {
            let trig = def
                .get("trigger")
                .and_then(|v| v.as_str())
                .map(String::from);
            let fires = def.get("remaining_fires_initial").and_then(|v| v.as_i64());
            let vt = def
                .get("valid_to")
                .and_then(|v| v.as_str())
                .map(String::from);
            let rs = def
                .get("rehearsal_script")
                .and_then(|v| v.as_str())
                .map(String::from);
            (trig, fires, vt, rs)
        } else {
            (None, None, None, None)
        }
    } else {
        (None, None, None, None)
    };
    let tags: Vec<String> = meta
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut rels: Vec<(String, String)> = Vec::new();
    if let Some(refs) = meta.get("references").and_then(|v| v.as_array()) {
        for r in refs {
            if let Some(s) = r.as_str() {
                rels.push(("references".to_string(), s.to_string()));
            }
        }
    }
    for r in &record.relationships {
        rels.push((r.kind.clone(), r.target.to_string()));
    }
    let created_at = record.lifecycle.created_at.to_rfc3339();
    let archived_at = record.lifecycle.archived_at.map(|d| d.to_rfc3339());
    let tombstoned_at = record.lifecycle.tombstoned_at.map(|d| d.to_rfc3339());
    let superseded_by = record.lifecycle.superseded_by.map(|u| u.to_string());
    let eligibility = meta.get("eligibility").and_then(|v| v.as_str());
    let source = meta.get("source").and_then(|v| v.as_str());
    let concept_iri = meta.get("concept_iri").and_then(|v| v.as_str());
    let update_id = record.update_id.to_string();
    let trust = record.trust.to_string();
    let (canonical, _digest) = build_mesh_canonical_nquads(
        &record.id.to_string(),
        &record.namespace,
        &record.memory_type,
        &record.lifecycle.state.to_string(),
        &created_at,
        &record.lifecycle.created_by,
        superseded_by.as_deref(),
        archived_at.as_deref(),
        tombstoned_at.as_deref(),
        &content_str,
        eligibility,
        source,
        &tags,
        concept_iri,
        &rels,
        &update_id,
        record.origin_mesh_epoch,
        &trust,
        trigger.as_deref(),
        initial_fires,
        valid_to.as_deref(),
        rehearsal_script.as_deref(),
        MeshOrderingMeta {
            bus_generation: record.bus_generation,
            bus_seq: record.bus_seq,
            applied_origins: &record.applied_origins,
        },
    );
    canonical
}

/// Parse an N-Quads text into a sorted set of canonical quad lines.
/// Returns (canonical lines, parsed error messages).
fn canonical_quads(text: &str) -> (std::collections::BTreeSet<String>, Vec<String>) {
    let mut set = std::collections::BTreeSet::new();
    let mut errors: Vec<String> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for q in oxttl::NQuadsParser::new().for_slice(trimmed.as_bytes()) {
            match q {
                Ok(qr) => {
                    set.insert(qr.to_string());
                }
                Err(e) => {
                    errors.push(format!("line {}: oxttl parse error: {}", i + 1, e));
                }
            }
        }
    }
    (set, errors)
}

/// Canonical mesh wire predicate allowlist (spec §5.2a). Any predicate
/// not in this set is refused at import time (default-deny).
pub const MESH_WIRE_PREDICATES: &[&str] = &[
    "urn:neurostrata:ns#id",
    "urn:neurostrata:ns#namespace",
    "urn:neurostrata:ns#memoryType",
    "urn:neurostrata:ns#lifecycleState",
    "urn:neurostrata:ns#createdAt",
    "urn:neurostrata:ns#createdBy",
    "urn:neurostrata:ns#supersededBy",
    "urn:neurostrata:ns#archivedAt",
    "urn:neurostrata:ns#tombstonedAt",
    "urn:neurostrata:ns#content",
    "urn:neurostrata:ns#trigger",
    "urn:neurostrata:ns#initialFires",
    "urn:neurostrata:ns#validTo",
    "urn:neurostrata:ns#rehearsalScript",
    "urn:neurostrata:ns#eligibility",
    "urn:neurostrata:ns#source",
    "urn:neurostrata:ns#tag",
    "urn:neurostrata:ns#conceptIri",
    "urn:neurostrata:ns#updateId",
    "urn:neurostrata:ns#originMeshEpoch",
    "urn:neurostrata:ns#trust",
    "urn:neurostrata:ns#busGeneration",
    "urn:neurostrata:ns#busSeq",
    "urn:neurostrata:ns#appliedOrigin",
    "urn:neurostrata:ns#supersedes",
    "urn:neurostrata:ns#references",
];

/// Validate a mesh record's canonical RDF payload (spec §5.2f shadow
/// reconstruction). Returns `Ok(())` when the payload is well-formed and
/// semantically equivalent to the JSON envelope; `Err(violations)` otherwise.
///
/// Phase 1 semantics: the caller applies the valid JSON payload regardless
/// and emits the violations as diagnostics; the canonical payload is
/// authoritative only in Phase 2.
pub fn validate_canonical_rdf(
    record: &crate::synaptic_mesh::record::MeshRecord,
    rdf: &crate::synaptic_mesh::record::RdfBlock,
) -> Result<(), Vec<String>> {
    use crate::synaptic_mesh::import::{MAX_RDF_QUADS_BYTES, MAX_RDF_QUADS_COUNT};
    let mut violations: Vec<String> = Vec::new();
    if !record.metadata.is_object() {
        violations.push("record.metadata must be a JSON object".to_string());
    }
    if rdf.schema != "neurostrata-rdf-record/v1" {
        violations.push(format!(
            "rdf.schema is {} (expected neurostrata-rdf-record/v1)",
            rdf.schema
        ));
    }
    if rdf.format != "n-quads" {
        violations.push(format!("rdf.format is {} (expected n-quads)", rdf.format));
    }
    if rdf.quads.is_empty() {
        violations.push("rdf.quads is empty".to_string());
        return Err(violations);
    }
    // Spec §5.5: bounds checks
    if rdf.quads.len() > MAX_RDF_QUADS_BYTES {
        violations.push(format!(
            "rdf.quads is {} bytes, exceeds 512 KiB max",
            rdf.quads.len()
        ));
    }
    // Count lines (quads) - each line ends with \n
    let quad_count = rdf.quads.lines().filter(|l| !l.trim().is_empty()).count();
    if quad_count > MAX_RDF_QUADS_COUNT {
        violations.push(format!(
            "rdf contains {} quads, exceeds {} max",
            quad_count, MAX_RDF_QUADS_COUNT
        ));
    }
    // Recompute the canonical hash from the quads text and compare.
    let mut h = Sha256::new();
    h.update(rdf.quads.as_bytes());
    let recomputed = format!("sha256:{}", hex::encode(h.finalize()));
    if recomputed != rdf.canonical_hash {
        violations.push(format!(
            "canonical_hash {} does not match recomputed {}",
            rdf.canonical_hash, recomputed
        ));
    }
    // Validate named graph IRI (spec §5.2e)
    let expected_graph = format!("<{}>", mesh_graph_iri(&record.namespace));
    // Parse each line
    for (i, line) in rdf.quads.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no_dot = line.strip_suffix('.').unwrap_or(line);
        // Quote-aware tokenize: literals may contain spaces/blanks inside
        // `"..."`, so plain whitespace splitting would produce bogus terms.
        let parts: Vec<&str> = split_nq_terms(line_no_dot);
        if parts.len() < 4 {
            violations.push(format!(
                "line {}: malformed N-Quads (expected 4 terms, got {})",
                i + 1,
                parts.len()
            ));
            continue;
        }
        let subj = parts[0];
        let pred = parts[1];
        let graph = parts.last().unwrap();

        // Validate subject
        let expected_subj = format!("<urn:neurostrata:memory:{}>", record.id);
        if subj != expected_subj {
            violations.push(format!(
                "line {}: subject {} does not match record id {}",
                i + 1,
                subj,
                record.id
            ));
        }
        // Validate named graph
        if *graph != expected_graph.as_str() {
            violations.push(format!(
                "line {}: graph {} does not match expected {}",
                i + 1,
                graph,
                expected_graph
            ));
        }
        // Strip angle brackets from predicate for allowlist check
        let pred_unbracketed = if pred.starts_with('<') && pred.ends_with('>') {
            &pred[1..pred.len() - 1]
        } else {
            pred
        };
        if !MESH_WIRE_PREDICATES.contains(&pred_unbracketed) {
            violations.push(format!(
                "line {}: predicate {} is not in the mesh wire allowlist",
                i + 1,
                pred
            ));
        }
    }
    // Spec §5.2f shadow reconstruction: compare canonical N-Quads
    // from MeshRecord against payload quads (single quad-set compare,
    // not per-line — eliminates O(N²) parse and duplicate errors).
    let rebuilt_text = rebuild_canonical_nquads(record);
    let (rebuilt_set, rebuilt_errors) = canonical_quads(&rebuilt_text);
    let (payload_set, payload_errors) = canonical_quads(&rdf.quads);
    for e in rebuilt_errors.into_iter().chain(payload_errors) {
        violations.push(e);
    }
    if rebuilt_set != payload_set {
        violations.push("§5.2f shadow reconstruction: rebuilt MeshRecord N-Quads (canonical_quads) do not match payload N-Quads".to_string());
        for q in rebuilt_set.iter() {
            if !payload_set.contains(q) {
                violations.push(format!("reconstructed-only quad: {}", q));
            }
        }
        for q in payload_set.iter() {
            if !rebuilt_set.contains(q) {
                violations.push(format!("payload-only quad: {}", q));
            }
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Quote-aware N-Quads tokenizer: splits a term line into terms while keeping
/// quoted literals (which may contain spaces, tabs, and escaped `\"`) intact.
fn split_nq_terms(line: &str) -> Vec<&str> {
    let mut terms: Vec<&str> = Vec::new();
    let bytes = line.as_bytes();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                in_quote = !in_quote;
                i += 1;
            }
            b'\\' if in_quote => {
                // Skip the escaped character (e.g. \" or \uXXXX start).
                i += 2.min(bytes.len().saturating_sub(i));
            }
            b' ' | b'\t' if !in_quote => {
                if start < i {
                    terms.push(&line[start..i]);
                }
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        let last = line[start..].trim();
        if !last.is_empty() {
            terms.push(last);
        }
    }
    terms
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_nq_terms_keeps_quoted_literals_with_spaces() {
        let line = "<urn:neurostrata:memory:m1> <urn:neurostrata:ns#content> \"hello world with spaces\" <urn:neurostrata:graph:ns:domain:gen:0> .";
        let no_dot = line.strip_suffix('.').unwrap_or(line);
        let terms = split_nq_terms(no_dot.trim());
        assert_eq!(terms.len(), 4, "terms: {:?}", terms);
        assert_eq!(terms[2], "\"hello world with spaces\"");
    }
    #[test]
    fn build_mesh_canonical_nquads_is_deterministic() {
        let tags: Vec<String> = vec!["a".to_string()];
        let (a, da) = build_mesh_canonical_nquads(
            "11111111-1111-1111-1111-111111111111",
            "ns",
            "rule",
            "active",
            "2026-10-29T00:00:00Z",
            "node-author",
            None,
            None,
            None,
            "content",
            Some("shareable"),
            Some("owner"),
            tags.as_slice(),
            Some("https://neurostrata/iri/concept/test"),
            &[(
                "supersedes".to_string(),
                "22222222-2222-2222-2222-222222222222".to_string(),
            )],
            "upd-1",
            1,
            "trusted",
            None,
            None,
            None,
            None,
            MeshOrderingMeta {
                bus_generation: None,
                bus_seq: None,
                applied_origins: &Default::default(),
            },
        );
        let (b, db) = build_mesh_canonical_nquads(
            "11111111-1111-1111-1111-111111111111",
            "ns",
            "rule",
            "active",
            "2026-10-29T00:00:00Z",
            "node-author",
            None,
            None,
            None,
            "content",
            Some("shareable"),
            Some("owner"),
            tags.as_slice(),
            Some("https://neurostrata/iri/concept/test"),
            &[(
                "supersedes".to_string(),
                "22222222-2222-2222-2222-222222222222".to_string(),
            )],
            "upd-1",
            1,
            "trusted",
            None,
            None,
            None,
            None,
            MeshOrderingMeta {
                bus_generation: None,
                bus_seq: None,
                applied_origins: &Default::default(),
            },
        );
        assert_eq!(a, b, "N-Quads must be byte-identical");
        assert_eq!(da, db, "SHA-256 must match");
    }

    #[test]
    fn validate_canonical_rdf_on_built_record() {
        let tags = vec!["t1".to_string(), "t2".to_string()];
        let uuid_str = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
        let update_id_val = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a14";
        let (nquads, digest) = build_mesh_canonical_nquads(
            uuid_str,
            "test.ns",
            "memory",
            "active",
            "2026-10-30T12:00:00+00:00",
            "author-1",
            Some("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a12"),
            Some("2026-10-30T13:00:00+00:00"),
            None,
            "test content body",
            Some("shareable"),
            Some("owner"),
            &tags,
            Some("https://example.com/concept/test"),
            &[(
                "supersedes".to_string(),
                "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a13".to_string(),
            )],
            update_id_val,
            3,
            "trusted", // origin_mesh_epoch=3 matches MeshRecord
            None,
            None,
            None,
            None,
            MeshOrderingMeta {
                bus_generation: None,
                bus_seq: None,
                applied_origins: &Default::default(),
            },
        );
        use crate::synaptic_mesh::record::{LifecycleState, MeshRecord, RdfBlock};
        use chrono::{DateTime, Utc};
        use uuid::Uuid;
        let record = MeshRecord {
            schema_version: "v1".to_string(),
            id: Uuid::parse_str(uuid_str).unwrap(),
            namespace: "test.ns".to_string(),
            memory_type: "memory".to_string(),
            lifecycle: crate::synaptic_mesh::record::Lifecycle {
                state: LifecycleState::Active,
                created_at: DateTime::parse_from_rfc3339("2026-10-30T12:00:00+00:00").unwrap().with_timezone(&Utc),
                created_by: "author-1".to_string(),
                superseded_by: Some(Uuid::parse_str("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a12").unwrap()),
                archived_at: Some(DateTime::parse_from_rfc3339("2026-10-30T13:00:00+00:00").unwrap().with_timezone(&Utc)),
                tombstoned_at: None,
            },
            content: serde_json::json!("test content body"),
            metadata: serde_json::from_str(r#"{"tags":["t1","t2"],"eligibility":"shareable","source":"owner","concept_iri":"https://example.com/concept/test","supersedes":["a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a13"],"update_id":"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a14"}"#).unwrap(),
            rdf: Some(RdfBlock { schema: "neurostrata-rdf-record/v1".to_string(), format: "n-quads".to_string(), canonical_hash: digest.clone(), quads: nquads.clone() }),
            relationships: vec![crate::synaptic_mesh::record::Relationship { kind: "supersedes".to_string(), target: Uuid::parse_str("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a13").unwrap() }],
            update_id: Uuid::parse_str(update_id_val).unwrap(),
            bus_seq: None,
            bus_generation: None,
            applied_origins: Default::default(),
            origin_mesh_epoch: 3,
            trust: crate::synaptic_mesh::manifest::Trust::Trusted,
            signer_did: None,
            public_key: None,
            signature: None,
            signature_scheme: None,
            patch: None,
        };
        assert!(
            validate_canonical_rdf(&record, record.rdf.as_ref().unwrap()).is_ok(),
            "shadow reconstruction (§5.2f) must pass for built record"
        );
    }

    fn ordering_test_record() -> crate::synaptic_mesh::record::MeshRecord {
        use crate::synaptic_mesh::record::{AppliedOrigin, Lifecycle, LifecycleState, MeshRecord};
        use chrono::{DateTime, Utc};
        use uuid::Uuid;
        let mut origins = std::collections::BTreeMap::new();
        let mut watermark = AppliedOrigin::new(5, 1_700_000_000);
        watermark.origins.insert(
            "node-a".to_string(),
            crate::synaptic_mesh::record::OriginWatermark {
                seq: 5,
                at: 1_700_000_000,
            },
        );
        origins.insert(2, watermark);
        MeshRecord {
            schema_version: "v1".to_string(),
            id: Uuid::parse_str("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11").unwrap(),
            namespace: "test.ns".to_string(),
            memory_type: "rule".to_string(),
            lifecycle: Lifecycle {
                state: LifecycleState::Active,
                created_at: DateTime::parse_from_rfc3339("2026-10-30T12:00:00+00:00")
                    .unwrap()
                    .with_timezone(&Utc),
                created_by: "author-1".to_string(),
                superseded_by: None,
                archived_at: None,
                tombstoned_at: None,
            },
            content: serde_json::json!("body"),
            metadata: serde_json::json!({}),
            rdf: None,
            relationships: vec![],
            update_id: Uuid::parse_str("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a14").unwrap(),
            bus_seq: Some(7),
            bus_generation: Some(2),
            applied_origins: origins,
            origin_mesh_epoch: 0,
            trust: crate::synaptic_mesh::manifest::Trust::Trusted,
            signer_did: None,
            public_key: None,
            signature: None,
            signature_scheme: None,
            patch: None,
        }
    }

    #[test]
    fn rdf_authenticates_ordering_requires_exact_consistent_set() {
        let record = ordering_test_record();
        let quads = mesh_ordering_quad_lines(
            &record.id.to_string(),
            &record.namespace,
            MeshOrderingMeta {
                bus_generation: record.bus_generation,
                bus_seq: record.bus_seq,
                applied_origins: &record.applied_origins,
            },
        )
        .join("\n");
        assert!(
            rdf_authenticates_ordering(&record, &quads),
            "exact expected ordering set authenticates"
        );
        // Cardinality (J1): dropping one ordering quad (the busSeq line)
        // must fail even though the remaining ones are a subset.
        let dropped: Vec<&str> = quads.lines().filter(|l| !l.contains("busSeq")).collect();
        assert!(
            !rdf_authenticates_ordering(&record, &dropped.join("\n")),
            "missing busSeq quad must not authenticate (J1/J2/J6)"
        );
        // Consistency (K14): a conflicting duplicate busGeneration quad
        // alongside the expected set must fail.
        let conflict = format!(
            "{quads}\n<urn:neurostrata:memory:{}> <urn:neurostrata:ns#busGeneration> \"9\"^^<http://www.w3.org/2001/XMLSchema#integer> <urn:neurostrata:graph:test.ns:domain:gen:0> .",
            record.id
        );
        assert!(
            !rdf_authenticates_ordering(&record, &conflict),
            "conflicting duplicate ordering quad must fail (K14)"
        );
        // Fail-closed diagnostics (J1/K7): an unparseable line must fail
        // rather than be silently discarded.
        let malformed = format!("{quads}\nthis is not an n-quad");
        assert!(
            !rdf_authenticates_ordering(&record, &malformed),
            "parse errors must fail closed (J1/K7)"
        );
    }

    #[test]
    fn per_origin_segment_escaping_is_unambiguous() {
        use crate::synaptic_mesh::record::{AppliedOrigin, OriginWatermark};
        let make = |origin: &str, seq: u64, at: i64| {
            let mut watermark = AppliedOrigin::new(9, 9);
            watermark
                .origins
                .insert(origin.to_string(), OriginWatermark { seq, at });
            let mut map = std::collections::BTreeMap::new();
            map.insert(0, watermark);
            map
        };
        let colon = mesh_ordering_quad_lines(
            "id-1",
            "ns",
            MeshOrderingMeta {
                bus_generation: None,
                bus_seq: None,
                applied_origins: &make("a:1", 2, 100),
            },
        );
        let joined = colon.join("\n");
        assert!(
            joined.contains("%3A"),
            "origin delimiter ':' must be percent-escaped at value level (K11): {joined}"
        );
        assert!(
            !joined.contains("@a:1:"),
            "raw delimiter shape must not appear (K11): {joined}"
        );
        let plain = mesh_ordering_quad_lines(
            "id-1",
            "ns",
            MeshOrderingMeta {
                bus_generation: None,
                bus_seq: None,
                applied_origins: &make("a", 1, 2),
            },
        );
        assert_ne!(
            colon, plain,
            "distinct (origin, seq, at) tuples must not collide (K11)"
        );
        // Isolate the escaping: same seq/at, only the origin differs. An
        // origin that is already an escape sequence must not collide with an
        // origin that escapes to it (this is why `%` is escaped too).
        let literal_percent = mesh_ordering_quad_lines(
            "id-1",
            "ns",
            MeshOrderingMeta {
                bus_generation: None,
                bus_seq: None,
                applied_origins: &make("a%3A1", 2, 100),
            },
        );
        assert_ne!(
            colon, literal_percent,
            "origin 'a:1' and origin 'a%3A1' must not collide at equal seq/at (K11)"
        );
    }

    #[test]
    fn escape_graph_token_is_injective_across_percent_sequences() {
        // K7: escaping must be injective. A literal `%3E` in one namespace
        // must not produce the same token as an escaped `>` from another.
        // Table-driven over the full escape set, plus lowercase and
        // double-escaped percent-sequence forms.
        let escape_chars: &[char] = &[
            '%', '>', '<', '"', '{', '}', '|', '^', '\\', '`', ' ', '\n', '\r', '\t',
        ];
        let mut seen = std::collections::BTreeSet::new();
        for &ch in escape_chars {
            let escaped = escape_graph_token(&format!("a{ch}b"));
            let literal = format!("a%{:02X}b", ch as u32);
            let literal_input = escape_graph_token(&literal);

            // The direct escape must encode the char.
            assert!(
                escaped.contains(&format!("%{:02X}", ch as u32))
                    || (ch == '%' && escaped.contains("%25")),
                "char U+{:04X} must be percent-encoded: {escaped}",
                ch as u32
            );
            // A literal percent-sequence input must not collide with the
            // escaped-char input (injectivity across % sequences).
            assert_ne!(
                escaped, literal_input,
                "escaped char U+{:04X} collided with literal percent-sequence input",
                ch as u32
            );
            // Distinct escape chars must not produce identical tokens.
            assert!(
                seen.insert(escaped.clone()),
                "duplicate escaped token for U+{:04X}: {escaped}",
                ch as u32
            );
        }

        // Lowercase percent-sequence input must not collide with the
        // uppercase escaped form or with a literal lowercase interpretation.
        assert_eq!(escape_graph_token("a>b"), "a%3Eb");
        assert_eq!(escape_graph_token("a%3Eb"), "a%253Eb");
        assert_ne!(
            escape_graph_token("a%3eb"),
            escape_graph_token("a>b"),
            "lowercase %3e literal must not collide with escaped '>'"
        );
        assert_ne!(
            escape_graph_token("a%3eb"),
            escape_graph_token("a%3Eb"),
            "lowercase %3e literal must not collide with uppercase %3E literal"
        );

        // Double-escaped forms must remain distinct.
        assert_eq!(escape_graph_token("a%253Eb"), "a%25253Eb");
        assert_ne!(
            escape_graph_token("a%253Eb"),
            escape_graph_token("a%3Eb"),
            "double-escaped %253E must not collide with single-escaped %3E"
        );
        assert_ne!(
            escape_graph_token("a%253e"),
            escape_graph_token("a%253E"),
            "lowercase double-escaped %253e must not collide with uppercase %253E"
        );
    }

    #[test]
    fn rdf_authenticates_ordering_rejects_stray_ordering_quads_when_record_has_none() {
        let mut record = ordering_test_record();
        record.bus_generation = None;
        record.bus_seq = None;
        record.applied_origins.clear();
        let graph = mesh_graph_iri(&record.namespace);
        let int_dt = "http://www.w3.org/2001/XMLSchema#integer";
        let str_dt = "http://www.w3.org/2001/XMLSchema#string";

        // Nothing to authenticate: an empty payload is consistent.
        assert!(
            rdf_authenticates_ordering(&record, ""),
            "record with no ordering metadata authenticates an empty set"
        );

        // No-ordering record accepts a payload of only non-ordering quads.
        let non_ordering_only = format!(
            "<urn:neurostrata:memory:{}> <urn:neurostrata:ns#content> \"hello\"^^<{}> <{}> .",
            record.id, str_dt, graph
        );
        assert!(
            rdf_authenticates_ordering(&record, &non_ordering_only),
            "non-ordering quads must not be treated as ordering metadata"
        );

        // Stray ordering quads must be rejected when the record carries none.
        let stray_bus_generation = format!(
            "<urn:neurostrata:memory:{}> <urn:neurostrata:ns#busGeneration> \"9\"^^<{}> <{}> .",
            record.id, int_dt, graph
        );
        let stray_bus_seq = format!(
            "<urn:neurostrata:memory:{}> <urn:neurostrata:ns#busSeq> \"9\"^^<{}> <{}> .",
            record.id, int_dt, graph
        );
        let stray_applied_origin = format!(
            "<urn:neurostrata:memory:{}> <urn:neurostrata:ns#appliedOrigin> \"2:5:1700000000\"^^<{}> <{}> .",
            record.id, str_dt, graph
        );
        for (name, stray) in [
            ("busGeneration", stray_bus_generation.clone()),
            ("busSeq", stray_bus_seq.clone()),
            ("appliedOrigin", stray_applied_origin.clone()),
        ] {
            assert!(
                !rdf_authenticates_ordering(&record, &stray),
                "stray {name} quad must not authenticate when the record carries none"
            );
        }

        // Mixed case: record carries some ordering metadata, payload carries
        // an extra ordering quad beyond the expected set.
        let mut mixed_record = ordering_test_record();
        mixed_record.bus_seq = None;
        mixed_record.applied_origins.clear();
        // mixed_record keeps bus_generation = Some(2) only.
        let expected = mesh_ordering_quad_lines(
            &mixed_record.id.to_string(),
            &mixed_record.namespace,
            MeshOrderingMeta {
                bus_generation: mixed_record.bus_generation,
                bus_seq: mixed_record.bus_seq,
                applied_origins: &mixed_record.applied_origins,
            },
        )
        .join("\n");
        for (name, extra) in [
            ("busSeq", stray_bus_seq),
            ("appliedOrigin", stray_applied_origin),
            ("busGeneration-duplicate", stray_bus_generation),
        ] {
            let mixed_payload = format!("{expected}\n{extra}");
            assert!(
                !rdf_authenticates_ordering(&mixed_record, &mixed_payload),
                "extra {name} quad must fail exact-set authentication"
            );
        }
    }

    #[test]
    fn rdf_authenticates_ordering_accepts_independently_authored_exact_set() {
        // The expected set is hand-authored here, not produced by the same
        // generator being tested: this is independent evidence that the
        // exact-set comparison accepts the true ordering projection.
        let record = ordering_test_record();
        let id = record.id;
        let graph = "<urn:neurostrata:graph:test.ns:domain:gen:0>";
        let mut literal = format!(
            "<urn:neurostrata:memory:{id}> <urn:neurostrata:ns#busGeneration> \"2\"^^<http://www.w3.org/2001/XMLSchema#integer> {graph} .\n\
             <urn:neurostrata:memory:{id}> <urn:neurostrata:ns#busSeq> \"7\"^^<http://www.w3.org/2001/XMLSchema#integer> {graph} .\n\
             <urn:neurostrata:memory:{id}> <urn:neurostrata:ns#appliedOrigin> \"2:5:1700000000\"^^<http://www.w3.org/2001/XMLSchema#string> {graph} .\n\
             <urn:neurostrata:memory:{id}> <urn:neurostrata:ns#appliedOrigin> \"2@node-a:5:1700000000\"^^<http://www.w3.org/2001/XMLSchema#string> {graph} ."
        );
        assert!(
            rdf_authenticates_ordering(&record, &literal),
            "hand-authored exact ordering set must authenticate: {literal}"
        );
        // A non-ordering quad whose literal VALUE contains an ordering
        // predicate's text must not be mistaken for an ordering quad.
        literal.push_str(&format!(
            "\n<urn:neurostrata:memory:{id}> <urn:neurostrata:ns#content> \"<urn:neurostrata:ns#busSeq>\"^^<http://www.w3.org/2001/XMLSchema#string> {graph} ."
        ));
        assert!(
            rdf_authenticates_ordering(&record, &literal),
            "predicate text inside a literal value must not be treated as an ordering quad"
        );
    }
}
