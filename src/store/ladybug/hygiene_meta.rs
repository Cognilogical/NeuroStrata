use serde_json::Value;

pub(crate) fn parse_hygiene_meta(meta_str: &str) -> Option<Value> {
    if meta_str.trim().is_empty() {
        Some(serde_json::json!({}))
    } else {
        match serde_json::from_str::<Value>(meta_str) {
            Ok(Value::Null) => Some(serde_json::json!({})),
            Ok(v) if v.is_object() => Some(v),
            _ => None,
        }
    }
}
