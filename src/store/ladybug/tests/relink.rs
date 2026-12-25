use super::*;
use crate::store::ladybug::tests::common::PROBE_SOURCE;

mod mention_scope;
mod replay;

/// A store with three nodes: a rule that declares the file it governs, a
/// second rule that declares the same file the way ingestion used to write
/// it -- absolute -- and the file itself.
pub(in crate::store::ladybug::tests) async fn store_with_two_declarations() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-relink-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let mut store = LadybugStore::for_testing(dir.join("db"), 4).expect("open temp database");
    store.test_cleanup_dir = Some(TestCleanupDir(dir));
    store.init("probe").await.expect("create the schema");

    let seed = |id: &str, metadata: &str| {
        format!(
                "CREATE (m:Memory {{id: '{}', namespace: 'probe', content: 'c', user_id: 'u', memory_type: 't', agent_name: 'a', location: '', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0]}})",
                escape_ladybug_string(id),
                escape_ladybug_string(metadata)
            )
    };
    // Ingested nodes are generation-scoped now, and generation 1 is the
    // published tree the relink must attach to. The file row therefore
    // carries the scoped id, and the active pointer is flipped below.
    let file_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs");
    let rows = [
        seed("rule", r#"{"governs": ["src/a.rs"]}"#),
        seed("legacy", r#"{"governs": ["C:/old/checkout/src/a.rs"]}"#),
        seed(&file_id, "{}"),
    ];
    for row in rows {
        store
            .with_conn(move |conn| {
                conn.query(&row)?;
                Ok(())
            })
            .await
            .expect("seed a memory");
    }
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .expect("publish generation 1");
    store
}
