//! Which arguments the trigger accepts and refuses.

use super::super::*;
use serde_json::json;

fn base() -> Value {
    json!({"trigger": "golden_rules", "namespace": "NeuroStrata"})
}

fn with(key: &str, value: Value) -> Value {
    let mut args = base();
    args[key] = value;
    args
}

fn refused(args: Value) -> String {
    validate_golden_args(&args).expect_err("arguments should be refused")
}

fn assert_refused_naming(args: Value, field: &str) {
    let err = refused(args);
    assert!(err.contains(field), "error {err:?} should name {field}");
}

#[test]
fn golden_rules_args_valid_minimal() {
    let got = validate_golden_args(&base()).expect("valid");
    assert_eq!(got.namespace, "NeuroStrata");
    assert!(!got.give_back_only);
    assert_eq!(got.max_bytes, None);
    assert_eq!(got.args, base());
}

#[cfg(test)]
#[test]
fn golden_rules_args_valid_full() {
    let args = json!({
        "trigger": "golden_rules",
        "namespace": "NeuroStrata",
        "session_id": "",
        "agent_id": "sub-1",
        "request_id": "r1",
        "pending": true,
        "stateless": false,
        "give_back_only": true,
        "settled": ["a", "b"],
        "forget_request": ["c"],
        "max_bytes": 6500
    });
    let got = validate_golden_args(&args).expect("valid");
    assert!(got.give_back_only);
    assert_eq!(got.max_bytes, Some(6500));
    assert_eq!(got.args, args);
}

#[test]
fn golden_rules_args_max_bytes_one_ok() {
    let got = validate_golden_args(&with("max_bytes", json!(1))).expect("valid");
    assert_eq!(got.max_bytes, Some(1));
}

#[test]
fn golden_rules_args_not_object_refused() {
    refused(json!(["golden_rules"]));
}

#[test]
fn golden_rules_args_namespace_absent_refused() {
    let err = refused(json!({"trigger": "golden_rules"}));
    assert_eq!(err, "namespace is not valid");
}

#[test]
fn golden_rules_args_namespace_non_string_refused() {
    assert_eq!(
        refused(with("namespace", json!(7))),
        "namespace is not valid"
    );
    assert_eq!(
        refused(with("namespace", Value::Null)),
        "namespace is not valid"
    );
}

#[test]
fn golden_rules_args_namespace_blank_refused() {
    assert_eq!(
        refused(with("namespace", json!(""))),
        "namespace is not valid"
    );
    assert_eq!(
        refused(with("namespace", json!(" \t "))),
        "namespace is not valid"
    );
}

#[test]
fn golden_rules_args_namespace_check_failure_refused() {
    assert!(crate::server::check_namespace_arg("bad/ns").is_err());
    assert_eq!(
        refused(with("namespace", json!("bad/ns"))),
        "namespace is not valid"
    );
}

#[test]
fn golden_rules_args_namespace_error_is_fixed_text() {
    let hostile = "\"\\\n\u{1}<>&".repeat(1500);
    assert!(hostile.len() >= 10 * 1024);
    assert_eq!(
        refused(with("namespace", json!(hostile))),
        "namespace is not valid"
    );
}

#[test]
fn golden_rules_args_pending_non_bool_refused() {
    assert_refused_naming(with("pending", json!("true")), "pending");
}

#[test]
fn golden_rules_args_stateless_non_bool_refused() {
    assert_refused_naming(with("stateless", json!(1)), "stateless");
}

#[test]
fn golden_rules_args_give_back_only_non_bool_refused() {
    assert_refused_naming(with("give_back_only", json!(null)), "give_back_only");
}

#[test]
fn golden_rules_args_session_id_non_string_refused() {
    assert_refused_naming(with("session_id", json!(42)), "session_id");
    assert_refused_naming(with("session_id", json!({})), "session_id");
    assert_refused_naming(with("session_id", json!(["s"])), "session_id");
}

#[cfg(test)]
#[test]
fn golden_rules_args_agent_id_non_string_refused() {
    assert_refused_naming(with("agent_id", json!(3)), "agent_id");
}

#[cfg(test)]
#[test]
fn golden_rules_args_agent_id_blank_refused() {
    assert_refused_naming(with("agent_id", json!("")), "agent_id");
    assert_refused_naming(with("agent_id", json!("  ")), "agent_id");
}

#[test]
fn golden_rules_args_request_id_non_string_refused() {
    assert_refused_naming(with("request_id", json!(5)), "request_id");
}

#[test]
fn golden_rules_args_blank_request_id_refused() {
    assert_refused_naming(with("request_id", json!("")), "request_id");
    assert_refused_naming(with("request_id", json!(" \t")), "request_id");
}

#[test]
fn golden_rules_args_forget_request_wrong_type_refused() {
    assert_refused_naming(with("forget_request", json!(9)), "forget_request");
    assert_refused_naming(with("forget_request", json!({})), "forget_request");
}

#[test]
fn golden_rules_args_forget_request_bad_entry_refused() {
    assert_refused_naming(with("forget_request", json!(["ok", 1])), "forget_request");
    assert_refused_naming(with("forget_request", json!(["ok", " "])), "forget_request");
    assert_refused_naming(with("forget_request", json!(" ")), "forget_request");
}

