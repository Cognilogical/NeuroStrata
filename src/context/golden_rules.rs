//! The `golden_rules` trigger of `neurostrata_context_plan`: the Golden Rules
//! a calling context is owed, returned whole as JSON data.
//!
//! Every argument is checked before anything is applied, so a refused call
//! never gives back, records or reads anything.

use serde_json::Value;

// Largest `max_bytes` a caller may ask for: claim's Golden Rule budget.
use crate::task::TASK_GOLDEN_RULE_MAX_BYTES;

/// Most entries `forget_request` or `settled` may carry.
pub const GOLDEN_RULES_MAX_CONTROLS: usize = 64;

/// Longest `request_id` or give-back entry, in bytes, after trimming.
pub const GOLDEN_RULES_MAX_ID_BYTES: usize = 128;

/// Arguments that passed validation.
#[derive(Debug, Clone)]
pub struct GoldenArgs {
    /// The caller's arguments with `request_id`, `forget_request` and
    /// `settled` trimmed, so a give-back matches the id it gives back.
    pub args: Value,
    /// The namespace as the caller spelled it.
    pub namespace: String,
    pub give_back_only: bool,
    pub max_bytes: Option<usize>,
    /// Every rule in this one reply, for a host that rebuilds its prompt on
    /// each model call and so keeps nothing between calls.
    pub whole_list: bool,
    /// The caller reports this context's clears and compactions, so a
    /// subagent or a session unknown after a daemon restart is tracked too.
    /// `None` when not sent.
    pub reports_resets: Option<bool>,
}

/// Validate the trigger's arguments, refusing with a message that names the
/// field. A namespace failure is always the fixed text "namespace is not
/// valid", because the namespace check's own error repeats the input.
pub fn validate_golden_args(raw: &Value) -> Result<GoldenArgs, String> {
    const NAMESPACE_INVALID: &str = "namespace is not valid";
    let Some(object) = raw.as_object() else {
        return Err("arguments must be an object".to_string());
    };
    let namespace = match object.get("namespace") {
        Some(Value::String(ns))
            if !ns.trim().is_empty() && crate::server::check_namespace_arg(ns).is_ok() =>
        {
            ns.clone()
        }
        _ => return Err(NAMESPACE_INVALID.to_string()),
    };
    for field in [
        "pending",
        "stateless",
        "give_back_only",
        "whole_list",
        "reports_resets",
    ] {
        if object.get(field).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("{field} must be a boolean"));
        }
    }
    if object.get("session_id").is_some_and(|v| !v.is_string()) {
        return Err("session_id must be a string".to_string());
    }
    if let Some(agent) = object.get("agent_id") {
        if !agent.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return Err("agent_id must be a non-blank string".to_string());
        }
    }
    let max_bytes = match object.get("max_bytes") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=TASK_GOLDEN_RULE_MAX_BYTES as u64).contains(&n) => Some(n as usize),
            _ => {
                return Err(format!(
                    "max_bytes must be an integer from 1 to {}",
                    TASK_GOLDEN_RULE_MAX_BYTES
                ))
            }
        },
    };

    let flag = |field: &str| object.get(field).and_then(Value::as_bool) == Some(true);
    let whole_list = flag("whole_list");
    // A tracked reply would record rules as held, and a byte limit would
    // leave some out; either contradicts asking for the whole list.
    if whole_list && !flag("stateless") {
        return Err("whole_list needs stateless to be true".to_string());
    }
    if whole_list && max_bytes.is_some() {
        return Err("whole_list cannot be combined with max_bytes".to_string());
    }

    let mut args = raw.clone();
    if let Some(v) = object.get("request_id") {
        let id = trimmed_id(v, "request_id")?;
        // "*" is reserved for the wildcard give-back: a request named "*"
        // could never be given back on its own.
        if id == "*" {
            return Err("request_id \"*\" is reserved for the wildcard give-back".to_string());
        }
        args["request_id"] = Value::String(id);
    }
    if let Some(v) = object.get("forget_request") {
        args["forget_request"] = match v {
            Value::String(_) => Value::String(trimmed_id(v, "forget_request")?),
            Value::Array(entries) => trimmed_ids(entries, "forget_request")?,
            _ => return Err("forget_request must be a string or an array".to_string()),
        };
    }
    // Same forms as file touch and the ledger: a bare string or an array.
    if let Some(v) = object.get("settled") {
        args["settled"] = match v {
            Value::String(_) => Value::String(trimmed_id(v, "settled")?),
            Value::Array(entries) => trimmed_ids(entries, "settled")?,
            _ => return Err("settled must be a string or an array".to_string()),
        };
    }
    let give_back_only = object
        .get("give_back_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(GoldenArgs {
        args,
        namespace,
        give_back_only,
        max_bytes,
        whole_list,
        reports_resets: object.get("reports_resets").and_then(Value::as_bool),
    })
}

/// One id trimmed of ASCII spaces and tabs: non-blank printable ASCII, at
/// most [`GOLDEN_RULES_MAX_ID_BYTES`]. ASCII keeps Rust and JavaScript
/// trimming and counting identical. The error never repeats the input.
fn trimmed_id(value: &Value, field: &str) -> Result<String, String> {
    let rule = format!(
        "{field} entries must be non-blank printable ASCII strings without spaces \
         (0x21-0x7E) of at most {GOLDEN_RULES_MAX_ID_BYTES} bytes"
    );
    let Some(s) = value.as_str() else {
        return Err(rule);
    };
    let id = s.trim_matches(|c| c == ' ' || c == '\t');
    let printable = id.bytes().all(|b| (0x21..=0x7e).contains(&b));
    if id.is_empty() || !printable || id.len() > GOLDEN_RULES_MAX_ID_BYTES {
        return Err(rule);
    }
    Ok(id.to_string())
}

