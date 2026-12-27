use super::*;
use crate::store::ladybug::tests::common::{found_ids, searchable_store};
use std::time::Duration;

/// Lexical search reads its hits in batches. Each must come out as `get`
/// returns it, past the first batch too, and a legacy row under the id it
/// is known by.
#[tokio::test]
async fn lexical_rows_read_in_batches_are_the_rows_get_returns() {
    let (_dir, store) = searchable_store().await;
    store
            .write_with_deadline("seeding", |conn| {
                for n in 0..=LEXICAL_ROWS_PER_TURN {
                    conn.query(&format!("CREATE (:Memory {{id: 'row-{n}', namespace: 'probe', content: 'text {n}', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}'}})"))?;
                }
                conn.query("CREATE (:Memory {id: 'src/a.rs', namespace: 'probe', content: 'legacy', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}'})")?;
                conn.query("CREATE (:LegacyIdAlias {canonical_id: 'probe::src/a.rs', id: 'src/a.rs', namespace: 'probe'})")?;
                conn.query("CREATE (:Memory {id: 'elsewhere', namespace: 'other', content: 'other', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}'})")?;
                Ok(())
            })
            .await
            .unwrap();
    let mut ids: Vec<String> = (0..=LEXICAL_ROWS_PER_TURN)
        .map(|n| format!("row-{n}"))
        .collect();
    let extra = ["probe::src/a.rs", "probe::src/gone.rs", "gone", "elsewhere"];
    ids.extend(extra.map(String::from));
    let mut rows = lexical_rows(&store, "probe", ids.iter().map(String::as_str))
        .await
        .unwrap();
    assert_eq!(rows.len(), LEXICAL_ROWS_PER_TURN + 1);
    for id in ids.iter().filter(|id| *id != "probe::src/a.rs") {
        let row = take_lexical_row(&store, "probe", &mut rows, id)
            .await
            .unwrap();
        let alone = store.get("probe", id).await.unwrap().map(|(_, row)| row);
        assert_eq!(
            serde_json::to_value(row).unwrap(),
            serde_json::to_value(alone).unwrap(),
            "{id}"
        );
    }

    // The legacy row goes the way of `get`, with its repairs and errors.
    store.invalidate_legacy_aliases();
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    take_lexical_row(&store, "probe", &mut rows, "probe::src/a.rs")
        .await
        .unwrap_err();
    let legacy = take_lexical_row(&store, "probe", &mut rows, "probe::src/a.rs")
        .await
        .unwrap();
    assert_eq!(legacy.unwrap().content, "legacy");

    // One turn for each batch, not for each row.
    let stored = &ids[..=LEXICAL_ROWS_PER_TURN];
    store
        .read_attempts
        .store(0, std::sync::atomic::Ordering::Relaxed);
    lexical_rows(&store, "probe", stored.iter().map(String::as_str))
        .await
        .unwrap();
    assert_eq!(
        store
            .read_attempts
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );

    // The same for each search path that reads hits: both engines'
    // hydration and the final recheck.
    let active = store
        .with_conn(|conn| Ok(ActiveGenerations::read(conn, "probe")))
        .await
        .unwrap();
    let turns = |store: &LadybugStore| {
        store
            .read_attempts
            .swap(0, std::sync::atomic::Ordering::Relaxed)
    };
    turns(&store);
    let tantivy_hits: Vec<crate::lexical::TantivyHit> = stored
        .iter()
        .map(|id| crate::lexical::TantivyHit {
            id: id.clone(),
            namespace: "probe".to_string(),
            score: 1.0,
            raw_bm25: 1.0,
        })
        .collect();
    let options = LexicalHydrationOptions {
        include_tasks: false,
        include_archived: false,
        include_code_ast: true,
        principal: "admin",
    };
    let found = store
        .hydrate_lexical_hits("probe", &tantivy_hits, &active, &options)
        .await
        .unwrap();
    assert_eq!((found.len(), turns(&store)), (stored.len(), 2));
    let hits = stored
        .iter()
        .map(|id| crate::fts::LexicalHit {
            id: id.clone(),
            score: 1.0,
        })
        .collect();
    let (kept, _, _) = hydrate_lexical_hits(
        &store,
        "probe",
        hits,
        &crate::fts::SearchOptions::default(),
        &active,
        false,
        &HashSet::new(),
        &mut HashSet::new(),
        stored.len(),
    )
    .await
    .unwrap();
    assert_eq!((kept.len(), turns(&store)), (stored.len(), 2));
    let rechecked = revalidate_lexical_results(
        &store,
        RevalidateRequest {
            namespace: "probe",
            results: kept,
            active: &active,
            principal: "admin",
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[],
            check_domain: false,
        },
    )
    .await
    .unwrap();
    assert_eq!((rechecked.len(), turns(&store)), (stored.len(), 2));

    // A writer waiting since the first batch gets in before the second.
    let held = store.hold_turn_for_tests().await;
    let finished = std::sync::Mutex::new(Vec::new());
    let both = async {
        tokio::join!(
            async {
                lexical_rows(&store, "probe", ids.iter().map(String::as_str))
                    .await
                    .unwrap();
                finished.lock().unwrap().push("rows");
            },
            async {
                store
                    .write_with_deadline("writing between", |_| Ok(()))
                    .await
                    .unwrap();
                finished.lock().unwrap().push("write");
            },
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                drop(held);
            }
        );
    };
    // As long as it takes: a slow machine must not refuse either one.
    TURN_WAIT.scope(Duration::from_secs(60), both).await;
    assert_eq!(finished.into_inner().unwrap(), ["write", "rows"]);

    // Hits past the first batch are kept, in rank order, when that
    // batch was skipped or already seen.
    let hits = ids
        .iter()
        .map(|id| crate::fts::LexicalHit {
            id: id.clone(),
            score: 1.0,
        })
        .collect();
    let active = store
        .with_conn(|conn| Ok(ActiveGenerations::read(conn, "probe")))
        .await
        .unwrap();
    let skip = ids[..100].iter().cloned().collect();
    let mut seen = ids[100..LEXICAL_ROWS_PER_TURN - 1]
        .iter()
        .cloned()
        .collect();
    let (kept, _, examined) = hydrate_lexical_hits(
        &store,
        "probe",
        hits,
        &crate::fts::SearchOptions::default(),
        &active,
        false,
        &skip,
        &mut seen,
        10,
    )
    .await
    .unwrap();
    assert_eq!(found_ids(&kept), ["row-127", "row-128", "probe::src/a.rs"]);
    assert_eq!(examined, ids.len());

    // Missing hits behind a full page are not looked up.
    let hits = ["row-0", "gone", "probe::src/gone.rs"]
        .map(|id| crate::fts::LexicalHit {
            id: id.to_string(),
            score: 1.0,
        })
        .to_vec();
    store
        .read_attempts
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let (kept, _, _) = hydrate_lexical_hits(
        &store,
        "probe",
        hits,
        &crate::fts::SearchOptions::default(),
        &active,
        false,
        &HashSet::new(),
        &mut HashSet::new(),
        1,
    )
    .await
    .unwrap();
    assert_eq!(found_ids(&kept), ["row-0"]);
    assert_eq!(
        store
            .read_attempts
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

/// A batch that gets no turn fails the whole read; the rows of the
/// batches before it are not passed off as the result.
#[tokio::test]
async fn a_refused_batch_of_lexical_rows_is_an_error() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = searchable_store().await;
    store
            .write_with_deadline("seeding", |conn| {
                conn.query(&format!("UNWIND range(0, {LEXICAL_ROWS_PER_TURN}) AS n CREATE (:Memory {{id: 'row-' + string(n), namespace: 'probe', content: 'text', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}'}})"))?;
                Ok(())
            })
            .await
            .unwrap();
    let hits = (0..=LEXICAL_ROWS_PER_TURN)
        .map(|n| crate::fts::LexicalHit {
            id: format!("row-{n}"),
            score: 1.0,
        })
        .collect();
    let active = store
        .with_conn(|conn| Ok(ActiveGenerations::read(conn, "probe")))
        .await
        .unwrap();
    let (options, skip, mut seen) = (
        crate::fts::SearchOptions::default(),
        HashSet::new(),
        HashSet::new(),
    );
    let held = store.hold_turn_for_tests().await;
    let write = store.write_with_deadline("writing between", |_| {
        std::thread::sleep(READ_TURN_BUDGET * 3);
        Ok(())
    });
    let (found, written, ()) = tokio::join!(
        hydrate_lexical_hits(
            &store, "probe", hits, &options, &active, false, &skip, &mut seen, 1000,
        ),
        TURN_WAIT.scope(Duration::from_secs(60), write),
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(held);
        }
    );
    written.unwrap();
    let Err(err) = found else {
        panic!("the second batch was refused");
    };
    assert!(is_store_busy_pre_dispatch(&err), "{err:?}");
    assert!(err.to_string().contains("writing between"), "{err}");
}
