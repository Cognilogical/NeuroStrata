use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

/// A repair planned from an old copy of a row must not overwrite the row
/// after someone else changed it.
#[tokio::test]
async fn repair_hygiene_write_is_skipped_when_the_row_changed_since_the_read() {
    let dir = std::env::temp_dir().join(format!("ns-repair-cas-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let rule = retired_test_payload("rule", "agent", json!({ "source": "N/A" }));
    store
        .upsert("probe", "r1", vec![0.1, 0.2, 0.3, 0.4], rule)
        .await
        .unwrap();

    // The plan was made from metadata that is no longer what is stored.
    let stale = HygieneRow {
        id: "r1".to_string(),
        mtype: "rule".to_string(),
        loc: "src/x.rs".to_string(),
        content: "kept".to_string(),
        content_empty: false,
        meta_str: r#"{"source":"N/A","an_older_field":1}"#.to_string(),
    };
    let mut writes = Vec::new();
    plan_hygiene_row(&stale, "probe", &PrefetchedView::default(), &mut writes);
    let HygieneWrite::Row { meta_q, .. } = writes.pop().expect("a repair was planned") else {
        panic!("expected a row write")
    };
    let matched = store
        .with_conn(move |conn| {
            Ok(conn
                .query(&meta_q)?
                .next()
                .map(|r| r.row_result())
                .transpose()?
                .is_some())
        })
        .await
        .unwrap();
    assert!(!matched, "a stale plan must not match the changed row");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A blank-content backfill planned from the read must not overwrite
/// content someone saved after the read, even when metadata is unchanged.
#[tokio::test]
async fn repair_hygiene_content_backfill_is_skipped_when_the_content_was_edited() {
    let dir = std::env::temp_dir().join(format!("ns-repair-content-cas-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let payload = |content: &str| MemoryPayload {
        content: content.to_string(),
        user_id: "probe".to_string(),
        memory_type: "fact".to_string(),
        agent_name: Some("probe".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    // `edited` was blank when the repair read it and was edited after;
    // `blank` is still blank.
    store
        .upsert(
            "probe",
            "edited",
            vec![0.1, 0.2, 0.3, 0.4],
            payload("a saved correction"),
        )
        .await
        .unwrap();
    store
        .upsert("probe", "blank", vec![0.1, 0.2, 0.3, 0.4], payload(""))
        .await
        .unwrap();

    let plan = |id: &str| {
        let read = HygieneRow {
            id: id.to_string(),
            mtype: "fact".to_string(),
            loc: String::new(),
            content: String::new(),
            content_empty: true,
            meta_str: "{}".to_string(),
        };
        let mut writes = Vec::new();
        plan_hygiene_row(&read, "probe", &PrefetchedView::default(), &mut writes);
        let HygieneWrite::Row { content_q, .. } = writes.pop().expect("a backfill was planned")
        else {
            panic!("expected a row write")
        };
        content_q.expect("the blank content is backfilled")
    };
    let (edited_q, blank_q) = (plan("edited"), plan("blank"));
    let (edited_matched, blank_matched) = store
        .with_conn(move |conn| {
            Ok((
                conn.query(&edited_q)?
                    .next()
                    .map(|r| r.row_result())
                    .transpose()?
                    .is_some(),
                conn.query(&blank_q)?
                    .next()
                    .map(|r| r.row_result())
                    .transpose()?
                    .is_some(),
            ))
        })
        .await
        .unwrap();
    assert!(
        !edited_matched,
        "the backfill must not overwrite an edit made since the read"
    );
    assert!(blank_matched, "a row that is still blank is backfilled");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The chunk repair re-reads everything inside its own write turn, so what
/// happened after the candidate pass is judged as it is now. A target
/// published after the pass, by a path that resolves logically and not by
/// its literal id, keeps the declaration that names it.
#[tokio::test]
async fn repair_hygiene_chunk_keeps_a_declaration_whose_target_appeared_after_the_candidate_pass() {
    let dir = std::env::temp_dir().join(format!("ns-repair-chunk-target-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];
    let declarer = retired_test_payload(
        "fact",
        "agent",
        json!({ "related_to": ["src/new.rs", "no-such-row"] }),
    );
    store
        .upsert("probe", "declarer", v.clone(), declarer)
        .await
        .unwrap();

    // `src/new.rs` is missing when the candidate pass reads; the file is
    // published (as the id `new.rs`) before the write turn runs.
    let target = retired_test_payload("fact", "agent", json!({}));
    store
        .upsert("probe", "new.rs", v.clone(), target)
        .await
        .unwrap();

    let ids = vec!["declarer".to_string()];
    let (_, dangling) = store
        .with_conn(move |conn| hygiene_repair_chunk(conn, "probe", &ids))
        .await
        .unwrap();
    assert_eq!(
        dangling, 1,
        "the row still had one ref that resolves to nothing"
    );

    let rows = store.list_memories("probe", None, None).await.unwrap();
    let row = rows
        .iter()
        .find(|r| r.id == "declarer")
        .expect("row survives");
    assert_eq!(
        row.payload.metadata["related_to"],
        json!(["src/new.rs"]),
        "the declaration that now resolves is kept"
    );
    assert_eq!(
        row.payload.metadata["archived_refs"],
        json!(["no-such-row"])
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Content saved after the candidate pass is not overwritten by the
/// blank-content backfill, even though the metadata is unchanged; a row
/// that is still blank in the same chunk is backfilled.
#[tokio::test]
async fn repair_hygiene_chunk_leaves_content_edited_after_the_candidate_pass() {
    let dir =
        std::env::temp_dir().join(format!("ns-repair-chunk-content-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let payload = |content: &str| MemoryPayload {
        content: content.to_string(),
        user_id: "probe".to_string(),
        memory_type: "fact".to_string(),
        agent_name: Some("probe".to_string()),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let v = vec![0.1, 0.2, 0.3, 0.4];
    store
        .upsert("probe", "edited", v.clone(), payload(""))
        .await
        .unwrap();
    store
        .upsert("probe", "blank", v.clone(), payload(""))
        .await
        .unwrap();
    // Someone saves a correction on `edited` after the candidate pass.
    store
        .upsert("probe", "edited", v.clone(), payload("a saved correction"))
        .await
        .unwrap();

    let ids = vec!["edited".to_string(), "blank".to_string()];
    store
        .with_conn(move |conn| hygiene_repair_chunk(conn, "probe", &ids))
        .await
        .unwrap();

    let rows = store.list_memories("probe", None, None).await.unwrap();
    let content_of = |id: &str| {
        rows.iter()
            .find(|r| r.id == id)
            .map(|r| r.payload.content.clone())
            .unwrap()
    };
    assert_eq!(content_of("edited"), "a saved correction");
    assert_eq!(
        content_of("blank"),
        "legacy",
        "a row that is still blank is backfilled"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The planner counts a long target as present when exactly one live row id
/// starts with it. The chunk repair sees only the rows it fetched, so check
/// it reproduces that rule: one match keeps the ref, two archive it.
#[tokio::test]
async fn repair_hygiene_chunk_applies_the_unique_prefix_rule() {
    let dir = std::env::temp_dir().join(format!("ns-repair-chunk-prefix-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];
    for id in ["target-row-alpha", "target-row-beta"] {
        store
            .upsert(
                "probe",
                id,
                v.clone(),
                retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
    }
    let declarer = retired_test_payload(
        "fact",
        "agent",
        json!({
            "related_to": ["target-row-al", "target-row"],
        }),
    );
    store
        .upsert("probe", "declarer", v.clone(), declarer)
        .await
        .unwrap();

    let ids = vec!["declarer".to_string()];
    store
        .with_conn(move |conn| hygiene_repair_chunk(conn, "probe", &ids))
        .await
        .unwrap();

    let rows = store.list_memories("probe", None, None).await.unwrap();
    let row = rows
        .iter()
        .find(|r| r.id == "declarer")
        .expect("row survives");
    assert_eq!(
        row.payload.metadata["related_to"],
        json!(["target-row-al"]),
        "one id starts with it"
    );
    assert_eq!(
        row.payload.metadata["archived_refs"],
        json!(["target-row"]),
        "two ids start with it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