fn trimmed_ids(entries: &[Value], field: &str) -> Result<Value, String> {
    if entries.len() > GOLDEN_RULES_MAX_CONTROLS {
        return Err(format!(
            "{field} must have at most {GOLDEN_RULES_MAX_CONTROLS} entries"
        ));
    }
    entries
        .iter()
        .map(|v| trimmed_id(v, field).map(Value::String))
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

/// The trigger's reply: owed rules whole, the owed ids left out, and whether
/// the call's give-backs were applied. The daemon adds no frame and escapes
/// nothing; a rule's text carries claim's provenance banners. `echoes` tell
/// the caller which optional arguments the daemon applied: a daemon that does
/// not know an argument ignores it and echoes nothing.
fn plan_reply(
    golden_rules: Vec<Value>,
    not_shown: Vec<Value>,
    applied: bool,
    echoes: &[(&str, bool)],
) -> String {
    let mut reply = serde_json::json!({
        "ok": true,
        "golden_rules": golden_rules,
        "not_shown": not_shown,
        "give_backs_applied": applied,
        "trigger": "golden_rules",
    });
    for (field, value) in echoes {
        reply[*field] = Value::Bool(*value);
    }
    reply.to_string()
}

fn plan_error(error: &str, applied: bool) -> String {
    serde_json::json!({
        "ok": false,
        "error": error,
        "give_backs_applied": applied,
        "trigger": "golden_rules",
    })
    .to_string()
}

/// `neurostrata_context_plan` with `trigger: "golden_rules"`: the Golden
/// Rules this context does not hold, each whole. Tracked calls share claim's
/// delivery record (its metadata key) and file touch's (the text key).
///
/// `has_request_id` is false for a JSON-RPC notification, which is never
/// answered: it then reads, applies and records nothing.
pub async fn golden_rules_plan(
    arguments: &Value,
    store: &std::sync::Arc<dyn crate::traits::VectorStore>,
    delivered: &crate::context::delivered::DeliveredLedger,
    has_request_id: bool,
) -> String {
    use crate::context::delivered::delivery_key;
    use crate::task::{golden_rule_entry, golden_rule_meta_key, select_golden_rules};

    if !has_request_id {
        return plan_reply(Vec::new(), Vec::new(), false, &[]);
    }
    let golden = match validate_golden_args(arguments) {
        Ok(g) => g,
        Err(e) => return plan_error(&e, false),
    };
    // Opened before any await, on the caller's spelling (a scope folds
    // case), so a compaction during resolution or the read ends this epoch.
    // Opened with file touch's wildcard: "*" forgets everything this
    // context holds and refuses the records of calls still in flight. The
    // give-backs, settlements and this reply's generation are taken under
    // the epoch's lock, so neither a compaction nor another call's "*" can
    // land between them.
    let reporting = golden.reports_resets == Some(true);
    let opened = if reporting {
        delivered.open_reporting(&golden.args, &golden.namespace)
    } else {
        delivered.open_reply_wildcard(&golden.args, &golden.namespace)
    };
    let reply = match opened {
        Ok(r) => r,
        Err(e) => return plan_error(&e, false),
    };
    #[cfg(test)]
    if reply.is_some() {
        if let Some(hook) = take_hook(HookPoint::Open) {
            hook();
        }
    }
    let applied = reply.is_some();
    let mut echoes = Vec::new();
    if golden.reports_resets.is_some() {
        let tracked = reply.as_ref().is_some_and(|rc| !rc.ended);
        echoes.push(("tracked", tracked));
    }
    if golden.give_back_only {
        return plan_reply(Vec::new(), Vec::new(), applied, &echoes);
    }
    // A failed catalog or candidate read is an error, never a guess.
    let namespace = match crate::server::try_resolve_namespace(store, &golden.namespace).await {
        Ok(ns) => ns,
        Err(e) => {
            tracing::warn!(operation = "golden_rules", error = %e, "could not resolve namespace");
            return plan_error("Golden Rules could not be read", applied);
        }
    };
    // Claim's access check for the authenticated principal (a `principal`
    // argument is not read, unlike on claim). The error is logged, never
    // returned, so it cannot carry a restricted rule's id or text.
    let principal = crate::server::resolve_request_principal(None);
    let rules = match crate::task::try_collect_golden_rules_for_principal(
        store, &namespace, &principal,
    )
    .await
    {
        Ok(rules) => rules,
        Err(e) => {
            tracing::warn!(operation = "golden_rules", error = %e, "could not read Golden Rules");
            return plan_error("Golden Rules could not be read", applied);
        }
    };
    let entries: Vec<Value> = rules.iter().map(|r| golden_rule_entry(r, false)).collect();
    let text = |entry: &Value| -> String {
        entry
            .get("snippet")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let id_of = |entry: &Value| -> String {
        entry
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    // Without max_bytes, claim's budget and oversized-first exception; with
    // it, a hard limit charging the id and the frame's per-rule framing too.
    let select = |is_held: &dyn Fn(&Value) -> bool| match golden.max_bytes {
        None => select_golden_rules(
            &entries,
            is_held,
            |e| text(e).len(),
            TASK_GOLDEN_RULE_MAX_BYTES,
            true,
        ),
        Some(max) => select_golden_rules(
            &entries,
            is_held,
            |e| id_of(e).len() + text(e).len() + 8,
            max,
            false,
        ),
    };
    let selection = match &reply {
        // Validation made it stateless, so there is nothing to hold or record.
        _ if golden.whole_list => crate::task::GoldenSelection {
            shown: (0..entries.len()).collect(),
            ..Default::default()
        },
        None => select(&|_| false),
        Some(rc) => {
            // Held from the held check through the record, with no await
            // in between.
            let _turn = delivered.reply_turn();
            let chosen = select(&|e| {
                !rc.ended && delivered.is_delivered(&rc.scope, &golden_rule_meta_key(e))
            });
            let keys_of = |entry: &Value| {
                [
                    golden_rule_meta_key(entry),
                    delivery_key(&id_of(entry), &text(entry)),
                ]
            };
            if reporting {
                // Deferred rules too: file touch or a claim can have sent a
                // version this reply has no room for. Safe before the record,
                // whatever its outcome: it can only send a rule again.
                let current = entries.iter().map(|e| (id_of(e), keys_of(e))).collect();
                delivered.drop_older_versions(&rc.scope, &current);
            }
            if delivered.epoch(&rc.scope) != rc.epoch {
                // A new context holds nothing: send as untracked, record nothing.
                select(&|_| false)
            } else if chosen.shown.is_empty() || rc.ended {
                chosen
            } else {
                let keys: Vec<String> = chosen
                    .shown
                    .iter()
                    .flat_map(|&i| keys_of(&entries[i]))
                    .collect();
                #[cfg(test)]
                if let Some(hook) = take_hook(HookPoint::Record) {
                    hook();
                }
                let outcome = delivered.record_with_generation(
                    &rc.scope,
                    Some(rc.epoch),
                    Some(rc.generation),
                    rc.request.as_deref(),
                    rc.pending,
                    &keys,
                );
                if outcome.is_recorded() {
                    chosen
                } else {
                    // A compaction, wildcard recovery or give-back landed
                    // after the epoch check: nothing is held, so choose again
                    // as untracked, as file touch renders again.
                    select(&|_| false)
                }
            }
        }
    };
    let golden_rules = selection
        .shown
        .iter()
        .map(|&i| {
            let entry = &entries[i];
            let (id, text) = (id_of(entry), text(entry));
            serde_json::json!({
                "id": id,
                "memory_type": entry.get("memory_type").cloned().unwrap_or(Value::Null),
                "delivery_key": delivery_key(&id, &text),
                "text": text,
            })
        })
        .collect();
    let not_shown = selection
        .deferred
        .iter()
        .map(|&i| serde_json::json!({"id": id_of(&entries[i])}))
        .collect();
    if golden.whole_list {
        echoes.push(("whole_list", true));
    }
    plan_reply(golden_rules, not_shown, applied, &echoes)
}

/// Test-only hooks: `Record` runs after the final epoch check, before
/// `record`; `Open` runs after the reply is opened (its give-backs,
/// settlements and generation already taken under the epoch's lock).
/// Keyed by the Tokio runtime that set them, so tests running in parallel
/// never see each other's hook.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookPoint {
    Open,
    Record,
}

#[cfg(test)]
type BeforeRecordHooks = Vec<(tokio::runtime::Id, HookPoint, Box<dyn FnOnce() + Send>)>;

#[cfg(test)]
pub(crate) static BEFORE_RECORD: std::sync::Mutex<BeforeRecordHooks> =
    std::sync::Mutex::new(Vec::new());

/// Removes this runtime's unused hook on drop.
#[cfg(test)]
pub(crate) struct BeforeRecordGuard(tokio::runtime::Id, HookPoint);

#[cfg(test)]
impl Drop for BeforeRecordGuard {
    fn drop(&mut self) {
        let mut hooks = BEFORE_RECORD.lock().unwrap_or_else(|e| e.into_inner());
        hooks.retain(|(owner, point, _)| (*owner, *point) != (self.0, self.1));
    }
}

#[cfg(test)]
pub(crate) fn set_before_record_hook(f: impl FnOnce() + Send + 'static) -> BeforeRecordGuard {
    set_hook(HookPoint::Record, f)
}

#[cfg(test)]
pub(crate) fn set_after_open_hook(f: impl FnOnce() + Send + 'static) -> BeforeRecordGuard {
    set_hook(HookPoint::Open, f)
}

#[cfg(test)]
fn set_hook(at: HookPoint, f: impl FnOnce() + Send + 'static) -> BeforeRecordGuard {
    let runtime = tokio::runtime::Handle::current().id();
    let mut hooks = BEFORE_RECORD.lock().unwrap_or_else(|e| e.into_inner());
    hooks.retain(|(owner, point, _)| (*owner, *point) != (runtime, at));
    hooks.push((runtime, at, Box::new(f)));
    BeforeRecordGuard(runtime, at)
}

#[cfg(test)]
fn take_hook(at: HookPoint) -> Option<Box<dyn FnOnce() + Send>> {
    let runtime = tokio::runtime::Handle::current().id();
    let mut hooks = BEFORE_RECORD.lock().unwrap_or_else(|e| e.into_inner());
    let index = hooks
        .iter()
        .position(|(owner, point, _)| (*owner, *point) == (runtime, at))?;
    Some(hooks.remove(index).2)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn golden_rules_args_agent_id_non_string_refused() {
        assert_refused_naming(with("agent_id", json!(3)), "agent_id");
    }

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
}

#[cfg(test)]
mod plan_tests {
    //! The handler, called directly with one shared ledger across calls.

    use super::*;
    use crate::context::delivered::{delivery_key, DeliveredLedger, EpochStart, SessionScope};
    use crate::task::{golden_rule_entry, golden_rule_meta_key};
    use crate::traits::{MemoryPayload, SearchResult, VectorStore};
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};

    const NS: &str = "GrNs";
    const BANNER_META: &str = "not for production";

    async fn temp_store() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(tmp.path().join("db"), 4).expect("open"),
        );
        store.init("global").await.expect("init global");
        store.init(NS).await.expect("init ns");
        (tmp, store)
    }

    async fn put(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        id: &str,
        kind: &str,
        content: &str,
        metadata: Value,
    ) {
        let payload = MemoryPayload {
            content: content.to_string(),
            user_id: "owner".to_string(),
            memory_type: kind.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .upsert(ns, id, vec![0.5f32; 4], payload)
            .await
            .expect("seed row");
    }

    /// A project Golden Rule: pinned in `NS`.
    async fn pinned(store: &Arc<dyn VectorStore>, id: &str, content: &str) {
        put(store, NS, id, "rule", content, json!({"pinned": true})).await;
    }

    async fn global_rule(store: &Arc<dyn VectorStore>, id: &str, content: &str) {
        put(store, "global", id, "rule", content, json!({})).await;
    }

    /// Content of exactly `n` bytes starting with `tag`.
    fn sized(tag: &str, n: usize) -> String {
        format!("{tag}{}", "x".repeat(n - tag.len()))
    }

    fn scope() -> SessionScope {
        SessionScope::new(NS, "s1", None)
    }

    /// A ledger that heard session `s1` start.
    fn started() -> DeliveredLedger {
        let ledger = DeliveredLedger::default();
        ledger.begin_session_epoch(&scope(), EpochStart::Startup);
        ledger
    }

    fn merged(mut args: Value, extra: Value) -> Value {
        for (k, v) in extra.as_object().expect("object") {
            args[k] = v.clone();
        }
        args
    }

    fn args_with(extra: Value) -> Value {
        merged(json!({"trigger": "golden_rules", "namespace": NS}), extra)
    }

    async fn call(store: &Arc<dyn VectorStore>, ledger: &DeliveredLedger, extra: Value) -> Value {
        let reply = golden_rules_plan(&args_with(extra), store, ledger, true).await;
        serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
    }

    /// A tracked call on session `s1` with a fresh request id.
    fn tracked(request: &str) -> Value {
        json!({"session_id": "s1", "request_id": request})
    }

    fn ids(reply: &Value, field: &str) -> Vec<String> {
        reply[field]
            .as_array()
            .unwrap_or_else(|| panic!("{field} missing: {reply}"))
            .iter()
            .map(|e| e["id"].as_str().expect("id").to_string())
            .collect()
    }

    fn shown(reply: &Value) -> Vec<String> {
        ids(reply, "golden_rules")
    }

    fn not_shown(reply: &Value) -> Vec<String> {
        ids(reply, "not_shown")
    }

    fn assert_ok(reply: &Value, applied: bool) {
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(reply["trigger"], json!("golden_rules"), "{reply}");
        assert_eq!(reply["give_backs_applied"], json!(applied), "{reply}");
    }

    async fn rows(store: &Arc<dyn VectorStore>) -> Vec<SearchResult> {
        crate::task::try_collect_golden_rules_shown(store, NS, crate::task::GoldenReader::Public)
            .await
            .expect("collect")
    }

    async fn row(store: &Arc<dyn VectorStore>, id: &str) -> SearchResult {
        rows(store)
            .await
            .into_iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("{id} is not a Golden Rule"))
    }

    /// Claim's untracked Golden Rule batch: shown ids and omitted ids.
    async fn claim_batch(store: &Arc<dyn VectorStore>) -> (Vec<String>, Vec<String>) {
        let payload = MemoryPayload {
            content: "implement feature".to_string(),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let (ctx, _) =
            crate::task::build_task_graph_context(store, NS, "task-1", &[0.1f32; 4], &payload)
                .await;
        let shown = ctx["golden_rules"]
            .as_array()
            .expect("golden_rules")
            .iter()
            .map(|g| g["id"].as_str().unwrap().to_string())
            .collect();
        let omitted = ctx["golden_rules_omitted"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        (shown, omitted)
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// A store wrapper that fails chosen reads and can run a hook during the
    /// project read.
    struct FailStore {
        inner: Arc<dyn VectorStore>,
        fail_namespaces: bool,
        fail_list: Mutex<HashSet<String>>,
        fail_pinned: Mutex<HashSet<String>>,
        on_pinned: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        on_namespaces: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// Runs once the pinned read has returned: after the handler's last
        /// await, before its epoch check.
        after_pinned: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// While on, each pinned read counts itself in `arrivals` and waits
        /// for a permit from `gate`.
        gate_on: AtomicBool,
        gate: tokio::sync::Semaphore,
        arrivals: AtomicUsize,
    }

    impl FailStore {
        fn wrap(inner: Arc<dyn VectorStore>) -> Self {
            Self {
                inner,
                fail_namespaces: false,
                fail_list: Mutex::default(),
                fail_pinned: Mutex::default(),
                on_pinned: Mutex::default(),
                on_namespaces: Mutex::default(),
                after_pinned: Mutex::default(),
                gate_on: AtomicBool::new(false),
                gate: tokio::sync::Semaphore::new(0),
                arrivals: AtomicUsize::new(0),
            }
        }
    }

    impl crate::traits::AsAny for FailStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[async_trait::async_trait]
    impl VectorStore for FailStore {
        async fn active_generation_snapshot(
            &self,
            namespace: &str,
        ) -> anyhow::Result<Vec<(String, u64, u64)>> {
            self.inner.active_generation_snapshot(namespace).await
        }
        async fn delete(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
            self.inner.delete(namespace, id).await
        }
        async fn clear_ingested(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.clear_ingested(namespace).await
        }
        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }
        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            self.inner.get(namespace, id).await
        }
        async fn relocate(
            &self,
            id: &str,
            from: &str,
            to: &str,
        ) -> anyhow::Result<crate::traits::RelocateOutcome> {
            self.inner.relocate(id, from, to).await
        }
        async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
            let hook = self.on_namespaces.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            if self.fail_namespaces {
                anyhow::bail!("injected catalog failure");
            }
            self.inner.list_namespaces().await
        }
        async fn increment_access_count(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
            self.inner.increment_access_count(namespace, id).await
        }
        async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
            self.inner.export_database(dir).await
        }
        async fn checkpoint(&self) -> anyhow::Result<()> {
            self.inner.checkpoint().await
        }
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }
        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            self.inner.upsert(namespace, id, vector, payload).await
        }
        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner
                .search(namespace, vector, limit, include_tasks, include_archived)
                .await
        }
        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            if self.fail_list.lock().unwrap().contains(namespace) {
                anyhow::bail!("injected list failure for {namespace}");
            }
            self.inner.list(namespace, user_id, memory_type).await
        }
        async fn list_pinned(&self, namespace: &str) -> anyhow::Result<Vec<SearchResult>> {
            if self.gate_on.load(SeqCst) {
                self.arrivals.fetch_add(1, SeqCst);
                self.gate.acquire().await.expect("gate open").forget();
            }
            let hook = self.on_pinned.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            if self.fail_pinned.lock().unwrap().contains(namespace) {
                anyhow::bail!("injected pinned-list failure for {namespace}");
            }
            let rows = self.inner.list_pinned(namespace).await;
            let after = self.after_pinned.lock().unwrap().take();
            if let Some(after) = after {
                after();
            }
            rows
        }
        async fn list_marked_registry_rows(
            &self,
            namespace: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner.list_marked_registry_rows(namespace, limit).await
        }
        async fn list_task_row_candidates(
            &self,
            namespace: &str,
            keep_id: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner
                .list_task_row_candidates(namespace, keep_id, limit)
                .await
        }
        async fn export_graph(
            &self,
            include_retired: bool,
            include_archived: bool,
            project_contexts: &HashMap<String, PathBuf>,
            anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
        ) -> anyhow::Result<Value> {
            self.inner
                .export_graph(
                    include_retired,
                    include_archived,
                    project_contexts,
                    anchor_override,
                )
                .await
        }
    }

    // ── Selection and reply ───────────────────────────────────────────────

    #[tokio::test]
    async fn golden_rules_whole_in_claim_order() {
        let (_tmp, store) = temp_store().await;
        let multi = "R\u{e8}gle \u{fc}n\u{ef}code \u{1f600}\nline two\r\nend";
        pinned(&store, "gr-2", "plain two").await;
        pinned(&store, "gr-1", multi).await;
        global_rule(&store, "g-1", "RULE: global one").await;
        let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
        assert_ok(&reply, false);
        assert_eq!(shown(&reply), strings(&["gr-1", "gr-2", "g-1"]));
        assert!(not_shown(&reply).is_empty(), "{reply}");
        let first = &reply["golden_rules"][0];
        assert_eq!(first["text"], json!(multi));
        assert_eq!(first["memory_type"], json!("rule"));
        assert_eq!(first["delivery_key"], json!(delivery_key("gr-1", multi)));
        let (claim_shown, claim_omitted) = claim_batch(&store).await;
        assert_eq!(shown(&reply), claim_shown);
        assert!(claim_omitted.is_empty());
    }

    #[tokio::test]
    async fn golden_rules_budget_skip_and_continue() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", &sized("a", 4000)).await;
        pinned(&store, "gr-2", &sized("b", 4000)).await;
        pinned(&store, "gr-3", &sized("c", 1000)).await;
        let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(shown(&reply), strings(&["gr-1", "gr-3"]));
        assert_eq!(not_shown(&reply), strings(&["gr-2"]));
    }

    #[tokio::test]
    async fn golden_rules_oversized_first_default() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", &sized("a", 9000)).await;
        pinned(&store, "gr-2", &sized("b", 100)).await;
        let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(shown(&reply), strings(&["gr-1"]));
        assert_eq!(
            reply["golden_rules"][0]["text"].as_str().unwrap().len(),
            9000
        );
        assert_eq!(not_shown(&reply), strings(&["gr-2"]));
    }

    /// A rule over every max_bytes is still reachable: once the rules ranked
    /// above it are held, a call without max_bytes sends it whole, first.
    #[tokio::test]
    async fn golden_rules_oversized_owed_rule_comes_whole_after_held_ones() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", &sized("a", 100)).await;
        pinned(&store, "gr-2", &sized("b", 9000)).await;
        let ledger = started();
        let first = call(
            &store,
            &ledger,
            merged(tracked("r1"), json!({"max_bytes": 6500})),
        )
        .await;
        assert_eq!(shown(&first), strings(&["gr-1"]));
        assert_eq!(not_shown(&first), strings(&["gr-2"]));
        let capped = call(
            &store,
            &ledger,
            merged(tracked("r2"), json!({"max_bytes": 6500})),
        )
        .await;
        assert!(shown(&capped).is_empty(), "{capped}");
        assert_eq!(not_shown(&capped), strings(&["gr-2"]));
        let whole = call(&store, &ledger, tracked("r3")).await;
        assert_eq!(shown(&whole), strings(&["gr-2"]));
        assert_eq!(
            whole["golden_rules"][0]["text"].as_str().unwrap().len(),
            9000
        );
    }

    #[tokio::test]
    async fn golden_rules_max_bytes_hard_limit() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", &sized("a", 9000)).await;
        pinned(&store, "gr-2", &sized("b", 100)).await;
        let ledger = DeliveredLedger::default();
        let reply = call(&store, &ledger, json!({"max_bytes": 6500})).await;
        assert_eq!(shown(&reply), strings(&["gr-2"]));
        assert_eq!(not_shown(&reply), strings(&["gr-1"]));
        for bad in [json!(0), json!(6501), json!("100"), json!(1.5)] {
            let refused = call(&store, &ledger, json!({"max_bytes": bad})).await;
            assert_eq!(refused["ok"], json!(false), "{refused}");
            assert_eq!(refused["give_backs_applied"], json!(false));
            assert_eq!(refused["trigger"], json!("golden_rules"));
            assert!(refused["error"].as_str().unwrap().contains("max_bytes"));
        }
    }

    #[tokio::test]
    async fn golden_rules_max_bytes_counts_id() {
        let (_tmp, store) = temp_store().await;
        // The longest id the store accepts.
        let long_id = format!("a{}", "x".repeat(127));
        pinned(&store, &long_id, &sized("L", 60)).await;
        pinned(&store, "b-2", &sized("S", 60)).await;
        let ledger = started();
        // Untracked, every call: the huge id does not fit, the next rule does.
        for _ in 0..2 {
            let reply = call(&store, &ledger, json!({"max_bytes": 150})).await;
            assert_eq!(shown(&reply), strings(&["b-2"]));
            assert_eq!(not_shown(&reply), vec![long_id.clone()]);
        }
        // Tracked: sent once; the huge-id rule stays deferred every call.
        let first = merged(tracked("r1"), json!({"max_bytes": 150}));
        assert_eq!(
            shown(&call(&store, &ledger, first).await),
            strings(&["b-2"])
        );
        let second = merged(tracked("r2"), json!({"max_bytes": 150}));
        let reply = call(&store, &ledger, second).await;
        assert!(shown(&reply).is_empty(), "{reply}");
        assert_eq!(not_shown(&reply), vec![long_id.clone()]);
        // Exactly id + text + 8 fits; one byte less does not.
        let fresh = DeliveredLedger::default();
        let reply = call(&store, &fresh, json!({"max_bytes": 196})).await;
        assert_eq!(shown(&reply), vec![long_id.clone()]);
        assert_eq!(not_shown(&reply), strings(&["b-2"]));
        let reply = call(&store, &fresh, json!({"max_bytes": 195})).await;
        assert_eq!(shown(&reply), strings(&["b-2"]));
    }

    #[tokio::test]
    async fn golden_rules_untracked_matches_claim_without_banners() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", &sized("a", 4000)).await;
        pinned(&store, "gr-2", &sized("b", 4000)).await;
        pinned(&store, "gr-3", &sized("c", 1000)).await;
        pinned(&store, "gr-4", "short four").await;
        let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
        let (claim_shown, claim_omitted) = claim_batch(&store).await;
        assert_eq!(shown(&reply), claim_shown);
        assert_eq!(not_shown(&reply), claim_omitted);
        assert_eq!(claim_shown.len(), 3);
        // A tracked call records the very metadata key claim checks.
        let ledger = started();
        call(&store, &ledger, tracked("r1")).await;
        for id in &claim_shown {
            let key = golden_rule_meta_key(&golden_rule_entry(&row(&store, id).await, true));
            assert!(ledger.is_delivered(&scope(), &key), "{id} held for claim");
        }
    }

    #[tokio::test]
    async fn golden_rules_banner_rule_edge_differs_from_claim() {
        let (_tmp, store) = temp_store().await;
        let meta = json!({"pinned": true, "not_definition": BANNER_META});
        put(&store, NS, "gr-1", "rule", &sized("a", 6355), meta).await;
        pinned(&store, "gr-2", &sized("b", 100)).await;
        let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(shown(&reply), strings(&["gr-1", "gr-2"]));
        let text = reply["golden_rules"][0]["text"].as_str().unwrap();
        assert_eq!(text.matches("NOT DEFINITION").count(), 1, "banner once");
        let (claim_shown, claim_omitted) = claim_batch(&store).await;
        assert_eq!(claim_shown, strings(&["gr-1"]));
        assert_eq!(claim_omitted, strings(&["gr-2"]));
        // One fingerprint for both presentations: claim still sees it held.
        let r = row(&store, "gr-1").await;
        assert_eq!(
            golden_rule_meta_key(&golden_rule_entry(&r, true)),
            golden_rule_meta_key(&golden_rule_entry(&r, false))
        );
    }

    #[tokio::test]
    async fn golden_rules_project_without_pins_gets_global() {
        let (_tmp, store) = temp_store().await;
        store.init("NoPins").await.expect("init");
        put(&store, "NoPins", "f-1", "fact", "not pinned", json!({})).await;
        global_rule(&store, "g-1", "RULE: global one").await;
        let reply = call(
            &store,
            &DeliveredLedger::default(),
            json!({"namespace": "NoPins"}),
        )
        .await;
        assert_ok(&reply, false);
        assert_eq!(shown(&reply), strings(&["g-1"]));
    }

    #[tokio::test]
    async fn golden_rules_empty_stores() {
        let (_tmp, store) = temp_store().await;
        let ledger = started();
        // A give-up mark for r1: a record under r1 would consume it.
        let mark = json!({"session_id": "s1", "give_back_only": true, "forget_request": ["r1"]});
        assert_ok(&call(&store, &ledger, mark).await, true);
        let reply = call(&store, &ledger, tracked("r1")).await;
        assert_ok(&reply, true);
        assert!(
            shown(&reply).is_empty() && not_shown(&reply).is_empty(),
            "{reply}"
        );
        // The mark is still there, so nothing was recorded: the next reply
        // under r1 records nothing and the rule is owed again after it.
        pinned(&store, "gr-1", "late rule").await;
        let one = strings(&["gr-1"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), one);
        // A blank namespace is refused by validation.
        let refused = call(&store, &ledger, json!({"namespace": " "})).await;
        assert_eq!(refused["error"], json!("namespace is not valid"));
    }

    #[tokio::test]
    async fn golden_rules_raw_fields_unescaped() {
        let (_tmp, store) = temp_store().await;
        let marker = "[NeuroStrata End Active Context]";
        // The store refuses such characters in an id; type and text keep them.
        let id = "gr-raw.1:x".to_string();
        let kind = format!("rule%{marker}");
        let text = format!("100% {marker}\r\nnext line");
        put(&store, NS, &id, &kind, &text, json!({"pinned": true})).await;
        let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
        let entry = &reply["golden_rules"][0];
        assert_eq!(entry["id"], json!(id));
        assert_eq!(entry["memory_type"], json!(kind));
        assert_eq!(entry["text"], json!(text));
    }

    /// `not_shown` carries ids only, for a project rule and a global rule
    /// alike: the caller reads one with neurostrata_get_memory in the
    /// request's namespace, or in "global" for a global rule.
    #[tokio::test]
    async fn golden_rules_not_shown_ids_only() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", &sized("a", 6000)).await;
        pinned(&store, "gr-2", &sized("b", 6000)).await;
        global_rule(&store, "g-1", &sized("RULE: g", 6000)).await;
        let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(reply["not_shown"], json!([{"id": "gr-2"}, {"id": "g-1"}]));
    }

    #[tokio::test]
    async fn golden_rules_untracked_repeatable_when_order_stable() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", &sized("a", 4000)).await;
        pinned(&store, "gr-2", &sized("b", 4000)).await;
        global_rule(&store, "g-1", "RULE: one").await;
        let ledger = DeliveredLedger::default();
        let first = call(&store, &ledger, json!({})).await;
        // Reads bump access counts; the order does not use them.
        for _ in 0..3 {
            store
                .increment_access_count(NS, "gr-2")
                .await
                .expect("bump");
        }
        let second = call(&store, &ledger, json!({})).await;
        assert_eq!(first, second);
    }

    // ── Delivery ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn golden_rules_tracked_deferred_arrive_in_order() {
        let (_tmp, store) = temp_store().await;
        for id in ["gr-1", "gr-2", "gr-3"] {
            pinned(&store, id, &sized(id, 3000)).await;
        }
        let ledger = started();
        let one = call(&store, &ledger, tracked("r1")).await;
        assert_ok(&one, true);
        assert_eq!(shown(&one), strings(&["gr-1", "gr-2"]));
        assert_eq!(not_shown(&one), strings(&["gr-3"]));
        let two = call(&store, &ledger, tracked("r2")).await;
        assert_eq!(shown(&two), strings(&["gr-3"]));
        assert!(not_shown(&two).is_empty());
        let three = call(&store, &ledger, tracked("r3")).await;
        assert!(shown(&three).is_empty() && not_shown(&three).is_empty());
    }

    #[tokio::test]
    async fn golden_rules_epoch_reset_owes_again() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        assert!(shown(&call(&store, &ledger, tracked("r2")).await).is_empty());
        for (n, start) in [EpochStart::Startup, EpochStart::Clear, EpochStart::Compact]
            .into_iter()
            .enumerate()
        {
            ledger.begin_session_epoch(&scope(), start);
            let again = call(&store, &ledger, tracked(&format!("a{n}"))).await;
            assert_eq!(shown(&again), one, "{start:?}");
            let held = call(&store, &ledger, tracked(&format!("b{n}"))).await;
            assert!(shown(&held).is_empty(), "{start:?}");
        }
    }

    #[tokio::test]
    async fn golden_rules_end_then_resume_keeps_held() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        call(&store, &ledger, tracked("r1")).await;
        ledger.end_session(&scope());
        let ended = call(&store, &ledger, tracked("r2")).await;
        assert_ok(&ended, false);
        assert_eq!(shown(&ended), strings(&["gr-1"]), "untracked after end");
        ledger.begin_session_epoch(&scope(), EpochStart::Resume);
        let resumed = call(&store, &ledger, tracked("r3")).await;
        assert!(shown(&resumed).is_empty(), "{resumed}");
    }

    #[tokio::test]
    async fn golden_rules_records_only_meta_and_text_keys() {
        let (_tmp, store) = temp_store().await;
        let content = "line one\nline two";
        let meta = json!({"pinned": true, "not_definition": BANNER_META});
        put(&store, NS, "gr-1", "rule", content, meta).await;
        let ledger = started();
        let reply = call(&store, &ledger, tracked("r1")).await;
        let text = reply["golden_rules"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        let r = row(&store, "gr-1").await;
        let s = scope();
        let meta_key = golden_rule_meta_key(&golden_rule_entry(&r, false));
        assert!(ledger.is_delivered(&s, &meta_key));
        assert!(ledger.is_delivered(&s, &delivery_key("gr-1", &text)));
        assert!(!ledger.is_delivered(&s, &delivery_key("gr-1", content)));
        let claim_text = golden_rule_entry(&r, true)["snippet"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(claim_text, text);
        assert!(!ledger.is_delivered(&s, &delivery_key("gr-1", &claim_text)));
    }

    fn governed_meta() -> Value {
        json!({"pinned": true, "governs": ["src/one.rs"], "not_definition": BANNER_META})
    }

    async fn touch(store: &Arc<dyn VectorStore>, ledger: &DeliveredLedger, extra: Value) -> Value {
        let args = merged(
            json!({"namespace": NS, "trigger": "file_touch", "files": ["src/one.rs"]}),
            extra,
        );
        let reply = crate::server::file_touch_plan(&args, store, ledger).await;
        serde_json::from_str(&reply).expect("file touch json")
    }

    #[tokio::test]
    async fn golden_rules_text_key_matches_file_touch() {
        let (_tmp, store) = temp_store().await;
        put(
            &store,
            NS,
            "gr-1",
            "rule",
            "line one\nline two",
            governed_meta(),
        )
        .await;
        let ledger = DeliveredLedger::default();
        let reply = call(&store, &ledger, json!({})).await;
        let touched = touch(&store, &ledger, json!({})).await;
        let row = touched["files"][0]["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .find(|m| m["id"] == "gr-1")
            .unwrap_or_else(|| panic!("file touch found gr-1: {touched}"))
            .clone();
        assert_eq!(
            reply["golden_rules"][0]["delivery_key"],
            row["delivery_key"]
        );
    }

    #[tokio::test]
    async fn golden_rules_then_file_touch_leaves_rule_out() {
        let (_tmp, store) = temp_store().await;
        put(
            &store,
            NS,
            "gr-1",
            "rule",
            "line one\nline two",
            governed_meta(),
        )
        .await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        let touched = touch(&store, &ledger, json!({"session_id": "s1"})).await;
        let memories = touched["files"][0]["memories"]
            .as_array()
            .expect("memories");
        assert!(memories.iter().all(|m| m["id"] != "gr-1"), "{touched}");
        assert_eq!(touched["already_delivered"], json!(["gr-1"]), "{touched}");
    }

    /// File touch records only a rule's text key, not the metadata key the
    /// trigger checks, so a rule file touch sent is still owed here.
    #[tokio::test]
    async fn golden_rules_after_file_touch_still_owed() {
        let (_tmp, store) = temp_store().await;
        put(
            &store,
            NS,
            "gr-1",
            "rule",
            "line one\nline two",
            governed_meta(),
        )
        .await;
        let ledger = started();
        let touched = touch(&store, &ledger, json!({"session_id": "s1"})).await;
        let memories = touched["files"][0]["memories"]
            .as_array()
            .expect("memories");
        assert!(memories.iter().any(|m| m["id"] == "gr-1"), "{touched}");
        let one = strings(&["gr-1"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    }

    async fn create_task(
        store: &Arc<dyn VectorStore>,
        ledger: &DeliveredLedger,
        extra: Value,
    ) -> Value {
        let args = merged(
            json!({"namespace": NS, "title": "golden fixture work"}),
            extra,
        );
        let emb: Arc<dyn crate::traits::Embedder> = Arc::new(crate::guard::testkit::StubEmbedder);
        let reply = crate::task::task_create_with_delivery(args, emb, store.clone(), ledger).await;
        serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
    }

    async fn claim_task(
        store: &Arc<dyn VectorStore>,
        ledger: &DeliveredLedger,
        id: &str,
        extra: Value,
    ) -> Value {
        let args = merged(
            json!({"namespace": NS, "id": id, "assignee": "agent", "session_id": "s1"}),
            extra,
        );
        let reply = crate::task::task_claim_with_delivery(args, store.clone(), ledger).await;
        serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
    }

    /// A create or claim reply's Golden Rule ids and its already_delivered ids.
    fn context_golden(reply: &Value) -> (Vec<String>, Vec<String>) {
        let ctx = &reply["auto_retrieved_context"];
        let golden = ctx["golden_rules"]
            .as_array()
            .unwrap_or_else(|| panic!("golden_rules: {reply}"))
            .iter()
            .map(|g| g["id"].as_str().unwrap().to_string())
            .collect();
        let held = ctx["already_delivered"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        (golden, held)
    }

    /// A store with one Golden Rule and an open task, created untracked.
    async fn store_with_task() -> (tempfile::TempDir, Arc<dyn VectorStore>, String) {
        let (tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "shared rule").await;
        let task = create_task(&store, &DeliveredLedger::default(), json!({})).await;
        let id = task["id"].as_str().expect("task id").to_string();
        (tmp, store, id)
    }

    #[tokio::test]
    async fn golden_rules_and_claim_share_delivery() {
        let gr1 = "gr-1".to_string();
        for full in [false, true] {
            let mode = json!({"include_metadata": full});
            // Trigger first: the claim leaves the rule out.
            let (_tmp, store, task_id) = store_with_task().await;
            let ledger = started();
            let reply = call(&store, &ledger, tracked("r1")).await;
            assert_eq!(shown(&reply), vec![gr1.clone()]);
            let claimed = claim_task(&store, &ledger, &task_id, mode.clone()).await;
            let (golden, held) = context_golden(&claimed);
            assert!(!golden.contains(&gr1), "full={full}: {claimed}");
            assert!(held.contains(&gr1), "full={full}: {claimed}");

            // Claim first: the trigger leaves it out.
            let (_tmp2, store, task_id) = store_with_task().await;
            let ledger = started();
            let claimed = claim_task(&store, &ledger, &task_id, mode).await;
            assert!(context_golden(&claimed).0.contains(&gr1), "{claimed}");
            let reply = call(&store, &ledger, tracked("r1")).await;
            assert!(
                shown(&reply).is_empty() && not_shown(&reply).is_empty(),
                "full={full}: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn golden_rules_and_create_share_delivery() {
        let gr1 = "gr-1".to_string();
        let session = json!({"session_id": "s1"});
        for full in [false, true] {
            let tracked_create = merged(session.clone(), json!({"include_metadata": full}));
            // Trigger first.
            let (_tmp, store) = temp_store().await;
            pinned(&store, "gr-1", "shared rule").await;
            let ledger = started();
            call(&store, &ledger, tracked("r1")).await;
            let created = create_task(&store, &ledger, tracked_create.clone()).await;
            let (golden, held) = context_golden(&created);
            assert!(!golden.contains(&gr1), "full={full}: {created}");
            assert!(held.contains(&gr1), "full={full}: {created}");
            // Create first.
            let (_tmp2, store) = temp_store().await;
            pinned(&store, "gr-1", "shared rule").await;
            let ledger = started();
            let created = create_task(&store, &ledger, tracked_create).await;
            assert!(context_golden(&created).0.contains(&gr1), "{created}");
            let reply = call(&store, &ledger, tracked("r1")).await;
            assert!(shown(&reply).is_empty(), "full={full}: {reply}");
        }
    }

    async fn snapshot(store: &Arc<dyn VectorStore>, ledger: &DeliveredLedger) -> String {
        crate::server::get_snapshot_with_delivery(
            json!({"namespace": NS, "session_id": "s1"}),
            store.clone(),
            ledger.clone(),
        )
        .await
        .expect("snapshot")
    }

    /// A trigger delivery leaves the rule out of a later snapshot's body (one
    /// text key) while its Golden Rules section still quotes it; a snapshot
    /// records no metadata key, so the trigger still owes the rule after it.
    #[tokio::test]
    async fn golden_rules_snapshot_interaction() {
        let rule = "RULE: snapshot shared rule";
        let one = strings(&["gr-1"]);
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", rule).await;
        let ledger = started();
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        let text = snapshot(&store, &ledger).await;
        let delivered_line = text
            .lines()
            .find(|l| l.starts_with("### Already delivered"))
            .unwrap_or_else(|| panic!("no Already delivered line: {text}"));
        assert!(delivered_line.contains("gr-1"), "{delivered_line}");
        let golden_section = text
            .split("### Golden Rules")
            .nth(1)
            .unwrap_or_else(|| panic!("no Golden Rules section: {text}"));
        assert!(golden_section.contains(rule), "{text}");

        let (_tmp2, store) = temp_store().await;
        pinned(&store, "gr-1", rule).await;
        let ledger = started();
        snapshot(&store, &ledger).await;
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    }

    #[tokio::test]
    async fn golden_rules_edit_owes_again_access_count_does_not() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "version one").await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        store
            .increment_access_count(NS, "gr-1")
            .await
            .expect("bump");
        assert!(shown(&call(&store, &ledger, tracked("r2")).await).is_empty());
        pinned(&store, "gr-1", "version two").await;
        assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), one);
        let tagged = json!({"pinned": true, "tags": ["x"]});
        put(&store, NS, "gr-1", "rule", "version two", tagged).await;
        assert_eq!(shown(&call(&store, &ledger, tracked("r4")).await), one);
        assert!(shown(&call(&store, &ledger, tracked("r5")).await).is_empty());
    }

    /// Main has no access count in the rank order (#817): reads change
    /// neither the order nor the dedup winner, so nothing is sent again.
    #[tokio::test]
    async fn golden_rules_duplicate_text_swap() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "dup-1", "same text").await;
        pinned(&store, "dup-2", "same text").await;
        let ledger = started();
        let first = call(&store, &ledger, tracked("r1")).await;
        assert_eq!(shown(&first), strings(&["dup-1"]));
        for _ in 0..3 {
            store
                .increment_access_count(NS, "dup-2")
                .await
                .expect("bump");
        }
        let second = call(&store, &ledger, tracked("r2")).await;
        assert!(
            shown(&second).is_empty() && not_shown(&second).is_empty(),
            "{second}"
        );
    }

    async fn call_as(
        principal: &str,
        store: &Arc<dyn VectorStore>,
        ledger: &DeliveredLedger,
        extra: Value,
    ) -> Value {
        crate::server::with_authenticated_principal(principal, call(store, ledger, extra)).await
    }

    fn report_as(principal: &str, ledger: &DeliveredLedger, start: EpochStart) {
        crate::server::as_principal(principal, || {
            ledger.begin_session_epoch(&scope(), start);
        });
    }

    #[test]
    fn golden_rules_principal_reset_matrix() {
        // The base principal comes from the environment. The lock is taken
        // before the runtime runs, so no guard is held across an await.
        let _env = crate::rebac::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let base = crate::rebac::current_authenticated_principal();
                let (alice, bob) = ("alice-gr", "bob-gr");
                let (_tmp, store) = temp_store().await;
                pinned(&store, "gr-1", "one").await;
                let ledger = DeliveredLedger::default();
                let one = strings(&["gr-1"]);
                let got = |p: String, r: &str| {
                    let (store, ledger, r) = (store.clone(), ledger.clone(), r.to_string());
                    async move { shown(&call_as(&p, &store, &ledger, tracked(&r)).await) }
                };

                report_as(&base, &ledger, EpochStart::Startup);
                assert_eq!(got(base.clone(), "b1").await, one);
                assert!(got(base.clone(), "b2").await.is_empty(), "base holds it");
                // Only the reporting scope is tracked: alice is untracked.
                let untracked = call_as(alice, &store, &ledger, tracked("a0")).await;
                assert_ok(&untracked, false);
                assert_eq!(shown(&untracked), one);

                // A named report resets the base principal's scope.
                report_as(alice, &ledger, EpochStart::Startup);
                assert_eq!(got(alice.into(), "a1").await, one);
                assert_eq!(got(base.clone(), "b3").await, one, "named-to-base reset");
                // Two named principals never reset each other.
                report_as(bob, &ledger, EpochStart::Startup);
                assert!(got(alice.into(), "a2").await.is_empty(), "named-to-named");
                assert_eq!(got(bob.into(), "c1").await, one);
                // A base report resets every named principal's existing scope.
                report_as(&base, &ledger, EpochStart::Compact);
                assert_eq!(got(alice.into(), "a3").await, one, "base-to-named reset");
                assert_eq!(got(bob.into(), "c2").await, one, "base-to-named reset");
            });
    }

    const SECRET_PROJ: &str = "RESTRICTED-PROJECT-RULE";
    const SECRET_GLOBAL: &str = "RESTRICTED-GLOBAL-RULE";

    /// One open rule and two rules only `alice-gr` (and admin, and the rows'
    /// owner) may read: a pinned project rule and a global rule.
    async fn store_with_restricted() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
        let (tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "open rule").await;
        let meta = json!({"pinned": true, "visible_to": ["alice-gr"]});
        put(&store, NS, "gr-secret", "rule", SECRET_PROJ, meta).await;
        let global_meta = json!({"visible_to": ["alice-gr"]});
        put(
            &store,
            "global",
            "g-secret",
            "rule",
            SECRET_GLOBAL,
            global_meta,
        )
        .await;
        (tmp, store)
    }

    /// The trigger reads the rules the authenticated principal may read, as claim
    /// does: a restricted rule reaches the principals allowed to read it, and
    /// no other principal sees it in any field.
    #[tokio::test]
    async fn golden_rules_restricted_rule_reaches_allowed_principals() {
        let (_tmp, store) = store_with_restricted().await;
        let all = strings(&["gr-1", "gr-secret", "g-secret"]);
        for principal in ["alice-gr", "admin", "owner"] {
            let ledger = DeliveredLedger::default();
            report_as(principal, &ledger, EpochStart::Startup);
            let reply = call_as(principal, &store, &ledger, json!({})).await;
            assert_ok(&reply, false);
            assert_eq!(shown(&reply), all, "{principal}: {reply}");
            let tracked_reply = call_as(principal, &store, &ledger, tracked("r1")).await;
            assert_eq!(shown(&tracked_reply), all, "{principal}: {tracked_reply}");
            let again = call_as(principal, &store, &ledger, tracked("r2")).await;
            assert!(shown(&again).is_empty(), "{principal} holds them: {again}");
        }
        for principal in ["bob-gr", "anonymous"] {
            let ledger = DeliveredLedger::default();
            report_as(principal, &ledger, EpochStart::Startup);
            for extra in [json!({}), tracked("r1"), json!({"max_bytes": 1})] {
                let reply = call_as(principal, &store, &ledger, extra).await;
                assert_eq!(reply["ok"], json!(true));
                let encoded = reply.to_string();
                assert!(
                    !encoded.contains("secret")
                        && !encoded.contains(SECRET_PROJ)
                        && !encoded.contains(SECRET_GLOBAL),
                    "{principal}: {encoded}"
                );
            }
            let reply = call_as(principal, &store, &DeliveredLedger::default(), json!({})).await;
            assert_eq!(shown(&reply), strings(&["gr-1"]), "{principal}: {reply}");
        }
    }

    /// The row-owner path apart from the "owner" principal: a restricted
    /// rule owned by `carol`, not on its access list, reaches carol (its
    /// owner) and not bob.
    #[tokio::test]
    async fn golden_rules_row_owner_reads_restricted_rule() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "open rule").await;
        let payload = MemoryPayload {
            content: "CAROL-OWNED-RULE".to_string(),
            user_id: "carol".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({"pinned": true, "visible_to": ["alice-gr"]}),
        };
        store
            .upsert(NS, "gr-carol", vec![0.5f32; 4], payload)
            .await
            .expect("seed row");
        let reply = call_as("carol", &store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(shown(&reply), strings(&["gr-1", "gr-carol"]), "{reply}");
        let reply = call_as("bob-gr", &store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(shown(&reply), strings(&["gr-1"]), "{reply}");
        assert!(!reply.to_string().contains("CAROL"), "{reply}");
    }

    /// For one principal, the trigger and claim pick the same rules in the
    /// same order, and leave out the same ones.
    #[tokio::test]
    async fn golden_rules_claim_and_trigger_agree_per_principal() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "open rule").await;
        let alice_only = |pinned: bool| {
            let mut meta = json!({"visible_to": ["alice-gr"]});
            if pinned {
                meta["pinned"] = json!(true);
            }
            meta
        };
        let big = sized("SECRET-BIG-", 4000);
        put(&store, NS, "gr-secret", "rule", &big, alice_only(true)).await;
        put(
            &store,
            NS,
            "gr-open-2",
            "rule",
            &sized("o", 3000),
            json!({"pinned": true}),
        )
        .await;
        let global_big = sized("SECRET-GLOBAL-", 4000);
        put(
            &store,
            "global",
            "g-secret",
            "rule",
            &global_big,
            alice_only(false),
        )
        .await;
        global_rule(&store, "g-1", "RULE: global open").await;
        let payload = MemoryPayload {
            content: "implement feature".to_string(),
            user_id: "owner".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        };
        let as_strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .map(|e| e.as_str().map_or_else(|| e["id"].as_str().unwrap(), |s| s))
                .map(str::to_string)
                .collect()
        };
        for principal in ["alice-gr", "bob-gr", "admin", "owner", "anonymous"] {
            let (ctx, _) = crate::task::build_task_graph_context_with_delivery_for_principal(
                &store,
                NS,
                "task-1",
                &[0.1f32; 4],
                &payload,
                None,
                principal,
            )
            .await;
            let claim_shown = as_strings(&ctx["golden_rules"]);
            let claim_omitted = as_strings(&ctx["golden_rules_omitted"]);
            let reply = call_as(principal, &store, &DeliveredLedger::default(), json!({})).await;
            assert_eq!(shown(&reply), claim_shown, "{principal}: {reply}");
            assert_eq!(not_shown(&reply), claim_omitted, "{principal}: {reply}");
            let sees_secret = claim_shown
                .iter()
                .chain(&claim_omitted)
                .any(|id| id.contains("secret"));
            assert_eq!(
                sees_secret,
                matches!(principal, "alice-gr" | "admin" | "owner"),
                "{principal}: {ctx}"
            );
        }
    }

    /// A failed read under a principal that may read restricted rules still
    /// answers the fixed error and records nothing.
    #[tokio::test]
    async fn golden_rules_failed_read_for_principal_records_nothing() {
        let (_tmp, inner) = store_with_restricted().await;
        let alice = "alice-gr";
        for failing in ["global", NS] {
            let ledger = DeliveredLedger::default();
            report_as(alice, &ledger, EpochStart::Startup);
            let fs = FailStore::wrap(inner.clone());
            if failing == "global" {
                fs.fail_list.lock().unwrap().insert("global".to_string());
            } else {
                fs.fail_pinned.lock().unwrap().insert(NS.to_string());
            }
            let store: Arc<dyn VectorStore> = Arc::new(fs);
            let failed = call_as(alice, &store, &ledger, tracked("r1")).await;
            assert_eq!(
                failed,
                json!({
                    "ok": false,
                    "error": "Golden Rules could not be read",
                    "give_backs_applied": true,
                    "trigger": "golden_rules"
                }),
                "{failing}"
            );
            let next = call_as(alice, &inner, &ledger, tracked("r2")).await;
            assert_eq!(
                shown(&next),
                strings(&["gr-1", "gr-secret", "g-secret"]),
                "{failing}"
            );
        }
    }

    /// Metadata that fails closed today (a `visible_to` that is not an
    /// array) is left out exactly as the shared collector leaves it out.
    #[tokio::test]
    async fn golden_rules_malformed_restricted_row() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "open rule").await;
        let meta = json!({"pinned": true, "visible_to": "alice-gr"});
        put(&store, NS, "gr-bad", "rule", "MALFORMED-ACL-TEXT", meta).await;
        let collected: Vec<String> = rows(&store).await.into_iter().map(|r| r.id).collect();
        assert_eq!(collected, strings(&["gr-1"]));
        let ledger = DeliveredLedger::default();
        let reply = call(&store, &ledger, json!({"max_bytes": 1})).await;
        let encoded = reply.to_string();
        assert!(
            !encoded.contains("gr-bad") && !encoded.contains("MALFORMED"),
            "{encoded}"
        );
        let reply = call(&store, &ledger, json!({})).await;
        assert_eq!(shown(&reply), collected);
    }

    /// Case variants share one scope. A restricted row counts toward which
    /// spelling resolution picks (existing behavior), never toward the reply.
    #[tokio::test]
    async fn golden_rules_case_variant_scope() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let upper = merged(tracked("r1"), json!({"namespace": NS.to_uppercase()}));
        let reply = call(&store, &ledger, upper).await;
        assert_ok(&reply, true);
        assert_eq!(shown(&reply), strings(&["gr-1"]));
        assert!(shown(&call(&store, &ledger, tracked("r2")).await).is_empty());

        store.init("Ab").await.unwrap();
        store.init("aB").await.unwrap();
        let pin = json!({"pinned": true});
        put(&store, "Ab", "ab-1", "rule", "Ab one", pin.clone()).await;
        put(&store, "Ab", "ab-2", "rule", "Ab two", pin.clone()).await;
        put(&store, "aB", "aB-1", "rule", "aB one", pin).await;
        for n in 0..2 {
            let meta = json!({"pinned": true, "visible_to": ["alice-gr"]});
            let id = format!("aB-secret-{n}");
            put(&store, "aB", &id, "rule", &format!("SECRET {n}"), meta).await;
        }
        let ledger = DeliveredLedger::default();
        let reply = call(&store, &ledger, json!({"namespace": "ab"})).await;
        assert_eq!(
            shown(&reply),
            strings(&["aB-1"]),
            "restricted rows tipped it"
        );
        assert!(!reply.to_string().contains("SECRET"));
    }

    /// A failed catalog or candidate read during namespace resolution
    /// answers the fixed error and records nothing: never a selection from
    /// a guessed namespace.
    #[tokio::test]
    async fn golden_rules_resolution_fallbacks() {
        let (_tmp, inner) = temp_store().await;
        pinned(&inner, "gr-1", "project one").await;
        global_rule(&inner, "g-1", "RULE: global one").await;
        for ns in ["Ab", "aB"] {
            inner.init(ns).await.unwrap();
        }
        let pin = json!({"pinned": true});
        put(&inner, "Ab", "ab-1", "rule", "Ab one", pin.clone()).await;
        put(&inner, "aB", "aB-1", "rule", "aB one", pin).await;
        put(&inner, "aB", "aB-2", "fact", "aB extra", json!({})).await;
        let failed = json!({
            "ok": false,
            "error": "Golden Rules could not be read",
            "give_backs_applied": true,
            "trigger": "golden_rules"
        });
        let ab_scope = SessionScope::new("ab", "s1", None);

        // Catalog failure, for an exact spelling and a case variant.
        for namespace in [NS.to_string(), NS.to_uppercase()] {
            let ledger = started();
            let mut fs = FailStore::wrap(inner.clone());
            fs.fail_namespaces = true;
            let store: Arc<dyn VectorStore> = Arc::new(fs);
            let args = merged(tracked("r1"), json!({"namespace": namespace}));
            assert_eq!(call(&store, &ledger, args).await, failed, "{namespace}");
            let next = call(&inner, &ledger, tracked("r2")).await;
            assert_eq!(shown(&next), strings(&["gr-1", "g-1"]), "{namespace}");
        }

        // aB holds more and wins; any failed candidate read is an error.
        let reply = call(
            &inner,
            &DeliveredLedger::default(),
            json!({"namespace": "ab"}),
        )
        .await;
        assert_eq!(shown(&reply), strings(&["aB-1", "g-1"]));
        for failing in [vec!["aB"], vec!["aB", "Ab"]] {
            let ledger = DeliveredLedger::default();
            ledger.begin_session_epoch(&ab_scope, EpochStart::Startup);
            let fs = FailStore::wrap(inner.clone());
            fs.fail_list
                .lock()
                .unwrap()
                .extend(failing.iter().map(|n| n.to_string()));
            let store: Arc<dyn VectorStore> = Arc::new(fs);
            let args = merged(tracked("r1"), json!({"namespace": "ab"}));
            assert_eq!(call(&store, &ledger, args).await, failed, "{failing:?}");
            let args = merged(tracked("r2"), json!({"namespace": "ab"}));
            let next = call(&inner, &ledger, args).await;
            assert_eq!(shown(&next), strings(&["aB-1", "g-1"]), "{failing:?}");
        }
    }

    #[tokio::test]
    async fn golden_rules_untracked_callers_record_nothing() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        for extra in [
            json!({"session_id": "s1", "stateless": true, "request_id": "u2"}),
            json!({"session_id": "s1", "agent_id": "sub-1", "request_id": "u3"}),
            json!({"session_id": "unreported", "request_id": "u1"}),
            json!({}),
        ] {
            for _ in 0..2 {
                let reply = call(&store, &ledger, extra.clone()).await;
                assert_ok(&reply, false);
                assert_eq!(shown(&reply), one, "{extra}");
            }
        }
        // The parent session still owes it.
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    }

    /// Step 7's epoch branch: a compaction during the read records nothing,
    /// and the reply carries every rule, held ones included.
    #[tokio::test]
    async fn golden_rules_epoch_change_during_read_records_nothing() {
        let (_tmp, inner) = temp_store().await;
        pinned(&inner, "gr-1", "one").await;
        pinned(&inner, "gr-2", "two").await;
        let ledger = started();
        let first = merged(tracked("r1"), json!({"max_bytes": 15}));
        assert_eq!(
            shown(&call(&inner, &ledger, first).await),
            strings(&["gr-1"])
        );
        let fs = FailStore::wrap(inner.clone());
        let hook_ledger = ledger.clone();
        *fs.on_pinned.lock().unwrap() = Some(Box::new(move || {
            hook_ledger.begin_session_epoch(&scope(), EpochStart::Compact);
        }));
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let both = strings(&["gr-1", "gr-2"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), both);
        // Nothing was recorded in the new epoch.
        assert_eq!(shown(&call(&inner, &ledger, tracked("r3")).await), both);
    }

    // ── Give-backs ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn golden_rules_pending_settle_forget() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        let pending = merged(tracked("p1"), json!({"pending": true}));
        assert_eq!(shown(&call(&store, &ledger, pending).await), one);
        let settle = merged(tracked("r2"), json!({"settled": ["p1"]}));
        let settled = call(&store, &ledger, settle).await;
        assert!(shown(&settled).is_empty(), "settled p1 holds it: {settled}");
        let forget = merged(tracked("r3"), json!({"forget_request": ["p1"]}));
        assert_eq!(
            shown(&call(&store, &ledger, forget).await),
            one,
            "given back"
        );
        // pending without request_id is refused with nothing applied.
        let refused = call(
            &store,
            &ledger,
            json!({"session_id": "s1", "pending": true}),
        )
        .await;
        assert_eq!(refused["ok"], json!(false));
        assert_eq!(refused["give_backs_applied"], json!(false));
    }

    /// `request_id: "*"` beside a give-back is refused before the give-back
    /// runs: the delivered rule stays delivered.
    #[tokio::test]
    async fn golden_rules_wildcard_request_id_applies_nothing() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        assert_eq!(
            shown(&call(&store, &ledger, tracked("r1")).await),
            strings(&["gr-1"])
        );
        for id in ["*", " * ", "\t*\t"] {
            let args = json!({"session_id": "s1", "request_id": id, "forget_request": ["r1"]});
            let refused = call(&store, &ledger, args).await;
            assert_eq!(refused["ok"], json!(false), "{refused}");
            assert_eq!(refused["give_backs_applied"], json!(false), "{refused}");
        }
        let after = call(&store, &ledger, tracked("r2")).await;
        assert!(shown(&after).is_empty(), "r1 still delivered: {after}");
    }

    /// A bare-string `settled` settles as the array form does.
    #[tokio::test]
    async fn golden_rules_settled_string_settles_like_array() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let pending = merged(tracked("p1"), json!({"pending": true}));
        assert_eq!(
            shown(&call(&store, &ledger, pending).await),
            strings(&["gr-1"])
        );
        let settle = merged(tracked("r2"), json!({"settled": " p1 "}));
        let settled = call(&store, &ledger, settle).await;
        assert!(
            shown(&settled).is_empty(),
            "string settled holds it: {settled}"
        );
    }

    #[tokio::test]
    async fn golden_rules_pending_not_held_until_settled() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        let pending = merged(tracked("p1"), json!({"pending": true}));
        assert_eq!(shown(&call(&store, &ledger, pending).await), one);
        // Inside the settle window a pending delivery does not count.
        let again = merged(tracked("p2"), json!({"pending": true}));
        assert_eq!(shown(&call(&store, &ledger, again).await), one);
    }

    #[tokio::test]
    async fn golden_rules_settle_before_record_noop() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        let hook_ledger = ledger.clone();
        let _hook = set_before_record_hook(move || hook_ledger.settle(&scope(), "p1"));
        let pending = merged(tracked("p1"), json!({"pending": true}));
        assert_eq!(shown(&call(&store, &ledger, pending).await), one);
        // The early settle did nothing: p1 is still pending, so not held.
        assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), one);
    }

    #[tokio::test]
    async fn golden_rules_unknown_id_mark_blocks_record() {
        let one = strings(&["gr-1"]);
        // Given back while in flight: the reply records nothing.
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let hook_ledger = ledger.clone();
        let hook = set_before_record_hook(move || hook_ledger.forget_request(&scope(), "r1"));
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        drop(hook);
        assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), one);
        // Given back before it was sent: the mark stops its later record.
        let ledger = started();
        let mark = json!({"session_id": "s1", "give_back_only": true, "forget_request": "r9"});
        assert_ok(&call(&store, &ledger, mark).await, true);
        assert_eq!(shown(&call(&store, &ledger, tracked("r9")).await), one);
        assert_eq!(shown(&call(&store, &ledger, tracked("r10")).await), one);
    }

    /// Each call sends one of the short rules.
    fn one_at_a_time(request: &str) -> Value {
        merged(tracked(request), json!({"max_bytes": 22}))
    }

    async fn three_rules() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
        let (tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "rule one").await;
        pinned(&store, "gr-2", "rule two").await;
        pinned(&store, "gr-3", "rule three").await;
        (tmp, store)
    }

    #[tokio::test]
    async fn golden_rules_mixed_batch() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        let r1 = call(&store, &ledger, one_at_a_time("r1")).await;
        assert_eq!(shown(&r1), strings(&["gr-1"]));
        let r2 = call(&store, &ledger, one_at_a_time("r2")).await;
        assert_eq!(shown(&r2), strings(&["gr-2"]));
        let mixed = merged(
            tracked("r3"),
            json!({"forget_request": ["r1", "never-sent"]}),
        );
        let reply = call(&store, &ledger, mixed).await;
        assert_ok(&reply, true);
        assert_eq!(
            shown(&reply),
            strings(&["gr-1", "gr-3"]),
            "r1 back, r2 held"
        );
    }

    /// Fills `scope()`'s request cap with give-up marks, evicting the oldest.
    fn fill_request_cap(ledger: &DeliveredLedger) {
        for i in 0..4096 {
            ledger.forget_request(&scope(), &format!("m{i}"));
        }
    }

    #[tokio::test]
    async fn golden_rules_eviction_settled_vs_pending() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        // Settled: evicted past the cap, its keys stay held for good.
        let ledger = started();
        call(&store, &ledger, tracked("r1")).await;
        fill_request_cap(&ledger);
        let forget = merged(tracked("r2"), json!({"forget_request": ["r1"]}));
        let reply = call(&store, &ledger, forget).await;
        assert!(
            shown(&reply).is_empty(),
            "evicted settled stays held: {reply}"
        );
        // Pending: evicted before it settled, its keys stop counting.
        let ledger = started();
        let pending = merged(tracked("p1"), json!({"pending": true}));
        call(&store, &ledger, pending).await;
        fill_request_cap(&ledger);
        let settle = merged(tracked("r3"), json!({"settled": ["p1"]}));
        let reply = call(&store, &ledger, settle).await;
        assert_eq!(
            shown(&reply),
            strings(&["gr-1"]),
            "evicted pending released"
        );
    }

    #[tokio::test]
    async fn golden_rules_give_back_only() {
        let (_tmp, inner) = temp_store().await;
        pinned(&inner, "gr-1", "one").await;
        let ledger = started();
        call(&inner, &ledger, tracked("r1")).await;
        // A case variant, and a store whose catalog, global and pinned reads fail.
        let mut fs = FailStore::wrap(inner.clone());
        fs.fail_namespaces = true;
        fs.fail_list.lock().unwrap().insert("global".to_string());
        fs.fail_pinned.lock().unwrap().insert(NS.to_uppercase());
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let args = json!({
            "namespace": NS.to_uppercase(), "session_id": "s1",
            "give_back_only": true, "forget_request": ["r1"]
        });
        let reply = call(&store, &ledger, args).await;
        assert_ok(&reply, true);
        assert!(
            shown(&reply).is_empty() && not_shown(&reply).is_empty(),
            "{reply}"
        );
        let next = call(&inner, &ledger, tracked("r2")).await;
        assert_eq!(shown(&next), strings(&["gr-1"]));
    }

    #[tokio::test]
    async fn golden_rules_give_backs_applied_matrix() {
        let (_tmp, inner) = temp_store().await;
        pinned(&inner, "gr-1", "one").await;
        let ledger = started();
        let refused = call(&inner, &ledger, json!({"session_id": "s1", "max_bytes": 0})).await;
        assert_eq!(refused["ok"], json!(false));
        assert_eq!(refused["give_backs_applied"], json!(false));
        let untracked = call(&inner, &ledger, json!({"forget_request": ["x"]})).await;
        assert_ok(&untracked, false);
        assert_ok(&call(&inner, &ledger, tracked("r1")).await, true);
        let fs = FailStore::wrap(inner.clone());
        fs.fail_list.lock().unwrap().insert("global".to_string());
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let failed = call(&store, &ledger, tracked("r2")).await;
        assert_eq!(failed["ok"], json!(false));
        assert_eq!(failed["give_backs_applied"], json!(true));
        assert_eq!(failed["trigger"], json!("golden_rules"));
        // A notification (no JSON-RPC id): nothing touched.
        let reply = golden_rules_plan(&args_with(tracked("r3")), &inner, &ledger, false).await;
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_ok(&reply, false);
        assert!(shown(&reply).is_empty() && not_shown(&reply).is_empty());
        assert_eq!(
            shown(&call(&inner, &ledger, tracked("r4")).await),
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn golden_rules_reused_request_id() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        let r1 = call(&store, &ledger, one_at_a_time("r1")).await;
        assert_eq!(shown(&r1), strings(&["gr-1"]));
        let r2 = call(&store, &ledger, one_at_a_time("r2")).await;
        assert_eq!(shown(&r2), strings(&["gr-2"]));
        // Reusing r1 replaces its earlier record: gr-1 is owed again.
        let reused = call(&store, &ledger, one_at_a_time("r1")).await;
        assert_eq!(shown(&reused), strings(&["gr-3"]));
        let r4 = call(&store, &ledger, one_at_a_time("r4")).await;
        assert_eq!(shown(&r4), strings(&["gr-1"]));
    }

    #[tokio::test]
    async fn golden_rules_empty_reused_call_keeps_record() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        let one = strings(&["gr-1"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
        assert!(shown(&call(&store, &ledger, tracked("r1")).await).is_empty());
        let forget = merged(tracked("r2"), json!({"forget_request": "r1"}));
        let reply = call(&store, &ledger, forget).await;
        assert_eq!(shown(&reply), one, "r1 still held its record");
    }

    /// Documented (ek10): a give-back sent while the session is ended is
    /// untracked and not applied; once the request has left the ledger (an
    /// hour's expiry, stood in for here by the 4,096-request cap, since the
    /// ledger clock cannot be moved from outside `delivered.rs`), a resumed
    /// give-back finds nothing and the keys stay held.
    #[tokio::test]
    async fn golden_rules_end_untracked_give_back_expired_resume() {
        let (_tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        let ledger = started();
        call(&store, &ledger, tracked("r1")).await;
        ledger.end_session(&scope());
        let give_back = merged(
            tracked("r2"),
            json!({"give_back_only": true, "forget_request": ["r1"]}),
        );
        assert_ok(&call(&store, &ledger, give_back.clone()).await, false);
        ledger.begin_session_epoch(&scope(), EpochStart::Resume);
        fill_request_cap(&ledger);
        assert_ok(&call(&store, &ledger, give_back).await, true);
        assert!(shown(&call(&store, &ledger, tracked("r3")).await).is_empty());
    }

    #[tokio::test]
    async fn golden_rules_failed_reads_record_nothing() {
        let (_tmp, inner) = temp_store().await;
        pinned(&inner, "gr-1", "one").await;
        global_rule(&inner, "g-1", "RULE: global one").await;
        for failing in ["global", NS] {
            let ledger = started();
            let first = call(&inner, &ledger, one_at_a_time("r1")).await;
            assert_eq!(shown(&first), strings(&["gr-1"]));
            let fs = FailStore::wrap(inner.clone());
            if failing == "global" {
                fs.fail_list.lock().unwrap().insert("global".to_string());
            } else {
                fs.fail_pinned.lock().unwrap().insert(NS.to_string());
            }
            let store: Arc<dyn VectorStore> = Arc::new(fs);
            let args = merged(tracked("r2"), json!({"forget_request": ["r1"]}));
            let failed = call(&store, &ledger, args).await;
            assert_eq!(
                failed,
                json!({
                    "ok": false,
                    "error": "Golden Rules could not be read",
                    "give_backs_applied": true,
                    "trigger": "golden_rules"
                }),
                "{failing}"
            );
            // The give-back stayed applied and nothing new was recorded.
            let next = call(&inner, &ledger, tracked("r3")).await;
            assert_eq!(shown(&next), strings(&["gr-1", "g-1"]), "{failing}");
        }
    }

    // ── Concurrency ───────────────────────────────────────────────────────

    /// A store over `inner` whose pinned reads wait at the gate while it is on.
    fn gated(inner: &Arc<dyn VectorStore>) -> (Arc<FailStore>, Arc<dyn VectorStore>) {
        let fs = Arc::new(FailStore::wrap(inner.clone()));
        fs.gate_on.store(true, SeqCst);
        let store: Arc<dyn VectorStore> = fs.clone();
        (fs, store)
    }

    /// Waits until `n` pinned reads have reached the gate.
    async fn wait_arrivals(fs: &FailStore, n: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while fs.arrivals.load(SeqCst) < n {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the calls reached the gate");
    }

    fn spawn_call(
        store: &Arc<dyn VectorStore>,
        ledger: &DeliveredLedger,
        extra: Value,
    ) -> tokio::task::JoinHandle<Value> {
        let (store, ledger) = (store.clone(), ledger.clone());
        tokio::spawn(async move { call(&store, &ledger, extra).await })
    }

    /// Three 3,000-byte rules: two fit one default reply.
    async fn three_big() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
        let (tmp, store) = temp_store().await;
        for id in ["gr-1", "gr-2", "gr-3"] {
            pinned(&store, id, &sized(id, 3000)).await;
        }
        (tmp, store)
    }

    /// Every rule of `three_big` in exactly one of `replies`.
    fn assert_each_once(replies: &[Vec<String>]) {
        let mut all: Vec<String> = replies.iter().flatten().cloned().collect();
        let count = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), count, "a rule in two replies: {replies:?}");
        assert_eq!(all, strings(&["gr-1", "gr-2", "gr-3"]), "{replies:?}");
    }

    #[tokio::test]
    async fn golden_rules_concurrent_non_pending_once() {
        let (_tmp, inner) = three_big().await;
        let ledger = started();
        let (fs, store) = gated(&inner);
        let a = spawn_call(&store, &ledger, tracked("r1"));
        let b = spawn_call(&store, &ledger, tracked("r2"));
        wait_arrivals(&fs, 2).await;
        fs.gate.add_permits(2);
        let (a, b) = (a.await.expect("a"), b.await.expect("b"));
        let later = call(&inner, &ledger, tracked("r3")).await;
        assert!(shown(&later).is_empty(), "{later}");
        assert_each_once(&[shown(&a), shown(&b)]);
    }

    /// Two pending calls before settlement can both send a rule (a second
    /// copy, by the ledger's design); once settled, neither this trigger,
    /// claim nor file touch sends it again.
    #[tokio::test]
    async fn golden_rules_pending_duplicates_until_settled() {
        let (_tmp, inner) = temp_store().await;
        put(
            &inner,
            NS,
            "gr-1",
            "rule",
            "line one\nline two",
            governed_meta(),
        )
        .await;
        let task = create_task(&inner, &DeliveredLedger::default(), json!({})).await;
        let task_id = task["id"].as_str().expect("task id").to_string();
        let ledger = started();
        let (fs, store) = gated(&inner);
        let pending = |r: &str| merged(tracked(r), json!({"pending": true}));
        let a = spawn_call(&store, &ledger, pending("p1"));
        let b = spawn_call(&store, &ledger, pending("p2"));
        wait_arrivals(&fs, 2).await;
        fs.gate.add_permits(2);
        let one = strings(&["gr-1"]);
        assert_eq!(shown(&a.await.expect("a")), one);
        assert_eq!(shown(&b.await.expect("b")), one);
        let settle = merged(tracked("r3"), json!({"settled": ["p1", "p2"]}));
        let settled = call(&inner, &ledger, settle).await;
        assert!(shown(&settled).is_empty(), "{settled}");
        let again = call(&inner, &ledger, tracked("r4")).await;
        assert!(
            shown(&again).is_empty() && not_shown(&again).is_empty(),
            "{again}"
        );
        let claimed = claim_task(&inner, &ledger, &task_id, json!({})).await;
        let (golden, held) = context_golden(&claimed);
        assert!(!golden.contains(&one[0]), "{claimed}");
        assert!(held.contains(&one[0]), "{claimed}");
        let touched = touch(&inner, &ledger, json!({"session_id": "s1"})).await;
        assert_eq!(touched["already_delivered"], json!(["gr-1"]), "{touched}");
    }

    /// Runs `waiter` until its pinned read waits at the gate, then `racer`
    /// to completion with the gate off, then lets `waiter` finish. Returns
    /// (waiter's reply, racer's reply).
    async fn race<W, R>(fs: &FailStore, waiter: W, racer: R) -> (Value, Value)
    where
        W: std::future::Future<Output = Value> + Send + 'static,
        R: std::future::Future<Output = Value>,
    {
        let waiting = tokio::spawn(waiter);
        wait_arrivals(fs, 1).await;
        fs.gate_on.store(false, SeqCst);
        let raced = racer.await;
        fs.gate.add_permits(1);
        (waiting.await.expect("waiter"), raced)
    }

    #[tokio::test]
    async fn golden_rules_races_claim_both_orders() {
        for trigger_waits in [true, false] {
            let (_tmp, inner) = three_big().await;
            let task = create_task(&inner, &DeliveredLedger::default(), json!({})).await;
            let task_id = task["id"].as_str().expect("task id").to_string();
            let ledger = started();
            let (fs, store) = gated(&inner);
            let claim = {
                let (store, ledger) = (store.clone(), ledger.clone());
                async move { claim_task(&store, &ledger, &task_id, json!({})).await }
            };
            let trigger = {
                let (store, ledger) = (store.clone(), ledger.clone());
                async move { call(&store, &ledger, tracked("r1")).await }
            };
            let (trigger, claimed) = if trigger_waits {
                race(&fs, trigger, claim).await
            } else {
                let (claimed, trigger) = race(&fs, claim, trigger).await;
                (trigger, claimed)
            };
            let later = call(&inner, &ledger, tracked("r2")).await;
            let last = call(&inner, &ledger, tracked("r3")).await;
            assert!(
                shown(&last).is_empty(),
                "trigger_waits={trigger_waits}: {last}"
            );
            assert_each_once(&[shown(&trigger), context_golden(&claimed).0, shown(&later)]);
        }
    }

    #[tokio::test]
    async fn golden_rules_races_create_both_orders() {
        for trigger_waits in [true, false] {
            let (_tmp, inner) = three_big().await;
            let ledger = started();
            let (fs, store) = gated(&inner);
            let create = {
                let (store, ledger) = (store.clone(), ledger.clone());
                async move { create_task(&store, &ledger, json!({"session_id": "s1"})).await }
            };
            let trigger = {
                let (store, ledger) = (store.clone(), ledger.clone());
                async move { call(&store, &ledger, tracked("r1")).await }
            };
            let (trigger, created) = if trigger_waits {
                race(&fs, trigger, create).await
            } else {
                let (created, trigger) = race(&fs, create, trigger).await;
                (trigger, created)
            };
            let later = call(&inner, &ledger, tracked("r2")).await;
            let last = call(&inner, &ledger, tracked("r3")).await;
            assert!(
                shown(&last).is_empty(),
                "trigger_waits={trigger_waits}: {last}"
            );
            assert_each_once(&[shown(&trigger), context_golden(&created).0, shown(&later)]);
        }
    }

    /// Two small rules, gr-1 already held on session s1.
    async fn one_held() -> (tempfile::TempDir, Arc<dyn VectorStore>, DeliveredLedger) {
        let (tmp, store) = temp_store().await;
        pinned(&store, "gr-1", "one").await;
        pinned(&store, "gr-2", "two").await;
        let ledger = started();
        let first = merged(tracked("r1"), json!({"max_bytes": 15}));
        assert_eq!(
            shown(&call(&store, &ledger, first).await),
            strings(&["gr-1"])
        );
        (tmp, store, ledger)
    }

    fn compact_on(ledger: &DeliveredLedger) -> Box<dyn FnOnce() + Send> {
        let ledger = ledger.clone();
        Box::new(move || {
            ledger.begin_session_epoch(&scope(), EpochStart::Compact);
        })
    }

    #[tokio::test]
    async fn golden_rules_compaction_during_resolution() {
        let (_tmp, inner, ledger) = one_held().await;
        let fs = FailStore::wrap(inner.clone());
        *fs.on_namespaces.lock().unwrap() = Some(compact_on(&ledger));
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let both = strings(&["gr-1", "gr-2"]);
        let reply = call(&store, &ledger, tracked("r2")).await;
        assert_ok(&reply, true);
        assert_eq!(shown(&reply), both, "the rerun carries every rule");
        // Nothing was recorded in the new epoch.
        assert_eq!(shown(&call(&inner, &ledger, tracked("r3")).await), both);
    }

    #[tokio::test]
    async fn golden_rules_compaction_before_epoch_check() {
        let (_tmp, inner, ledger) = one_held().await;
        let fs = FailStore::wrap(inner.clone());
        *fs.after_pinned.lock().unwrap() = Some(compact_on(&ledger));
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let both = strings(&["gr-1", "gr-2"]);
        let reply = call(&store, &ledger, tracked("r2")).await;
        assert_eq!(shown(&reply), both, "the rerun carries every rule");
        assert_eq!(shown(&call(&inner, &ledger, tracked("r3")).await), both);
    }

    /// A compaction between the epoch check and `record`: the ledger refuses
    /// the keys, so the reply is chosen again with nothing held (as file
    /// touch renders again) and carries every rule; nothing is recorded.
    #[tokio::test]
    async fn golden_rules_compaction_before_record() {
        let (_tmp, store, ledger) = one_held().await;
        let compact = compact_on(&ledger);
        let _hook = set_before_record_hook(compact);
        let both = strings(&["gr-1", "gr-2"]);
        let reply = call(&store, &ledger, tracked("r2")).await;
        assert_eq!(shown(&reply), both, "{reply}");
        assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
    }

    /// The open takes this call's own `"*"` before reading its generation,
    /// under one lock: a plain give-back leaves the generation, a wildcard's
    /// is the one it left, and another call's later wildcard differs from it.
    #[test]
    fn golden_rules_open_takes_its_own_wildcard_generation() {
        let ledger = started();
        let before = ledger.forget_generation(&scope());
        let plain = merged(tracked("r1"), json!({"forget_request": "r0"}));
        let rc = ledger
            .open_reply_wildcard(&plain, NS)
            .expect("open")
            .expect("tracked");
        assert_eq!(rc.generation, before);
        let own = merged(tracked("r2"), json!({"forget_request": ["r0", "*"]}));
        let rc = ledger
            .open_reply_wildcard(&own, NS)
            .expect("open")
            .expect("tracked");
        assert_eq!(rc.generation, ledger.forget_generation(&scope()));
        assert_ne!(rc.generation, before);
        ledger.forget_all(&scope());
        assert_ne!(rc.generation, ledger.forget_generation(&scope()));
    }

    /// A wildcard recovery between the epoch check and `record` (a stale
    /// generation): as after a compaction, every rule is sent and nothing
    /// is recorded.
    #[tokio::test]
    async fn golden_rules_stale_generation_before_record() {
        let (_tmp, store, ledger) = one_held().await;
        let forget = ledger.clone();
        let _hook = set_before_record_hook(move || {
            forget.forget_all(&scope());
        });
        let both = strings(&["gr-1", "gr-2"]);
        let reply = call(&store, &ledger, tracked("r2")).await;
        assert_eq!(shown(&reply), both, "{reply}");
        assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
    }

    /// Another call's `"*"` landing after this reply opened (its generation
    /// already taken) refuses this reply's record: nothing is held after.
    #[tokio::test]
    async fn golden_rules_other_wildcard_after_open_refuses_record() {
        let (_tmp, store, ledger) = one_held().await;
        let forget = ledger.clone();
        let _hook = set_after_open_hook(move || {
            forget.forget_all(&scope());
        });
        let both = strings(&["gr-1", "gr-2"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), both);
        assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
    }

    /// A call's own `"*"` does not refuse its own record.
    #[tokio::test]
    async fn golden_rules_own_wildcard_records() {
        let (_tmp, store, ledger) = one_held().await;
        let own = merged(tracked("r2"), json!({"forget_request": "*"}));
        let both = strings(&["gr-1", "gr-2"]);
        assert_eq!(shown(&call(&store, &ledger, own).await), both);
        assert!(shown(&call(&store, &ledger, tracked("r3")).await).is_empty());
    }

    /// Through the trigger: this call's `"*"` is applied inside the open, so
    /// a compaction after it, and a rule the new context is then sent, are
    /// not undone by it.
    #[tokio::test]
    async fn golden_rules_wildcard_in_open_survives_a_later_compaction() {
        let (_tmp, store, ledger) = one_held().await;
        let hook_ledger = ledger.clone();
        let key = "gr-2#new-context".to_string();
        let hook_key = key.clone();
        let _hook = set_after_open_hook(move || {
            hook_ledger.begin_session_epoch(&scope(), EpochStart::Compact);
            let epoch = hook_ledger.epoch(&scope());
            let _ = hook_ledger.record(&scope(), Some(epoch), Some("b1"), false, &[hook_key]);
        });
        let wildcard = merged(
            tracked("r2"),
            json!({"give_back_only": true, "forget_request": "*"}),
        );
        let _ = call(&store, &ledger, wildcard).await;
        assert!(ledger.is_delivered(&scope(), &key));
    }

    /// Through the trigger: this call's `"*"` is applied inside the open, so
    /// an End after it cannot undo the clear, and after a Resume the rule is
    /// sent again.
    #[tokio::test]
    async fn golden_rules_wildcard_in_open_survives_a_later_end() {
        let (_tmp, store, ledger) = one_held().await;
        let hook_ledger = ledger.clone();
        let _hook = set_after_open_hook(move || {
            hook_ledger.end_session(&scope());
        });
        let wildcard = merged(
            tracked("r2"),
            json!({"give_back_only": true, "forget_request": "*"}),
        );
        let _ = call(&store, &ledger, wildcard).await;
        ledger.begin_session_epoch(&scope(), EpochStart::Resume);
        let both = strings(&["gr-1", "gr-2"]);
        assert_eq!(shown(&call(&store, &ledger, tracked("r3")).await), both);
    }

    /// `forget_request: "*"`, alone or in an array, with or without a read,
    /// forgets everything the session holds, as on file touch.
    #[tokio::test]
    async fn golden_rules_wildcard_forget_releases() {
        let one = strings(&["gr-1"]);
        for (forget, give_back_only) in [
            (json!("*"), true),
            (json!(["r9", "*"]), true),
            (json!("*"), false),
            (json!(["r9", "*"]), false),
        ] {
            let (_tmp, store) = temp_store().await;
            pinned(&store, "gr-1", "one").await;
            let ledger = started();
            assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
            let args = merged(
                tracked("r2"),
                json!({"forget_request": forget, "give_back_only": give_back_only}),
            );
            let reply = call(&store, &ledger, args).await;
            assert_ok(&reply, true);
            let want = if give_back_only { vec![] } else { one.clone() };
            assert_eq!(shown(&reply), want, "{forget}: {reply}");
            let next = call(&store, &ledger, tracked("r3")).await;
            let want = if give_back_only { one.clone() } else { vec![] };
            assert_eq!(shown(&next), want, "{forget}: {next}");
        }
    }

    /// A wildcard give-back landing while a call is in flight refuses that
    /// call's record, as on file touch: the rule stays owed.
    #[tokio::test]
    async fn golden_rules_wildcard_refuses_inflight_record() {
        let one = strings(&["gr-1"]);
        let (_tmp, inner) = temp_store().await;
        pinned(&inner, "gr-1", "one").await;
        let ledger = started();
        let (fs, store) = gated(&inner);
        let inflight = spawn_call(&store, &ledger, tracked("r1"));
        wait_arrivals(&fs, 1).await;
        let give_back = merged(
            tracked("g"),
            json!({"give_back_only": true, "forget_request": "*"}),
        );
        assert_ok(&call(&inner, &ledger, give_back).await, true);
        fs.gate.add_permits(1);
        assert_eq!(shown(&inflight.await.expect("in-flight reply")), one);
        assert_eq!(shown(&call(&inner, &ledger, tracked("n")).await), one);
    }

    /// Two in-flight copies of request r1 (both opened, both past
    /// `open_reply`) and a give-back of r1, in all three orders.
    /// - copy, copy, give-back: the second copy finds the rule held and
    ///   sends nothing; the give-back makes it owed again.
    /// - copy, give-back, copy: the second copy sends it but records
    ///   nothing (the give-back's mark); owed again.
    /// - give-back, copy, copy: the mark stops the first copy's record and is
    ///   used up; the second copy records what it sent, so the rule stays
    ///   held (existing ledger behavior: one mark stops one record).
    #[tokio::test]
    async fn golden_rules_inflight_copies_three_orders() {
        let one = strings(&["gr-1"]);
        let none = Vec::<String>::new();
        for (order, copies_want, next_want) in [
            (
                "copy copy give-back",
                vec![one.clone(), none.clone()],
                one.clone(),
            ),
            (
                "copy give-back copy",
                vec![one.clone(), one.clone()],
                one.clone(),
            ),
            (
                "give-back copy copy",
                vec![one.clone(), one.clone()],
                none.clone(),
            ),
        ] {
            let (_tmp, inner) = temp_store().await;
            pinned(&inner, "gr-1", "one").await;
            let ledger = started();
            let (fs, store) = gated(&inner);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            for _ in 0..2 {
                let (store, ledger, tx) = (store.clone(), ledger.clone(), tx.clone());
                tokio::spawn(async move {
                    let _ = tx.send(call(&store, &ledger, tracked("r1")).await);
                });
            }
            wait_arrivals(&fs, 2).await;
            let give_back = merged(
                tracked("g"),
                json!({"give_back_only": true, "forget_request": ["r1"]}),
            );
            let mut copies = Vec::new();
            for step in order.split(' ') {
                if step == "give-back" {
                    assert_ok(&call(&inner, &ledger, give_back.clone()).await, true);
                } else {
                    fs.gate.add_permits(1);
                    copies.push(shown(&rx.recv().await.expect("copy reply")));
                }
            }
            assert_eq!(copies, copies_want, "{order}");
            let next = call(&inner, &ledger, tracked("n")).await;
            assert_eq!(shown(&next), next_want, "{order}");
        }
    }

    async fn five_large_rules() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
        let (tmp, store) = temp_store().await;
        for i in 1..=5 {
            let id = format!("r{i}");
            pinned(&store, &id, &sized(&id, 2000)).await;
        }
        (tmp, store)
    }

    fn assert_whole_list_refused(reply: &Value, field: &str) {
        assert_eq!(reply["ok"], json!(false), "{reply}");
        let error = reply["error"].as_str().expect("error");
        assert!(error.contains("whole_list"), "{reply}");
        assert!(error.contains(field), "{reply}");
        assert!(reply.get("whole_list").is_none(), "{reply}");
    }

    #[tokio::test]
    async fn whole_list_returns_every_rule_past_the_budget() {
        let (_tmp, store) = five_large_rules().await;
        let listed: Vec<String> = rows(&store).await.iter().map(|r| r.id.clone()).collect();
        assert_eq!(listed.len(), 5);
        let reply = call(
            &store,
            &started(),
            json!({"stateless": true, "whole_list": true}),
        )
        .await;
        assert_ok(&reply, false);
        assert_eq!(shown(&reply), listed);
        assert!(not_shown(&reply).is_empty(), "{reply}");
        assert_eq!(reply["whole_list"], json!(true), "{reply}");
        for rule in reply["golden_rules"].as_array().expect("rules") {
            assert_eq!(rule["text"].as_str().expect("text").len(), 2000, "{rule}");
        }
    }

    /// Naming a session does not make the call tracked: a later tracked call
    /// still owes every rule.
    #[tokio::test]
    async fn whole_list_with_a_session_records_nothing() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        let listed = call(
            &store,
            &ledger,
            merged(
                tracked("r1"),
                json!({"stateless": true, "whole_list": true}),
            ),
        )
        .await;
        assert_ok(&listed, false);
        assert_eq!(shown(&listed).len(), 3, "{listed}");
        let next = call(&store, &ledger, tracked("r2")).await;
        assert_eq!(shown(&next), shown(&listed), "{next}");
    }

    #[tokio::test]
    async fn whole_list_hides_a_restricted_rule() {
        let (_tmp, store) = store_with_restricted().await;
        let ledger = DeliveredLedger::default();
        let list = json!({"stateless": true, "whole_list": true});
        let reply = call_as("bob-gr", &store, &ledger, list.clone()).await;
        assert_eq!(shown(&reply), strings(&["gr-1"]), "{reply}");
        let encoded = reply.to_string();
        assert!(
            !encoded.contains("secret")
                && !encoded.contains(SECRET_PROJ)
                && !encoded.contains(SECRET_GLOBAL),
            "{encoded}"
        );
        let reply = call_as("alice-gr", &store, &ledger, list).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
    }

    #[tokio::test]
    async fn whole_list_needs_stateless() {
        let (_tmp, store) = temp_store().await;
        for extra in [
            json!({"whole_list": true}),
            json!({"whole_list": true, "stateless": false}),
        ] {
            let reply = call(&store, &started(), extra).await;
            assert_whole_list_refused(&reply, "stateless");
        }
    }

    #[tokio::test]
    async fn whole_list_refuses_max_bytes() {
        let (_tmp, store) = temp_store().await;
        let extra = json!({"stateless": true, "whole_list": true, "max_bytes": 6500});
        let reply = call(&store, &started(), extra).await;
        assert_whole_list_refused(&reply, "max_bytes");
    }

    #[tokio::test]
    async fn whole_list_must_be_a_boolean() {
        let (_tmp, store) = temp_store().await;
        for bad in [json!("yes"), json!(1), Value::Null] {
            let extra = json!({"stateless": true, "whole_list": bad});
            let reply = call(&store, &started(), extra).await;
            assert_whole_list_refused(&reply, "boolean");
        }
    }

    #[tokio::test]
    async fn without_whole_list_the_reply_is_unchanged() {
        let (_tmp, store) = five_large_rules().await;
        for extra in [
            json!({"stateless": true}),
            json!({"stateless": true, "whole_list": false}),
            // Asked for, but a give-back reads no list to apply it to.
            json!({"stateless": true, "whole_list": true, "give_back_only": true}),
        ] {
            let reply = call(&store, &started(), extra).await;
            assert_ok(&reply, false);
            assert!(reply.get("whole_list").is_none(), "{reply}");
        }
        let reply = call(&store, &started(), json!({"stateless": true})).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        assert_eq!(not_shown(&reply).len(), 2, "{reply}");
    }

    fn agent_scope() -> SessionScope {
        SessionScope::new(NS, "s1", Some("a1"))
    }

    /// A pending call on session `s1` from a caller that reports its resets,
    /// settling `settles` first.
    fn reporting(request: &str, settles: &[&str]) -> Value {
        json!({
            "session_id": "s1",
            "request_id": request,
            "pending": true,
            "settled": settles,
            "reports_resets": true,
        })
    }

    /// [`reporting`] from subagent `a1` of that session.
    fn sub_reporting(request: &str, settles: &[&str]) -> Value {
        merged(reporting(request, settles), json!({"agent_id": "a1"}))
    }

    fn texts(reply: &Value) -> Vec<String> {
        reply["golden_rules"]
            .as_array()
            .unwrap_or_else(|| panic!("golden_rules missing: {reply}"))
            .iter()
            .map(|e| e["text"].as_str().expect("text").to_string())
            .collect()
    }

    #[tokio::test]
    async fn subagent_with_reports_resets_is_tracked() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        let first = call(&store, &ledger, sub_reporting("r1", &[])).await;
        assert_ok(&first, true);
        assert_eq!(first["tracked"], json!(true), "{first}");
        assert_eq!(shown(&first), strings(&["gr-1", "gr-2", "gr-3"]));
        let second = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
        assert_eq!(second["tracked"], json!(true), "{second}");
        assert!(shown(&second).is_empty(), "{second}");
        // The parent's record is its own.
        let parent = call(&store, &ledger, reporting("p1", &[])).await;
        assert_eq!(shown(&parent).len(), 3, "{parent}");
    }

    #[tokio::test]
    async fn subagent_and_parent_each_get_a_correction() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        for (n, args) in [
            reporting("p1", &[]),
            sub_reporting("a1", &[]),
            reporting("p2", &["p1"]),
            sub_reporting("a2", &["a1"]),
        ]
        .into_iter()
        .enumerate()
        {
            let reply = call(&store, &ledger, args).await;
            assert_eq!(shown(&reply).len(), if n < 2 { 3 } else { 0 }, "{reply}");
        }
        pinned(&store, "gr-2", "rule two, corrected").await;
        for (got, after) in [
            (reporting("p3", &[]), reporting("p4", &["p3"])),
            (sub_reporting("a3", &[]), sub_reporting("a4", &["a3"])),
        ] {
            let reply = call(&store, &ledger, got).await;
            assert_eq!(texts(&reply), strings(&["rule two, corrected"]), "{reply}");
            let reply = call(&store, &ledger, after).await;
            assert!(shown(&reply).is_empty(), "{reply}");
        }
    }

    /// After a daemon restart no lifecycle report has named the session.
    #[tokio::test]
    async fn unknown_session_gets_every_batch_once() {
        let (_tmp, store) = three_rules().await;
        let ledger = DeliveredLedger::default();
        let one = |request: &str, settles: &[&str]| {
            merged(reporting(request, settles), json!({"max_bytes": 22}))
        };
        let mut seen = Vec::new();
        for args in [one("r1", &[]), one("r2", &["r1"]), one("r3", &["r2"])] {
            let reply = call(&store, &ledger, args).await;
            assert_eq!(reply["tracked"], json!(true), "{reply}");
            assert_eq!(shown(&reply).len(), 1, "{reply}");
            seen.extend(shown(&reply));
        }
        assert_eq!(seen, strings(&["gr-1", "gr-2", "gr-3"]));
        let last = call(&store, &ledger, one("r4", &["r3"])).await;
        assert!(shown(&last).is_empty(), "{last}");
        assert!(not_shown(&last).is_empty(), "{last}");
    }

    #[tokio::test]
    async fn a_session_compaction_owes_a_subagent_every_rule_again() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        call(&store, &ledger, sub_reporting("r1", &[])).await;
        let held = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
        assert!(shown(&held).is_empty(), "{held}");
        ledger.begin_session_epoch(&scope(), EpochStart::Compact);
        let reply = call(&store, &ledger, sub_reporting("r3", &[])).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
    }

    #[tokio::test]
    async fn a_wildcard_on_an_agent_scope_clears_only_that_scope() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        call(&store, &ledger, reporting("p1", &[])).await;
        call(&store, &ledger, sub_reporting("a1", &[])).await;
        call(&store, &ledger, reporting("p2", &["p1"])).await;
        let held = call(&store, &ledger, sub_reporting("a2", &["a1"])).await;
        assert!(shown(&held).is_empty(), "{held}");
        let wild = merged(sub_reporting("a3", &[]), json!({"forget_request": "*"}));
        let reply = call(&store, &ledger, wild).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        let parent = call(&store, &ledger, reporting("p3", &[])).await;
        assert!(shown(&parent).is_empty(), "{parent}");
    }

    #[tokio::test]
    async fn a_rule_changed_back_is_sent_again() {
        let (_tmp, store) = temp_store().await;
        let ledger = started();
        let mut last: Option<String> = None;
        for (n, text) in ["text A", "text B", "text A"].into_iter().enumerate() {
            pinned(&store, "gr-1", text).await;
            let settles: Vec<&str> = last.as_deref().into_iter().collect();
            let request = format!("r{n}");
            let reply = call(&store, &ledger, sub_reporting(&request, &settles)).await;
            assert_eq!(texts(&reply), strings(&[text]), "delivery {n}: {reply}");
            last = Some(request);
        }
        // Late controls for the first delivery touch nothing of the third.
        let late = merged(
            sub_reporting("r3", &["r2", "r1"]),
            json!({"forget_request": ["r0"]}),
        );
        let reply = call(&store, &ledger, late).await;
        assert!(shown(&reply).is_empty(), "{reply}");
    }

    /// The context got text B from a claim, which keeps the older version on
    /// record; the next call here finds B held and still drops A.
    #[tokio::test]
    async fn a_rule_changed_back_after_a_claim_is_sent_again() {
        let (_tmp, store, task) = store_with_task().await;
        let ledger = started();
        pinned(&store, "gr-back", "text A").await;
        call(&store, &ledger, reporting("r1", &[])).await;
        call(&store, &ledger, reporting("r2", &["r1"])).await;
        pinned(&store, "gr-back", "text B").await;
        let claimed = claim_task(&store, &ledger, &task, json!({})).await;
        let (got, _) = context_golden(&claimed);
        assert!(got.contains(&"gr-back".to_string()), "{claimed}");
        let held = call(&store, &ledger, reporting("r3", &[])).await;
        assert!(shown(&held).is_empty(), "{held}");
        pinned(&store, "gr-back", "text A").await;
        let back = call(&store, &ledger, reporting("r4", &[])).await;
        assert_eq!(texts(&back), strings(&["text A"]), "{back}");
    }

    /// File touch records text B's text key only, on the main session.
    #[tokio::test]
    async fn a_rule_changed_back_after_a_file_touch_is_sent_again() {
        let (_tmp, store) = temp_store().await;
        let ledger = started();
        let write = |text: &'static str| put(&store, NS, "gr-1", "rule", text, governed_meta());
        write("text A").await;
        call(&store, &ledger, reporting("r1", &[])).await;
        write("text B").await;
        let touched = touch(&store, &ledger, json!({"session_id": "s1"})).await;
        assert!(touched.to_string().contains("text B"), "{touched}");
        let seen = call(&store, &ledger, reporting("r2", &["r1"])).await;
        assert_eq!(shown(&seen), strings(&["gr-1"]), "{seen}");
        write("text A").await;
        let back = call(&store, &ledger, reporting("r3", &["r2"])).await;
        assert!(texts(&back)[0].contains("text A"), "{back}");
    }

    /// Text B does not fit the one call made while it is current. The
    /// context may still have got it elsewhere, so A no longer counts.
    #[tokio::test]
    async fn a_rule_changed_back_after_a_deferral_is_sent_again() {
        let (_tmp, store) = temp_store().await;
        let ledger = started();
        for args in [reporting as fn(&str, &[&str]) -> Value, sub_reporting] {
            pinned(&store, "gr-1", "text A").await;
            call(&store, &ledger, args("r1", &[])).await;
            let held = call(&store, &ledger, args("r2", &["r1"])).await;
            assert!(shown(&held).is_empty(), "{held}");
            pinned(&store, "gr-1", "text B").await;
            let small = merged(args("r3", &[]), json!({"max_bytes": 1}));
            let deferred = call(&store, &ledger, small).await;
            assert_eq!(not_shown(&deferred), strings(&["gr-1"]), "{deferred}");
            pinned(&store, "gr-1", "text A").await;
            let back = call(&store, &ledger, args("r4", &[])).await;
            assert_eq!(texts(&back), strings(&["text A"]), "{back}");
        }
    }

    #[tokio::test]
    async fn a_call_after_session_end_hides_nothing() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        call(&store, &ledger, sub_reporting("r1", &[])).await;
        let held = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
        assert!(shown(&held).is_empty(), "{held}");
        ledger.end_session(&scope());
        for (request, settles) in [("r3", vec![]), ("r4", vec!["r3"])] {
            let reply = call(&store, &ledger, sub_reporting(request, &settles)).await;
            assert_eq!(shown(&reply).len(), 3, "{reply}");
            assert_eq!(reply["tracked"], json!(false), "{reply}");
        }
    }

    /// The end is read when the call opens: a resume that lands while the
    /// rules are being read must not let the ended call's record in.
    #[tokio::test]
    async fn a_resume_during_an_ended_call_records_nothing() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        ledger.end_session(&scope());
        let resuming = ledger.clone();
        let _hook = set_after_open_hook(move || {
            resuming.begin_session_epoch(&scope(), EpochStart::Resume);
        });
        let ended = call(&store, &ledger, reporting("r1", &[])).await;
        assert_eq!(shown(&ended).len(), 3, "{ended}");
        assert_eq!(ended["tracked"], json!(false), "{ended}");
        let next = call(&store, &ledger, reporting("r2", &["r1"])).await;
        assert_eq!(next["tracked"], json!(true), "{next}");
        assert_eq!(shown(&next).len(), 3, "nothing was recorded: {next}");
    }

    /// After a daemon restart the ledger does not know the session that ends.
    #[tokio::test]
    async fn an_end_for_an_unknown_session_still_hides_and_records_nothing() {
        let (_tmp, store) = three_rules().await;
        let ledger = DeliveredLedger::default();
        ledger.end_session(&scope());
        for (request, settles) in [("r1", vec![]), ("r2", vec!["r1"])] {
            for args in [
                reporting(request, &settles),
                sub_reporting(request, &settles),
            ] {
                let reply = call(&store, &ledger, args).await;
                assert_eq!(shown(&reply).len(), 3, "{reply}");
                assert_eq!(reply["tracked"], json!(false), "{reply}");
            }
        }
        ledger.begin_session_epoch(&scope(), EpochStart::Resume);
        for args in [reporting("r3", &["r2"]), sub_reporting("r3", &["r2"])] {
            let reply = call(&store, &ledger, args).await;
            assert_eq!(reply["tracked"], json!(true), "{reply}");
            assert_eq!(shown(&reply).len(), 3, "nothing was recorded: {reply}");
        }
    }

    #[tokio::test]
    async fn a_new_subagent_after_the_end_is_not_recorded() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        ledger.end_session(&scope());
        for (request, settles) in [("r1", vec![]), ("r2", vec!["r1"])] {
            let reply = call(&store, &ledger, sub_reporting(request, &settles)).await;
            assert_eq!(shown(&reply).len(), 3, "{reply}");
            assert_eq!(reply["tracked"], json!(false), "{reply}");
        }
        ledger.begin_session_epoch(&scope(), EpochStart::Resume);
        let reply = call(&store, &ledger, sub_reporting("r3", &["r2"])).await;
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        assert_eq!(reply["tracked"], json!(true), "{reply}");
    }

    /// A call after the end may come from another context that passes this id
    /// by mistake: what it got must not count as held once the session
    /// resumes, while what the session held before its end still does.
    #[tokio::test]
    async fn resume_after_it_loses_nothing() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        let one = merged(sub_reporting("r1", &[]), json!({"max_bytes": 22}));
        assert_eq!(shown(&call(&store, &ledger, one).await), strings(&["gr-1"]));
        let settle = merged(
            sub_reporting("r2", &["r1"]),
            json!({"give_back_only": true}),
        );
        assert_eq!(call(&store, &ledger, settle).await["tracked"], json!(true));
        ledger.end_session(&scope());
        let ended = call(&store, &ledger, sub_reporting("r3", &[])).await;
        assert_eq!(shown(&ended).len(), 3, "{ended}");
        ledger.begin_session_epoch(&scope(), EpochStart::Resume);
        let resumed = call(&store, &ledger, sub_reporting("r4", &["r3"])).await;
        assert_eq!(shown(&resumed), strings(&["gr-2", "gr-3"]), "{resumed}");
        let last = call(&store, &ledger, sub_reporting("r5", &["r4"])).await;
        assert!(shown(&last).is_empty(), "{last}");
    }

    #[tokio::test]
    async fn without_reports_resets_a_subagent_stays_untracked() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        for request in ["r1", "r2"] {
            let extra = merged(tracked(request), json!({"agent_id": "a1"}));
            let reply = call(&store, &ledger, extra).await;
            assert_ok(&reply, false);
            assert_eq!(shown(&reply).len(), 3, "{reply}");
            assert!(reply.get("tracked").is_none(), "{reply}");
        }
        // Sent as false: the same reply, and the caller is told so.
        let extra = merged(sub_reporting("r3", &[]), json!({"reports_resets": false}));
        let reply = call(&store, &ledger, extra).await;
        assert_ok(&reply, false);
        assert_eq!(reply["tracked"], json!(false), "{reply}");
        assert_eq!(ledger.epoch(&agent_scope()), 0, "no scope was opened");
    }

    #[tokio::test]
    async fn reports_resets_without_a_scope_is_untracked() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        for extra in [
            json!({"reports_resets": true}),
            json!({"reports_resets": true, "session_id": " "}),
            merged(sub_reporting("r1", &[]), json!({"stateless": true})),
        ] {
            let reply = call(&store, &ledger, extra).await;
            assert_ok(&reply, false);
            assert_eq!(reply["tracked"], json!(false), "{reply}");
        }
        let reply = call(&store, &ledger, json!({"reports_resets": "yes"})).await;
        assert_eq!(reply["ok"], json!(false), "{reply}");
        let error = reply["error"].as_str().expect("error");
        assert!(error.contains("reports_resets"), "{reply}");
    }

    #[tokio::test]
    async fn a_compaction_during_the_call_records_nothing() {
        let (_tmp, store) = three_rules().await;
        let ledger = started();
        let _hook = set_before_record_hook(compact_on(&ledger));
        let reply = call(&store, &ledger, sub_reporting("r1", &[])).await;
        assert_eq!(reply["tracked"], json!(true), "{reply}");
        assert_eq!(shown(&reply).len(), 3, "{reply}");
        let next = call(&store, &ledger, sub_reporting("r2", &["r1"])).await;
        assert_eq!(shown(&next).len(), 3, "nothing was recorded: {next}");
    }
}
