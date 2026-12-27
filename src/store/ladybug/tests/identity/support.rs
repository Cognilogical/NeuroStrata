use super::*;
use crate::store::ladybug::tests::common::{
    read_sidecar, serving_descriptor_for, store_state_fixture, store_state_payload,
    StoreStateFixture,
};

/// A remote embedders.json entry at the fixture width: base_url
/// and api_key_env both set — the predicate `build_embedder`
/// branches on — with `api_model` present or absent.
pub(in crate::store::ladybug::tests) fn write_remote_embedders_config(
    config_dir: &std::path::Path,
    api_model: Option<&str>,
) {
    let api_model_field = match api_model {
        Some(model) => format!(",\"api_model\":\"{model}\""),
        None => String::new(),
    };
    std::fs::write(
            config_dir.join("embedders.json"),
            format!(
                "[{{\"model_name\":\"RemoteEntry\",\"dimensions\":4,\"base_url\":\"http://127.0.0.1:9/v1\",\"api_key_env\":\"NS_TEST_REMOTE_KEY\"{api_model_field}}}]"
            ),
        )
        .expect("write fixture remote embedders.json");
}

/// The recorded identity a sidecar owns — everything except the `#212`
/// health fields, which a checkpoint or a recovery legitimately advances
/// in place. The invariant "this open never moves the recorded identity"
/// is about these fields, not about the health bytes beside them.
pub(in crate::store::ladybug::tests) fn sidecar_identity(
    db: &std::path::Path,
) -> serde_json::Value {
    let mut value = read_sidecar(db);
    if let Some(object) = value.as_object_mut() {
        for key in [
            "last_recovery",
            "last_checkpoint_at",
            "last_checkpoint_duration_ms",
            "checkpoint_failures",
        ] {
            object.remove(key);
        }
    }
    value
}

/// The legacy placeholder descriptor `store_embedding_descriptor`
/// produces with `NEUROSTRATA_MODEL` unset.
pub(in crate::store::ladybug::tests) fn placeholder_descriptor(
    dims: usize,
) -> crate::traits::EmbeddingDescriptor {
    crate::traits::EmbeddingDescriptor {
        provider: "store-registered".into(),
        model: "local-fastembed".into(),
        revision: "store-lifetime".into(),
        dims,
        normalization: "unknown".into(),
        preprocessing: "unknown".into(),
        distance_metric: "cosine".into(),
    }
}

/// A remote embedder's descriptor: the shape
/// `RemoteEmbedder::embedding_descriptor` produces, and the shape a
/// matching remote configured entry synthesizes.
pub(in crate::store::ladybug::tests) fn remote_descriptor_for(
    model: &str,
) -> crate::traits::EmbeddingDescriptor {
    crate::traits::EmbeddingDescriptor {
        provider: "openai-compatible".into(),
        model: model.into(),
        revision: "unknown".into(),
        dims: 4,
        normalization: "unknown".into(),
        preprocessing: "unknown".into(),
        distance_metric: "cosine".into(),
    }
}

/// A data-bearing fixture: a store recorded under BGESmallENV15 with one
/// row landed, its instance dropped.
pub(in crate::store::ladybug::tests) async fn data_bearing_store_fixture(
    tag: &str,
) -> StoreStateFixture {
    let fx = store_state_fixture(tag, "BGESmallENV15");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store.init("probe").await.expect("init");
    store
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("seed upsert");
    assert!(
        crate::model_choice::store_has_data(&fx.db),
        "the fixture store is data-bearing"
    );
    drop(store);
    fx
}

/// Raw handle fixture for the attestation-helper tests: run
/// `body` against a connection to a database at a fresh temp
/// path, with no NeuroStrata schema created unless the body
/// creates it.
pub(in crate::store::ladybug::tests) fn with_attestation_conn(
    name: &str,
    body: impl FnOnce(&Connection),
) {
    // #88: a UUID suffix, not just the pid, so concurrent test
    // processes/iterations never share a fixture directory.
    let root = std::env::temp_dir().join(format!(
        "{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the fixture root");
    let db_path = root.join("attestation.db");
    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024);
    let raw = Database::new(&db_path, cfg).expect("raw open");
    let conn = Connection::new(&raw).expect("raw connection");
    body(&conn);
    drop(conn);
    drop(raw);
    let _ = std::fs::remove_dir_all(&root);
}

pub(in crate::store::ladybug::tests) fn attestation_node_ddl(width: usize) -> String {
    // Mirrors `memory_table_ddl`: the recreation DDL names the
    // serving width, so the drop/recreate leg exercised here is
    // the production one.
    format!("CREATE NODE TABLE Memory (id STRING, namespace STRING, content STRING, user_id STRING, memory_type STRING, agent_name STRING, location STRING, location_lines STRING, metadata STRING, embedding FLOAT[{width}], PRIMARY KEY (id))")
}

/// All five production rel tables (#83, #88): the attestation
/// fixture mirrors the schema `memory_table_ddl` creates, so the
/// drop/recreate leg exercised here is the production one.
pub(in crate::store::ladybug::tests) const ATTESTATION_REL_DDLS: [&str; 5] = [
        "CREATE REL TABLE RELATES_TO (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)",
        "CREATE REL TABLE CONTAINS (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)",
        "CREATE REL TABLE GOVERNS (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)",
        "CREATE REL TABLE EXTRACTED_FROM (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)",
        "CREATE REL TABLE DEPENDS_ON (FROM Memory TO Memory, source STRING, valid_from INT64, valid_to INT64, generation INT64, extractor STRING, confidence DOUBLE, evidence_id STRING, origin STRING)",
    ];

/// The physical width of `Memory.embedding` as the engine's
/// catalog reports it for an already-open store.
pub(in crate::store::ladybug::tests) async fn physical_embedding_width(
    store: &LadybugStore,
) -> Option<usize> {
    store
        .with_conn(|conn| {
            let mut width = None;
            for row in conn.query("CALL table_info('Memory') RETURN *")? {
                let row = row.row_result()?;
                let name = match row.get(1) {
                    Some(lbug::Value::String(s)) => s.as_str(),
                    _ => continue,
                };
                if name != "embedding" {
                    continue;
                }
                if let Some(lbug::Value::String(ty)) = row.get(2) {
                    width = ty
                        .strip_prefix("FLOAT[")
                        .and_then(|rest| rest.strip_suffix(']'))
                        .and_then(|digits| digits.parse::<usize>().ok());
                }
            }
            Ok(width)
        })
        .await
        .expect("read the physical embedding width")
}
