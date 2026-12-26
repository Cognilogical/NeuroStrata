use super::*;
use crate::store::ladybug::tests::common::{
    allow_unverified_wal_recovery, cap_test_limits, capped_test_store,
    plant_recoverable_wal_with_corrupted_tail, restore_wal_env, retired_test_payload, CAP_ENV_LOCK,
    WAL_ENV_LOCK,
};
use serde_json::json;

/// The pre-write check is inclusive at the boundary: a write that lands
/// exactly on the cap is allowed, one byte past it is refused.
#[test]
fn a_write_exactly_at_the_cap_is_allowed_and_one_byte_over_is_not() {
    assert!(!would_exceed_cap(100, 50, 150), "exactly at the cap");
    assert!(would_exceed_cap(100, 51, 150), "one byte past the cap");
    assert!(!would_exceed_cap(100, 50, 0), "0 is no cap");
    assert!(would_exceed_cap(200, 1, 150), "already over the cap");
}

/// Two layers: the engine gets `cap.max(current)` so an over-cap store
/// still opens, while a cap of 0 leaves the engine's own default alone.
#[test]
fn the_engine_config_carries_the_size_cap_backstop() {
    const MIB: u64 = 1024 * 1024;
    assert_eq!(
        size_cap_backstop(0, 4096),
        None,
        "0 leaves the engine alone"
    );
    assert_eq!(
        size_cap_backstop(16 * MIB, 4096),
        Some(16 * MIB),
        "a cap above the store is the backstop"
    );
    assert_eq!(
        size_cap_backstop(32 * MIB, 64 * MIB),
        Some(64 * MIB),
        "an over-cap store still opens"
    );
    assert_eq!(
        size_cap_backstop(1024, 4096),
        Some(ENGINE_MIN_DB_BYTES),
        "the engine refuses max_db_size below 8 MiB"
    );
    assert_eq!(
        size_cap_backstop(16 * MIB, 20 * MIB + 1),
        Some(32 * MIB),
        "the engine requires a power of two, so a real over-cap byte count rounds up"
    );
    // `next_power_of_two` panics above `1 << 63`; the round-up must instead
    // saturate at the largest power-of-two `u64`.
    assert_eq!(
        size_cap_backstop(u64::MAX, 0),
        Some(MAX_POWER_OF_TWO_U64),
        "a wild cap must saturate instead of panicking"
    );
    assert_eq!(
        size_cap_backstop((1u64 << 63) + 1, 0),
        Some(MAX_POWER_OF_TWO_U64),
        "one byte over the largest power of two must saturate, not panic"
    );
    assert_eq!(
        size_cap_backstop(0, u64::MAX),
        None,
        "0 still leaves the engine alone even with a wild store size"
    );
}

#[tokio::test]
async fn a_write_that_would_pass_the_cap_is_refused_and_lands_nothing() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("capped.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    let cap = current_store_bytes_at(&path);
    let store = capped_test_store(&path, cap).await;
    let before = store.current_store_bytes();
    let err = store
        .upsert(
            "probe",
            "refused-row",
            vec![0.1; 4],
            retired_test_payload("fact", "agent", json!({"note": "would pass the cap"})),
        )
        .await
        .expect_err("a write past the cap must be refused");
    let text = err.to_string();
    assert!(text.contains("STORE_FULL"), "{text}");
    assert!(text.contains(&cap.to_string()), "cap not named: {text}");
    assert!(
        text.contains(&before.to_string()),
        "current size not named: {text}"
    );
    assert!(
        store.get("probe", "refused-row").await.unwrap().is_none(),
        "the refused write landed a row"
    );
    assert_eq!(
        store.current_store_bytes(),
        before,
        "the refused write changed the store's bytes"
    );
}

#[tokio::test]
async fn an_oversized_single_payload_is_refused_before_the_engine_write() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("oversized.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    let cap = current_store_bytes_at(&path) + 4096;
    let store = capped_test_store(&path, cap).await;
    let before = store.current_store_bytes();
    let oversized = "x".repeat(4 * 1024 * 1024);
    let err = store
        .upsert(
            "probe",
            "oversized-row",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({"body": oversized})),
        )
        .await
        .expect_err("a payload larger than the remaining room must be refused");
    let text = err.to_string();
    assert!(text.contains("STORE_FULL"), "{text}");
    assert!(store.get("probe", "oversized-row").await.unwrap().is_none());
    assert_eq!(store.current_store_bytes(), before);
}

#[tokio::test]
async fn an_action_batch_that_would_pass_the_cap_lands_nothing() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("batch.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    let cap = current_store_bytes_at(&path) + 4096;
    let store = capped_test_store(&path, cap).await;
    let before = store.current_store_bytes();
    let batch = crate::rdf::action::ActionWriteSet {
        expected_heads: Vec::new(),
        writes: vec![crate::rdf::action::StagedMemoryWrite {
            id: "batch-refused".to_string(),
            vector: vec![0.0; 4],
            payload: retired_test_payload("fact", "agent", json!({"body": "y".repeat(8192)})),
        }],
        edge_deltas: Vec::new(),
    };
    let err = store
        .commit_action_batch("probe", batch)
        .await
        .expect_err("a batch past the cap must be refused");
    let text = err.to_string();
    assert!(text.contains("STORE_FULL"), "{text}");
    assert!(store.get("probe", "batch-refused").await.unwrap().is_none());
    assert_eq!(store.current_store_bytes(), before);
}

