//! The SHACL shapes shipped in the binary, and the check of one memory's data
//! graph against all of them.

use std::sync::OnceLock;

use ontobug::validate::{CompiledShapes, DataGraph, Mode};

use super::{violations_from_report, ShaclViolation};

static EMBEDDED_SHAPES: &[(&str, &str)] = &[
    (
        "memory-shapes.v1.ttl",
        include_str!("../../schemas/shacl/memory-shapes.v1.ttl"),
    ),
    ("fact.ttl", include_str!("../../schemas/shacl/fact.ttl")),
    ("rule.ttl", include_str!("../../schemas/shacl/rule.ttl")),
    (
        "attempt-shapes.v1.ttl",
        include_str!("../../schemas/shacl/attempt-shapes.v1.ttl"),
    ),
    (
        "edge-shapes.v1.ttl",
        include_str!("../../schemas/shacl/edge-shapes.v1.ttl"),
    ),
    (
        "topology-shapes.v1.ttl",
        include_str!("../../schemas/shacl/topology-shapes.v1.ttl"),
    ),
    (
        "mesh-record-shapes.v1.ttl",
        include_str!("../../schemas/shacl/mesh-record-shapes.v1.ttl"),
    ),
    (
        "multimodal-shapes.v1.ttl",
        include_str!("../../schemas/shacl/multimodal-shapes.v1.ttl"),
    ),
];

pub fn embedded_ttl_shapes() -> &'static [(&'static str, &'static str)] {
    EMBEDDED_SHAPES
}

type CompiledShape = Result<CompiledShapes, String>;

