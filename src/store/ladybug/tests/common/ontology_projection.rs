use super::*;
use crate::store::ladybug::tests::ontology::FaultGuard;
use serde_json::json;

impl FaultGuard {
    pub(in crate::store::ladybug::tests) fn arm(
        store: &LadybugStore,
        faults: &[fault_injection::Fault],
    ) -> Self {
        let key = store.test_fault_key();
        fault_injection::arm(key, faults);
        Self { key }
    }
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        fault_injection::disarm(self.key);
    }
}

pub(in crate::store::ladybug::tests) fn rule_payload() -> MemoryPayload {
    MemoryPayload {
        content: "rule body".to_string(),
        user_id: "u1".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"source": "owner", "enforcement": "ENFORCED"}),
    }
}

pub(in crate::store::ladybug::tests) fn registry_payload(
    owner: &str,
    shacl: Option<&str>,
    restricted_to: Option<&str>,
) -> MemoryPayload {
    let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    if let Some(shacl) = shacl {
        metadata["shacl_shapes"] = json!(shacl);
    }
    if let Some(restricted) = restricted_to {
        metadata["visible_to"] = json!([{ "principal": restricted, "role": "owner" }]);
    }
    MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: owner.to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

pub(in crate::store::ladybug::tests) async fn generation_row_count(
    store: &LadybugStore,
    namespace: &str,
) -> i64 {
    let namespace = namespace.to_string();
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&format!(
                "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' RETURN count(*)",
                escape_ladybug_string(&namespace)
            ))?;
            let row = rows
                .next()
                .expect("count query returns one row")
                .row_result()?;
            Ok(catalog_column_value(&row, 0)
                .parse::<i64>()
                .expect("count is an integer"))
        })
        .await
        .expect("count generation rows")
}
