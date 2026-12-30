//! Tests of the embedded SHACL shapes as `validate_memory` runs them: for
//! fixtures whose answer is fixed, kept compiled shapes answer as a fresh
//! parse does.

use serde_json::{json, Value};

use crate::rdf::embedded_shapes::check_embedded_shapes;
use crate::rdf::shacl::{
    embedded_ttl_shapes, memory_rule_violations, merge_w3c_violations,
    project_memory_payload_to_turtle, validate_against_embedded_shapes, validate_memory,
    validate_rdf_with_ontobug, ShaclViolation,
};
use crate::traits::MemoryPayload;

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
fn payload_with_attachments() -> MemoryPayload {
    payload_with_metadata(json!({
        "attachments": [
            valid_attachment(),
            {"id": "a2", "mime": "text/bogus", "size_bytes": 0, "digest": "md5:1"},
        ],
    }))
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
    let procedure = |memory_type: &str, metadata: Value| {
        let mut payload = payload_with_metadata(metadata);
        payload.memory_type = memory_type.to_string();
        payload
    };
    let payloads = [
        payload_with_metadata(json!({"domain": "a", "mentions": ["b"]})),
        payload_with_metadata(json!({"feedback_score": 7, "stale_after": "not-a-date"})),
        payload_with_metadata(json!({"topology": {"component": 3}, "task": {"status": "x"}})),
        payload_with_metadata(json!("bare")),
        payload_with_attachments(),
        blank,
        rule,
        procedure("procedure", json!({})),
        procedure("procedure", json!({"trigger": 5})),
        procedure("Procedure", json!({})),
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
    const MULTIMODAL: &str = "multimodal-shapes.v1.ttl";
    let ran = |data: &str| {
        check_embedded_shapes(data)
            .into_iter()
            .find(|(name, _)| *name == MULTIMODAL)
            .map(|(_, checked)| checked.expect("checks").expect("not skipped"))
            .expect("multimodal shapes are embedded")
    };
    let valid = payload_with_metadata(json!({"attachments": [valid_attachment()]}));
    let valid = project_memory_payload_to_turtle(&valid);
    assert!(ran(&valid).results.is_empty(), "{valid}");

    let mixed = project_memory_payload_to_turtle(&payload_with_attachments());
    assert!(
        !ran(&mixed).results.is_empty(),
        "the bad attachment must break the shapes"
    );
    let fresh = freshly_checked(&mixed);
    assert_eq!(validate_against_embedded_shapes(&mixed), fresh);
    let multimodal = fresh.iter().find(|(name, _)| *name == MULTIMODAL);
    assert!(
        multimodal.is_some_and(|(_, checked)| checked.as_ref().is_ok_and(|v| !v.is_empty())),
        "{fresh:?}"
    );
}

/// The speedup itself: a plain memory is checked only against the files
/// for memories; the rest are skipped, not run, on the same path
/// `validate_memory` takes.
#[test]
fn a_plain_memory_is_checked_against_the_memory_shapes_only() {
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

const REQUIRED: &str = "trigger is required for a procedure";

/// A trigger's presence and its value are separate property shapes with one
/// message each, so a procedure whose trigger is missing or not a string gets
/// the same answer from every parse. The
/// hand-written check knows only the lowercase spelling, so `Procedure` gets
/// the shape's answer alone.
#[test]
fn a_procedure_without_a_string_trigger_gets_one_answer() {
    for (memory_type, metadata, expected) in [
        ("procedure", json!({}), vec![REQUIRED]),
        (
            "procedure",
            json!({"trigger": 5}),
            vec!["trigger must be a string", REQUIRED],
        ),
        ("Procedure", json!({}), vec![REQUIRED]),
    ] {
        let mut procedure = payload_with_metadata(metadata);
        procedure.memory_type = memory_type.to_string();
        let data = project_memory_payload_to_turtle(&procedure);
        for _ in 0..8 {
            let mut fresh = memory_rule_violations(&procedure);
            for (_, shapes) in embedded_ttl_shapes() {
                let violations = validate_rdf_with_ontobug(&data, shapes).expect("validates");
                merge_w3c_violations(&mut fresh, violations);
            }
            assert_eq!(validate_memory(&procedure), fresh, "{memory_type}");
        }
        let triggers: Vec<String> = validate_memory(&procedure)
            .into_iter()
            .filter(|v| v.field == "metadata.trigger")
            .map(|v| v.why)
            .collect();
        assert_eq!(triggers, expected, "{memory_type}");
    }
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

/// `validate_memory` must parse a memory's data once for all eight shapes
/// files, not once per file.
#[test]
fn validate_memory_parses_the_data_once() {
    use ontobug::validate::data_graphs_parsed_on_this_thread as parsed;
    let mut fact = payload_with_metadata(json!({"domain": "a"}));
    fact.memory_type = "fact".to_string();
    let mut rule = payload_with_metadata(json!({"enforcement": "sometimes"}));
    rule.memory_type = "rule".to_string();
    for payload in [fact, rule] {
        let _ = validate_memory(&payload);
        let before = parsed();
        let _ = validate_memory(&payload);
        assert_eq!(parsed(), before + 1, "{payload:?}");
    }
}
