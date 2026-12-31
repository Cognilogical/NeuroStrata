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

/// Most ids `skip` may carry: more than the give-back limit, because a caller
/// refused for naming too many rules would get none.
pub const GOLDEN_RULES_MAX_SKIP: usize = 1024;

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
    /// Every rule in this one reply, held or not.
    pub whole_list: bool,
    /// The caller reports this context's clears and compactions, so a
    /// subagent or a session unknown after a daemon restart is tracked too.
    /// `None` when not sent.
    pub reports_resets: Option<bool>,
    /// Ids of rules the caller can't show in this hook: left out of the
    /// selection, never recorded, and named in `not_shown` while owed, or
    /// with `whole_list` whether owed or not.
    pub skip: std::collections::HashSet<String>,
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
    if whole_list && max_bytes.is_some() {
        return Err("whole_list cannot be combined with max_bytes".to_string());
    }
    let skip = skipped_ids(object.get("skip"))?;
    if whole_list && flag("stateless") && object.contains_key("skip") {
        return Err("whole_list cannot be combined with skip".to_string());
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
        skip,
    })
}

/// The ids in `skip`, exactly as a reply spelled them: a rule's id can be
/// longer than a request id when it names its namespace.
fn skipped_ids(raw: Option<&Value>) -> Result<std::collections::HashSet<String>, String> {
    let entries = match raw {
        None => return Ok(Default::default()),
        Some(Value::Array(entries)) => entries,
        Some(_) => return Err("skip must be an array".to_string()),
    };
    if entries.len() > GOLDEN_RULES_MAX_SKIP {
        return Err(format!(
            "skip must have at most {GOLDEN_RULES_MAX_SKIP} entries"
        ));
    }
    entries
        .iter()
        .map(|v| match v.as_str() {
            Some(id) if !id.trim().is_empty() => Ok(id.to_string()),
            _ => Err("skip entries must be non-blank strings".to_string()),
        })
        .collect()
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
/// Rules this context does not hold, each whole. A tracked call checks a key
/// only this trigger records, so a rule another tool sent is still owed. It
/// also records claim's metadata key and file touch's text key, so those leave
/// out what was sent here.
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
    use crate::task::{
        golden_rule_entry, golden_rule_hook_key, golden_rule_keys, golden_rule_meta_key,
        select_golden_rules,
    };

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
    let opened = if golden.reports_resets == Some(true) {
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
    let pick = |is_held: &dyn Fn(&Value) -> bool| match golden.max_bytes {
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
    // A skipped rule takes no room, like a held one, but it is still owed.
    let select = |is_held: &dyn Fn(&Value) -> bool| {
        if golden.whole_list {
            let (deferred, shown) =
                (0..entries.len()).partition(|&i| golden.skip.contains(&id_of(&entries[i])));
            return crate::task::GoldenSelection {
                shown,
                deferred,
                ..Default::default()
            };
        }
        let mut chosen = pick(&|e| golden.skip.contains(&id_of(e)) || is_held(e));
        if !golden.skip.is_empty() {
            let (held, owed): (Vec<usize>, Vec<usize>) =
                chosen.held.iter().partition(|&&i| is_held(&entries[i]));
            chosen.held = held;
            chosen.deferred.extend(owed);
            chosen.deferred.sort_unstable();
        }
        chosen
    };
    let selection = match &reply {
        None => select(&|_| false),
        Some(rc) => {
            // Held from the held check through the record, with no await
            // in between.
            let _turn = delivered.reply_turn();
            let chosen = select(&|e| {
                !rc.ended && delivered.is_delivered(&rc.scope, &golden_rule_hook_key(e))
            });
            let keys_of = |entry: &Value| {
                [
                    golden_rule_hook_key(entry),
                    golden_rule_meta_key(entry),
                    delivery_key(&id_of(entry), &text(entry)),
                ]
            };
            // Deferred rules too: file touch or a claim can have sent a
            // version this reply has no room for. Safe before the record,
            // whatever its outcome: in this epoch it can only send a rule
            // again, and in a later one it does nothing.
            let current = entries.iter().map(|e| (id_of(e), golden_rule_keys(e)));
            delivered.drop_older_versions(&rc.scope, rc.epoch, &current.collect());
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
mod tests;
