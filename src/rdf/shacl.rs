use crate::traits::MemoryPayload;
use serde_json::Value;
use std::sync::OnceLock;

use crate::rdf::provenance::validate_epistemic_metadata;

static EMBEDDED_SHAPES: &[(&str, &str)] = &[
    (
        "memory-shapes.v1.ttl",
        include_str!("../schemas/shacl/memory-shapes.v1.ttl"),
    ),
    ("fact.ttl", include_str!("../schemas/shacl/fact.ttl")),
    ("rule.ttl", include_str!("../schemas/shacl/rule.ttl")),
    (
        "attempt-shapes.v1.ttl",
        include_str!("../schemas/shacl/attempt-shapes.v1.ttl"),
    ),
    (
        "edge-shapes.v1.ttl",
        include_str!("../schemas/shacl/edge-shapes.v1.ttl"),
    ),
    (
        "topology-shapes.v1.ttl",
        include_str!("../schemas/shacl/topology-shapes.v1.ttl"),
    ),
    (
        "mesh-record-shapes.v1.ttl",
        include_str!("../schemas/shacl/mesh-record-shapes.v1.ttl"),
    ),
    (
        "multimodal-shapes.v1.ttl",
        include_str!("../schemas/shacl/multimodal-shapes.v1.ttl"),
    ),
];

pub fn embedded_ttl_shapes() -> &'static [(&'static str, &'static str)] {
    EMBEDDED_SHAPES
}

type CompiledShape = Result<ontobug::validate::CompiledShapes, String>;

/// The embedded shapes, compiled once per process. They never change, and
/// compiling them for every memory made a check of a whole namespace take
/// minutes.
fn compiled_embedded_shapes() -> &'static [(&'static str, CompiledShape)] {
    static COMPILED: OnceLock<Vec<(&'static str, CompiledShape)>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        embedded_ttl_shapes()
            .iter()
            .map(|(name, content)| {
                // A failure here means the shipped schemas drifted from strict
                // W3C SHACL-Core compliance.
                let shapes = ontobug::validate::CompiledShapes::from_turtle(content)
                    .map_err(|e| e.to_string());
                if shapes.is_err() {
                    tracing::warn!(shape = %name, "embedded SHACL shape failed to parse");
                }
                (*name, shapes)
            })
            .collect()
    })
}

pub fn parse_embedded_shapes() -> usize {
    compiled_embedded_shapes()
        .iter()
        .filter(|(_, shapes)| shapes.is_ok())
        .count()
}

/// Validate one Turtle data graph against every embedded shapes graph, in
/// order. The data is parsed once. A shapes graph that cannot be checked
/// reports its error under its own name.
fn validate_against_embedded_shapes(
    data_ttl: &str,
) -> Vec<(&'static str, Result<Vec<ShaclViolation>, String>)> {
    let data = ontobug::validate::DataGraph::from_turtle(data_ttl).map_err(|e| e.to_string());
    compiled_embedded_shapes()
        .iter()
        .map(|(name, shapes)| {
            let checked = match (shapes, &data) {
                (Err(e), _) | (_, Err(e)) => Err(e.clone()),
                (Ok(shapes), Ok(data)) => data
                    .validate(shapes, &ontobug::validate::Mode::Native)
                    .map(violations_from_report)
                    .map_err(|e| e.to_string()),
            };
            (*name, checked)
        })
        .collect()
}

/// Validate RDF data against SHACL shapes using ontobug/rudof.
///
/// Accepts Turtle or N-Triples data. Returns violations as `ShaclViolation` rows.
pub fn validate_rdf_with_ontobug(
    data: &str,
    shapes_ttl: &str,
) -> anyhow::Result<Vec<ShaclViolation>> {
    let mode = ontobug::validate::Mode::Native;
    let report = match ontobug::validate::shacl_turtle(data, shapes_ttl, &mode) {
        Ok(report) => report,
        Err(turtle_err) => ontobug::validate::shacl(
            data,
            shapes_ttl,
            &ontobug::validate::RDFFormat::NTriples,
            &mode,
        )
        .map_err(|_| anyhow::anyhow!(turtle_err))?,
    };
    Ok(violations_from_report(report))
}

fn violations_from_report(report: ontobug::validate::Report) -> Vec<ShaclViolation> {
    report
        .results
        .into_iter()
        .map(|finding| ShaclViolation {
            field: normalize_ontobug_field_for_focus(
                &finding
                    .path
                    .clone()
                    .unwrap_or_else(|| finding.focus.clone()),
                Some(&finding.focus),
            ),
            why: finding
                .message
                .unwrap_or_else(|| format!("{} ({})", finding.component, finding.severity)),
        })
        .collect()
}

