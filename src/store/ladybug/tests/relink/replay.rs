use super::*;
use crate::store::ladybug::tests::common::{
    governs_count, governs_edges_from, insert_row, memory_ddl, open, query_count, rel_table_ddl,
    retired_test_payload, retired_test_store, seed, PROBE_SOURCE,
};
use crate::store::ladybug::tests::relink::store_with_two_declarations;
use serde_json::json;

/// `#487`: on a legacy store whose memories carry unscoped ids and no
/// published generation, `relink_edges` must not delete a pre-existing
/// mention-detector edge or scrub `metadata.mentions` — there is no active
/// symbol index to rediscover against.
#[tokio::test]
async fn relink_edges_preserves_mention_edges_on_a_legacy_unscoped_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy-mention.lbug");
    let mention_edge = "MATCH (a:Memory {id: 'doc'}), (b:Memory {id: 'symbol'}) \
                            CREATE (a)-[:RELATES_TO {source: 'alpha', extractor: 'mention-detector'}]->(b)";
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rel_table_ddl(),
            &insert_row("doc", Some("alpha"), r#"{"mentions": ["symbol"]}"#),
            &insert_row("symbol", Some("alpha"), "{}"),
            mention_edge,
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");

    let created = store
        .relink_edges("alpha", "src")
        .await
        .expect("relink on a legacy store");
    assert_eq!(created, 0, "no active generation means no edge work");

    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory {id: 'doc'})-[r:RELATES_TO]->(b:Memory {id: 'symbol'}) \
                 WHERE r.extractor = 'mention-detector' RETURN count(r)"
                .to_string()
        )
        .await,
        1,
        "the pre-existing mention-detector edge survives relink"
    );
    let (_vector, payload) = store
        .get("alpha", "doc")
        .await
        .expect("read the doc")
        .expect("the doc row exists");
    assert_eq!(
        payload.metadata.get("mentions"),
        Some(&serde_json::json!(["symbol"])),
        "metadata.mentions survives relink verbatim"
    );
}