#[tokio::test]
async fn an_over_cap_store_still_opens_and_reads() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("over-cap.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({"kept": true})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    let current = current_store_bytes_at(&path);
    let cap = current / 2;
    let limits = cap_test_limits(cap);
    let cfg = engine_config_for(limits, current);
    let store = LadybugStore::with_system_config_and_limits(&path, 4, cfg, limits)
        .expect("a store above a lowered cap must still open");
    store.init("probe").await.expect("init over-cap store");
    assert_eq!(store.max_db_bytes, cap);
    assert!(
        store.get("probe", "seed-row").await.unwrap().is_some(),
        "an over-cap store must still serve reads"
    );
}

/// #414 Fix 2A: WAL recovery must finish on an over-cap store. The
/// verified-reopen arm builds its size-cap backstop from the store's real
/// current bytes; a backstop sized from 0 stays at the engine's 8 MiB
/// floor, which is below this fixture's database, and the reopen is
/// refused.
#[tokio::test]
async fn an_over_cap_store_recovers_its_wal_and_verified_reopens() {
    use crate::traits::VectorStore;

    let _env_guard = WAL_ENV_LOCK.lock().await;
    // This test also sets NEUROSTRATA_MAX_DB_BYTES below; hold the cap
    // lock for the whole run so the temporary cap cannot leak into a
    // concurrent store open.
    let _cap_env_guard = CAP_ENV_LOCK.lock().await;
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("over-cap-recovery.lbug");

    let creator_limits = StoreLimits {
        buffer_pool_bytes: 512 * 1024 * 1024,
        max_db_bytes: 0,
    };
    let creator_cfg = engine_config_for(creator_limits, current_store_bytes_at(&db));
    let creator = LadybugStore::with_system_config_and_limits(&db, 8, creator_cfg, creator_limits)
        .expect("open the seed store");
    creator.init("probe").await.expect("init");
    // Several incompressible rows rather than one huge one: enough
    // on-disk bytes to clear the engine's 8 MiB floor without asking a
    // single statement for an outsized buffer-pool allocation.
    for index in 0..24u64 {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ index;
        let body: String = (0..1024 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                const ALPHABET: &[u8] =
                    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/";
                ALPHABET[(seed as usize) % ALPHABET.len()] as char
            })
            .collect();
        creator
            .upsert(
                "probe",
                &format!("big-row-{index}"),
                vec![0.0; 8],
                retired_test_payload("fact", "agent", json!({ "body": body })),
            )
            .await
            .expect("write the rows that put the store above the engine minimum");
    }
    drop(creator);
    assert!(
        current_store_bytes_at(&db) > ENGINE_MIN_DB_BYTES,
        "the fixture must exceed the engine's 8 MiB floor, got {}",
        current_store_bytes_at(&db)
    );

    plant_recoverable_wal_with_corrupted_tail(&db, 2);

    let previous_wal = allow_unverified_wal_recovery();
    let previous_cap = std::env::var("NEUROSTRATA_MAX_DB_BYTES").ok();
    unsafe {
        std::env::set_var(
            "NEUROSTRATA_MAX_DB_BYTES",
            (ENGINE_MIN_DB_BYTES / 2).to_string(),
        );
    }

    let reopen_limits = StoreLimits {
        buffer_pool_bytes: 512 * 1024 * 1024,
        max_db_bytes: 0,
    };
    let reopen_cfg = engine_config_for(reopen_limits, current_store_bytes_at(&db));
    let store = LadybugStore::with_system_config_and_limits(&db, 8, reopen_cfg, reopen_limits)
        .expect("an over-cap store must recover its WAL and reopen verified");
    assert_eq!(
        store.open_provenance(),
        OpenProvenance::UnverifiedWalReplay,
        "the corrupted tail recovers through the unverified replay arm"
    );
    let recovered: i64 = store
        .with_conn(|conn| {
            let mut rows =
                conn.query("MATCH (m:Memory) WHERE m.id STARTS WITH 'wal-only-' RETURN count(m);")?;
            match rows.next() {
                Some(row) => match row.row_result()?.first() {
                    Some(lbug::Value::Int64(n)) => Ok(*n),
                    other => anyhow::bail!("unexpected count cell: {other:?}"),
                },
                None => Ok(0),
            }
        })
        .await
        .expect("count recovered rows");
    assert_eq!(recovered, 2, "the committed WAL rows must be recovered");
    drop(store);

    match previous_cap {
        Some(value) => unsafe { std::env::set_var("NEUROSTRATA_MAX_DB_BYTES", value) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_MAX_DB_BYTES") },
    }
    restore_wal_env(previous_wal);
}

