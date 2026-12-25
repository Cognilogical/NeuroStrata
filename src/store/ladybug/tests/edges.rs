use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

mod declaration_resolution;
mod known_ids;
mod provenance;
mod vocabulary;
mod write_shape;

pub(in crate::store::ladybug::tests) fn well_formed_topology() -> Value {
    json!({
        "component": "api-gateway",
        "target_system": "ledger-service",
        "channel": "mTLS",
        "credential_boundary": "eu-west-1 VPC",
        "reason": "the ledger accepts traffic only from inside the VPC",
    })
}

pub(in crate::store::ladybug::tests) fn fact_with_topology(topology: Value) -> MemoryPayload {
    MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "fact".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "topology": topology }),
    }
}

pub(in crate::store::ladybug::tests) fn well_formed_attempt() -> Value {
    json!({
        "approach": "retry with backoff",
        "outcome": "failed",
        "failure_mode": "timeout",
        "context": "under load"
    })
}

pub(in crate::store::ladybug::tests) fn fact_with_attempt(attempt: Value) -> MemoryPayload {
    MemoryPayload {
        content: "c".into(),
        user_id: "u".into(),
        memory_type: "fact".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "attempt": attempt }),
    }
}

pub(in crate::store::ladybug::tests) async fn assert_f6_evidence_id_hash(
    hash_field: &str,
    hash: &str,
    expected: &str,
) {
    let store = retired_test_store().await;
    let v = vec![0.1, 0.2, 0.3, 0.4];
    store
        .upsert(
            "probe",
            "target-node",
            v.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    let mut metadata = json!({
        "governs": ["target-node"],
        "absolute_path": "src/a.rs",
        "source": "src/a.rs"
    });
    metadata[hash_field] = json!(hash);
    let mut declarer = retired_test_payload("rule", "agent", metadata);
    declarer.location = "src/a.rs".to_string();
    declarer.location_lines = "3-4".to_string();
    store
        .upsert("probe", "declaring-rule", v, declarer)
        .await
        .expect("persist declaration and its resolved edge");

    let evidence_ids = store
            .with_conn(|conn| {
                let rows = conn.query(
                    "MATCH (a:Memory {id: 'declaring-rule'})-[r:GOVERNS]->(b:Memory {id: 'target-node'}) RETURN r.evidence_id",
                )?;
                let mut out = Vec::new();
                for row in rows {
                    let row = row.row_result()?;
                    out.push(format!("{}", row[0]));
                }
                Ok(out)
            })
            .await
            .unwrap();
    assert_eq!(evidence_ids, vec![expected.to_string()]);

    let (_, payload) = store
        .get("probe", "declaring-rule")
        .await
        .unwrap()
        .expect("persisted declaration");
    let sources = payload.metadata["edge_sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["evidence_id"], expected);
    assert_eq!(sources[0]["content_hash"], hash);
    assert_eq!(sources[0]["file"], "src/a.rs");
    assert_eq!(sources[0]["line_start"], 3);
    assert_eq!(sources[0]["line_end"], 4);
}
