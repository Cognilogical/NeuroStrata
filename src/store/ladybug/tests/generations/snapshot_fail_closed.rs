use super::*;
use crate::store::ladybug::tests::common::DIMS;

/// The row-pinned snapshot fails closed on a corrupt publication stamp: a
/// missing or nonpositive version must error, never read as zero (zero
/// would disable the A→B→A check). The schema migration explicitly
/// backfills legacy rows to 1, so an old store is readable rather than
/// permanently corrupt.
#[tokio::test]
async fn active_generation_snapshot_fails_closed_on_a_corrupt_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let mut store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));

    let healthy = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].1, first);
    assert!(healthy[0].2 > 0, "a published pointer carries a stamp");

    for corrupt in ["NULL", "0"] {
        let pointer = pointer.clone();
        store
                .with_conn(move |conn| {
                    conn.query(&format!(
                        "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.publication_version = {corrupt}"
                    ))?;
                    Ok(())
                })
                .await
                .unwrap();
        let error = store
            .active_generation_snapshot("alpha")
            .await
            .expect_err("a corrupt stamp must fail the bracket, not read as zero");
        assert!(
            error.to_string().contains("publication_version"),
            "the error names the corrupt column: {error}"
        );
    }

    // A legacy row (NULL stamp) or a corrupt one (0) becomes readable again
    // after the explicit migration backfill: the reader fails closed on
    // both, so both must be repaired, not only NULL.
    for corrupt in ["NULL", "0"] {
        let pointer = pointer.clone();
        store
                .with_conn(move |conn| {
                    conn.query(&format!(
                        "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.publication_version = {corrupt}"
                    ))?;
                    Ok(())
                })
                .await
                .unwrap();
        drop(store);
        store = LadybugStore::for_testing(&db, DIMS).unwrap();
        store.init("alpha").await.unwrap();
        assert_eq!(
            store.active_generation_snapshot("alpha").await.unwrap(),
            vec![(source.to_string(), first, 1)],
            "the migration backfills a legacy {corrupt} stamp to the first version"
        );
    }
}

/// A corrupt active generation fails the bracket instead of being hidden
/// by the query's old `active_generation > 0` filter. Exactly zero stays
/// an explicit "no active pointer", which is not corruption.
#[tokio::test]
async fn active_generation_snapshot_fails_closed_on_a_corrupt_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    let healthy = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].1, first);

    for corrupt in ["NULL", "-3"] {
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.active_generation = {corrupt}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        let error = store
            .active_generation_snapshot("alpha")
            .await
            .expect_err("a corrupt generation must fail the bracket, not be filtered out");
        assert!(
            error.to_string().contains("active_generation"),
            "the error names the corrupt column: {error}"
        );

        // Restore and prove the snapshot recovers end-to-end, not just in
        // the scalar helper: the corrupt row is repaired, not stuck.
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.active_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            store.active_generation_snapshot("alpha").await.unwrap(),
            healthy,
            "restoring the generation makes the snapshot healthy again ({corrupt})"
        );
    }

    let pointer = pointer.clone();
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.active_generation = 0"
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        store
            .active_generation_snapshot("alpha")
            .await
            .unwrap()
            .is_empty(),
        "zero is an explicit no-active-pointer answer, not corruption"
    );
}

/// The generation parser fails closed on every non-integer shape, including
/// the ones the engine will not store in an INT64 column: a non-numeric
/// string and a value wider than i64 (overflow). A default of zero would
/// disable the ABA check.
#[test]
fn snapshot_generation_rejects_non_numeric_and_overflowing_values() {
    assert_eq!(
        snapshot_generation_of(&lbug::Value::Int64(3), "ns").unwrap(),
        3
    );
    assert!(
        snapshot_generation_of(&lbug::Value::String("abc".into()), "ns").is_err(),
        "a non-numeric generation is unreadable, not zero"
    );
    assert!(
        snapshot_generation_of(&lbug::Value::Int128(i64::MAX as i128 + 1), "ns").is_err(),
        "an overflowing generation is unreadable, not truncated"
    );
    assert!(
        snapshot_generation_of(&lbug::Value::Null(lbug::LogicalType::Any), "ns").is_err(),
        "a typed NULL generation is unreadable, not zero"
    );
}

