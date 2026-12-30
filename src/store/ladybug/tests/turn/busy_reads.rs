use super::*;
use crate::store::ladybug::tests::common::{
    fresh_store, retired_test_payload, retired_test_store, PROBE_SOURCE,
};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[tokio::test]
async fn a_read_behind_a_held_turn_reports_busy_not_empty() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let busy_before = READ_TURNS_BUSY.load(Ordering::Relaxed);

    let err = match store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| {
            Ok(Vec::<u8>::new())
        })
        .await
    {
        Ok(empty) => panic!("a read behind a held turn returned {empty:?}"),
        Err(e) => e,
    };

    assert!(is_store_busy(&err), "{err:?}");
    assert_eq!(
        READ_TURNS_BUSY.load(Ordering::Relaxed),
        busy_before + 1,
        "read contention must be visible in engine statistics"
    );
    assert!(
        store_busy_message(&err)
            .as_deref()
            .is_some_and(|m| m.contains("reading a memory")),
        "{err}"
    );
    drop(held);
}

#[tokio::test]
async fn active_generations_behind_a_held_turn_report_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;

    let err = match store.active_generations_public("probe").await {
        Ok(gens) => panic!("a held turn returned generations {gens:?}"),
        Err(e) => e,
    };

    assert!(is_store_busy(&err), "{err:?}");
    drop(held);
}

#[tokio::test]
async fn mention_symbol_ids_behind_a_held_turn_report_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;

    let err = match store.mention_symbol_ids("probe").await {
        Ok(ids) => panic!("a held turn returned symbol ids {ids:?}"),
        Err(e) => e,
    };

    assert!(is_store_busy(&err), "{err:?}");
    drop(held);
}

#[tokio::test]
async fn shape_warnings_behind_a_held_turn_report_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    // A caller that already listed the rows still reads the link targets.
    let row = serde_json::json!({
        "content": "a", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "fact", "metadata": { "related_to": ["b"] },
    });
    let row = SearchResult {
        id: "a".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    let held = Arc::clone(&store.write_lock).lock_owned().await;

    for reply in [
        store.shape_warnings("probe").await,
        store.shape_warnings_for("probe", &[row]).await,
    ] {
        let err = match reply {
            Ok(warnings) => panic!("a held turn returned shape warnings {warnings:?}"),
            Err(e) => e,
        };
        assert!(is_store_busy(&err), "{err:?}");
    }
    drop(held);
}

/// A blank target, or a qualified one with an empty half, is no link to the
/// broken-link check, so the shape check neither looks it up nor judges its
/// role: its warnings come back while another caller holds the turn.
#[tokio::test]
async fn shape_warnings_skip_targets_the_broken_link_check_drops() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let row = serde_json::json!({
        "content": "a", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "context",
        "metadata": {
            "governs": ["probe::", "::x", "", "  "],
            "related_to": ["probe::", "::x", ""],
        },
    });
    let row = SearchResult {
        id: "a".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    assert!(edge_specs(&row.payload.metadata).is_empty());
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
    drop(held);
    assert!(
        !warnings.iter().any(|w| w["why"]
            .as_str()
            .is_some_and(|why| why.contains("endpoint role mismatch"))),
        "{warnings:?}"
    );
}

/// A list whose rows declare no links, or link only into quarantine, needs no
/// store turn: its warnings come back while another caller holds it.
#[tokio::test]
async fn shape_warnings_without_links_need_no_turn() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let row = serde_json::json!({
        "content": "", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "fact", "metadata": {},
    });
    let row = SearchResult {
        id: "a".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    // A link into quarantine resolves to nothing, as in the broken-link
    // check, so it needs no turn either.
    let mut linked = row.clone();
    linked.id = "b".to_string();
    linked.payload.metadata = serde_json::json!({
        "related_to": [format!("{QUARANTINE_NAMESPACE}::x")],
    });
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let warnings = store
        .shape_warnings_for("probe", &[row, linked])
        .await
        .unwrap();
    drop(held);
    for id in ["a", "b"] {
        assert!(
            warnings
                .iter()
                .any(|w| w["id"] == id && w["field"] == "content"),
            "{warnings:?}"
        );
    }
}