/// #414 Fix 2B: the cap admission shares the writer turn with the write.
/// Two writers started together each fit alone; without the serialized
/// check both observe the same headroom and both land, overshooting the
/// cap. With it, the second writer sees the first one's bytes and is
/// refused.
#[tokio::test]
async fn concurrent_writers_cannot_both_pass_the_cap() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("concurrent.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    // Room for one of the two rows below, not both.
    let cap = current_store_bytes_at(&path) + 80 * 1024;
    let store = capped_test_store(&path, cap).await;

    let first = store.upsert(
        "probe",
        "concurrent-a",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({"body": "a".repeat(64 * 1024)})),
    );
    let second = store.upsert(
        "probe",
        "concurrent-b",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({"body": "b".repeat(64 * 1024)})),
    );
    let (first, second) = tokio::join!(first, second);

    let results = [first, second];
    let admitted = results.iter().filter(|result| result.is_ok()).count();
    let refused = results
        .iter()
        .filter(|result| {
            result
                .as_ref()
                .err()
                .map(|e| e.to_string().contains("STORE_FULL"))
                .unwrap_or(false)
        })
        .count();
    assert_eq!(
        admitted, 1,
        "exactly one concurrent writer may pass the cap"
    );
    assert_eq!(
        refused, 1,
        "the second writer must see the first writer's bytes and refuse"
    );

    let rows = [
        store.get("probe", "concurrent-a").await.unwrap().is_some(),
        store.get("probe", "concurrent-b").await.unwrap().is_some(),
    ];
    assert_eq!(
        rows.iter().filter(|present| **present).count(),
        1,
        "only the admitted row may persist: {rows:?}"
    );
}

/// #414 Fix 2E: a real write admitted under a configured cap must land.
/// The refusal tests alone would also pass a store that refused
/// everything, so pin the success side end to end.
#[tokio::test]
async fn a_write_within_the_cap_succeeds_and_persists() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("admitted.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    let cap = current_store_bytes_at(&path) + 256 * 1024;
    let store = capped_test_store(&path, cap).await;

    store
        .upsert(
            "probe",
            "admitted-row",
            vec![0.5; 4],
            retired_test_payload("fact", "agent", json!({"note": "fits under the cap"})),
        )
        .await
        .expect("a write inside the configured cap must be admitted");

    let row = store
        .get("probe", "admitted-row")
        .await
        .unwrap()
        .expect("the admitted row must persist");
    assert_eq!(row.1.memory_type, "fact");
    assert!(
        store.current_store_bytes() <= cap,
        "the admitted write left the store above its cap"
    );
}

/// PR #453 review: an upsert that materialises stub `governs` targets and
/// edges must pay for them at admission, not only for the submitted row.
#[test]
fn estimates_include_generated_stubs_edges_and_provenance() {
    let plain = retired_test_payload("rule", "agent", json!({}));
    let mut two = plain.clone();
    two.metadata = json!({"governs": ["src/one.rs", "src/two.rs"]});
    let mut three = plain.clone();
    three.metadata = json!({"governs": ["src/one.rs", "src/two.rs", "src/three.rs"]});
    let two_bytes = estimate_upsert_write_bytes(4, "rule-id", "probe", &two, 4, &[]);
    let three_bytes = estimate_upsert_write_bytes(4, "rule-id", "probe", &three, 4, &[]);
    assert!(
        three_bytes - two_bytes >= estimate_stub_row_bytes(4, "probe", "src/three.rs"),
        "one extra declared target must pay for its own stub row: {two_bytes} -> {three_bytes}"
    );

    let none = estimate_upsert_write_bytes(4, "rule-id", "probe", &plain, 4, &[]);
    let one = estimate_upsert_write_bytes(
        4,
        "rule-id",
        "probe",
        &plain,
        4,
        &["probe::one".to_string()],
    );
    assert!(
        one - none
            >= "RELATES_TO".len() as u64
                + "rule-id".len() as u64
                + "probe::one".len() as u64
                + EDGE_ROW_OVERHEAD_BYTES
                + ROW_OVERHEAD_BYTES
                + "probe".len() as u64,
        "one generated mention must pay for its edge and namespace: {none} -> {one}"
    );
}

/// PR #453 review: an unreadable database or WAL stat must not be read as
/// zero bytes on the admission path.
#[test]
fn a_failed_size_measurement_is_an_error_not_zero() {
    let root = tempfile::tempdir().unwrap();
    let blocker = root.path().join("not-a-directory");
    std::fs::write(&blocker, b"x").unwrap();
    // Windows answers "not found" for a path below a file, as it does for a
    // missing folder, so use a name that no file can have there.
    let path = blocker.join(if cfg!(windows) {
        "bad\0name"
    } else {
        "ladybug.db"
    });
    assert!(
        measure_store_bytes_at(&path).is_err(),
        "a stat that fails must surface as an error"
    );
    assert_eq!(
        current_store_bytes_at(&path),
        0,
        "the lenient open/test wrapper stays lenient"
    );
}