/// A positive generation with a missing source key is corrupt, not a
/// no-pointer row: fail closed and name the source_key.
#[tokio::test]
async fn active_generation_snapshot_fails_closed_on_missing_source_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));

    let healthy = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].0, source);
    assert_eq!(healthy[0].1, first);
    // NULL exercises the typed check; '' is how a NULL formats. A source
    // literally named "null"/"Null" is legitimate and is pinned below.
    for corrupt in ["NULL", "''"] {
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.source_key = {corrupt}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        let error = store
            .active_generation_snapshot("alpha")
            .await
            .expect_err("a positive generation with a missing source_key must fail closed");
        assert!(
            error.to_string().contains("missing source_key"),
            "the error names the corrupt column for {corrupt}: {error}"
        );

        // Restore and prove the snapshot is healthy again, not stuck.
        let p = pointer.clone();
        store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.source_key = 'source-a'"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            store.active_generation_snapshot("alpha").await.unwrap(),
            healthy,
            "restoring the source_key makes the snapshot healthy again ({corrupt})"
        );
    }

    // Only a typed NULL or an empty key is missing. A source literally
    // named "Null" is a legitimate name; denying it would be a production
    // behaviour change caused by matching on spelling instead of type.
    let p = pointer.clone();
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MATCH (g:IngestGeneration {{id: '{p}'}}) SET g.source_key = 'Null'"
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    let named = store.active_generation_snapshot("alpha").await.unwrap();
    assert_eq!(named.len(), 1);
    assert_eq!(
        named[0].0, "Null",
        "a source named Null is legitimate, not a missing key"
    );
}

/// A corrupt source is never silently dropped from a mixed snapshot: with
/// one healthy pointer and one corrupt one, the whole snapshot errors and
/// names the bad source. Skipping it would hide a source from the bracket
/// and let the doctor classify against an incomplete generation set.
#[tokio::test]
async fn active_generation_snapshot_never_skips_a_corrupt_source() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    for source in ["source-a", "source-b"] {
        let generation = store.begin_generation("alpha", source).await.unwrap();
        store
            .publish_generation("alpha", source, generation)
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .active_generation_snapshot("alpha")
            .await
            .unwrap()
            .len(),
        2,
        "both sources are pinned before the corruption"
    );
    let corrupt_pointer =
        escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", "source-b"));
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{corrupt_pointer}'}}) SET g.publication_version = 0"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let error = store
        .active_generation_snapshot("alpha")
        .await
        .expect_err("a corrupt source fails the whole snapshot");
    let message = error.to_string();
    assert!(
        message.contains("source-b") && message.contains("publication_version"),
        "the error names the corrupt source and column: {message}"
    );
}

/// A corrupt active-generation pointer is an error, never an empty set:
/// skipping it would silently mark a live generation as superseded.
#[test]
fn a_corrupt_active_generation_pointer_fails_closed() {
    assert_eq!(
        active_generation_pointer_of(&lbug::Value::Int64(7), "ns").expect("a real pointer"),
        7
    );
    assert_eq!(
        active_generation_pointer_of(&lbug::Value::Int64(0), "ns").expect("no pointer"),
        0
    );
    for corrupt in [
        lbug::Value::String("not-a-number".to_string()),
        lbug::Value::Null(lbug::LogicalType::Any),
    ] {
        let error = active_generation_pointer_of(&corrupt, "ns")
            .expect_err("a corrupt pointer is an error");
        assert!(
            format!("{error:#}").contains("unreadable active_generation"),
            "{error:#}"
        );
    }
}