/// Validate RDF data against a ShExC schema using ontobug/rudof.
///
/// `shape_map` is a compact shape-map string such as `<http://ex/a>@<http://ex/Shape>`.
/// Compiled for tests only: production paths validate SHACL shapes, and the ShEx
/// fixture pins in `tests/shex_fixtures_test.rs` cover `ontobug::validate::shex`
/// through this mapping.
#[cfg(test)]
pub fn validate_shex_with_ontobug(
    data: &str,
    shexc: &str,
    base: &str,
    shape_map: &str,
) -> anyhow::Result<Vec<ShaclViolation>> {
    let results = ontobug::validate::shex(data, shexc, base, shape_map)?;
    Ok(results
        .into_iter()
        .filter(|r| !r.conformant)
        .map(|r| ShaclViolation {
            field: r.shape,
            why: format!("node {}: {}", r.node, r.reason),
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShaclViolation {
    pub field: String,
    pub why: String,
}

const TOPOLOGY_KEYS: [&str; 5] = [
    "component",
    "target_system",
    "channel",
    "credential_boundary",
    "reason",
];

/// Metadata keys with a dedicated projection in
/// `project_memory_payload_to_turtle`. The generic projection must not
/// duplicate them or re-interpret their structured values.
const FIXED_METADATA_KEYS: [&str; 29] = [
    "domain",
    "mentions",
    "facets",
    "feedback_score",
    "generated_by",
    "verified_by",
    "epistemic_tier",
    "trigger",
    "valid_to",
    "last_performed_at",
    "stale_after",
    "not_definition",
    "enforcement",
    "source",
    "performance_count",
    "remaining_fires",
    "task",
    "topology",
    "attempt",
    "attachments",
    // Marker predicates have dedicated emitters; a metadata key with one of
    // these names must not spoof a marker triple (#731 N-731-1).
    "projectionDropped",
    "metadataRaw",
    "attachment",
    // Core payload predicates already have a dedicated projection above; a
    // metadata key with one of these names must not emit a colliding `ns:<key>`
    // triple that could spoof the core field (#672 N-C2).
    "content",
    "user_id",
    "memory_type",
    "location",
    "location_lines",
    "metadata",
];

/// Whether a custom metadata key can be projected as a prefixed-name local
/// part without Turtle escaping. Conservative on purpose: exotic keys stay out
/// of the graph instead of producing unparseable Turtle. Dots are allowed in
/// the middle of a local part (but not at the end), so dotted operator keys
/// such as `retry.budget` are projected rather than silently dropped (#672
/// N-C7).
fn is_iri_safe_metadata_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    let rest: Vec<char> = chars.collect();
    if rest.is_empty() {
        return true;
    }
    let last = *rest.last().expect("rest is non-empty");
    if !(last.is_ascii_alphanumeric() || last == '_' || last == '-') {
        return false;
    }
    rest.iter()
        .all(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
}

fn ttl_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // All remaining C0 and C1 controls, plus DEL, are escaped: a shape
            // file is reviewed and diffed as text, and raw controls make that
            // unreliable (#672 P3-3).
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
fn emit_str(triples: &mut Vec<String>, pred: &str, value: &str) {
    triples.push(format!("ns:focus ns:{} {} .", pred, ttl_string(value)));
}
fn emit_i64(triples: &mut Vec<String>, pred: &str, value: i64) {
    triples.push(format!("ns:focus ns:{} \"{}\"^^xsd:integer .", pred, value));
}
/// Expand shortest scientific notation into plain `xsd:decimal` lexical form.
///
/// `xsd:decimal` has no exponent component, so a magnitude whose shortest
/// round-trip form is scientific must have its exponent folded into explicit
/// leading/trailing zeros instead of shedding the growth component.
fn expand_scientific_decimal(s: &str) -> String {
    let (mantissa, exp_str) = match s.split_once('e').or_else(|| s.split_once('E')) {
        Some(parts) => parts,
        None => (s, "0"),
    };
    let exp: i32 = exp_str
        .parse()
        .expect("scientific exponent must be an integer");
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, mantissa.strip_prefix('+').unwrap_or(mantissa)),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits: String = format!("{int_part}{frac_part}");
    let mut decimal_pos: i32 = int_part.len() as i32 + exp;
    let leading_zeros = digits.chars().take_while(|c| *c == '0').count();
    if leading_zeros == digits.len() {
        return if negative {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    digits.drain(..leading_zeros);
    decimal_pos -= leading_zeros as i32;
    while digits.ends_with('0') {
        digits.pop();
    }
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if decimal_pos <= 0 {
        out.push_str("0.");
        for _ in 0..(-decimal_pos) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if decimal_pos >= digits.len() as i32 {
        out.push_str(&digits);
        for _ in 0..(decimal_pos - digits.len() as i32) {
            out.push('0');
        }
    } else {
        let split = decimal_pos as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    }
    out
}

/// Format a finite f64 as the shortest plain round-trip `xsd:decimal` literal.
fn format_xsd_decimal(value: f64) -> String {
    debug_assert!(value.is_finite());
    expand_scientific_decimal(&format!("{:e}", value))
}

fn emit_f64(triples: &mut Vec<String>, pred: &str, value: f64) {
    if value.is_finite() {
        // Shortest round-trip decimal, not a fixed six-decimal truncation: a
        // fixed width silently rounds custom values (#672 P3-7), and an
        // exponent must be expanded explicitly for xsd:decimal (#731 P3-8).
        triples.push(format!(
            "ns:focus ns:{} \"{}\"^^xsd:decimal .",
            pred,
            format_xsd_decimal(value)
        ));
    }
}
fn emit_bool(triples: &mut Vec<String>, pred: &str, value: bool) {
    triples.push(format!(
        "ns:focus ns:{} \"{}\"^^xsd:boolean .",
        pred,
        if value { "true" } else { "false" }
    ));
}

/// Emit a JSON number on an arbitrary subject node without silently dropping
/// values that do not fit i64/u64 (they degrade to xsd:decimal, which a shape
/// can reject) (#672 P3-8).
fn emit_node_number(
    triples: &mut Vec<String>,
    subject: &str,
    pred: &str,
    value: &serde_json::Number,
) {
    if let Some(i) = value.as_i64() {
        triples.push(format!("{} ns:{} \"{}\"^^xsd:integer .", subject, pred, i));
    } else if let Some(u) = value.as_u64() {
        triples.push(format!("{} ns:{} \"{}\"^^xsd:integer .", subject, pred, u));
    } else if let Some(f) = value.as_f64() {
        if f.is_finite() {
            triples.push(format!(
                "{} ns:{} \"{}\"^^xsd:decimal .",
                subject,
                pred,
                format_xsd_decimal(f)
            ));
        } else {
            triples.push(format!(
                "{} ns:projectionDropped {} .",
                subject,
                ttl_string(pred)
            ));
        }
    } else {
        triples.push(format!(
            "{} ns:projectionDropped {} .",
            subject,
            ttl_string(pred)
        ));
    }
}

/// Normalize an ontobug/W3C SHACL field path to the legacy NeuroStrata field name.
///
/// The same local predicate name can appear on different focus nodes (for
/// example `ns:status` is a task status but also a free custom key). This
/// context-free form is used where the focus is unknown; it never claims a
/// task field unless the caller passes the focus node via
/// [`normalize_ontobug_field_for_focus`]. Already-normalized labels and core
/// payload fields are returned unchanged, so the function is idempotent.
///
/// Unknown field names keep their signal but shed any IRI prefix: the local
/// name is returned, never a raw `<scheme:...>` string, so a custom-shape field
/// reads as an opaque label instead of leaking transport syntax (#672 P3-4).
pub fn normalize_ontobug_field(raw_field: &str) -> String {
    normalize_ontobug_field_for_focus(raw_field, None)
}

fn field_local_name(raw: &str) -> &str {
    // One strip can expose another (e.g. the fragment `a:b` still looks
    // prefixed), while a preserved local name may legitimately contain '/',
    // '#' or ':'. Repeat to a fixed point so the documented idempotence holds
    // for every input: each pass returns the same slice or a strict suffix, so
    // this terminates.
    let mut current = raw;
    loop {
        let next = field_local_name_once(current);
        if next == current {
            return current;
        }
        current = next;
    }
}

fn field_local_name_once(raw: &str) -> &str {
    let trimmed = raw.trim().trim_start_matches('<').trim_end_matches('>');
    // Full IRI: the fragment starts at the first '#', and everything after it
    // is the local name, including any '/' or '#' characters it contains.
    // A '#' only separates a fragment when what precedes it is IRI-like (or
    // empty); otherwise it is part of an already-preserved local name.
    if let Some((prefix, fragment)) = trimmed.split_once('#') {
        let prefix_is_iri = prefix.is_empty()
            || prefix.contains("://")
            || prefix.contains(':')
            || prefix.starts_with('/');
        if !fragment.is_empty() && prefix_is_iri {
            return fragment;
        }
    }
    // Prefixed name (prefix:local) or non-hierarchical IRI (urn:...): the
    // local segment follows the final ':'. Hierarchical IRIs without a
    // fragment take the final path segment.
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        if !rest.starts_with("//") && !prefix.contains('/') {
            return rest.rsplit(':').next().unwrap_or(rest);
        }
    }
    // Only a hierarchical IRI has a path to strip; an opaque label keeps its
    // '/' characters so re-normalization is a no-op.
    if trimmed.contains("://") {
        return trimmed.rsplit('/').next().unwrap_or(trimmed);
    }
    trimmed
}

/// Context-aware form of [`normalize_ontobug_field`]. `focus` is the SHACL
/// result's focus node, which disambiguates nested projections such as a task
/// status (`ns:task_node`) from a topology sub-key (`ns:topology_node`) and a
/// same-named custom metadata key on the memory focus itself (#672 P2-10).
pub fn normalize_ontobug_field_for_focus(raw_field: &str, focus: Option<&str>) -> String {
    const CORE: [&str; 6] = [
        "content",
        "user_id",
        "memory_type",
        "location",
        "location_lines",
        "metadata",
    ];
    const DEDICATED: [&str; 17] = [
        "source",
        "enforcement",
        "trigger",
        "performance_count",
        "remaining_fires",
        "valid_to",
        "last_performed_at",
        "feedback_score",
        "epistemic_tier",
        "generated_by",
        "verified_by",
        "domain",
        "mentions",
        "facets",
        "stale_after",
        "not_definition",
        "task",
    ];
    if raw_field.starts_with("metadata.") {
        return raw_field.to_string();
    }
    if CORE.contains(&raw_field) {
        return raw_field.to_string();
    }
    let f = field_local_name(raw_field);
    let focus_is = |needle: &str| {
        focus
            .map(field_local_name)
            .map(|node| node == needle)
            .unwrap_or(false)
    };
    if CORE.contains(&f) {
        return f.to_string();
    }
    match f {
        "status" if focus_is("task_node") => "metadata.task.status".to_string(),
        "status" => "metadata.status".to_string(),
        "component" | "target_system" | "channel" | "credential_boundary" | "reason"
            if focus_is("topology_node") =>
        {
            format!("metadata.topology.{f}")
        }
        "topology" | "attempt" => format!("metadata.{f}"),
        _ if DEDICATED.contains(&f) => format!("metadata.{f}"),
        _ => f.to_string(),
    }
}

/// Merge W3C SHACL findings into the hand-rolled violation list.
///
/// The Rust checks mirror the shipped shapes, so a W3C finding is only
/// appended when the same normalized field+message is not already reported.
/// Field OR message matching would suppress a distinct violation that merely
/// shares one axis (see #672 P2-3 / #687 N2-A); field OR why dedup would drop
/// distinct violations that share only one axis, and ontology custom-shape
/// merges share this helper so both paths apply the identical AND rule.
pub(crate) fn merge_w3c_violations(out: &mut Vec<ShaclViolation>, violations: Vec<ShaclViolation>) {
    for v in violations {
        let field = normalize_ontobug_field(&v.field);
        if !out
            .iter()
            .any(|e| normalize_ontobug_field(&e.field) == field && e.why == v.why)
        {
            out.push(ShaclViolation { field, why: v.why });
        }
    }
}

/// Deterministically project a MemoryPayload into Turtle using the NeuroStrata vocab
/// (ns: = https://neurostrata.org/vocab#). Emits only fields consumed by embedded/custom SHACL shapes.
///
/// Lossy projections are recorded as `ns:projectionDropped "<key>"` triples on
/// the affected node. The marker is visibility-only and intentionally
/// non-enforcing: structured custom metadata is valid, so no embedded shape
/// rejects it. Custom shapes may still constrain `ns:projectionDropped`.
pub fn project_memory_payload_to_turtle(payload: &MemoryPayload) -> String {
    let mut triples: Vec<String> = Vec::new();
    triples.push("@prefix ns: <https://neurostrata.org/vocab#> .".to_string());
    triples.push("@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .".to_string());
    triples.push("@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .".to_string());

    let structural = is_structural(payload.memory_type.as_str());
    if !structural || !payload.content.trim().is_empty() {
        triples.push("ns:focus a ns:Memory .".to_string());
    }
    if payload.memory_type.eq_ignore_ascii_case("rule") {
        triples.push("ns:focus a ns:Rule .".to_string());
    }
    if payload.memory_type.eq_ignore_ascii_case("fact") {
        triples.push("ns:focus a ns:Fact .".to_string());
    }
    if payload.memory_type.eq_ignore_ascii_case("procedure") {
        triples.push("ns:focus a ns:Procedure .".to_string());
    }
    if payload.memory_type.eq_ignore_ascii_case("task") {
        triples.push("ns:focus a ns:Task .".to_string());
    }
    if payload
        .memory_type
        .eq_ignore_ascii_case(crate::store::ontology_catalog::ONTOLOGY_MEMORY_TYPE)
    {
        triples.push("ns:focus a ns:Ontology .".to_string());
    }
    let has_attempt = payload
        .metadata
        .get("attempt")
        .map(|v| v.is_object())
        .unwrap_or(false);
    if payload.memory_type.eq_ignore_ascii_case("attempt") || has_attempt {
        triples.push("ns:focus a ns:Attempt .".to_string());
    }

    if !payload.content.trim().is_empty() {
        emit_str(&mut triples, "content", &payload.content);
    }
    if !payload.user_id.trim().is_empty() {
        emit_str(&mut triples, "user_id", &payload.user_id);
    }
    if !payload.memory_type.trim().is_empty() {
        emit_str(&mut triples, "memory_type", &payload.memory_type);
    }
    if !payload.location.trim().is_empty() {
        emit_str(&mut triples, "location", &payload.location);
    }
    if !payload.location_lines.trim().is_empty() {
        emit_str(&mut triples, "location_lines", &payload.location_lines);
    }

    if let Some(meta) = payload.metadata.as_object() {
        triples.push("ns:focus ns:metadata ns:meta .".to_string());
        if let Some(domain) = meta.get("domain") {
            match domain {
                Value::String(s) => emit_str(&mut triples, "domain", s),
                Value::Array(arr) => {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            emit_str(&mut triples, "domain", s);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(arr) = meta.get("mentions").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    emit_str(&mut triples, "mentions", s);
                }
            }
        }
        if let Some(arr) = meta.get("facets").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    emit_str(&mut triples, "facets", s);
                }
            }
        }
        if let Some(n) = meta.get("feedback_score").and_then(|v| v.as_f64()) {
            emit_f64(&mut triples, "feedback_score", n);
        }
        for key in [
            "generated_by",
            "verified_by",
            "epistemic_tier",
            "trigger",
            "valid_to",
            "last_performed_at",
        ] {
            if let Some(s) = meta.get(key).and_then(|v| v.as_str()) {
                emit_str(&mut triples, key, s);
            }
        }
        if let Some(sa) = meta.get("stale_after") {
            if let Some(s) = sa.as_str() {
                emit_str(&mut triples, "stale_after", s);
            } else if let Some(i) = sa.as_i64() {
                emit_i64(&mut triples, "stale_after", i);
            } else if let Some(u) = sa.as_u64() {
                triples.push(format!("ns:focus ns:stale_after \"{}\"^^xsd:integer .", u));
            } else if let Some(n) = sa.as_f64() {
                // Preserve finite f64 rather than silently dropping it (#731).
                // Non-finite values emit no triple: the shapes admit absence
                // (`sh:minCount 0`), so omission is not a rejection path.
                if n.is_finite() {
                    emit_f64(&mut triples, "stale_after", n);
                }
            }
        }
        if let Some(nd) = meta.get("not_definition") {
            match nd {
                Value::String(s) => emit_str(&mut triples, "not_definition", s),
                Value::Bool(b) => emit_bool(&mut triples, "not_definition", *b),
                Value::Array(_) | Value::Object(_) => {
                    triples.push("ns:focus ns:not_definition ns:notdef .".to_string());
                }
                _ => {}
            }
        }
        if let Some(s) = meta.get("enforcement").and_then(|v| v.as_str()) {
            emit_str(&mut triples, "enforcement", s);
        }
        // Provenance must be real, not fabricated (#707 D-P2-1 / #731).
        // A present-but-unusable source (null/blank/wrong type/empty container)
        // is omitted so W3C SHACL minCount rejects it; the legacy has_source
        // check rejects it too. Non-empty object sources are preserved as their
        // JSON representation (real provenance) rather than a placeholder.
        // `has_source` is a function of `metadata.source` alone, so when the
        // key is absent it is always false: there is no separate structured
        // fallback to project.
        if let Some(src_val) = meta.get("source") {
            if let Some(s) = src_val.as_str().filter(|s| !s.trim().is_empty()) {
                emit_str(&mut triples, "source", s);
            } else if let Some(obj) = src_val.as_object() {
                if !obj.is_empty() {
                    let serialized = serde_json::to_string(src_val).unwrap_or_default();
                    if !serialized.is_empty() {
                        emit_str(&mut triples, "source", &serialized);
                    }
                }
                // empty object: unusable provenance, omit (fail closed).
            }
            // null/blank string/number/bool/array: unusable provenance, omit.
        }
        // missing source key: omit (fail closed). Never fabricate "structured-source".
        if let Some(i) = meta.get("performance_count").and_then(|v| v.as_i64()) {
            emit_i64(&mut triples, "performance_count", i);
        }
        if let Some(i) = meta.get("remaining_fires").and_then(|v| v.as_i64()) {
            emit_i64(&mut triples, "remaining_fires", i);
        }

        if let Some(task) = meta.get("task").and_then(|v| v.as_object()) {
            triples.push("ns:focus ns:task ns:task_node .".to_string());
            if let Some(st) = task.get("status").and_then(|v| v.as_str()) {
                triples.push(format!("ns:task_node ns:status {} .", ttl_string(st)));
            }
        }
        if let Some(ontology) = meta.get("ontology").and_then(|v| v.as_object()) {
            for key in ["format", "schema_role"] {
                if let Some(s) = ontology.get(key).and_then(|v| v.as_str()) {
                    emit_str(
                        &mut triples,
                        &format!("ontology_{key}"),
                        &s.to_ascii_lowercase(),
                    );
                }
            }
            if let Some(s) = ontology.get("ontology_iri").and_then(|v| v.as_str()) {
                emit_str(&mut triples, "ontology_iri", s);
            }
            if let Some(s) = ontology.get("version").and_then(|v| v.as_str()) {
                emit_str(&mut triples, "ontology_version", s);
            }
            for key in ["imports", "applies_to"] {
                if let Some(arr) = ontology.get(key).and_then(|v| v.as_array()) {
                    for value in arr.iter().filter_map(|v| v.as_str()) {
                        emit_str(&mut triples, &format!("ontology_{key}"), value);
                    }
                }
            }
        }
        if let Some(topo) = meta.get("topology").and_then(|v| v.as_object()) {
            triples.push("ns:focus ns:topology ns:topology_node .".to_string());
            triples.push("ns:topology_node a ns:Topology .".to_string());
            for key in [
                "component",
                "target_system",
                "channel",
                "credential_boundary",
                "reason",
            ] {
                if let Some(s) = topo
                    .get(key)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    triples.push(format!("ns:topology_node ns:{} {} .", key, ttl_string(s)));
                }
            }
        }
        if let Some(attempt) = meta.get("attempt").and_then(|v| v.as_object()) {
            triples.push("ns:focus ns:attempt ns:attempt_node .".to_string());
            triples.push("ns:attempt_node a ns:Attempt .".to_string());
            // Project the attempt's scalar fields so custom shapes can constrain
            // them instead of seeing a field-less node (#672 P3-8).
            for (k, v) in attempt {
                if !is_iri_safe_metadata_key(k) {
                    triples.push(format!(
                        "ns:attempt_node ns:projectionDropped {} .",
                        ttl_string(k)
                    ));
                    continue;
                }
                match v {
                    Value::String(s) => {
                        triples.push(format!("ns:attempt_node ns:{} {} .", k, ttl_string(s)))
                    }
                    Value::Bool(b) => triples.push(format!(
                        "ns:attempt_node ns:{} \"{}\"^^xsd:boolean .",
                        k,
                        if *b { "true" } else { "false" }
                    )),
                    Value::Number(n) => emit_node_number(&mut triples, "ns:attempt_node", k, n),
                    Value::Array(arr) => {
                        let mut dropped = false;
                        for item in arr {
                            match item.as_str() {
                                Some(s) => triples.push(format!(
                                    "ns:attempt_node ns:{} {} .",
                                    k,
                                    ttl_string(s)
                                )),
                                None => dropped = true,
                            }
                        }
                        if dropped {
                            triples.push(format!(
                                "ns:attempt_node ns:projectionDropped {} .",
                                ttl_string(k)
                            ));
                        }
                    }
                    Value::Null | Value::Object(_) => triples.push(format!(
                        "ns:attempt_node ns:projectionDropped {} .",
                        ttl_string(k)
                    )),
                }
            }
        }
        if let Some(atts) = meta.get("attachments").and_then(|v| v.as_array()) {
            for (i, a) in atts.iter().enumerate() {
                let Some(o) = a.as_object() else {
                    continue;
                };
                let node = format!("ns:att_{}", i);
                triples.push(format!("ns:focus ns:attachment {} .", node));
                triples.push(format!("{} a ns:Attachment .", node));
                for (k, pred) in [
                    ("id", "attachmentId"),
                    ("mime", "attachmentMime"),
                    ("digest", "attachmentDigest"),
                    ("uri", "attachmentUri"),
                    ("alt_text", "attachmentAltText"),
                ] {
                    if let Some(s) = o.get(k).and_then(|v| v.as_str()) {
                        triples.push(format!("{} ns:{} {} .", node, pred, ttl_string(s)));
                    }
                }
                for (k, pred) in [
                    ("size_bytes", "attachmentSizeBytes"),
                    ("width", "attachmentWidth"),
                    ("height", "attachmentHeight"),
                ] {
                    if let Some(n) = o.get(k).and_then(|v| v.as_i64()) {
                        triples.push(format!("{} ns:{} \"{}\"^^xsd:integer .", node, pred, n));
                    } else if let Some(n) = o.get(k).and_then(|v| v.as_u64()) {
                        triples.push(format!("{} ns:{} \"{}\"^^xsd:integer .", node, pred, n));
                    } else if let Some(n) = o.get(k).and_then(|v| v.as_f64()) {
                        // Non-integral numbers are contract-invalid; project as
                        // decimal so the shape rejects them instead of the value
                        // vanishing from the validation input (#672 P3-8).
                        triples.push(format!(
                            "{} ns:{} \"{}\"^^xsd:decimal .",
                            node,
                            pred,
                            format_xsd_decimal(n)
                        ));
                    } else if o.get(k).is_some() {
                        triples.push(format!("{} ns:projectionDropped {} .", node, ttl_string(k)));
                    }
                }
            }
        }

        // Custom metadata: project every remaining key whose name is a safe
        // prefixed-name local part and whose value is a scalar or a string
        // array, so operator-defined SHACL shapes can constrain fields the
        // fixed list above does not know about (e.g. ns:criticality). A key or
        // value that cannot be projected emits an explicit
        // `ns:projectionDropped "<key>"` marker so the loss is visible to
        // shapes (and tests) instead of silent (#672 P2-1). The marker is
        // visibility-only: embedded shapes do not reject it because valid
        // payloads carry structured custom metadata, while custom shapes can.
        for (key, value) in meta {
            if FIXED_METADATA_KEYS.contains(&key.as_str()) {
                continue;
            }
            let drop_marker = |triples: &mut Vec<String>| {
                triples.push(format!(
                    "ns:focus ns:projectionDropped {} .",
                    ttl_string(key)
                ));
            };
            if !is_iri_safe_metadata_key(key) {
                drop_marker(&mut triples);
                continue;
            }
            match value {
                Value::String(s) => emit_str(&mut triples, key, s),
                Value::Bool(b) => emit_bool(&mut triples, key, *b),
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        emit_i64(&mut triples, key, i);
                    } else if let Some(u) = n.as_u64() {
                        triples.push(format!("ns:focus ns:{} \"{}\"^^xsd:integer .", key, u));
                    } else if let Some(f) = n.as_f64() {
                        emit_f64(&mut triples, key, f);
                    } else {
                        drop_marker(&mut triples);
                    }
                }
                Value::Array(arr) => {
                    let mut dropped = false;
                    for v in arr {
                        match v.as_str() {
                            Some(s) => emit_str(&mut triples, key, s),
                            None => dropped = true,
                        }
                    }
                    if dropped {
                        drop_marker(&mut triples);
                    }
                }
                Value::Null | Value::Object(_) => drop_marker(&mut triples),
            }
        }
    } else if !payload.metadata.is_null() {
        // Non-object metadata cannot be projected as `ns:metadata` (the shapes
        // require a blank node or IRI), but skipping it silently also skipped
        // W3C validation for the entire payload (#672 P2-7). Project the raw
        // JSON under a distinct predicate so shapes still see the value.
        triples.push(format!(
            "ns:focus ns:metadataRaw {} .",
            ttl_string(&payload.metadata.to_string())
        ));
    }

    triples.join("\n") + "\n"
}
pub fn validate_memory(payload: &MemoryPayload) -> Vec<ShaclViolation> {
    // Embedded .ttl SHACL schemas must parse cleanly. A decode error here
    // means the shipped schemas drifted — surface it as a violation instead
    // of silently validating against nothing.
    let loaded = parse_embedded_shapes();
    let mut out = Vec::new();
    if loaded < embedded_ttl_shapes().len() {
        out.push(ShaclViolation {
            field: "shacl.embedded_shapes".to_string(),
            why: format!(
                "only {}/{} embedded SHACL shapes parsed cleanly",
                loaded,
                embedded_ttl_shapes().len()
            ),
        });
    }

    if payload.content.trim().is_empty() && !is_structural(payload.memory_type.as_str()) {
        out.push(ShaclViolation {
            field: "content".to_string(),
            why: "content must be non-empty".to_string(),
        });
    }
    if payload.user_id.trim().is_empty() {
        out.push(ShaclViolation {
            field: "user_id".to_string(),
            why: "user_id must be non-empty".to_string(),
        });
    }
    if payload.memory_type.trim().is_empty() {
        out.push(ShaclViolation {
            field: "memory_type".to_string(),
            why: "memory_type must be non-empty".to_string(),
        });
    }
    if !payload.metadata.is_null() && !payload.metadata.is_object() {
        out.push(ShaclViolation {
            field: "metadata".to_string(),
            why: "metadata must be an object or null".to_string(),
        });
    }
    if payload.location_lines.trim().is_empty() && !payload.location.trim().is_empty() {
        tracing::debug!(
            "location '{}' present without location_lines; location implies lines",
            payload.location
        );
    }

    match &payload.metadata {
        Value::Null => {}
        Value::Object(_) => {}
        _ => {
            out.push(ShaclViolation {
                field: "metadata".to_string(),
                why: "metadata must be an object or null".to_string(),
            });
            // Non-object metadata still reaches the embedded W3C pass below:
            // it is projected as `ns:metadataRaw`, and returning here would
            // make that projection unreachable (#672 review PRRT_kwDOSGVZFM7CmU0l).
        }
    }

    if let Some(domain) = payload.metadata.get("domain") {
        match domain {
            Value::String(_) => {}
            Value::Array(arr) => {
                if !arr.iter().all(|v| v.is_string()) {
                    out.push(ShaclViolation {
                        field: "metadata.domain".to_string(),
                        why: "domain array must contain only strings".to_string(),
                    });
                }
            }
            _ => {
                out.push(ShaclViolation {
                    field: "metadata.domain".to_string(),
                    why: "domain must be a string or array of strings".to_string(),
                });
            }
        }
    }

    if let Some(mentions) = payload.metadata.get("mentions") {
        match mentions {
            Value::Array(arr) => {
                if !arr.iter().all(|v| v.is_string()) {
                    out.push(ShaclViolation {
                        field: "metadata.mentions".to_string(),
                        why: "mentions must be an array of strings".to_string(),
                    });
                }
            }
            _ => {
                out.push(ShaclViolation {
                    field: "metadata.mentions".to_string(),
                    why: "mentions must be an array of strings".to_string(),
                });
            }
        }
    }

    if let Some(facets) = payload.metadata.get("facets") {
        match facets {
            Value::Array(arr) => {
                if !arr.iter().all(|v| v.is_string()) {
                    out.push(ShaclViolation {
                        field: "metadata.facets".to_string(),
                        why: "facets must be an array of strings".to_string(),
                    });
                }
            }
            _ => {
                out.push(ShaclViolation {
                    field: "metadata.facets".to_string(),
                    why: "facets must be an array of strings".to_string(),
                });
            }
        }
    }

    if let Some(score) = payload.metadata.get("feedback_score") {
        if let Some(n) = score.as_f64() {
            if n < -1.0 || n > 1.0 {
                out.push(ShaclViolation {
                    field: "metadata.feedback_score".to_string(),
                    why: "feedback_score must be in [-1, 1]".to_string(),
                });
            }
        } else {
            out.push(ShaclViolation {
                field: "metadata.feedback_score".to_string(),
                why: "feedback_score must be a number".to_string(),
            });
        }
    }

    if let Some(topology) = payload.metadata.get("topology") {
        match topology {
            Value::Object(fields) => {
                for key in TOPOLOGY_KEYS {
                    match fields.get(key) {
                        None => {
                            out.push(ShaclViolation {
                                field: format!("metadata.topology.{}", key),
                                why: "required key missing".to_string(),
                            });
                        }
                        Some(Value::String(_)) => {}
                        Some(_) => {
                            out.push(ShaclViolation {
                                field: format!("metadata.topology.{}", key),
                                why: "must be a string".to_string(),
                            });
                        }
                    }
                }
            }
            _ => {
                out.push(ShaclViolation {
                    field: "metadata.topology".to_string(),
                    why: "must be an object".to_string(),
                });
            }
        }
    }

    if let Some(attempt) = payload.metadata.get("attempt") {
        if !attempt.is_object() {
            out.push(ShaclViolation {
                field: "metadata.attempt".to_string(),
                why: "must be an object".to_string(),
            });
        }
    }

    // Required fields per memory_type (F18).
    match payload.memory_type.as_str() {
        "rule" => {
            // A rule carries provenance only if `has_source` reports true: a
            // non-empty string OR a non-empty object. Blank/whitespace string,
            // empty object {}, and other scalar types read as unsourced, so we
            // delegate to crate::traits::has_source rather than re-implementing
            // the rule — the task gate and search ranker already share this
            // predicate, so any future drift between them begins here.
            //
            // W3C rule.ttl also enforces source minCount (and owns the
            // "required" message for projected-missing sources); this legacy
            // check remains to catch non-blank/unsourced values the projection
            // intentionally omits. validate_memory_w3c_catches_shape_violation_missing_rule_source
            // proves the W3C path fires.
            let sourced = crate::traits::has_source(&payload.metadata);
            if !sourced {
                out.push(ShaclViolation {
                    field: "metadata.source".to_string(),
                    why: if payload.metadata.get("source").is_none() {
                        "source is required for a rule".to_string()
                    } else {
                        "source must be non-blank for a rule".to_string()
                    },
                });
            }
            if let Some(enf) = payload.metadata.get("enforcement") {
                match enf.as_str() {
                    Some("ENFORCED") | Some("PARTIAL") | Some("NOT_ENFORCED") => {}
                    _ => {
                        out.push(ShaclViolation {
                            field: "metadata.enforcement".to_string(),
                            why: "enforcement must be ENFORCED, PARTIAL, or NOT_ENFORCED"
                                .to_string(),
                        });
                    }
                }
            }
        }
        "procedure" => {
            if let Some(trigger) = payload.metadata.get("trigger") {
                if let Some(s) = trigger.as_str() {
                    let valid = s == "session-start"
                        || s == "before-edit"
                        || s == "after-mutation"
                        || s.starts_with("every-n-sessions:")
                        || s.starts_with("every-n-days:");
                    if !valid {
                        out.push(ShaclViolation {
                            field: "metadata.trigger".to_string(),
                            why: "trigger must be a valid enum or every-n-sessions:N / every-n-days:N".to_string(),
                        });
                    }
                } else {
                    out.push(ShaclViolation {
                        field: "metadata.trigger".to_string(),
                        why: "trigger must be a string".to_string(),
                    });
                }
            } else {
                out.push(ShaclViolation {
                    field: "metadata.trigger".to_string(),
                    why: "trigger is required for a procedure".to_string(),
                });
            }
            if let Some(pc) = payload.metadata.get("performance_count") {
                if !pc.is_i64() && !pc.is_u64() {
                    out.push(ShaclViolation {
                        field: "metadata.performance_count".to_string(),
                        why: "performance_count must be an integer".to_string(),
                    });
                }
            }
        }
        "task" => {
            if let Some(task) = payload.metadata.get("task") {
                if !task.is_object() {
                    out.push(ShaclViolation {
                        field: "metadata.task".to_string(),
                        why: "task must be an object".to_string(),
                    });
                } else if let Some(status) = task.get("status") {
                    let ok = status
                        .as_str()
                        .map(|s| matches!(s, "open" | "in_progress" | "blocked" | "done"))
                        .unwrap_or(false);
                    if !ok {
                        out.push(ShaclViolation {
                            field: "metadata.task.status".to_string(),
                            why: "status must be open/in_progress/blocked/done".to_string(),
                        });
                    }
                }
            } else {
                out.push(ShaclViolation {
                    field: "metadata.task".to_string(),
                    why: "task object is required for a task memory".to_string(),
                });
            }
        }
        "digital_twin" => {
            let dt = payload
                .metadata
                .get("digital_twin")
                .or_else(|| payload.metadata.get("twin"));
            if let Some(dt) = dt {
                if let Some(obj) = dt.as_object() {
                    if obj
                        .get("twin_id")
                        .or_else(|| obj.get("id"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().is_empty())
                        .unwrap_or(true)
                    {
                        out.push(ShaclViolation {
                            field: "metadata.digital_twin.twin_id".to_string(),
                            why: "twin_id is required and must be a non-empty string".to_string(),
                        });
                    }
                    let observed_at = obj
                        .get("observed_at")
                        .or_else(|| payload.metadata.get("valid_from"));
                    if observed_at
                        .and_then(|v| v.as_i64())
                        .map(|ts| ts <= 0)
                        .unwrap_or(true)
                    {
                        out.push(ShaclViolation {
                            field: "metadata.digital_twin.observed_at".to_string(),
                            why: "observed_at is required and must be a positive integer"
                                .to_string(),
                        });
                    }
                    let properties = obj.get("properties").or_else(|| obj.get("variables"));
                    if !properties.map(|v| v.is_object()).unwrap_or(false) {
                        out.push(ShaclViolation {
                            field: "metadata.digital_twin.properties".to_string(),
                            why: "properties is required and must be an object".to_string(),
                        });
                    }
                } else {
                    out.push(ShaclViolation {
                        field: "metadata.digital_twin".to_string(),
                        why: "digital_twin must be an object".to_string(),
                    });
                }
            } else {
                out.push(ShaclViolation {
                    field: "metadata.digital_twin".to_string(),
                    why: "digital_twin object is required for a digital_twin memory".to_string(),
                });
            }
        }
        "action_type" => match crate::rdf::action::ActionTypeDefinition::from_payload(payload) {
            Ok(def) => out.extend(def.validate_definition()),
            Err(why) => out.push(ShaclViolation {
                field: "metadata.action_type".to_string(),
                why,
            }),
        },
        "action_receipt" => match crate::rdf::action::ActionReceiptPayload::from_payload(payload) {
            Ok(receipt) => out.extend(receipt.validate_receipt(payload)),
            Err(why) => out.push(ShaclViolation {
                field: "metadata.action_receipt".to_string(),
                why,
            }),
        },
        "thesis" => match payload.metadata.get("thesis") {
            Some(Value::Object(t)) => {
                let primary_domain = t
                    .get("primary_domain")
                    .or_else(|| t.get("domain_summary"))
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !primary_domain {
                    out.push(ShaclViolation {
                        field: "metadata.thesis.primary_domain".to_string(),
                        why: "primary_domain is required and must be a non-empty string"
                            .to_string(),
                    });
                }
                let mission = t
                    .get("mission")
                    .or_else(|| t.get("project_purpose"))
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !mission {
                    out.push(ShaclViolation {
                        field: "metadata.thesis.mission".to_string(),
                        why: "mission is required and must be a non-empty string".to_string(),
                    });
                }
                let direction = t
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .or_else(|| {
                        t.get("architectural_tenets")
                            .and_then(|v| v.as_array())
                            .map(|a| !a.is_empty())
                    })
                    .unwrap_or(false);
                if !direction {
                    out.push(ShaclViolation {
                        field: "metadata.thesis.direction".to_string(),
                        why: "direction is required and must be a non-empty string".to_string(),
                    });
                }
                let core_pillars = t
                    .get("core_pillars")
                    .or_else(|| t.get("canonical_concepts"))
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        !a.is_empty()
                            && a.iter().all(|v| {
                                v.as_str()
                                    .and_then(crate::domain::normalize_domain_slug)
                                    .is_some()
                            })
                    })
                    .unwrap_or(false);
                if !core_pillars {
                    out.push(ShaclViolation {
                        field: "metadata.thesis.core_pillars".to_string(),
                        why: "core_pillars is required and must be a non-empty array of valid domain slugs".to_string(),
                    });
                }
            }
            _ => out.push(ShaclViolation {
                field: "metadata.thesis".to_string(),
                why: "thesis object is required for a thesis memory".to_string(),
            }),
        },
        "concept" => match payload.metadata.get("concept") {
            Some(Value::Object(c)) => {
                let valid_slug = c
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .and_then(crate::domain::normalize_domain_slug)
                    .is_some();
                if !valid_slug {
                    out.push(ShaclViolation {
                        field: "metadata.concept.slug".to_string(),
                        why: "slug is required and must be a valid lowercase-kebab slug"
                            .to_string(),
                    });
                }
                let valid_label = c
                    .get("pref_label")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !valid_label {
                    out.push(ShaclViolation {
                        field: "metadata.concept.pref_label".to_string(),
                        why: "pref_label is required and must be a non-empty string".to_string(),
                    });
                }
                let valid_def = c
                    .get("definition")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !valid_def {
                    out.push(ShaclViolation {
                        field: "metadata.concept.definition".to_string(),
                        why: "definition is required and must be a non-empty string".to_string(),
                    });
                }
                if let Some(rs) = c.get("realization_status").and_then(|v| v.as_str()) {
                    if !matches!(
                        rs,
                        "unknown" | "unimplemented" | "partial" | "implemented" | "external_only"
                    ) {
                        out.push(ShaclViolation {
                            field: "metadata.concept.realization_status".to_string(),
                            why: "realization_status must be unknown, unimplemented, partial, implemented, or external_only".to_string(),
                        });
                    }
                }
            }
            _ => out.push(ShaclViolation {
                field: "metadata.concept".to_string(),
                why: "concept object is required for a concept memory".to_string(),
            }),
        },
        "ontology" => {
            if let Err(err) =
                crate::store::ontology_catalog::OntologyMetadata::from_metadata(&payload.metadata)
            {
                out.push(ShaclViolation {
                    field: "metadata.ontology".to_string(),
                    why: err.to_string(),
                });
            }
        }
        _ => {}
    }

    if let Some(vt) = payload.metadata.get("visible_to") {
        for err in crate::rebac::validate_visible_to(vt) {
            out.push(ShaclViolation {
                field: "metadata.visible_to".to_string(),
                why: err,
            });
        }
    }

    if payload.metadata.get("attachments").is_some() {
        let cfg = crate::multimodal::MultimodalConfig::default();
        for w in crate::multimodal::validate_metadata_attachments(&payload.metadata, &cfg, None) {
            if w.is_strict_failure(cfg.require_dimensions) {
                out.push(ShaclViolation {
                    field: "metadata.attachments".to_string(),
                    why: w.to_string(),
                });
            }
        }
    }

    // Capability C: epistemic tier provenance validation (fail-closed).
    // Every invariant break surfaces as a violation the caller must act on;
    // absent metadata carries no tier => verified by backward-compatible
    // unverified semantics, so no warning here either.
    for w in validate_epistemic_metadata(&payload.metadata, payload.agent_name.as_deref()) {
        out.push(ShaclViolation {
            field: w.field,
            why: w.message,
        });
    }

    // W3C SHACL (embedded shapes) over projected Turtle. Fail closed on runtime error.
    // The embedded shapes are compiled once per process, the data once per call.
    // Runs for every metadata value: non-object metadata is projected as
    // `ns:metadataRaw`, so a bare string/array cannot skip validation (#672 P2-7).
    {
        let data_ttl = project_memory_payload_to_turtle(payload);
        for (name, checked) in validate_against_embedded_shapes(&data_ttl) {
            match checked {
                Ok(violations) => merge_w3c_violations(&mut out, violations),
                Err(e) => {
                    out.push(ShaclViolation {
                        field: "shacl.runtime".to_string(),
                        why: format!("W3C SHACL validation failed for {name}: {e}"),
                    });
                }
            }
        }
    }

    out
}