/// The embedded shapes, compiled once per process. They never change, and
/// compiling them for every memory made a check of a whole namespace take
/// minutes. One choice is now made once per process, not once per memory:
/// the trigger property of a procedure has two untagged `sh:message` values,
/// and the parser keeps one of them in no set order.
fn compiled_embedded_shapes() -> &'static [(&'static str, CompiledShape)] {
    static COMPILED: OnceLock<Vec<(&'static str, CompiledShape)>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        embedded_ttl_shapes()
            .iter()
            .map(|(name, content)| {
                // A failure here means the shipped schemas drifted from strict
                // W3C SHACL-Core compliance.
                let shapes = CompiledShapes::from_turtle(content).map_err(|e| e.to_string());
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

/// One shapes graph's answer. `Ok(None)` means it was skipped because no node
/// in the data can be targeted by it.
type ShapesCheck = Result<Option<Vec<ShaclViolation>>, String>;

/// Check one Turtle data graph against every embedded shapes graph, in order.
/// The data is parsed once. A shapes graph that cannot be checked reports its
/// error under its own name.
fn check_embedded_shapes(data_ttl: &str) -> Vec<(&'static str, ShapesCheck)> {
    let data = DataGraph::from_turtle(data_ttl).map_err(|e| e.to_string());
    compiled_embedded_shapes()
        .iter()
        .map(|(name, shapes)| {
            let checked = match (shapes, &data) {
                (Err(e), _) | (_, Err(e)) => Err(e.clone()),
                (Ok(shapes), Ok(data)) => data
                    .validate_if_targeted(shapes, &Mode::Native)
                    .map(|report| report.map(violations_from_report))
                    .map_err(|e| e.to_string()),
            };
            (*name, checked)
        })
        .collect()
}

/// As `check_embedded_shapes`, with a skipped shapes graph answering no
/// violations, as a full run of it would.
pub(super) fn validate_against_embedded_shapes(
    data_ttl: &str,
) -> Vec<(&'static str, Result<Vec<ShaclViolation>, String>)> {
    check_embedded_shapes(data_ttl)
        .into_iter()
        .map(|(name, checked)| (name, checked.map(Option::unwrap_or_default)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    // Through `super::super`, not `crate::rdf::shacl`: the SHACL test crate
    // compiles this module at another path.
    use super::super::tests::payload_with_metadata;
    use super::super::{
        project_memory_payload_to_turtle, validate_memory, validate_rdf_with_ontobug,
    };
    use serde_json::json;

    #[test]
    fn parse_embedded_shapes_returns_count() {
        assert!(
            parse_embedded_shapes() > 0,
            "embedded SHACL .ttl shapes must parse"
        );
    }

    #[test]
    fn embedded_shape_inventory_is_exactly_eight() {
        assert_eq!(embedded_ttl_shapes().len(), 8);
        assert_eq!(parse_embedded_shapes(), 8);
    }

    /// Each embedded shapes graph parsed afresh and run in full, with no skip.
    fn freshly_checked(data: &str) -> Vec<(&'static str, Result<Vec<ShaclViolation>, String>)> {
        embedded_ttl_shapes()
            .iter()
            .map(|(name, shapes)| {
                let checked = validate_rdf_with_ontobug(data, shapes);
                (*name, checked.map_err(|e| e.to_string()))
            })
            .collect()
    }

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

    fn valid_attachment() -> serde_json::Value {
        json!({
            "id": "a1",
            "mime": "text/plain",
            "size_bytes": 10,
            "digest": DIGEST,
            "uri": "file:///a1.txt",
        })
    }

    /// One valid attachment and one with a bad type, size and digest.
    fn payload_with_attachments() -> super::super::MemoryPayload {
        payload_with_metadata(json!({
            "attachments": [
                valid_attachment(),
                {"id": "a2", "mime": "text/bogus", "size_bytes": 0, "digest": "md5:1"},
            ],
        }))
    }

    /// The kept compiled shapes must answer as a fresh parse of the same
    /// files does, also when they are used again and for data no shape accepts.
    /// A procedure with no trigger is left to its own test: its message is
    /// picked anew on each parse.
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
            payload_with_attachments(),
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
                let fresh = freshly_checked(data);
                found += fresh
                    .iter()
                    .filter(|(_, checked)| checked.as_ref().is_ok_and(|v| !v.is_empty()))
                    .count();
                assert_eq!(validate_against_embedded_shapes(data), fresh, "{data}");
            }
        }
        assert!(found > 0, "the payloads must break some shapes");
    }

    /// The class that brings in the attachment shapes sits on a node of its
    /// own, not on the memory. Those shapes must still run there, and answer
    /// as a full run does.
    #[test]
    fn attachments_on_their_own_nodes_are_checked() {
        let multimodal = |data: &str| {
            check_embedded_shapes(data)
                .into_iter()
                .find(|(name, _)| *name == "multimodal-shapes.v1.ttl")
                .map(|(_, checked)| checked)
                .expect("multimodal shapes are embedded")
        };
        let valid = payload_with_metadata(json!({"attachments": [valid_attachment()]}));
        let valid = project_memory_payload_to_turtle(&valid);
        assert_eq!(multimodal(&valid), Ok(Some(Vec::new())), "{valid}");

        let mixed = project_memory_payload_to_turtle(&payload_with_attachments());
        let found = multimodal(&mixed).expect("checks").expect("not skipped");
        assert!(
            !found.is_empty(),
            "the bad attachment must break the shapes"
        );
        let fresh = freshly_checked(&mixed);
        let fresh_multimodal = fresh
            .iter()
            .find(|(name, _)| *name == "multimodal-shapes.v1.ttl")
            .map(|(_, checked)| checked.clone());
        assert_eq!(fresh_multimodal, Some(Ok(found)));
        assert_eq!(validate_against_embedded_shapes(&mixed), fresh);
    }

    /// The speedup itself: the shapes are compiled once, and a plain memory is
    /// checked only against the files for memories; the rest are skipped, not
    /// run, on the same path `validate_memory` takes.
    #[test]
    fn a_plain_memory_is_checked_against_the_memory_shapes_only() {
        assert!(std::ptr::eq(
            compiled_embedded_shapes(),
            compiled_embedded_shapes()
        ));
        let mut fact = payload_with_metadata(json!({"domain": "a"}));
        fact.memory_type = "fact".to_string();
        let checks = check_embedded_shapes(&project_memory_payload_to_turtle(&fact));
        let ran: Vec<&str> = checks
            .iter()
            .filter(|(_, checked)| matches!(checked, Ok(Some(_))))
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(ran, ["memory-shapes.v1.ttl", "fact.ttl"]);
        let skipped = checks
            .iter()
            .filter(|(_, checked)| matches!(checked, Ok(None)))
            .count();
        assert_eq!(skipped, embedded_ttl_shapes().len() - ran.len());
    }

    const TRIGGER_MESSAGES: [&str; 2] = [
        "trigger is required for a procedure",
        "trigger must be a valid enum or every-n-sessions:N / every-n-days:N",
    ];

    /// A procedure with no trigger breaks a property shape that has two
    /// untagged messages, and the parser keeps one of them, in no set order, on
    /// each parse. So the text is only checked to be one of the two; the shapes
    /// that answer and the fields they name must match a fresh parse.
    #[test]
    fn a_procedure_without_a_trigger_answers_as_a_fresh_parse_but_for_the_message() {
        let mut procedure = payload_with_metadata(json!({}));
        procedure.memory_type = "procedure".to_string();
        let data = project_memory_payload_to_turtle(&procedure);
        let kept = validate_against_embedded_shapes(&data);
        let trigger: Vec<&str> = kept
            .iter()
            .flat_map(|(_, checked)| checked.iter().flatten())
            .map(|v| v.why.as_str())
            .filter(|why| TRIGGER_MESSAGES.contains(why))
            .collect();
        assert_eq!(trigger.len(), 1, "{kept:?}");
        let fields = |checks: Vec<(&'static str, Result<Vec<ShaclViolation>, String>)>| {
            checks
                .into_iter()
                .map(|(name, checked)| {
                    let fields = checked.map(|v| v.into_iter().map(|x| x.field).collect());
                    (name, fields)
                })
                .collect::<Vec<(&str, Result<Vec<String>, String>)>>()
        };
        assert_eq!(fields(kept), fields(freshly_checked(&data)));
    }

    /// `validate_memory` must use the kept compiled shapes and compile none
    /// again once they are kept.
    #[test]
    fn validate_memory_compiles_no_shapes_once_they_are_kept() {
        let mut fact = payload_with_metadata(json!({"domain": "a"}));
        fact.memory_type = "fact".to_string();
        let _ = validate_memory(&fact);
        let before = ontobug::validate::shapes_compiled_on_this_thread();
        let _ = validate_memory(&fact);
        let _ = validate_memory(&fact);
        assert_eq!(ontobug::validate::shapes_compiled_on_this_thread(), before);
        // The counter does see a fresh compile.
        let data = project_memory_payload_to_turtle(&fact);
        let _ = validate_rdf_with_ontobug(&data, embedded_ttl_shapes()[0].1);
        assert_eq!(
            ontobug::validate::shapes_compiled_on_this_thread(),
            before + 1
        );
    }
}
