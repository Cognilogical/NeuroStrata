use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

/// The hygiene repair must not DESTROY a structured source. Reading
/// `metadata.source` as a string alone made an object source look blank,
/// and the repair then overwrote the provenance it was meant to preserve
/// with the row's location. `crate::traits::has_source` is the canonical
/// predicate for "this names its origin", so the repair asks it too.
#[tokio::test]
async fn repair_hygiene_keeps_an_object_valued_rule_source() {
    let dir = std::env::temp_dir().join(format!("ns-repair-src-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];

    let rule = retired_test_payload(
        "rule",
        "agent",
        json!({
            "source": { "kind": "release-run", "ref": "v1.16.0" },
        }),
    );
    store
        .upsert("probe", "rule-object-source", v.clone(), rule)
        .await
        .unwrap();

    let (shape_fixes, _) = store.repair_namespace_hygiene("probe").await.unwrap();
    assert_eq!(
        shape_fixes, 0,
        "an object source is provenance: nothing to repair"
    );

    let rows = store.list_memories("probe", None, None).await.unwrap();
    let row = rows
        .iter()
        .find(|r| r.id == "rule-object-source")
        .expect("the row survives the repair");
    assert_eq!(
        row.payload.metadata.get("source"),
        Some(&json!({ "kind": "release-run", "ref": "v1.16.0" })),
        "the repair must not overwrite an object source with a string"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `source` is published to mesh peers, so the repair fills a missing one
/// from the row's location only when that location is relative. An
/// absolute one names the author's machine (Windows or POSIX).
#[tokio::test]
async fn repair_hygiene_never_copies_an_absolute_location_into_source() {
    let dir = std::env::temp_dir().join(format!("ns-repair-abs-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];

    for (id, location) in [
        (
            "rule-windows",
            r"C:\Users\src-leak-sentinel\proj\src\lib.rs",
        ),
        ("rule-posix", "/home/src-leak-sentinel/proj/src/lib.rs"),
        ("rule-relative", "src/lib.rs"),
    ] {
        let rule = MemoryPayload {
            location: location.to_string(),
            ..retired_test_payload("rule", "agent", json!({}))
        };
        store.upsert("probe", id, v.clone(), rule).await.unwrap();
    }

    store.repair_namespace_hygiene("probe").await.unwrap();

    let rows = store.list_memories("probe", None, None).await.unwrap();
    let source = |id: &str| {
        rows.iter()
            .find(|r| r.id == id)
            .and_then(|r| r.payload.metadata.get("source").cloned())
    };
    assert_eq!(source("rule-windows"), Some(json!("legacy-rule")));
    assert_eq!(source("rule-posix"), Some(json!("legacy-rule")));
    assert_eq!(source("rule-relative"), Some(json!("src/lib.rs")));
    // Neither absolute location (Windows nor POSIX) may leak a host path.
    for id in ["rule-windows", "rule-posix", "rule-relative"] {
        let s = source(id)
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap();
        assert!(!s.contains("src-leak-sentinel"), "{id} leaked a host path");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The batched repair must do what the per-row one did: archive refs that
/// resolve to nothing, keep ones that do, make the missing edge, and then
/// find nothing left to do.
#[tokio::test]
async fn repair_hygiene_archives_dangling_refs_makes_edges_and_settles() {
    let dir = std::env::temp_dir().join(format!("ns-repair-dangling-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];

    let target = retired_test_payload("fact", "agent", json!({}));
    store
        .upsert("probe", "target-row", v.clone(), target)
        .await
        .unwrap();
    let declarer = retired_test_payload(
        "fact",
        "agent",
        json!({
            "related_to": ["target-row", "no-such-row", "samples"],
        }),
    );
    store
        .upsert("probe", "declarer", v.clone(), declarer)
        .await
        .unwrap();

    let (_, dangling) = store.repair_namespace_hygiene("probe").await.unwrap();
    assert_eq!(dangling, 1, "one row had refs that resolve to nothing");

    let rows = store.list_memories("probe", None, None).await.unwrap();
    let row = rows
        .iter()
        .find(|r| r.id == "declarer")
        .expect("row survives");
    assert_eq!(row.payload.metadata["related_to"], json!(["target-row"]));
    let archived = row.payload.metadata["archived_refs"].as_array().unwrap();
    assert!(archived.contains(&json!("no-such-row")) && archived.contains(&json!("samples")));

    let edge_targets = store
        .with_conn(|conn| {
            let res = conn.query(
                "MATCH (a:Memory {id: 'declarer'})-[r:RELATES_TO]->(b:Memory) RETURN b.id",
            )?;
            let mut out = Vec::new();
            for row in res {
                let row = row.row_result()?;
                out.push(format!("{}", row[0]));
            }
            Ok(out)
        })
        .await
        .unwrap();
    assert!(
        edge_targets.contains(&"target-row".to_string()),
        "edges: {edge_targets:?}"
    );

    let again = store.repair_namespace_hygiene("probe").await.unwrap();
    assert_eq!(again, (0, 0), "a second pass has nothing left to repair");
    let _ = std::fs::remove_dir_all(&dir);
}

/// G1: a failed chunk must not discard the counts from chunks that
/// committed, and the run must keep going.
#[tokio::test]
async fn chunk_failure_keeps_prior_counts() {
    let dir = std::env::temp_dir().join(format!("ns-chunk-fail-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let ids: Vec<String> = (0..60).map(|i| format!("row-{i:02}")).collect();
    let calls = std::cell::Cell::new(0usize);
    let (shape, dangling, failed) = store
        .run_hygiene_chunks_with("probe", &ids, |_ns, chunk| {
            let index = calls.get();
            calls.set(index + 1);
            async move {
                if index == 1 {
                    Err(anyhow::anyhow!("injected chunk failure"))
                } else {
                    Ok((chunk.len(), 1usize))
                }
            }
        })
        .await
        .unwrap();
    assert_eq!(
        (shape, dangling, failed),
        (35, 2, 1),
        "25-row chunks: chunk 2 fails, chunks 1 and 3 keep their counts"
    );
}

/// G1: the public result reports the committed totals while still
/// returning an error, so the caller can log and retry.
#[test]
fn repair_partial_counts_are_reported() {
    let message = hygiene_partial_error("probe", 7, 3, 2).to_string();
    assert!(
        message.contains("7 shape and 3 dangling updates committed"),
        "{message}"
    );
    assert!(message.contains("2 chunk(s) failed"), "{message}");
    assert!(message.contains("not complete"), "{message}");
}

/// G4: the candidate pass pages by id. Pin the cursor with a page smaller
/// than the namespace and a row that needs repair after the first page.
#[tokio::test]
async fn hygiene_paging_pin() {
    let dir = std::env::temp_dir().join(format!("ns-page-pin-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];
    for id in ["a", "b", "c", "d"] {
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
    store
        .upsert(
            "probe",
            "z-needs-repair",
            v.clone(),
            retired_test_payload("rule", "agent", json!({"source": "N/A"})),
        )
        .await
        .unwrap();

    let (shape, _) = store
        .repair_namespace_hygiene_with_page("probe", 2)
        .await
        .unwrap();
    assert!(shape >= 1, "the page cursor skipped the row after page one");

    let rows = store.list_memories("probe", None, None).await.unwrap();
    let row = rows
        .iter()
        .find(|r| r.id == "z-needs-repair")
        .expect("row survives");
    assert_eq!(
        row.payload.metadata.get("source"),
        Some(&json!("legacy-rule")),
        "the last-page row was repaired"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
