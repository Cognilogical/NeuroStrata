use super::*;
use serde_json::json;

mod legacy_rows;
mod machine_records;

/// Write one row straight into the engine under an exact id and payload,
/// the way a release that predates DR-2 left it behind.
pub(in crate::store::ladybug::tests) async fn seed_legacy_row_with_payload(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
) {
    let query = format!(
            "CREATE (:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '', location: '{}', location_lines: '', metadata: '{}'}})",
            escape_ladybug_string(id),
            escape_ladybug_string(namespace),
            escape_ladybug_string(&payload.content),
            escape_ladybug_string(&payload.user_id),
            escape_ladybug_string(&payload.memory_type),
            escape_ladybug_string(&payload.location),
            escape_ladybug_string(&payload.metadata.to_string()),
        );
    store
        .with_conn(move |conn| {
            conn.query(&query)?;
            Ok(())
        })
        .await
        .expect("seed the legacy row");
}

pub(in crate::store::ladybug::tests) fn audit_test_payload(trace: &str) -> MemoryPayload {
    MemoryPayload {
        content: format!("guard_validate [allow] Bash: trace {trace}, payload_hash 7, rules none"),
        user_id: "system".to_string(),
        memory_type: "guard_event".to_string(),
        agent_name: Some("thalamic_bus".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"trace_id": trace, "verdict": "allow", "rule_ids_triggered": []}),
    }
}