/// `settled` takes a bare string or an array, as file touch and the
/// ledger do; a string is trimmed like an array entry.
#[test]
fn golden_rules_args_settled_string_or_array() {
    let got = validate_golden_args(&with("settled", json!(" r1\t"))).expect("string ok");
    assert_eq!(got.args["settled"], json!("r1"));
    let got = validate_golden_args(&with("settled", json!(["r1"]))).expect("array ok");
    assert_eq!(got.args["settled"], json!(["r1"]));
    assert_refused_naming(with("settled", json!(9)), "settled");
    assert_refused_naming(with("settled", json!({})), "settled");
    assert_refused_naming(with("settled", json!(" ")), "settled");
}

#[test]
fn golden_rules_args_settled_bad_entry_refused() {
    assert_refused_naming(with("settled", json!([null])), "settled");
    assert_refused_naming(with("settled", json!([""])), "settled");
}

#[test]
fn golden_rules_args_too_many_entries_refused() {
    let max: Vec<String> = (0..GOLDEN_RULES_MAX_CONTROLS)
        .map(|i| format!("r{i}"))
        .collect();
    let over: Vec<String> = (0..=GOLDEN_RULES_MAX_CONTROLS)
        .map(|i| format!("r{i}"))
        .collect();
    validate_golden_args(&with("settled", json!(max))).expect("64 settled ok");
    validate_golden_args(&with("forget_request", json!(max))).expect("64 forget ok");
    assert_refused_naming(with("settled", json!(over)), "settled");
    assert_refused_naming(with("forget_request", json!(over)), "forget_request");
}

#[test]
fn golden_rules_args_max_bytes_not_integer_refused() {
    assert_refused_naming(with("max_bytes", json!("100")), "max_bytes");
    assert_refused_naming(with("max_bytes", json!(100.5)), "max_bytes");
    assert_refused_naming(with("max_bytes", json!(-1)), "max_bytes");
}

#[test]
fn golden_rules_args_max_bytes_out_of_range_refused() {
    assert_refused_naming(with("max_bytes", json!(0)), "max_bytes");
    assert_refused_naming(with("max_bytes", json!(6501)), "max_bytes");
}

/// An id is taken as the reply spelled it: a qualified one can pass 128 bytes.
#[test]
fn golden_rules_args_skip() {
    let ids = |n: usize| (0..n).map(|i| format!("r{i}")).collect::<Vec<_>>();
    let long = format!("Some-Namespace::{}", "x".repeat(128));
    for ok in [json!([]), json!([long]), json!(ids(1024))] {
        validate_golden_args(&with("skip", ok)).expect("valid");
    }
    for bad in [
        json!("gr-1"),
        json!(null),
        json!({}),
        json!(["gr-1", 1]),
        json!([" "]),
        json!(ids(1025)),
    ] {
        assert_refused_naming(with("skip", bad), "skip");
    }
    let mut whole = with("skip", json!(["gr-1"]));
    whole["whole_list"] = json!(true);
    validate_golden_args(&whole).expect("a tracked whole list takes skip");
    whole["stateless"] = json!(true);
    assert_eq!(refused(whole), "whole_list cannot be combined with skip");
}

#[test]
fn golden_rules_args_trim_ids() {
    let mut args = base();
    args["request_id"] = json!(" r1 ");
    args["settled"] = json!(["\tr1 "]);
    args["forget_request"] = json!([" r1\t"]);
    let got = validate_golden_args(&args).expect("valid");
    assert_eq!(got.args["request_id"], json!("r1"));
    assert_eq!(got.args["settled"], json!(["r1"]));
    assert_eq!(got.args["forget_request"], json!(["r1"]));
}

#[test]
fn golden_rules_args_single_string_forget_request() {
    let got = validate_golden_args(&with("forget_request", json!(" r1 "))).expect("valid");
    assert_eq!(got.args["forget_request"], json!("r1"));
    let long = "x".repeat(GOLDEN_RULES_MAX_ID_BYTES + 1);
    assert_refused_naming(with("forget_request", json!(long)), "forget_request");
}

#[test]
fn golden_rules_args_128_ok_129_refused() {
    let ok = "a".repeat(GOLDEN_RULES_MAX_ID_BYTES);
    let over = "a".repeat(GOLDEN_RULES_MAX_ID_BYTES + 1);
    validate_golden_args(&with("request_id", json!(ok))).expect("128 ok");
    validate_golden_args(&with("request_id", json!(format!("  {ok}\t"))))
        .expect("128 after trimming ok");
    validate_golden_args(&with("settled", json!([ok]))).expect("128 settled ok");
    assert_refused_naming(with("request_id", json!(over)), "request_id");
    assert_refused_naming(with("settled", json!([over])), "settled");
    assert_refused_naming(with("forget_request", json!([over])), "forget_request");
}

#[test]
fn golden_rules_args_non_ascii_refused() {
    assert_refused_naming(with("request_id", json!("r\u{e9}1")), "request_id");
    assert_refused_naming(with("settled", json!(["\u{a0}r1"])), "settled");
    assert_refused_naming(
        with("forget_request", json!(["r\u{2003}"])),
        "forget_request",
    );
}

#[test]
fn golden_rules_args_wildcard_request_id_refused() {
    assert_refused_naming(with("request_id", json!("*")), "request_id");
    assert_refused_naming(with("request_id", json!(" *\t")), "request_id");
    assert!(validate_golden_args(&with("forget_request", json!("*"))).is_ok());
}

#[test]
fn golden_rules_args_control_char_refused() {
    assert_refused_naming(with("request_id", json!("r\n1")), "request_id");
    assert_refused_naming(with("request_id", json!("r 1")), "request_id");
    assert_refused_naming(with("request_id", json!("r\u{7f}")), "request_id");
    assert_refused_naming(with("settled", json!(["r\u{0}"])), "settled");
    assert_refused_naming(with("forget_request", json!("\rr1")), "forget_request");
}
