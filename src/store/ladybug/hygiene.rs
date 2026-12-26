use serde_json::Value;

/// Parse hygiene-row metadata. Empty, blank and JSON `null` read as an empty
/// public object; unreadable or non-object metadata returns `None` so the
/// caller leaves the row untouched and does not erase its access list.
pub(crate) fn hygiene_meta(meta_str: &str) -> Option<Value> {
    match meta_str.trim() {
        "" => Some(serde_json::json!({})),
        s => match serde_json::from_str::<Value>(s) {
            Ok(Value::Null) => Some(serde_json::json!({})),
            Ok(v) if v.is_object() => Some(v),
            _ => None,
        },
    }
}

/// Whether row metadata marks the row archived.
pub(crate) fn hygiene_meta_archived_inner(meta_str: &str) -> bool {
    serde_json::from_str::<Value>(meta_str)
        .ok()
        .and_then(|m| m.get("archived").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}
