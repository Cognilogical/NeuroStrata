use super::parse_valid_to_epoch;
use serde_json::json;

#[test]
fn parse_valid_to_epoch_contract_p3a() {
    assert_eq!(parse_valid_to_epoch(&json!({"valid_to": 123})), Some(123));
    assert_eq!(parse_valid_to_epoch(&json!({"valid_to": 123.9})), Some(123));
    assert_eq!(parse_valid_to_epoch(&json!({"valid_to": -5.0})), Some(-5));
    let rfc = "2026-01-02T03:04:05Z";
    let expected = chrono::DateTime::parse_from_rfc3339(rfc)
        .unwrap()
        .timestamp();
    assert_eq!(
        parse_valid_to_epoch(&json!({"valid_to": rfc})),
        Some(expected)
    );
    assert_eq!(parse_valid_to_epoch(&json!({"valid_to": null})), None);
    assert_eq!(parse_valid_to_epoch(&json!({})), None);
    // Unreadable present value is fail-closed retired (Some(0)).
    assert_eq!(
        parse_valid_to_epoch(&json!({"valid_to": "not-a-date"})),
        Some(0)
    );
    assert_eq!(parse_valid_to_epoch(&json!({"valid_to": true})), Some(0));
    assert_eq!(parse_valid_to_epoch(&json!({"valid_to": "true"})), Some(0));
    // JSON cannot represent non-finite floats; serde_json numbers are finite.
}