#[tokio::test]
async fn relinking_does_not_give_a_retired_rule_its_edges_back() {
    let store = retired_test_store().await;
    let file = "probe::src/a.rs";
    let zero = vec![0.0f32; 4];

    // Both rules are written before the file exists, so only relinking can
    // give them edges.
    store
        .upsert(
            "probe",
            "retired-rule",
            zero.clone(),
            retired_test_payload("rule", "agent", json!({ "governs": [file], "valid_to": 1 })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "live-rule",
            zero.clone(),
            retired_test_payload("rule", "agent", json!({ "governs": [file] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            file,
            zero,
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();

    store
        .relink_edges("probe", PROBE_SOURCE)
        .await
        .expect("relink");

    assert_eq!(
        governs_edges_from(&store, "live-rule").await,
        1,
        "a live rule is relinked"
    );
    assert_eq!(
        governs_edges_from(&store, "retired-rule").await,
        0,
        "a retired rule is not"
    );
}

/// Both declarations are replayed, including the one that names the file by
/// its old absolute path.
#[tokio::test]
async fn relinking_replays_every_declaration_once() {
    let store = store_with_two_declarations().await;

    let created = store
        .relink_edges("probe", PROBE_SOURCE)
        .await
        .expect("relink");
    assert_eq!(created, 2, "both declarations name a node that exists");
    assert_eq!(governs_count(&store).await, 2);
}

/// A rule that declares a file by a superseded generation-scoped id
/// (`probe::1::src/a.rs`) relinks onto the active generation's row
/// (`probe::2::src/a.rs`) instead of stranding on the stale id (#556).
#[tokio::test]
async fn relink_remaps_a_superseded_scoped_declaration_onto_the_active_generation() {
    let dir = std::env::temp_dir().join(format!("ns-relink-superseded-{}", uuid::Uuid::new_v4()));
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
    // The rule names the file by its generation-1 id, but generation 2 is
    // the published tree, so generation 1 is superseded and unreachable.
    let file_id = crate::parser::ingest::generation_scoped_id("probe", 2, "src/a.rs");
    let rows = [
        seed("rule", r#"{"governs": ["probe::1::src/a.rs"]}"#),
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
        .publish_generation("probe", PROBE_SOURCE, 2)
        .await
        .expect("publish generation 2");

    let created = store
        .relink_edges("probe", PROBE_SOURCE)
        .await
        .expect("relink");
    assert_eq!(created, 1, "the superseded declaration still relinks");
    assert!(
        store
            .has_edge("probe", "rule", "GOVERNS", &file_id)
            .await
            .unwrap(),
        "the edge lands on the active generation-2 row"
    );
    assert!(
        !store
            .has_edge("probe", "rule", "GOVERNS", "probe::1::src/a.rs")
            .await
            .unwrap(),
        "no edge strands on the superseded generation-1 id"
    );
}

/// Relinking runs at the end of every ingest, so running it twice must not
/// double the graph. The count is of edges actually created, not of
/// statements that did not error -- the loop this replaced reported the
/// latter, so it claimed hundreds of edges on a run that made none.
#[tokio::test]
async fn relinking_twice_creates_nothing_the_second_time() {
    let store = store_with_two_declarations().await;

    assert_eq!(
        store
            .relink_edges("probe", PROBE_SOURCE)
            .await
            .expect("first"),
        2
    );
    assert_eq!(
        store
            .relink_edges("probe", PROBE_SOURCE)
            .await
            .expect("second"),
        0,
        "the edges already exist, so none are created"
    );
    assert_eq!(governs_count(&store).await, 2);
}

#[tokio::test]
async fn relinking_twice_with_mentions_creates_nothing_the_second_time() {
    let store = retired_test_store().await;
    let sym_id = crate::parser::ingest::generation_scoped_id(
        "probe",
        1,
        "src/a.rs#functions:compute_relink_digest",
    );
    store
        .upsert(
            "probe",
            &sym_id,
            vec![0.0; 4],
            retired_test_payload(
                "symbol",
                "auto-ingestor",
                json!({ "source_key": PROBE_SOURCE }),
            ),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .unwrap();

    let mut rule_payload = retired_test_payload("rule", "agent", json!({}));
    rule_payload.content = "Always validate compute_relink_digest before publishing.".into();
    store
        .upsert("probe", "rule-mention", vec![0.0; 4], rule_payload)
        .await
        .unwrap();

    assert_eq!(
        store
            .relink_edges("probe", PROBE_SOURCE)
            .await
            .expect("first relink after upsert with mentions"),
        0,
        "upsert already created the mention-detector edge, so relink creates nothing"
    );
    assert_eq!(
        store
            .relink_edges("probe", PROBE_SOURCE)
            .await
            .expect("second relink"),
        0,
        "repeating relink does not delete and recreate unchanged mention-detector edges"
    );

    // Publish generation 2 so the mentioned symbol's scoped ID changes:
    // relink_edges must update metadata["mentions"] via UNWIND and replace
    // the stale gen-1 mention edge once, then do nothing on a repeat pass.
    let sym_id_gen2 = crate::parser::ingest::generation_scoped_id(
        "probe",
        2,
        "src/a.rs#functions:compute_relink_digest",
    );
    store
        .upsert(
            "probe",
            &sym_id_gen2,
            vec![0.0; 4],
            retired_test_payload(
                "symbol",
                "auto-ingestor",
                json!({ "source_key": PROBE_SOURCE }),
            ),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", PROBE_SOURCE, 2)
        .await
        .unwrap();

    assert_eq!(
        store
            .relink_edges("probe", PROBE_SOURCE)
            .await
            .expect("relink after gen 2"),
        1,
        "new generation re-targets the mention edge once"
    );
    let updated_rule = store
        .get("probe", "rule-mention")
        .await
        .unwrap()
        .expect("rule exists");
    assert_eq!(
        updated_rule.1.metadata.get("mentions"),
        Some(&json!([sym_id_gen2])),
        "mentions metadata updated to generation 2 symbol id"
    );
    assert_eq!(
        store
            .relink_edges("probe", PROBE_SOURCE)
            .await
            .expect("repeat relink after gen 2"),
        0,
        "repeating relink after gen 2 creates nothing"
    );
}
