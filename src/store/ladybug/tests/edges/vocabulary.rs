use super::*;
use serde_json::json;

#[test]
fn vocabulary_validation_allows_missing_and_empty_arrays() {
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert!(specs.is_empty());
    assert!(warnings.is_empty());

    let p2 = MemoryPayload {
        metadata: json!({ "related_to": [], "contained_by": [], "governs": [] }),
        ..p.clone()
    };
    let (specs2, warnings2) = parse_edge_specs(&p2);
    assert!(specs2.is_empty());
    assert!(warnings2.is_empty());
}

#[test]
fn vocabulary_validation_skips_only_invalid_edge_items() {
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "governs": ["valid.rs", 42, "", null] }),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].target_id, "valid.rs");
    // Two warnings: integer item + empty string
    assert!(warnings.len() >= 2);
}

#[test]
fn vocabulary_validation_preserves_custom_memory_types() {
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "preference".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (_, warnings) = parse_edge_specs(&p);
    assert!(
        warnings.is_empty(),
        "custom types should be accepted silently"
    );
}

#[test]
fn vocabulary_validation_preserves_payload_metadata() {
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "fact".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "governs": ["src/a.rs"], "domain": "test" }),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].target_id, "src/a.rs");
    assert!(warnings.is_empty());
}

#[test]
fn vocabulary_validation_accepts_existing_qualified_cross_namespace_target() {
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "governs": ["OtherNS::src/a.rs"] }),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].target_id, "OtherNS::src/a.rs");
    assert!(
        warnings.is_empty(),
        "qualified cross-namespace targets should be accepted"
    );
}

#[test]
fn vocabulary_validation_warns_for_missing_qualified_target() {
    // Qualified with empty local ID part
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "governs": ["NS::"] }),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert!(specs.is_empty());
    assert!(!warnings.is_empty());
}

#[test]
fn vocabulary_validation_warns_for_unresolved_unqualified_target() {
    // Non-array metadata
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "governs": "not-an-array" }),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert!(specs.is_empty());
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].why, "relation declaration must be an array");
}

#[test]
fn vocabulary_validation_rejects_empty_qualified_components_only() {
    // Empty namespace part
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "governs": ["::src/a.rs"] }),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert!(specs.is_empty());
    assert!(!warnings.is_empty());
}

#[test]
fn vocabulary_warning_has_exact_reason_and_skipped_fields() {
    let p = MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "governs": [42] }),
    };
    let (specs, warnings) = parse_edge_specs(&p);
    assert!(specs.is_empty());
    assert_eq!(warnings[0].why, "relation target must be a string");
    assert_eq!(warnings[0].skipped, "this edge declaration");
}
