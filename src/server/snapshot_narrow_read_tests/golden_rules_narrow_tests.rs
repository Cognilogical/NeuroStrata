use super::*;

async fn both_reads(store: Arc<dyn VectorStore>, args: Value) -> (String, String) {
    let full = get_snapshot_reading(args.clone(), store.clone(), SnapshotRead::Full)
        .await
        .expect("full-read snapshot");
    let narrow = get_snapshot_reading(args, store, SnapshotRead::Narrow)
        .await
        .expect("narrow-read snapshot");
    (full, narrow)
}

/// The narrow read decides the domain strap only when the rows it holds
/// fill the strap after the Golden Rules are left out, as the final
/// strap leaves them out: three pinned dated facts do not count, so a
/// domain document the narrow read skips still reaches the strap.
#[tokio::test]
async fn the_narrow_read_does_not_count_golden_rules_toward_the_strap() {
    let store = test_store().await;
    put_fresh_registry(&store).await;
    for i in 0..5 {
        put(
            &store,
            &format!("hot-{i}"),
            row(
                "fact",
                "agent",
                &format!("much-read fact {i}"),
                json!({ "access_count": 100 + i as i64 }),
            ),
        )
        .await;
    }
    for (i, domain) in ["alpha", "beta", "gamma"].iter().enumerate() {
        put(
            &store,
            &format!("pinned-{i}"),
            row(
                "fact",
                "agent",
                &format!("pinned dated fact {i} about {domain}"),
                json!({ "domain": domain, "valid_from": 3_000 + i as i64, "pinned": true }),
            ),
        )
        .await;
    }
    put(
        &store,
        "probe::docs/d.md#section:delta@ee",
        row(
            "doc_section",
            "auto-ingestor",
            "a delta domain document",
            json!({ "domain": "delta" }),
        ),
    )
    .await;
    let store: Arc<dyn VectorStore> = Arc::new(store);
    let (full, narrow) = both_reads(store, json!({ "namespace": NS })).await;
    assert!(full.contains("probe::docs/d.md#section:delta@ee"), "{full}");
    assert_eq!(narrow, full);
}

/// The narrow read gives the reply the whole-namespace read gives, on a
/// namespace where it does not fall back: pinned rows of the bulk types
/// reach Golden Rules, a stale doc_section still warns, a much-read code
/// row still takes its top-five place, and the migration notice still
/// counts the unqualified ingested ids out of every ingested row.
#[tokio::test]
async fn the_narrow_read_gives_the_whole_namespace_reply() {
    let store = test_store().await;
    put_fresh_registry(&store).await;
    seed_mixed(&store, 6).await;
    let store: Arc<dyn VectorStore> = Arc::new(store);
    let (full, narrow) = both_reads(store, json!({ "namespace": NS })).await;
    assert_eq!(narrow, full);
    // The cases the reply must keep, so this test fails if a key goes.
    assert!(narrow.contains("`probe::src/pinned.rs`"), "{narrow}");
    assert!(
        narrow.contains("`probe::docs/a.md#section:pin@aa`"),
        "{narrow}"
    );
    assert!(
        narrow.contains("probe::docs/a.md#section:old@bb [stale_memories]"),
        "{narrow}"
    );
    assert!(
        narrow.contains("probe::src/hot.rs#functions:hot@cc"),
        "{narrow}"
    );
    assert!(narrow.contains("MIGRATION NEEDED -- 2 of"), "{narrow}");
}