const ARTIFACT_TYPES: [&str; 6] = [
    "file",
    "directory",
    "markdown",
    "symbol",
    "code_ast",
    "doc_section",
];
const CONTAINER_TYPES: [&str; 3] = ["directory", "file", "markdown"];
const CONTAINED_TYPES: [&str; 6] = [
    "directory",
    "file",
    "markdown",
    "symbol",
    "code_ast",
    "doc_section",
];

fn is_structural(t: &str) -> bool {
    ARTIFACT_TYPES.contains(&t)
        || t == "freshness_flag"
        || t == "guard_event"
        || t == "community_summary"
        || t == "digital_twin"
        || t == "digital_twin_schema"
        || t == "action_type"
        || t == "action_receipt"
}

pub fn endpoint_role_allowed(rel_type: &str, source_type: &str, target_type: &str) -> bool {
    match rel_type {
        "GOVERNS" => source_type == "rule" || source_type == "fact",
        "CONTAINS" => {
            (CONTAINED_TYPES.contains(&source_type) && CONTAINER_TYPES.contains(&target_type))
                || (source_type == "task" && target_type == "task")
        }
        "EXTRACTED_FROM" => !is_structural(source_type) && target_type == "task",
        _ => true,
    }
}

/// Enforce shapes at a boundary: returns Err if any violations.
pub fn enforce(
    payload: &crate::traits::MemoryPayload,
) -> std::result::Result<(), Vec<ShaclViolation>> {
    let v = validate_memory(payload);
    if v.is_empty() {
        Ok(())
    } else {
        Err(v)
    }
}

