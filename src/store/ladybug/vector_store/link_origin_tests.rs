//! Every writer that creates a link stamps `origin` and `confidence`.
//!
//! A link created with `origin` left NULL, from an existing node to one made
//! since the last checkpoint, made lbug's checkpoint fail with "String
//! dictionary index is outside the offset table" on a store whose origin
//! column already read inconsistently. These tests pin that each writer sets
//! both columns at creation, the same values the start-up backfill uses.

use super::super::*;
use serde_json::{Value, json};

async fn origin_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-link-origin-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let mut store = LadybugStore::for_testing(dir.join("db"), 4).expect("open temp database");
    store.test_cleanup_dir = Some(TestCleanupDir(dir));
    store.init("probe").await.expect("create the schema");
    store
}

fn payload(memory_type: &str, user_id: &str, metadata: Value) -> MemoryPayload {
    MemoryPayload {
        content: format!("a {} row", memory_type),
        user_id: user_id.to_string(),
        memory_type: memory_type.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

/// (extractor, origin, confidence) of every `rel` link leaving `from`.
async fn links_from(store: &LadybugStore, from: &str, rel: &str) -> Vec<(String, String, f64)> {
    let query = format!(
        "MATCH (a:Memory {{id: '{}'}})-[r:{}]->(b:Memory) RETURN r.extractor, r.origin, r.confidence",
        escape_ladybug_string(from),
        rel
    );
    store
        .with_conn(move |conn| {
            let mut out = Vec::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                let text = |v: &lbug::Value| match v {
                    lbug::Value::String(s) => s.clone(),
                    other => format!("<{other:?}>"),
                };
                let confidence = match &row[2] {
                    lbug::Value::Double(d) => *d,
                    lbug::Value::Float(f) => f64::from(*f),
                    _ => f64::NAN,
                };
                out.push((text(&row[0]), text(&row[1]), confidence));
            }
            Ok(out)
        })
        .await
        .expect("read the links")
}

fn assert_stamped(links: &[(String, String, f64)], extractor: &str) {
    assert!(
        links.iter().any(|(e, _, _)| e == extractor),
        "expected a '{extractor}' link, got {links:?}"
    );
    for (e, origin, confidence) in links {
        assert_eq!(origin, "local", "'{e}' link origin: {links:?}");
        assert_eq!(*confidence, 1.0, "'{e}' link confidence: {links:?}");
    }
}

#[tokio::test]
async fn an_upserted_declared_link_gets_origin_and_confidence() {
    let store = origin_test_store().await;
    let file = "probe::src/a.rs";
    store
        .upsert(
            "probe",
            file,
            vec![0.0; 4],
            payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "rule-governs",
            vec![0.0; 4],
            payload("rule", "agent", json!({ "governs": [file] })),
        )
        .await
        .unwrap();

    assert_stamped(
        &links_from(&store, "rule-governs", "GOVERNS").await,
        "upsert",
    );
}

#[tokio::test]
async fn an_upserted_mention_link_gets_origin_and_confidence() {
    let store = origin_test_store().await;
    let source = "/worktrees/probe";
    let sym_id = crate::parser::ingest::generation_scoped_id(
        "probe",
        1,
        "src/a.rs#functions:compute_origin_digest",
    );
    store
        .upsert(
            "probe",
            &sym_id,
            vec![0.0; 4],
            payload("symbol", "auto-ingestor", json!({ "source_key": source })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", source, 1).await.unwrap();

    let mut rule = payload("rule", "agent", json!({}));
    rule.content = "Always validate compute_origin_digest before publishing.".into();
    store
        .upsert("probe", "rule-mention", vec![0.0; 4], rule)
        .await
        .unwrap();

    assert_stamped(
        &links_from(&store, "rule-mention", "RELATES_TO").await,
        "mention-detector",
    );
}

#[tokio::test]
async fn an_action_batch_link_gets_origin_and_confidence() {
    use crate::rdf::action::{
        ActionWriteSet, EdgeDelta, EdgeMutationOp, ExpectedHead, StagedMemoryWrite,
    };

    let store = origin_test_store().await;
    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![
                    ExpectedHead::AbsentOrInactive {
                        row_id: "probe::target".to_string(),
                    },
                    ExpectedHead::AbsentOrInactive {
                        row_id: "probe::source".to_string(),
                    },
                ],
                writes: vec![
                    StagedMemoryWrite {
                        id: "probe::target".to_string(),
                        vector: vec![0.1; 4],
                        payload: payload("fact", "agent", json!({})),
                    },
                    StagedMemoryWrite {
                        id: "probe::source".to_string(),
                        vector: vec![0.1; 4],
                        payload: payload(
                            "fact",
                            "agent",
                            json!({ "related_to": ["probe::target"] }),
                        ),
                    },
                ],
                edge_deltas: vec![EdgeDelta {
                    source: "probe::source".to_string(),
                    relation: "GOVERNS".to_string(),
                    target: "probe::target".to_string(),
                    existed_before: false,
                    op: EdgeMutationOp::EnsurePresent,
                }],
            },
        )
        .await
        .expect("commit the batch");

    // The row's declared link goes through the action row writer, the edge
    // delta through the action edge writer.
    assert_stamped(
        &links_from(&store, "probe::source", "RELATES_TO").await,
        "upsert",
    );
    assert_stamped(
        &links_from(&store, "probe::source", "GOVERNS").await,
        "action",
    );
}

#[tokio::test]
async fn a_relinked_link_gets_origin_and_confidence() {
    let store = origin_test_store().await;
    let file = "probe::src/a.rs";
    // The rule is written before the file exists, so only relinking can give
    // it its link.
    store
        .upsert(
            "probe",
            "rule-late",
            vec![0.0; 4],
            payload("rule", "agent", json!({ "governs": [file] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            file,
            vec![0.0; 4],
            payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    assert!(links_from(&store, "rule-late", "GOVERNS").await.is_empty());

    store
        .relink_edges("probe", "/worktrees/probe")
        .await
        .expect("relink");

    let links = links_from(&store, "rule-late", "GOVERNS").await;
    assert_eq!(links.len(), 1, "relink creates the link: {links:?}");
    for (e, origin, confidence) in &links {
        assert_eq!(origin, "local", "'{e}' link origin: {links:?}");
        assert_eq!(*confidence, 1.0, "'{e}' link confidence: {links:?}");
    }
}

/// Give every link leaving `from` a provenance no writer would set, and a
/// `valid_from` of 7, so a re-merge that rewrote the provenance would show, and
/// one that did not run at all would leave `valid_from` at 7.
async fn mark_links_from(store: &LadybugStore, from: &str) {
    let query = format!(
        "MATCH (a:Memory {{id: '{}'}})-[r]->(b:Memory) SET r.origin = 'imported', r.confidence = 0.4, r.valid_from = 7",
        escape_ladybug_string(from)
    );
    store
        .with_conn(move |conn| {
            conn.query(&query)?;
            Ok(())
        })
        .await
        .expect("mark the links");
}

/// The one `rel` link leaving `from` was merged again (its ON MATCH moved
/// `valid_from`) and kept its marked origin and confidence.
async fn assert_kept(store: &LadybugStore, from: &str, rel: &str) {
    let query = format!(
        "MATCH (a:Memory {{id: '{}'}})-[r:{}]->(b:Memory) RETURN r.origin, r.confidence, r.valid_from",
        escape_ladybug_string(from),
        rel
    );
    let links: Vec<String> = store
        .with_conn(move |conn| {
            let mut out = Vec::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                out.push(format!("{} {} {}", row[0], row[1], row[2]));
            }
            Ok(out)
        })
        .await
        .expect("read the links");
    assert_eq!(links.len(), 1, "one {rel} link, not a second: {links:?}");
    let fields: Vec<&str> = links[0].split(' ').collect();
    assert_eq!(
        fields[0], "imported",
        "{rel} origin was rewritten: {links:?}"
    );
    assert_eq!(
        fields[1].parse::<f64>().ok(),
        Some(0.4),
        "{rel} confidence was rewritten: {links:?}"
    );
    assert_ne!(fields[2], "7", "{rel} link was not merged again: {links:?}");
}

/// Re-merging a link that already exists leaves its origin and confidence as
/// they were: only creation stamps them. Covers the three MERGE writers: the
/// upsert declared-link writer, and the action row and edge-delta writers.
#[tokio::test]
async fn a_re_merged_link_keeps_its_origin_and_confidence() {
    use crate::rdf::action::{
        ActionWriteSet, EdgeDelta, EdgeMutationOp, ExpectedHead, StagedMemoryWrite,
    };

    let store = origin_test_store().await;

    // Upsert writer.
    let file = "probe::src/a.rs";
    let rule = || payload("rule", "agent", json!({ "governs": [file] }));
    store
        .upsert(
            "probe",
            file,
            vec![0.0; 4],
            payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert("probe", "rule-again", vec![0.0; 4], rule())
        .await
        .unwrap();
    mark_links_from(&store, "rule-again").await;
    // Changed content, so the second write is a real update that runs the
    // link writer again.
    let mut updated = rule();
    updated.content = "the rule, reworded".to_string();
    store
        .upsert("probe", "rule-again", vec![0.0; 4], updated)
        .await
        .unwrap();
    assert_kept(&store, "rule-again", "GOVERNS").await;

    // Action writers.
    let source = || payload("fact", "agent", json!({ "related_to": ["probe::target"] }));
    let delta = || EdgeDelta {
        source: "probe::source".to_string(),
        relation: "GOVERNS".to_string(),
        target: "probe::target".to_string(),
        existed_before: false,
        op: EdgeMutationOp::EnsurePresent,
    };
    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![
                    ExpectedHead::AbsentOrInactive {
                        row_id: "probe::target".to_string(),
                    },
                    ExpectedHead::AbsentOrInactive {
                        row_id: "probe::source".to_string(),
                    },
                ],
                writes: vec![
                    StagedMemoryWrite {
                        id: "probe::target".to_string(),
                        vector: vec![0.1; 4],
                        payload: payload("fact", "agent", json!({})),
                    },
                    StagedMemoryWrite {
                        id: "probe::source".to_string(),
                        vector: vec![0.1; 4],
                        payload: source(),
                    },
                ],
                edge_deltas: vec![delta()],
            },
        )
        .await
        .expect("create through the action batch");
    mark_links_from(&store, "probe::source").await;

    let (_, live) = store.get("probe", "probe::source").await.unwrap().unwrap();
    let now_ts = crate::rdf::action::current_action_timestamp();
    let fingerprint = crate::rdf::scenario::fingerprint_live_row(Some(&live), now_ts);
    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![ExpectedHead::RowFingerprint {
                    row_id: "probe::source".to_string(),
                    expected_fingerprint: fingerprint,
                }],
                writes: vec![StagedMemoryWrite {
                    id: "probe::source".to_string(),
                    vector: vec![0.1; 4],
                    payload: source(),
                }],
                edge_deltas: vec![EdgeDelta {
                    existed_before: true,
                    ..delta()
                }],
            },
        )
        .await
        .expect("re-merge through the action batch");
    assert_kept(&store, "probe::source", "RELATES_TO").await;
    assert_kept(&store, "probe::source", "GOVERNS").await;
}