/// The shape check yields to other tasks during a long list, even when no row
/// declares a link.
#[tokio::test]
async fn shape_warnings_yield_during_a_long_list() {
    let (_dir, store) = fresh_store().await;
    let rows: Vec<SearchResult> = (0..1000)
        .map(|i| {
            let row = serde_json::json!({
                "content": "a", "user_id": "u", "location": "", "location_lines": "",
                "memory_type": "fact", "metadata": {},
            });
            SearchResult {
                id: format!("r{i}"),
                score: 0.0,
                payload: serde_json::from_value(row).unwrap(),
                evidence: None,
            }
        })
        .collect();
    let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ticker = {
        let ticks = Arc::clone(&ticks);
        tokio::spawn(async move {
            loop {
                ticks.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        })
    };
    store.shape_warnings_for("probe", &rows).await.unwrap();
    let seen = ticks.load(Ordering::Relaxed);
    ticker.abort();
    // An aggregate lower bound on yields: it shows the check yielded about
    // once per row overall, not that the ticker ran evenly throughout.
    assert!(
        seen >= rows.len() / 2,
        "the ticker ran {seen} times for {} rows",
        rows.len()
    );
}

/// The typed classification must not mistake an ordinary failure for a
/// busy store: callers retry a busy store and not a broken one.
#[test]
fn busy_detection_rejects_an_ordinary_error() {
    let ordinary = anyhow::anyhow!("the engine refused a duplicate key");
    assert!(!is_store_busy(&ordinary), "{ordinary:?}");
    assert_eq!(store_busy_message(&ordinary), None);
}

/// A busy store stays recognisable under the context a caller adds.
#[test]
fn busy_detection_finds_a_wrapped_busy() {
    let wrapped = anyhow::Error::new(StoreBusy {
        operation: "reading a memory".to_string(),
        budget: Duration::from_secs(3),
        dispatched: true,
        held_by: None,
    })
    .context("outer context");
    assert!(is_store_busy(&wrapped), "{wrapped:?}");
    assert_eq!(
            store_busy_message(&wrapped).as_deref(),
            Some(
                "the database is busy: reading a memory did not finish within 3s. The statement may still be running, so read the record back before retrying."
            ),
            "{wrapped}"
        );
}

/// Only a pre-dispatch busy failure is safe to retry blindly: nothing was
/// sent, so re-applying the write cannot overcount. A post-dispatch busy
/// error is ambiguous (the statement may have landed) and must not be
/// retried.
#[test]
fn busy_pre_dispatch_is_retryable_post_dispatch_is_not() {
    let pre = anyhow::Error::new(StoreBusy {
        operation: "recording a guard rule hit".to_string(),
        budget: Duration::from_millis(5),
        dispatched: false,
        held_by: None,
    });
    let post = anyhow::Error::new(StoreBusy {
        operation: "recording a guard rule hit".to_string(),
        budget: Duration::from_millis(5),
        dispatched: true,
        held_by: None,
    });

    assert!(is_store_busy(&pre));
    assert!(is_store_busy(&post), "both are busy");
    assert!(
        is_store_busy_pre_dispatch(&pre),
        "pre-dispatch busy is safe to retry: {pre}"
    );
    assert!(
        !is_store_busy_pre_dispatch(&post),
        "post-dispatch busy may have landed; retry would overcount: {post}"
    );

    // Mirror the retry gate used by the concurrent hit-count test.
    let attempts = 1u32;
    assert!(attempts < 16 && is_store_busy_pre_dispatch(&pre));
    assert!(!(attempts < 16 && is_store_busy_pre_dispatch(&post)));
}

/// A busy refresh must leave the last good list in place: an empty list
/// cached here would silently drop every mention the caller checks.
#[tokio::test]
async fn mention_symbol_ids_keep_their_cache_when_a_refresh_is_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let store = retired_test_store().await;
    let id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/lib.rs");
    store
        .upsert(
            "probe",
            &id,
            vec![0.5; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .expect("store the symbol row");
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .expect("publish generation 1");

    let seeded = store
        .mention_symbol_ids("probe")
        .await
        .expect("seed the cache");
    assert_eq!(
        seeded.as_slice(),
        std::slice::from_ref(&id),
        "the seeded cache must hold the symbol"
    );

    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let err = store
        .mention_symbol_ids("probe")
        .await
        .expect_err("a held turn must report busy, not an empty list");
    assert!(is_store_busy(&err), "{err:?}");
    drop(held);

    // The busy refresh inserted nothing: the cached list still holds
    // the symbol rather than an empty list.
    let cached = store
        .mention_symbol_ids
        .read()
        .await
        .get("probe")
        .cloned()
        .expect("the cache entry survives a busy refresh");
    assert_eq!(cached.1.as_slice(), std::slice::from_ref(&id));

    let after = store
        .mention_symbol_ids("probe")
        .await
        .expect("the cache is served cleanly once the turn is free");
    assert_eq!(after.as_slice(), std::slice::from_ref(&id));
    assert!(
        !after.is_empty(),
        "a busy refresh must not poison the cache with an empty list"
    );
}

/// `get` is a direct read: behind a held turn it must say busy, never
/// report the row as absent.
#[tokio::test]
async fn get_behind_a_held_turn_reports_busy_not_a_missing_row() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;

    let err = store
        .get("probe", "missing-row")
        .await
        .expect_err("a held turn must report busy, not a missing row");
    assert!(is_store_busy(&err), "{err:?}");
    drop(held);
}

/// `write_with_deadline` must bound its wait for the turn: a caller
/// behind a held turn hears busy instead of queueing for the default
/// thirty seconds, and its statement is never dispatched.
#[tokio::test]
async fn write_with_deadline_behind_a_held_turn_reports_busy() {
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let _timeout_guard = WriteTimeoutEnvGuard::set("1");

    let outcome = store
        .write_with_deadline("writing a memory", |_conn| Ok(()))
        .await;
    let err = outcome.expect_err("a held turn must report busy, not dispatch the statement");
    assert!(is_store_busy(&err), "{err:?}");
    assert!(
        store_busy_message(&err)
            .as_deref()
            .is_some_and(|m| m.contains("writing a memory")),
        "{err}"
    );
    drop(held);
}

#[tokio::test]
async fn reads_recover_once_the_turn_is_released() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;

    let busy = match store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| Ok(42u64))
        .await
    {
        Ok(value) => panic!("a held turn returned {value}"),
        Err(e) => e,
    };
    assert!(is_store_busy(&busy), "{busy:?}");

    drop(held);
    let value = store
        .read_with_turn_within("reading a memory", READ_TURN_BUDGET, |_| Ok(42u64))
        .await
        .expect("the read recovers once the turn is released");
    assert_eq!(value, 42);
}