/// Infer a minimal shape report from a payload (field presence).
pub fn infer_shape(payload: &crate::traits::MemoryPayload) -> Vec<String> {
    let mut fields = vec![
        "content".to_string(),
        "user_id".to_string(),
        "memory_type".to_string(),
    ];
    if let Some(obj) = payload.metadata.as_object() {
        for k in obj.keys() {
            fields.push(format!("metadata.{}", k));
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_embedded_shapes_returns_count() {
        assert!(
            parse_embedded_shapes() > 0,
            "embedded SHACL .ttl shapes must parse"
        );
    }

    #[test]
    fn ontobug_validation_accepts_turtle_without_prefix_directives() {
        let shapes = r#"
            @prefix sh: <http://www.w3.org/ns/shacl#> .
            @prefix ex: <http://example.com/> .
            @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
            ex:PersonShape a sh:NodeShape ;
                sh:targetClass ex:Person ;
                sh:property [
                    sh:path ex:name ;
                    sh:minCount 1 ;
                    sh:datatype xsd:string
                ] .
        "#;
        let data = r#"
            <http://example.com/alice> a <http://example.com/Person> ;
                <http://example.com/name> "Alice" .
        "#;

        let violations = validate_rdf_with_ontobug(data, shapes)
            .expect("prefix-less Turtle must be parsed as Turtle, not N-Triples");
        assert!(
            violations.is_empty(),
            "unexpected violations: {violations:?}"
        );
    }

    #[test]
    fn endpoint_contains_task_task_and_rejects_invalid() {
        assert!(
            endpoint_role_allowed("CONTAINS", "task", "task"),
            "task contains task should be valid"
        );
        assert!(
            !endpoint_role_allowed("CONTAINS", "rule", "fact"),
            "rule contains fact should be invalid"
        );
    }

    #[test]
    fn rule_source_nonempty_object_is_sourced() {
        let payload = MemoryPayload {
            content: "x".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: serde_json::json!({ "source": { "kind": "release-run", "ref": "v1.16.0" } }),
        };
        let v = validate_memory(&payload);
        assert!(
            v.iter().all(|vi| vi.field != "metadata.source"),
            "object source must be sourced: {:?}",
            v
        );
    }

    #[test]
    fn rule_source_empty_object_is_blank() {
        let payload = MemoryPayload {
            content: "x".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: serde_json::json!({ "source": {} }),
        };
        let v = validate_memory(&payload);
        assert!(
            v.iter()
                .any(|vi| vi.field == "metadata.source" && vi.why.contains("must be non-blank")),
            "empty object source is blank: {:?}",
            v
        );
    }

    #[test]
    fn rule_source_whitespace_string_is_blank() {
        let payload = MemoryPayload {
            content: "x".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: serde_json::json!({ "source": "   " }),
        };
        let v = validate_memory(&payload);
        assert!(
            v.iter()
                .any(|vi| vi.field == "metadata.source" && vi.why.contains("must be non-blank")),
            "whitespace string is blank: {:?}",
            v
        );
    }

    #[test]
    fn rule_source_nonempty_string_is_sourced() {
        let payload = MemoryPayload {
            content: "x".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: serde_json::json!({ "source": "owner 2026-10-08" }),
        };
        let v = validate_memory(&payload);
        assert!(
            v.iter().all(|vi| vi.field != "metadata.source"),
            "string source must be sourced: {:?}",
            v
        );
    }

    #[test]
    fn rule_source_missing_is_required() {
        let payload = MemoryPayload {
            content: "x".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: serde_json::json!({}),
        };
        let v = validate_memory(&payload);
        assert!(
            v.iter()
                .any(|vi| vi.field == "metadata.source" && vi.why.contains("source is required")),
            "missing source is required: {:?}",
            v
        );
    }

    #[test]
    fn rule_source_null_is_present_but_unusable() {
        // #707 D-P2-1: null source is unusable provenance and must be rejected.
        // We must NOT fabricate a "structured-source" placeholder to satisfy W3C.
        let payload = MemoryPayload {
            content: "x".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: serde_json::json!({ "source": null }),
        };
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            !ttl.contains("structured-source"),
            "null source must not fabricate placeholder: {ttl}"
        );
        assert!(
            !ttl.contains("ns:source"),
            "null source must be omitted: {ttl}"
        );
        let v = validate_memory(&payload);
        // Legacy provenance keeps the supply-vs-fix distinction: a present but
        // unusable source says "must be non-blank".
        assert!(
            v.iter().any(|vi| vi.field == "metadata.source"
                && vi.why == "source must be non-blank for a rule"),
            "the legacy non-blank message must survive: {:?}",
            v
        );
        // The W3C minCount message also fires because the unusable value is
        // omitted from the projection; it does not replace the legacy message.
        assert!(
            v.iter().any(|vi| vi.field == "metadata.source"
                && vi.why.contains("source is required for a rule")),
            "the W3C required message is expected for an omitted source: {:?}",
            v
        );
    }

    #[test]
    fn validate_memory_file_empty_content_no_content_violation() {
        let payload = MemoryPayload {
            content: "".to_string(),
            user_id: "u1".to_string(),
            memory_type: "file".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: serde_json::Value::Object(serde_json::Map::new()),
        };
        let v = validate_memory(&payload);
        assert!(
            v.iter().all(|vi| vi.field != "content"),
            "structural file with empty content must not emit content violation: got {:?}",
            v
        );
    }

    fn ontology_payload(metadata: Value) -> MemoryPayload {
        MemoryPayload {
            content: "@prefix ex: <https://example.org/> .\nex:a ex:b ex:c .".to_string(),
            user_id: "u1".to_string(),
            memory_type: "ontology".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata,
        }
    }

    #[test]
    fn ontology_memory_projects_type_and_metadata_contract() {
        let payload = ontology_payload(json!({"ontology": {
            "format": "TTL",
            "schema_role": "shacl",
            "ontology_iri": "https://example.org/o",
            "version": "1.2",
            "imports": ["urn:a"],
            "applies_to": ["urn:g"]
        }}));
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(ttl.contains("ns:focus a ns:Ontology"), "{ttl}");
        assert!(ttl.contains("ns:ontology_format \"ttl\""), "{ttl}");
        assert!(ttl.contains("ns:ontology_schema_role \"shacl\""), "{ttl}");
        assert!(
            ttl.contains("ns:ontology_iri \"https://example.org/o\""),
            "{ttl}"
        );
        assert!(ttl.contains("ns:ontology_version \"1.2\""), "{ttl}");
        assert!(ttl.contains("ns:ontology_imports \"urn:a\""), "{ttl}");
        assert!(ttl.contains("ns:ontology_applies_to \"urn:g\""), "{ttl}");

        let v = validate_memory(&payload);
        assert!(
            v.iter().all(|vi| vi.field != "metadata.ontology"),
            "valid ontology metadata must not violate: {v:?}"
        );
        assert!(!is_structural("ontology"), "ontology is semantic content");
    }

    #[test]
    fn ontology_memory_rejects_invalid_known_metadata_fields() {
        let payload = ontology_payload(json!({"ontology": {"imports": "urn:a"}}));
        let v = validate_memory(&payload);
        assert_eq!(
            v,
            vec![ShaclViolation {
                field: "metadata.ontology".to_string(),
                why: "INVALID_ONTOLOGY_METADATA: metadata.ontology.imports must be an array of strings"
                    .to_string(),
            }],
            "invalid imports type must be rejected exactly once with the legacy message"
        );
    }

    fn payload_with_metadata(metadata: Value) -> MemoryPayload {
        MemoryPayload {
            content: "content".to_string(),
            user_id: "u1".to_string(),
            memory_type: "fact".to_string(),
            agent_name: Some("agent-1".to_string()),
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata,
        }
    }

    #[test]
    fn embedded_shape_inventory_is_exactly_eight() {
        assert_eq!(embedded_ttl_shapes().len(), 8);
        assert_eq!(parse_embedded_shapes(), 8);
    }

    #[test]
    fn validate_memory_malformed_stale_after_is_a_violation() {
        let bad = validate_memory(&payload_with_metadata(json!({"stale_after": "not-a-date"})));
        assert!(
            bad.iter().any(|v| v.field == "stale_after"),
            "malformed stale_after must surface on validate_memory: {bad:?}"
        );
        let good = validate_memory(&payload_with_metadata(json!({
            "stale_after": "2026-01-01T00:00:00Z"
        })));
        assert!(good.iter().all(|v| v.field != "stale_after"));
    }

    #[test]
    fn validate_memory_unknown_tier_is_a_violation() {
        let v = validate_memory(&payload_with_metadata(json!({
            "epistemic_tier": "not-a-tier",
            "verified_by": "v"
        })));
        assert!(v.iter().any(|x| x.field == "epistemic_tier"), "{v:?}");
    }

    #[test]
    fn validate_memory_nested_self_verification_is_a_violation() {
        let v = validate_memory(&payload_with_metadata(json!({
            "generated_by": "agent-1",
            "provenance": {"verified_by": "agent-1", "epistemic_tier": "unverified_agent"}
        })));
        assert!(
            v.iter()
                .any(|x| x.field == "verified_by" && x.why.contains("self-verification")),
            "{v:?}"
        );
    }

    #[test]
    fn validate_memory_odd_provenance_shapes_never_panic() {
        let shapes = [
            json!(null),
            json!({"source": null, "provenance": null}),
            json!({"not_definition": []}),
            json!({"not_definition": [1, null, {}]}),
            json!({"epistemic_tier": 123}),
            json!({"stale_after": [1, 2]}),
            json!({"provenance": {"verified_by": null, "generated_by": []}}),
        ];
        for metadata in shapes {
            let _ = validate_memory(&payload_with_metadata(metadata));
        }
    }

    #[test]
    fn project_memory_payload_to_turtle_emits_required_core_fields() {
        let payload = MemoryPayload {
            content: "c".to_string(),
            user_id: "u".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "src/lib.rs".to_string(),
            location_lines: "1-2".to_string(),
            metadata: json!({
                "domain": ["architecture"],
                "mentions": ["src/lib.rs"],
                "facets": ["design"],
                "feedback_score": 0.5,
                "topology": {
                    "component": "daemon",
                    "target_system": "ladybug",
                    "channel": "unix",
                    "credential_boundary": "local",
                    "reason": "test"
                }
            }),
        };
        let ttl = project_memory_payload_to_turtle(&payload);
        for needle in [
            "@prefix ns:",
            "ns:focus a ns:Memory",
            "ns:content",
            "ns:user_id",
            "ns:memory_type",
            "ns:location",
            "ns:location_lines",
            "ns:metadata",
            "ns:topology",
            "ns:component",
            "ns:target_system",
            "ns:channel",
            "ns:credential_boundary",
            "ns:reason",
        ] {
            assert!(ttl.contains(needle), "projection missing {needle}: {ttl}");
        }
    }

    #[test]
    fn custom_shacl_shape_validates_extra_metadata_field_like_criticality() {
        let shapes = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ns: <https://neurostrata.org/vocab#> .
ns:CriticalityShape a sh:NodeShape ;
    sh:targetClass ns:Memory ;
    sh:property [
        sh:path ns:criticality ;
        sh:in ( "low" "medium" "high" )
    ] .
"#;
        let good = payload_with_metadata(json!({
            "criticality": "high",
            "retry_budget": 3,
            "escalate": true,
            "custom_tags": ["a", "b"],
            "not a key": "ignored",
        }));
        let ttl = project_memory_payload_to_turtle(&good);
        for needle in [
            "ns:criticality \"high\"",
            "ns:retry_budget \"3\"^^xsd:integer",
            "ns:escalate \"true\"^^xsd:boolean",
            "ns:custom_tags \"a\"",
            "ns:custom_tags \"b\"",
        ] {
            assert!(ttl.contains(needle), "projection missing {needle}: {ttl}");
        }
        assert!(
            !ttl.contains("ns:not a key"),
            "unsafe metadata key must not be projected as a predicate: {ttl}"
        );
        assert!(
            ttl.contains("ns:projectionDropped \"not a key\""),
            "unsafe metadata key must emit a drop marker: {ttl}"
        );
        let violations =
            validate_rdf_with_ontobug(&ttl, shapes).expect("custom shape must parse and validate");
        assert!(
            violations.is_empty(),
            "valid criticality rejected: {violations:?}"
        );

        let bad = payload_with_metadata(json!({"criticality": "urgent"}));
        let ttl = project_memory_payload_to_turtle(&bad);
        let violations =
            validate_rdf_with_ontobug(&ttl, shapes).expect("custom shape must parse and validate");
        assert!(
            !violations.is_empty(),
            "custom shape must reject an out-of-enum criticality: {ttl}"
        );
    }

    #[test]
    fn project_memory_payload_to_turtle_emits_rule_and_fact_types() {
        let rule = MemoryPayload {
            content: "r".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: json!({"source": "owner"}),
        };
        let ttl = project_memory_payload_to_turtle(&rule);
        assert!(ttl.contains("ns:focus a ns:Rule"), "{ttl}");
        assert!(ttl.contains("ns:source"), "{ttl}");
        let fact = MemoryPayload {
            memory_type: "fact".to_string(),
            ..rule
        };
        let ttl = project_memory_payload_to_turtle(&fact);
        assert!(ttl.contains("ns:focus a ns:Fact"), "{ttl}");
    }

    #[test]
    fn projection_does_not_fabricate_source_placeholder_for_unusable_source() {
        // #707 D-P2-1: present-but-unusable provenance must not be projected as
        // the fabricated "structured-source" placeholder; W3C SHACL must reject.
        let base = MemoryPayload {
            content: "r".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: json!({"source": "   "}),
        };
        // Every unusable shape: blank string, null, number, bool, array, empty
        // object. Omission by fall-through must be pinned for each.
        for unusable in [
            json!("   "),
            json!(null),
            json!(42),
            json!(true),
            json!(["a"]),
            json!({}),
        ] {
            let payload = MemoryPayload {
                metadata: json!({ "source": unusable }),
                ..base.clone()
            };
            let ttl = project_memory_payload_to_turtle(&payload);
            assert!(
                !ttl.contains("structured-source"),
                "fabricated placeholder must not be emitted for {unusable}: {ttl}"
            );
            assert!(
                !ttl.contains("ns:source"),
                "unusable source {unusable} must be omitted: {ttl}"
            );
            let v = validate_memory(&payload);
            // Both rejection paths must survive per shape: the legacy
            // supply-vs-fix message and the W3C minCount message.
            assert!(
                v.iter().any(|x| x.field == "metadata.source"
                    && x.why == "source must be non-blank for a rule"),
                "unusable source {unusable} must keep the legacy rejection: {v:?}"
            );
            assert!(
                v.iter().any(|x| x.field == "metadata.source"
                    && x.why.contains("source is required for a rule")),
                "unusable source {unusable} must keep the W3C rejection: {v:?}"
            );
        }

        let missing = MemoryPayload {
            metadata: json!({"enforcement": "ENFORCED"}),
            ..base
        };
        let ttl_missing = project_memory_payload_to_turtle(&missing);
        assert!(
            !ttl_missing.contains("structured-source"),
            "missing source must not fabricate placeholder: {ttl_missing}"
        );
        // `has_source` reads only `metadata.source`, so the removed fallback
        // branch was unreachable when the key is absent.
        assert!(
            !ttl_missing.contains("ns:source"),
            "missing source must not project ns:source: {ttl_missing}"
        );
        let v_missing = validate_memory(&missing);
        assert!(
            v_missing.iter().any(|x| x.field == "metadata.source"),
            "missing source must be rejected: {v_missing:?}"
        );
    }

    #[test]
    fn projection_preserves_object_source_as_serialized_json() {
        // #707 D-P2-1: a non-empty object source is real provenance and must be
        // projected as its actual JSON, not a constant placeholder.
        let source = json!({"kind": "owner", "release-run": "r1"});
        let payload = MemoryPayload {
            content: "r".to_string(),
            user_id: "u".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: json!({"source": source}),
        };
        let expected = serde_json::to_string(&source).expect("source serializes");
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains(&ttl_string(&expected)),
            "object source must project its serialized JSON {expected}: {ttl}"
        );
        assert!(
            !ttl.contains("structured-source"),
            "object source must not collapse to a placeholder: {ttl}"
        );
        let v = validate_memory(&payload);
        assert!(
            !v.iter().any(|x| x.field == "metadata.source"),
            "non-empty object source must be accepted: {v:?}"
        );
    }

    #[test]
    fn projection_preserves_finite_stale_after_f64() {
        // #731: f64 stale_after must not be silently dropped.
        let payload = MemoryPayload {
            content: "f".to_string(),
            user_id: "u".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: json!({"stale_after": 1.5}),
        };
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("ns:stale_after \"1.5\"^^xsd:decimal"),
            "finite f64 stale_after must be projected as xsd:decimal: {ttl}"
        );

        // JSON cannot carry NaN/Inf (serde_json turns them into null), so the
        // non-finite guard is only exercised by calling the emitter directly.
        let mut emitted = Vec::new();
        emit_f64(&mut emitted, "stale_after", f64::NAN);
        emit_f64(&mut emitted, "stale_after", f64::INFINITY);
        emit_f64(&mut emitted, "stale_after", f64::NEG_INFINITY);
        assert!(
            emitted.is_empty(),
            "non-finite f64 must emit no triple: {emitted:?}"
        );

        // A JSON null is a separate omission path: no triple either.
        let null_payload = MemoryPayload {
            metadata: json!({"stale_after": null}),
            ..payload
        };
        let ttl_null = project_memory_payload_to_turtle(&null_payload);
        assert!(
            !ttl_null.contains("ns:stale_after"),
            "null stale_after must be omitted: {ttl_null}"
        );
    }

    #[test]
    fn xsd_decimal_formatter_handles_exponent_growth_and_round_trips_extremes() {
        assert_eq!(expand_scientific_decimal("1.5e3"), "1500");
        assert_eq!(
            expand_scientific_decimal("5e-324"),
            format!("0.{}5", "0".repeat(323))
        );
        assert_eq!(expand_scientific_decimal("-2.5e-2"), "-0.025");

        for value in [f64::MAX, f64::MIN_POSITIVE, 5e-324, 1e30, 1e-30, 0.1] {
            let mut emitted = Vec::new();
            emit_f64(&mut emitted, "stale_after", value);
            assert_eq!(emitted.len(), 1);
            let literal = emitted[0].split('"').nth(1).expect("quoted literal");
            assert!(
                !literal.contains(['e', 'E']),
                "xsd:decimal must not contain exponent syntax: {literal}"
            );
            let parsed: f64 = literal.parse().expect("plain decimal must parse");
            assert_eq!(
                parsed.to_bits(),
                value.to_bits(),
                "decimal {literal} must round-trip {value:e}"
            );
        }

        // A JSON number outside i64/u64 also reaches emit_f64 via generic metadata.
        let payload = payload_with_metadata(json!({"retry.budget": 1e308}));
        let ttl = project_memory_payload_to_turtle(&payload);
        let literal = ttl
            .split("ns:retry.budget \"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("retry.budget decimal literal");
        assert!(!literal.contains(['e', 'E']), "{literal}");
        let parsed: f64 = literal.parse().expect("plain decimal must parse");
        assert_eq!(parsed.to_bits(), 1e308f64.to_bits());
    }

    #[test]
    fn finite_f64_stale_after_is_rejected_not_dropped() {
        // The honest claim: a finite f64 is projected as xsd:decimal so the
        // stale_after validator rejects it, instead of silently dropping it.
        // The rejection comes from the provenance parser (integer epoch or
        // RFC3339 only), not from StaleAfterPropertyShape, which is not
        // attached to any targeted node shape in the shipped shapes graph.
        let payload = MemoryPayload {
            content: "f".to_string(),
            user_id: "u".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: json!({"stale_after": 1.5}),
        };
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("\"1.5\"^^xsd:decimal"),
            "f64 must project as xsd:decimal: {ttl}"
        );
        let v = validate_memory(&payload);
        assert!(
            v.iter().any(|x| x.field == "stale_after"
                && x.why
                    == "stale_after must be an RFC3339 timestamp or a non-negative Unix epoch"),
            "the exact provenance rejection message must fire: {v:?}"
        );
    }

    #[test]
    fn stale_after_projection_matrix_is_explicit() {
        // R4: every JSON arm that reaches the emitter is pinned: projected arms
        // emit one typed triple, fall-through arms omit it. Omission is only
        // safe for malformed values because the provenance validator still
        // rejects them.
        let payload = |value: serde_json::Value| MemoryPayload {
            content: "f".to_string(),
            user_id: "u".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "".to_string(),
            location_lines: "".to_string(),
            metadata: json!({ "stale_after": value }),
        };
        // Trailing boundary: `ns:stale_after "1767225600" .` cannot be
        // satisfied by the mis-typed `"1767225600"^^xsd:integer .`.
        const MALFORMED: &str =
            "stale_after must be an RFC3339 timestamp or a non-negative Unix epoch";
        for (value, expected, accepted) in [
            (
                json!("2026-01-01T00:00:00Z"),
                "\"2026-01-01T00:00:00Z\"",
                true,
            ),
            (json!("1767225600"), "\"1767225600\"", true),
            (json!(42), "\"42\"^^xsd:integer", true),
            (json!(-5), "\"-5\"^^xsd:integer", false),
            (json!(1.5), "\"1.5\"^^xsd:decimal", false),
            // f64 Display drops the fractional zero: 42.0 renders as "42".
            (json!(42.0), "\"42\"^^xsd:decimal", false),
            (json!("not-a-timestamp"), "\"not-a-timestamp\"", false),
            (json!(""), "\"\"", false),
            (
                json!(u64::MAX),
                "\"18446744073709551615\"^^xsd:integer",
                false,
            ),
        ] {
            let p = payload(value.clone());
            let ttl = project_memory_payload_to_turtle(&p);
            assert!(
                ttl.contains(&format!("ns:stale_after {expected} .")),
                "{value} must project as {expected} with a trailing boundary: {ttl}"
            );
            let v = validate_memory(&p);
            if accepted {
                assert!(
                    !v.iter().any(|x| x.field == "stale_after"),
                    "{value} must be accepted: {v:?}"
                );
            } else {
                assert!(
                    v.iter()
                        .any(|x| x.field == "stale_after" && x.why == MALFORMED),
                    "{value} must be rejected with the exact provenance message: {v:?}"
                );
            }
        }
        for value in [json!(null), json!(true), json!(["a"]), json!({"k": "v"})] {
            let p = payload(value.clone());
            let ttl = project_memory_payload_to_turtle(&p);
            assert!(
                !ttl.contains("ns:stale_after"),
                "{value} must be omitted from projection: {ttl}"
            );
            let v = validate_memory(&p);
            if value.is_null() {
                // Null means absent, and the shapes admit absence.
                assert!(
                    !v.iter().any(|x| x.field == "stale_after"),
                    "null stale_after is absent, not a violation: {v:?}"
                );
            } else {
                assert!(
                    v.iter().any(|x| x.field == "stale_after"
                        && x.why
                            == "stale_after must be an RFC3339 timestamp or a non-negative Unix epoch"),
                    "malformed {value} must still be rejected: {v:?}"
                );
            }
        }
    }

    /// The kept compiled shapes must answer as a fresh parse of the same
    /// files does, also when they are used again and for data no shape accepts.
    #[test]
    fn compiled_embedded_shapes_answer_as_freshly_parsed_ones_do() {
        let mut blank = payload_with_metadata(json!({}));
        blank.content = String::new();
        blank.user_id = String::new();
        let mut rule = payload_with_metadata(json!({"enforcement": "sometimes"}));
        rule.memory_type = "rule".to_string();
        let payloads = [
            payload_with_metadata(json!({"domain": "a", "mentions": ["b"]})),
            payload_with_metadata(json!({"feedback_score": 7, "stale_after": "not-a-date"})),
            payload_with_metadata(json!({"topology": {"component": 3}, "task": {"status": "x"}})),
            payload_with_metadata(json!("bare")),
            blank,
            rule,
        ];
        let mut graphs: Vec<String> = payloads
            .iter()
            .map(project_memory_payload_to_turtle)
            .collect();
        graphs.push("this is not turtle".to_string());
        let mut found = 0;
        for _ in 0..2 {
            for data in &graphs {
                let fresh: Vec<_> = embedded_ttl_shapes()
                    .iter()
                    .map(|(name, shapes)| {
                        let checked = validate_rdf_with_ontobug(data, shapes);
                        (*name, checked.map_err(|e| e.to_string()))
                    })
                    .collect();
                found += fresh
                    .iter()
                    .filter(|(_, checked)| checked.as_ref().is_ok_and(|v| !v.is_empty()))
                    .count();
                assert_eq!(validate_against_embedded_shapes(data), fresh, "{data}");
            }
        }
        assert!(found > 0, "the payloads must break some shapes");
    }

    /// The speedup itself: the shapes are compiled once, and a plain memory is
    /// checked only against the files for memories.
    #[test]
    fn a_plain_memory_is_checked_against_the_memory_shapes_only() {
        assert!(std::ptr::eq(
            compiled_embedded_shapes(),
            compiled_embedded_shapes()
        ));
        let mut fact = payload_with_metadata(json!({"domain": "a"}));
        fact.memory_type = "fact".to_string();
        let data = project_memory_payload_to_turtle(&fact);
        let data = ontobug::validate::DataGraph::from_turtle(&data).expect("data parses");
        let checked: Vec<&str> = compiled_embedded_shapes()
            .iter()
            .filter(|(_, shapes)| {
                shapes
                    .as_ref()
                    .is_ok_and(|shapes| data.may_be_targeted_by(shapes))
            })
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(checked, ["memory-shapes.v1.ttl", "fact.ttl"]);
    }

    /// Skipping shapes that target no class in the data must never change an
    /// answer: also for a class reached through a subclass, and for shapes
    /// that find their nodes another way.
    #[test]
    fn compiled_shapes_answer_the_same_when_nothing_is_targeted() {
        use ontobug::validate::{shacl_turtle, CompiledShapes, DataGraph, Mode};
        let prefixes = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             @prefix ex: <http://example.org/> .\n";
        // Named, because an unnamed property gets a new id on every parse.
        let name = "sh:property ex:P . ex:P sh:path ex:name ; sh:minCount 1 .";
        let shapes = [
            format!("{prefixes}ex:S a sh:NodeShape ; sh:targetClass ex:Person ; {name}"),
            format!("{prefixes}ex:S a sh:NodeShape ; sh:targetNode ex:a ; {name}"),
            format!("{prefixes}ex:S a sh:NodeShape ; sh:targetSubjectsOf ex:age ; {name}"),
            format!("{prefixes}ex:S a sh:PropertyShape ; sh:path ex:name ; sh:minCount 1 ."),
        ];
        let data = [
            "ex:a a ex:Person .",
            "ex:a a ex:Robot ; ex:age 3 .",
            "ex:a a ex:Student . ex:Student rdfs:subClassOf ex:Person .",
        ];
        let mut conforming = Vec::new();
        for shapes in &shapes {
            let compiled = CompiledShapes::from_turtle(shapes).expect("shapes compile");
            for data in data {
                let data = format!("{prefixes}{data}");
                let always_run = shacl_turtle(&data, shapes, &Mode::Native).expect("validates");
                let report = DataGraph::from_turtle(&data)
                    .and_then(|data| data.validate(&compiled, &Mode::Native))
                    .expect("validates");
                assert_eq!(report, always_run, "{shapes}\n{data}");
                conforming.push(report.conforms);
            }
        }
        let expected = [
            [false, true, false],
            [false, false, false],
            [true, false, true],
            [true, true, true],
        ];
        assert_eq!(conforming, expected.concat());
    }

    #[test]
    fn validate_memory_runs_w3c_shacl_and_keeps_legacy_messages() {
        let mut payload = payload_with_metadata(json!({"feedback_score": 2.0}));
        let v = validate_memory(&payload);
        assert!(
            v.iter().any(|x| x.field == "metadata.feedback_score"
                && x.why.contains("feedback_score must be in [-1, 1]")),
            "{v:?}"
        );
        payload.content = "   ".to_string();
        let v = validate_memory(&payload);
        assert!(
            v.iter()
                .any(|x| x.field == "content" && x.why.contains("content must be non-empty")),
            "{v:?}"
        );
    }

    #[test]
    fn merge_w3c_violations_keeps_distinct_reasons_same_field() {
        let mut out = vec![ShaclViolation {
            field: "metadata.source".to_string(),
            why: "source must be non-blank for a rule".to_string(),
        }];
        merge_w3c_violations(
            &mut out,
            vec![ShaclViolation {
                field: "metadata.source".to_string(),
                why: "source is required for a rule".to_string(),
            }],
        );
        assert_eq!(
            out.len(),
            2,
            "same field but different reason must both remain: {out:?}"
        );
    }

    #[test]
    fn merge_w3c_violations_pins_all_and_condition_pairs() {
        // #707 P1-3: the merge rule is AND (field AND why). Pin the full
        // truth table, one fixture per pair, not only the same-field row.
        let seed = || {
            vec![ShaclViolation {
                field: "metadata.source".to_string(),
                why: "reason A".to_string(),
            }]
        };
        let cases: [(&str, ShaclViolation, usize); 4] = [
            (
                "same field + same why dedups",
                ShaclViolation {
                    field: "metadata.source".to_string(),
                    why: "reason A".to_string(),
                },
                1,
            ),
            (
                "same field + different why both remain",
                ShaclViolation {
                    field: "metadata.source".to_string(),
                    why: "reason B".to_string(),
                },
                2,
            ),
            (
                "different field + same why both remain",
                ShaclViolation {
                    field: "metadata.enforcement".to_string(),
                    why: "reason A".to_string(),
                },
                2,
            ),
            (
                "different field + different why both remain",
                ShaclViolation {
                    field: "metadata.enforcement".to_string(),
                    why: "reason B".to_string(),
                },
                2,
            ),
        ];
        for (label, incoming, expected_len) in cases {
            let mut out = seed();
            let want = incoming.clone();
            merge_w3c_violations(&mut out, vec![incoming]);
            assert_eq!(out.len(), expected_len, "{label}: {out:?}");
            if expected_len == 2 {
                assert_eq!(out[1], want, "{label}: incoming retained: {out:?}");
            }
        }

        // Incoming raw field normalizes before comparison; a stored normalized
        // field with the same why dedups too.
        let mut out = seed();
        merge_w3c_violations(
            &mut out,
            vec![ShaclViolation {
                field: "ns:source".to_string(),
                why: "reason A".to_string(),
            }],
        );
        assert_eq!(out.len(), 1, "normalized field must dedup: {out:?}");
    }

    #[test]
    fn merge_w3c_violations_keeps_same_message_on_different_fields() {
        let mut out = vec![ShaclViolation {
            field: "metadata.domain".to_string(),
            why: "shared msg".to_string(),
        }];
        let incoming = ShaclViolation {
            field: "metadata.trigger".to_string(),
            why: "shared msg".to_string(),
        };
        merge_w3c_violations(&mut out, vec![incoming.clone()]);
        assert_eq!(
            out,
            vec![
                ShaclViolation {
                    field: "metadata.domain".to_string(),
                    why: "shared msg".to_string(),
                },
                incoming
            ],
            "same message on different fields must both survive dedup"
        );
    }

    #[test]
    fn merge_w3c_violations_normalizes_stored_and_incoming_fields() {
        let mut out = vec![ShaclViolation {
            field: "ns:source".to_string(),
            why: "reason A".to_string(),
        }];
        merge_w3c_violations(
            &mut out,
            vec![ShaclViolation {
                field: "metadata.source".to_string(),
                why: "reason A".to_string(),
            }],
        );
        assert_eq!(
            out,
            vec![ShaclViolation {
                field: "ns:source".to_string(),
                why: "reason A".to_string(),
            }],
            "stored unnormalized field must dedup against normalized incoming"
        );
    }

    /// #849 P3: a preserved local name (fragment containing '/') must survive
    /// re-normalization, so the AND dedup still recognizes the same violation
    /// when the stored copy is already normalized and the incoming one is raw.
    #[test]
    fn merge_w3c_violations_dedups_renormalized_preserved_labels() {
        let mut out = vec![ShaclViolation {
            field: "group/customThing".to_string(),
            why: "shared reason".to_string(),
        }];
        merge_w3c_violations(
            &mut out,
            vec![ShaclViolation {
                field: "<https://example.com/vocab#group/customThing>".to_string(),
                why: "shared reason".to_string(),
            }],
        );
        assert_eq!(
            out.len(),
            1,
            "re-normalized preserved label must dedup: {out:?}"
        );
        assert_eq!(out[0].field, "group/customThing");
    }

    #[test]
    fn validate_memory_w3c_catches_shape_violation_missing_rule_source() {
        // #685 F5: W3C-only catch. Legacy accepts trigger strings that merely
        // start with the recognized prefix; W3C ProcedureShape enforces \d+1
        let mut payload = payload_with_metadata(json!({
            "trigger": "every-n-sessions:not-a-number"
        }));
        payload.memory_type = "procedure".to_string();
        let v = validate_memory(&payload);
        assert!(
            !v.iter().any(|x| x.field == "metadata.trigger"
                && x.why == "trigger must be a valid enum or every-n-sessions:N / every-n-days:N"),
            "legacy prefix check must accept the malformed suffix, got {v:?}"
        );
        assert!(
            v.iter()
                .any(|x| x.field == "metadata.trigger" && x.why == "OR not satisfied"),
            "W3C ProcedureShape OR violation must be reported exactly, got {v:?}"
        );
        assert!(
            !v.iter()
                .any(|x| x.why == "trigger is required for a procedure"),
            "legacy should not report missing trigger when trigger is present, got {v:?}"
        );
    }

    #[test]
    fn ttl_string_escapes_all_c0_c1_controls_and_del() {
        let mut s = String::new();
        for b in 0u8..=0x1F {
            s.push(b as char);
        }
        s.push('\u{7F}');
        for b in 0x80u8..=0x9F {
            s.push(b as char);
        }
        let out = super::ttl_string(&s);
        // No raw control char should remain inside the quoted string; the
        // named C0 escapes (\n, \r, \t) are the only allowed representation.
        let inner = &out[1..out.len() - 1];
        for c in (0u8..=0x1F)
            .map(|b| b as char)
            .chain([char::from(0x7F)])
            .chain((0x80u8..=0x9F).map(|b| b as char))
        {
            if c == '\n' || c == '\r' || c == '\t' {
                continue;
            }
            assert!(
                !inner.contains(c),
                "raw control U+{:04X} remained: {out}",
                c as u32
            );
        }
        assert!(out.contains("\\u0000"));
        assert!(out.contains("\\u001F"));
        assert!(out.contains("\\u007F"));
        assert!(out.contains("\\u0080"));
        assert!(out.contains("\\u009F"));
    }

    /// P3-2: the test above pins absence only; a regression that escaped every
    /// control but mangled the named escapes or a non-control character would
    /// still pass it. Pin the exact output instead.
    #[test]
    fn ttl_string_emits_the_exact_escaped_form() {
        let input = "a\"b\\c\n\r\t\u{0}\u{1F}\u{7F}\u{80}\u{9F}é𝄞";
        let expected = "\"a\\\"b\\\\c\\n\\r\\t\\u0000\\u001F\\u007F\\u0080\\u009Fé𝄞\"";
        assert_eq!(super::ttl_string(input), expected);
    }

    #[test]
    fn validate_memory_w3c_catches_invalid_enforcement_enum() {
        let mut payload = payload_with_metadata(json!({"source": "owner", "enforcement": "MAYBE"}));
        payload.memory_type = "rule".to_string();
        let v = validate_memory(&payload);
        assert!(
            v.iter().any(|x| x
                .why
                .contains("enforcement must be ENFORCED, PARTIAL, or NOT_ENFORCED")),
            "{v:?}"
        );
    }

    #[test]
    fn validate_memory_valid_rule_payload_has_no_false_positive_source_error() {
        let mut payload =
            payload_with_metadata(json!({"source": "owner", "enforcement": "ENFORCED"}));
        payload.memory_type = "rule".to_string();
        let v = validate_memory(&payload);
        assert!(
            !v.iter().any(|x| x.field == "metadata.source"),
            "valid rule payload must not report a source violation: {v:?}"
        );
        assert!(
            !v.iter().any(|x| x.field == "metadata.enforcement"),
            "valid rule payload must not report an enforcement violation: {v:?}"
        );
    }

    #[test]
    fn normalize_ontobug_field_is_focus_aware_and_idempotent() {
        // Same local predicate, different focus nodes: the task status must not
        // be confused with a free custom `status` key on the memory focus.
        assert_eq!(
            normalize_ontobug_field_for_focus("ns:status", Some("ns:task_node")),
            "metadata.task.status"
        );
        assert_eq!(
            normalize_ontobug_field_for_focus("ns:status", Some("ns:focus")),
            "metadata.status"
        );
        assert_eq!(
            normalize_ontobug_field_for_focus("ns:status", None),
            "metadata.status"
        );
        assert_eq!(
            normalize_ontobug_field_for_focus(
                "<https://neurostrata.org/vocab#component>",
                Some("ns:topology_node")
            ),
            "metadata.topology.component"
        );
        // Already-normalized labels survive re-normalization unchanged.
        for label in ["metadata.task.status", "metadata.domain", "content"] {
            assert_eq!(normalize_ontobug_field(label), label);
        }
    }

    #[test]
    fn normalize_ontobug_field_returns_local_name_for_unknown_iri() {
        assert_eq!(
            normalize_ontobug_field("<https://example.com/vocab#customThing>"),
            "customThing"
        );
        assert_eq!(
            normalize_ontobug_field("https://example.com/vocab#customThing"),
            "customThing"
        );
        assert_eq!(normalize_ontobug_field("plainKey"), "plainKey");
    }

    #[test]
    fn normalize_ontobug_field_preserves_iri_local_name_with_path_or_hash() {
        for (raw, want) in [
            (
                "<https://example.com/vocab#group/customThing>",
                "group/customThing",
            ),
            (
                "https://example.com/vocab#group#customThing",
                "group#customThing",
            ),
        ] {
            let once = normalize_ontobug_field(raw);
            assert_eq!(
                once, want,
                "local name containing '/' or '#' must not be truncated"
            );
            assert_eq!(
                normalize_ontobug_field(&once),
                once,
                "normalized label {once:?} must be a fixed point"
            );
        }
    }

    /// #746 F0051: the local-name split is total on adversarial input: every
    /// branch must handle missing segments without panicking on an unwrap or
    /// a non-char-boundary slice.
    #[test]
    fn normalize_ontobug_field_never_panics_on_malformed_iri_inputs() {
        let inputs = [
            "",
            " ",
            "<",
            ">",
            "<>",
            "http://",
            "http:///",
            "http://ex.org/#",
            "http://ex.org/?",
            "http://[::1",
            "http://ex.org/%ZZ",
            "urn:",
            "a:b:c",
            "_:",
            "_:b0",
            "prefix:",
            ":local",
            "tag:example.com,2020:foo/bar",
            "https://example.com/vocab#group#Thing",
            "é/𝄞",
            "\u{0}\u{1F}\u{7F}",
            "\\\\server\\share",
        ];
        for raw in inputs {
            let plain = normalize_ontobug_field(raw);
            let _ = normalize_ontobug_field_for_focus(raw, Some(raw));
            let _ = normalize_ontobug_field_for_focus(raw, None);
            assert!(
                !plain.starts_with('<'),
                "normalized label must not keep transport brackets: {raw:?} -> {plain:?}"
            );
        }
    }

    #[test]
    fn validate_rdf_with_ontobug_attributes_task_status_to_focus_node() {
        let shapes = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ns: <https://neurostrata.org/vocab#> .
ns:StatusShape a sh:NodeShape ;
    sh:targetNode ns:task_node ;
    sh:property [ sh:path ns:status ; sh:in ( "open" ) ] .
"#;
        let data = r#"
@prefix ns: <https://neurostrata.org/vocab#> .
ns:focus a ns:Task .
ns:focus ns:task ns:task_node .
ns:task_node ns:status "bogus" .
"#;
        let violations = validate_rdf_with_ontobug(data, shapes).expect("shapes must parse");
        assert!(
            violations.iter().any(|v| v.field == "metadata.task.status"),
            "task-node status must normalize to metadata.task.status: {violations:?}"
        );
        assert!(
            !violations.iter().any(|v| v.field == "metadata.status"),
            "must not be re-attributed to the memory-level status key: {violations:?}"
        );
    }

    #[test]
    fn project_memory_payload_to_turtle_projects_dotted_operator_keys() {
        let payload = payload_with_metadata(json!({
            "retry.budget": 3,
            "trailing.dot.": "x",
        }));
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("ns:retry.budget \"3\"^^xsd:integer"),
            "dotted key must be projected: {ttl}"
        );
        assert!(
            ttl.contains("ns:projectionDropped \"trailing.dot.\""),
            "a key that cannot be a local part must be marked, not dropped silently: {ttl}"
        );
    }

    /// #672 N-C3: one custom dotted key flows through the generic projection
    /// into `emit_f64` (shortest round-trip) and through
    /// `normalize_ontobug_field_for_focus` unchanged, proving the field fixes
    /// compose on the same key rather than each covering a different one.
    #[test]
    fn generic_projection_composes_dotted_key_normalize_and_shortest_f64() {
        let payload = payload_with_metadata(json!({ "retry.budget": 0.1 }));
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("ns:retry.budget \"0.1\"^^xsd:decimal"),
            "dotted key must reach emit_f64 with the shortest round-trip form: {ttl}"
        );
        assert!(
            !ttl.contains("0.100000"),
            "fixed six-decimal truncation must not return: {ttl}"
        );
        assert_eq!(
            normalize_ontobug_field_for_focus("ns:retry.budget", None),
            "retry.budget",
            "a dotted custom predicate must keep its full local name"
        );
    }

    #[test]
    fn project_memory_payload_to_turtle_marker_metadata_keys_cannot_spoof_markers() {
        let payload = payload_with_metadata(json!({
            "projectionDropped": "spoof",
            "metadataRaw": "spoof",
            "attachment": "spoof",
            "safeKey": "ok",
        }));
        let ttl = project_memory_payload_to_turtle(&payload);
        for forbidden in ["ns:projectionDropped", "ns:metadataRaw", "ns:attachment"] {
            assert!(
                !ttl.contains(forbidden),
                "reserved metadata key must not emit {forbidden}: {ttl}"
            );
        }
        assert!(
            ttl.contains("ns:safeKey \"ok\""),
            "non-reserved key must still project: {ttl}"
        );
    }

    #[test]
    fn project_memory_payload_to_turtle_marks_unprojectable_values() {
        let payload = payload_with_metadata(json!({
            "obj": {"a": 1},
            "nil": null,
            "mixed": ["ok", 2],
        }));
        let ttl = project_memory_payload_to_turtle(&payload);
        for needle in [
            "ns:projectionDropped \"obj\"",
            "ns:projectionDropped \"nil\"",
            "ns:projectionDropped \"mixed\"",
            "ns:mixed \"ok\"",
        ] {
            assert!(ttl.contains(needle), "projection missing {needle}: {ttl}");
        }
    }

    #[test]
    fn projection_dropped_marker_is_shape_visible_but_non_enforcing() {
        let payload = payload_with_metadata(json!({
            "customObj": {"nested": true},
            "trailing.dot.": "drop",
        }));
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("ns:focus ns:projectionDropped \"customObj\" ."),
            "object-valued custom metadata must record its key: {ttl}"
        );
        assert!(
            ttl.contains("ns:focus ns:projectionDropped \"trailing.dot.\" ."),
            "unprojectable key must record its key: {ttl}"
        );

        // Documented contract: the marker is visibility-only. Structured custom
        // metadata is valid, so no embedded shape rejects projectionDropped.
        let embedded = validate_memory(&payload);
        assert!(
            !embedded
                .iter()
                .any(|v| v.field.contains("projectionDropped")),
            "embedded shapes must not reject the diagnostic marker: {embedded:?}"
        );

        // A custom shape can inspect the marker in the projected graph.
        let shapes = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ns: <https://neurostrata.org/vocab#> .
ns:DroppedShape a sh:NodeShape ;
    sh:targetClass ns:Memory ;
    sh:property [
        sh:path ns:projectionDropped ;
        sh:maxCount 0 ;
        sh:message "projection drop recorded" ;
    ] .
"#;
        let marker_violations =
            validate_rdf_with_ontobug(&ttl, shapes).expect("projected graph and shape must parse");
        assert!(
            !marker_violations.is_empty()
                && marker_violations
                    .iter()
                    .all(|v| v.why == "projection drop recorded"),
            "custom shape must see the recorded marker: {marker_violations:?}"
        );
    }

    #[test]
    fn project_memory_payload_to_turtle_core_metadata_keys_cannot_spoof_core_predicates() {
        let payload = MemoryPayload {
            content: "real".to_string(),
            user_id: "u".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "src/lib.rs".to_string(),
            location_lines: "1-2".to_string(),
            metadata: json!({
                "content": "spoof",
                "user_id": "spoof",
                "memory_type": "spoof",
                "location": "spoof",
                "metadata": "spoof",
            }),
        };
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            !ttl.contains("spoof"),
            "core-named metadata keys must not be re-projected as ns:<key>: {ttl}"
        );
    }

    #[test]
    fn project_memory_payload_to_turtle_attempt_emits_scalar_fields() {
        let payload = payload_with_metadata(json!({
            "attempt": {
                "step": "parse",
                "count": 2,
                "ratio": 0.5,
                "ok": true,
                "tags": ["a", "b"],
                "bad": null,
            }
        }));
        let ttl = project_memory_payload_to_turtle(&payload);
        for needle in [
            "ns:attempt_node ns:step \"parse\"",
            "ns:attempt_node ns:count \"2\"^^xsd:integer",
            "ns:attempt_node ns:ratio \"0.5\"^^xsd:decimal",
            "ns:attempt_node ns:ok \"true\"^^xsd:boolean",
            "ns:attempt_node ns:tags \"a\"",
            "ns:attempt_node ns:tags \"b\"",
            "ns:attempt_node ns:projectionDropped \"bad\"",
        ] {
            assert!(
                ttl.contains(needle),
                "attempt projection missing {needle}: {ttl}"
            );
        }
    }

    #[test]
    fn project_memory_payload_to_turtle_emits_shortest_round_trip_f64() {
        let payload = payload_with_metadata(json!({"ratio": 0.1234567890123}));
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("ns:ratio \"0.1234567890123\"^^xsd:decimal"),
            "f64 must round-trip exactly: {ttl}"
        );
        assert!(
            !ttl.contains("0.123457"),
            "fixed six-decimal truncation must be gone: {ttl}"
        );
    }

    #[test]
    fn project_memory_payload_to_turtle_projects_non_object_metadata_as_raw() {
        let payload = payload_with_metadata(json!("bare-string"));
        let ttl = project_memory_payload_to_turtle(&payload);
        // The raw arm carries the JSON encoding of the value, so a bare string
        // is projected with its JSON quotes escaped into the Turtle literal.
        assert!(
            ttl.contains("ns:metadataRaw \"\\\"bare-string\\\"\""),
            "{ttl}"
        );
        let payload = payload_with_metadata(json!([1, 2]));
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("ns:metadataRaw \"[1,2]\""),
            "array metadata must be projected, not silently skipped: {ttl}"
        );
    }

    #[test]
    fn validate_memory_runs_w3c_shapes_for_non_object_metadata() {
        // #672 review PRRT_kwDOSGVZFM7CmU0l: the non-object metadata arm
        // returned before the embedded W3C pass, so the projected
        // `ns:metadataRaw` was never validated. MemoryShape constrains that
        // predicate, so its violation can only come from the W3C pass.
        let payload = payload_with_metadata(json!("bare-string"));
        let ttl = project_memory_payload_to_turtle(&payload);
        assert!(
            ttl.contains("ns:metadataRaw \"\\\"bare-string\\\"\""),
            "non-object metadata must be projected for validation: {ttl}"
        );
        let v = validate_memory(&payload);
        assert!(
            v.iter()
                .any(|x| x.field == "metadataRaw" && x.why == "metadata must be an object or null"),
            "non-object metadata must still reach embedded W3C validation: {v:?}"
        );
        assert!(
            !v.iter().any(|x| x.field == "shacl.runtime"),
            "W3C pass must not fail at runtime: {v:?}"
        );
        // Object metadata projects `ns:metadata` instead, so the shape is silent.
        let object = payload_with_metadata(json!({"k": 1}));
        let vo = validate_memory(&object);
        assert!(
            !vo.iter().any(|x| x.field == "metadataRaw"),
            "object metadata must not be flagged: {vo:?}"
        );
    }

    #[test]
    fn validate_shex_with_ontobug_maps_nonconformant_results() {
        let schema = r#"PREFIX ex: <http://example.org/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ex:S { ex:age xsd:integer }
"#;
        let shape_map = "<http://example.org/a>@<http://example.org/S>";
        let base = "http://example.org/";
        let conforming = r#"<http://example.org/a> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> ."#;
        let clean = validate_shex_with_ontobug(conforming, schema, base, shape_map)
            .expect("conforming data validates");
        assert!(
            clean.is_empty(),
            "conforming data yields no violations: {clean:?}"
        );

        let violating = r#"<http://example.org/a> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#string> ."#;
        let bad = validate_shex_with_ontobug(violating, schema, base, shape_map)
            .expect("non-conforming data still returns results");
        assert_eq!(bad.len(), 1, "one node-shape result is mapped: {bad:?}");
        assert!(
            !bad[0].field.is_empty(),
            "violation names its shape: {bad:?}"
        );
        assert!(
            bad[0].why.contains("Datatype error"),
            "the rudof reason is carried into why: {bad:?}"
        );
    }
}
