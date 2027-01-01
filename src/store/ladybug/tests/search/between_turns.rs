use super::*;
use crate::store::ladybug::tests::common::{
    found_ids, probe_search, request_with_a_write_behind_it, search_row,
    search_with_a_write_behind_it, searchable_store, store_with_a_linked_row,
};
use crate::store::ladybug::tests::search::{seed_generation_row, supersede_generation};
use serde_json::json;
use std::time::Duration;

/// The surviving row links to the dropped one, which must not return
/// that way.
#[tokio::test]
async fn a_superseded_row_does_not_come_back_through_a_link() {
    let (_dir, store) = store_with_a_linked_row().await;
    seed_generation_row(&store, "[1.0, 0.0, 0.0, 0.0]").await;
    store
            .write_with_deadline("linking", |conn| {
                conn.query("MATCH (a:Memory {id: 'seed'}), (b:Memory {id: 'probe::1::src/a.rs'}) CREATE (a)-[:RELATES_TO]->(b)")?;
                Ok(())
            })
            .await
            .unwrap();
    let (found, _) = search_with_a_write_behind_it(&store, 2, |_| Ok(())).await;
    assert!(found_ids(&found.unwrap().results).contains(&"probe::1::src/a.rs"));
    // Dropped for its type first, then for its generation.
    let retype = |conn: &Connection| {
        conn.query(
            "MATCH (m:Memory {id: 'probe::1::src/a.rs'}) SET m.memory_type = 'guard_event'",
        )?;
        Ok(())
    };
    let (found, _) = search_with_a_write_behind_it(&store, 2, retype).await;
    let found = found.unwrap();
    assert_eq!(found_ids(&found.results), ["seed", "linked"]);
    assert!(found.incomplete);
    store
        .write_with_deadline("restoring", |conn| {
            conn.query(
                "MATCH (m:Memory {id: 'probe::1::src/a.rs'}) SET m.memory_type = 'code_ast'",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (found, _) = search_with_a_write_behind_it(&store, 2, supersede_generation).await;
    let found = found.unwrap();
    assert_eq!(found_ids(&found.results), ["seed", "linked"]);
    assert!(found.incomplete);
}

/// With a limit of 1 the vector part stops at `seed`, so only the link
/// leads to the code row: a generation published between the turns must
/// drop it there too. One published before the search changes nothing.
#[tokio::test]
async fn a_linked_row_the_search_never_ranked_is_dropped_when_superseded() {
    let (_dir, store) = store_with_a_linked_row().await;
    seed_generation_row(&store, "[-1.0, 0.0, 0.0, 0.0]").await;
    store
            .write_with_deadline("linking", |conn| {
                conn.query("MATCH (a:Memory {id: 'seed'}), (b:Memory {id: 'probe::1::src/a.rs'}) CREATE (a)-[:RELATES_TO]->(b)")?;
                // It would take the one place a limit of 1 leaves for links.
                conn.query("MATCH (m:Memory {id: 'linked'}) DETACH DELETE m")?;
                Ok(())
            })
            .await
            .unwrap();
    let with_the_link = ["seed", "probe::1::src/a.rs"];
    let (found, _) = search_with_a_write_behind_it(&store, 1, |_| Ok(())).await;
    let found = found.unwrap();
    assert_eq!(found_ids(&found.results), with_the_link);
    let by_link = found.results[1].evidence.iter().flatten();
    assert!(
        by_link
            .map(|e| e.kind.clone())
            .eq([crate::traits::EvidenceKind::OneHop])
    );
    let (found, _) = search_with_a_write_behind_it(&store, 1, supersede_generation).await;
    assert_eq!(found_ids(&found.unwrap().results), ["seed"]);
    let (found, _) = search_with_a_write_behind_it(&store, 1, |_| Ok(())).await;
    assert_eq!(found_ids(&found.unwrap().results), with_the_link);
}

/// A query that is a row's id brings that row in without ranking it.
#[tokio::test]
async fn a_superseded_row_the_query_names_does_not_come_back_through_a_link() {
    let (_dir, store) = store_with_a_linked_row().await;
    seed_generation_row(&store, "[-1.0, 0.0, 0.0, 0.0]").await;
    store
            .write_with_deadline("linking", |conn| {
                conn.query("MATCH (a:Memory {id: 'seed'}), (b:Memory {id: 'probe::1::src/a.rs'}) CREATE (a)-[:RELATES_TO]->(b)")?;
                // It would take the one place a limit of 1 leaves for links.
                conn.query("MATCH (m:Memory {id: 'linked'}) DETACH DELETE m")?;
                Ok(())
            })
            .await
            .unwrap();
    let named = || {
        let mut request = probe_search(1);
        request.query_text = Some("probe::1::src/a.rs".to_string());
        request
    };
    let (found, _) = request_with_a_write_behind_it(&store, named(), |_| Ok(())).await;
    assert!(found_ids(&found.unwrap().results).contains(&"probe::1::src/a.rs"));
    let (found, _) = request_with_a_write_behind_it(&store, named(), supersede_generation).await;
    let found = found.unwrap();
    assert_eq!(found_ids(&found.results), ["seed"]);
    assert!(found.incomplete);
}

/// A keyword hit is picked before the first turn of the vector part. A
/// generation published in between must drop it all the same, also when
/// a surviving row links to it, and also when its newer version is picked.
#[tokio::test]
async fn a_keyword_hit_superseded_before_the_first_turn_is_dropped() {
    for (supersede, newer_row) in [(false, false), (true, false), (true, true)] {
        let (_dir, store) = store_with_a_linked_row().await;
        seed_generation_row(&store, "[-1.0, 0.0, 0.0, 0.0]").await;
        store
                .write_with_deadline("linking", move |conn| {
                    conn.query("MATCH (a:Memory {id: 'seed'}), (b:Memory {id: 'probe::1::src/a.rs'}) CREATE (a)-[:RELATES_TO]->(b)")?;
                    if newer_row {
                        conn.query("CREATE (:Memory {id: 'probe::2::src/a.rs', namespace: 'probe', content: 'newer row', user_id: 'owner', memory_type: 'code_ast', agent_name: '', location: '', location_lines: '', metadata: '{\"source_key\": \"src\"}', embedding: CAST([-1.0, 0.0, 0.0, 0.0] AS FLOAT[4])})")?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
        let (reached, go_on) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let mut request = probe_search(5);
        request.query_text = Some("needle".to_string());
        request.search_mode = crate::traits::SearchMode::Hybrid;
        let (found, ()) = tokio::join!(
            SEARCH_PAUSE.scope(
                (reached.clone(), go_on.clone()),
                search_inner(&store, request)
            ),
            async {
                tokio::time::timeout(Duration::from_secs(60), reached.notified())
                    .await
                    .expect("the search never came to its first turn");
                if supersede {
                    store
                        .write_with_deadline("publishing", supersede_generation)
                        .await
                        .unwrap();
                }
                go_on.notify_one();
            }
        );
        let found = found.unwrap();
        assert!(found_ids(&found.results).contains(&"seed"));
        let hit = found.results.iter().find(|r| r.id == "probe::1::src/a.rs");
        if supersede {
            assert!(hit.is_none(), "newer row: {newer_row}");
            let newer = found_ids(&found.results).contains(&"probe::2::src/a.rs");
            assert_eq!(newer, newer_row);
            // The newer version takes the place of the one dropped.
            assert_eq!(found.incomplete, !newer_row);
        } else {
            let by_keyword = hit.unwrap().evidence.iter().flatten().any(|e| {
                e.kind == crate::traits::EvidenceKind::DirectMatch
                    && e.derivation.iter().any(|d| d == "lexical")
            });
            assert!(by_keyword, "the row must have been a keyword hit");
        }
    }
}

/// The domain filter is judged again, and a search that fell back to
/// other domains still drops a row for any other reason.
#[tokio::test]
async fn a_domain_search_judges_its_rows_again() {
    let (_dir, store) = searchable_store().await;
    for (id, vector, domain) in [
        ("near", vec![1.0, 0.0, 0.0, 0.0], "auth"),
        ("far", vec![0.0, 1.0, 0.0, 0.0], "auth"),
    ] {
        let row = search_row("fact", id, json!({"domain": domain}));
        store.upsert("probe", id, vector, row).await.unwrap();
    }
    let in_domain = |domain: &str| {
        let mut request = probe_search(2);
        request.domain_keys = crate::domain::domain_keys(&json!({"domain": domain}))
            .into_iter()
            .collect();
        request
    };
    let set = |metadata: &'static str| {
        move |conn: &Connection| {
            conn.query(&format!(
                "MATCH (m:Memory {{id: 'near'}}) SET m.metadata = '{metadata}'"
            ))?;
            Ok(())
        }
    };
    let (found, _) = request_with_a_write_behind_it(&store, in_domain("auth"), |_| Ok(())).await;
    assert_eq!(found_ids(&found.unwrap().results), ["near", "far"]);
    let moved = set(r#"{"domain": "billing"}"#);
    let (found, _) = request_with_a_write_behind_it(&store, in_domain("auth"), moved).await;
    assert_eq!(found_ids(&found.unwrap().results), ["far"]);
    let archived = set(r#"{"domain": "billing", "archived": true}"#);
    let (found, _) = request_with_a_write_behind_it(&store, in_domain("nowhere"), archived).await;
    assert_eq!(found_ids(&found.unwrap().results), ["far"]);
}

#[tokio::test]
async fn a_search_never_returns_a_row_that_stopped_matching_between_its_turns() {
    for (change, statement) in [
        (
            "deleted",
            "MATCH (m:Memory {id: 'seed'}) DETACH DELETE m".to_string(),
        ),
        (
            "retired",
            format!(
                "MATCH (m:Memory {{id: 'seed'}}) SET m.metadata = '{{\"valid_to\": {}}}'",
                chrono::Utc::now().timestamp()
            ),
        ),
        (
            "archived",
            "MATCH (m:Memory {id: 'seed'}) SET m.metadata = '{\"archived\": true}'".to_string(),
        ),
        (
            "in conflict",
            "MATCH (m:Memory {id: 'seed'}) SET m.metadata = '{\"mesh\": {\"conflict\": true}}'"
                .to_string(),
        ),
        (
            "moved to another namespace",
            "MATCH (m:Memory {id: 'seed'}) SET m.namespace = 'elsewhere'".to_string(),
        ),
        (
            "turned into a task",
            "MATCH (m:Memory {id: 'seed'}) SET m.memory_type = 'task'".to_string(),
        ),
        (
            "turned into a structural row",
            "MATCH (m:Memory {id: 'seed'}) SET m.memory_type = 'guard_event'".to_string(),
        ),
    ] {
        let (_dir, store) = store_with_a_linked_row().await;
        let (found, _) = search_with_a_write_behind_it(&store, 2, move |conn| {
            conn.query(&statement)?;
            Ok(())
        })
        .await;
        // `linked` was only reachable through the row that went away.
        let found = found.unwrap();
        assert_eq!(found_ids(&found.results), ["other"], "{change}");
        assert!(found.incomplete, "{change}: the lost row must be reported");
    }
}

/// The retirement stamp is later than the first turn's clock, so only
/// a clock read again in the second turn sees the row as retired.
#[tokio::test]
async fn a_row_retired_after_the_first_turn_read_the_clock_is_not_returned() {
    let (_dir, store) = store_with_a_linked_row().await;
    let into_second = u64::from(chrono::Utc::now().timestamp_subsec_millis());
    tokio::time::sleep(Duration::from_millis((1850 - into_second) % 1000)).await;
    let started = chrono::Utc::now().timestamp();
    let (found, _) = search_with_a_write_behind_it(&store, 2, move |conn| {
        let left = 1000 - u64::from(chrono::Utc::now().timestamp_subsec_millis());
        std::thread::sleep(Duration::from_millis(left));
        conn.query(&format!(
            "MATCH (m:Memory {{id: 'seed'}}) SET m.metadata = '{{\"valid_to\": {}}}'",
            chrono::Utc::now().timestamp()
        ))?;
        Ok(())
    })
    .await;
    assert!(
        chrono::Utc::now().timestamp() > started,
        "the clock must move on during the search"
    );
    assert_eq!(found_ids(&found.unwrap().results), ["other"]);
}

#[tokio::test]
async fn a_search_drops_rows_of_a_generation_superseded_between_its_turns() {
    let (_dir, store) = searchable_store().await;
    seed_generation_row(&store, "[1.0, 0.0, 0.0, 0.0]").await;
    let (found, _) = search_with_a_write_behind_it(&store, 2, supersede_generation).await;
    assert!(found.unwrap().results.is_empty());
    // The same row is found while its generation is the active one.
    store
        .write_with_deadline("restoring", |conn| {
            conn.query("MATCH (g:IngestGeneration) SET g.active_generation = 1")?;
            Ok(())
        })
        .await
        .unwrap();
    let found = store
        .search("probe", vec![1.0, 0.0, 0.0, 0.0], 2, false, false)
        .await
        .unwrap();
    assert_eq!(found_ids(&found), ["probe::1::src/a.rs"]);
}

/// A lexical hit can name a legacy row by its qualified id. Rechecking
/// must find that row as `get` does, also when it is private.
#[tokio::test]
async fn a_recheck_finds_a_private_row_through_its_legacy_alias() {
    let (_dir, store) = searchable_store().await;
    store
            .write_with_deadline("seeding", |conn| {
                conn.query("CREATE (:Memory {id: 'src/a.rs', namespace: 'probe', content: 'current', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{\"eligibility\": \"private\"}'})")?;
                conn.query("CREATE (:LegacyIdAlias {canonical_id: 'probe::src/a.rs', id: 'src/a.rs', namespace: 'probe'})")?;
                Ok(())
            })
            .await
            .unwrap();
    let picked = ["probe::src/a.rs", "probe::src/gone.rs", "gone"]
        .map(|id| SearchResult {
            id: id.to_string(),
            score: 0.0,
            payload: search_row("fact", "stale", json!({})),
            evidence: None,
        })
        .to_vec();
    let kept = store
        .with_conn(move |conn| recheck_rows(conn, "probe", picked, |_, _| [false]))
        .await
        .unwrap();
    assert_eq!(found_ids(&kept), ["probe::src/a.rs"]);
    assert_eq!(kept[0].payload.content, "current");
}

/// The server checks access on the payload a search hands back, so the
/// payload must be the row as it stands when the search ends.
#[tokio::test]
async fn a_search_returns_the_payload_written_between_its_turns() {
    let (_dir, store) = store_with_a_linked_row().await;
    let (found, _) = search_with_a_write_behind_it(&store, 1, |conn| {
            conn.query("MATCH (m:Memory {id: 'seed'}) SET m.metadata = '{\"visible_to\": []}', m.content = 'edited'")?;
            Ok(())
        })
        .await;
    let found = found.unwrap().results;
    assert_eq!(found_ids(&found), ["seed", "linked"]);
    assert_eq!(found[0].payload.content, "edited");
    assert_eq!(found[0].payload.metadata, json!({"visible_to": []}));
}

#[tokio::test]
async fn a_search_whose_second_turn_is_refused_reports_busy_not_a_partial_result() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = store_with_a_linked_row().await;
    let refused = search_with_a_write_behind_it(&store, 1, |_| {
        std::thread::sleep(READ_TURN_BUDGET * 3);
        Ok(())
    });
    let (found, _) = TURN_WAIT.scope(READ_TURN_BUDGET, refused).await;
    let err = found.expect_err("the graph was never read");
    assert!(is_store_busy_pre_dispatch(&err), "{err:?}");
    // The write runs after the first turn, so it can only refuse the second.
    assert!(err.to_string().contains("writing between"), "{err}");
}

/// Filtered rows cost no slot and equally near rows come back in id
/// order, also past the first page of rows the scan fetches.
#[tokio::test]
async fn tied_rows_keep_id_order_across_fetched_pages() {
    let (_dir, store) = searchable_store().await;
    store
            .write_with_deadline("seeding", |conn| {
                conn.query("UNWIND range(100, 219) AS n CREATE (:Memory {id: 'row-' + string(n), namespace: 'probe', content: 'row ' + string(n), user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: CASE WHEN n % 2 = 0 THEN '{\"archived\": true}' ELSE '{}' END, embedding: CAST([1.0, 0.0, 0.0, 0.0] AS FLOAT[4])})")?;
                Ok(())
            })
            .await
            .unwrap();
    let found = store
        .search("probe", vec![1.0, 0.0, 0.0, 0.0], 45, false, false)
        .await
        .unwrap();
    let want: Vec<String> = (0..45).map(|i| format!("row-{}", 101 + 2 * i)).collect();
    assert_eq!(found_ids(&found), want);
    assert_eq!(found[7].payload.content, "row 115");
}

/// The exact-name pass leaves out the same types with and without the
/// escape hatches, and still finds a row that has no type at all.
#[tokio::test]
async fn exact_names_skip_the_types_a_search_never_returns() {
    let (_dir, store) = searchable_store().await;
    let skipped = ["task", "code_ast", "doc_section", "fact"];
    for memory_type in STRUCTURAL_MEMORY_TYPES.iter().copied().chain(skipped) {
        store
            .upsert(
                "probe",
                memory_type,
                vec![0.0; 4],
                search_row(memory_type, "Wanted Name", json!({})),
            )
            .await
            .unwrap();
    }
    store
            .write_with_deadline("seeding", |conn| {
                conn.query("CREATE (:Memory {id: 'untyped', namespace: 'probe', content: 'wanted name', metadata: '{}'})")?;
                Ok(())
            })
            .await
            .unwrap();
    for (include_tasks, include_code_ast, want) in [
        (false, false, vec!["fact", "untyped"]),
        (true, false, vec!["fact", "task", "untyped"]),
        (
            true,
            true,
            vec!["code_ast", "doc_section", "fact", "task", "untyped"],
        ),
    ] {
        let found = store
            .search_hybrid_with_domain(HybridDomainSearchRequest {
                principal: "admin",
                namespace: "probe",
                vector: vec![1.0, 0.0, 0.0, 0.0],
                limit: 5,
                include_tasks,
                include_archived: false,
                include_code_ast,
                domains: &[],
                query_text: Some("wanted name"),
                exact: true,
                search_mode: crate::traits::SearchMode::Default,
                shown: None,
                keeps: None,
            })
            .await
            .unwrap();
        let mut exact: Vec<&str> = found
            .results
            .iter()
            .filter(|r| {
                r.evidence
                    .iter()
                    .flatten()
                    .any(|e| e.derivation.iter().any(|step| step == "exact-name"))
            })
            .map(|r| r.id.as_str())
            .collect();
        exact.sort();
        assert_eq!(exact, want);
    }
}

/// A reader whose access is taken away between the turns no longer gets the
/// row, nor the row reached only through it; a reader still listed does.
#[tokio::test]
async fn a_row_the_reader_lost_access_to_between_its_turns_is_dropped() {
    for (principal, expected) in [("alice", vec!["other"]), ("bob", vec!["other", "seed"])] {
        let (_dir, store) = store_with_a_linked_row().await;
        let request = SearchInnerRequest {
            principal,
            ..probe_search(2)
        };
        let (found, _) = request_with_a_write_behind_it(&store, request, |conn| {
            conn.query(
                "MATCH (m:Memory {id: 'seed'}) \
                 SET m.metadata = '{\"related_to\": [\"linked\"], \"visible_to\": [\"bob\"]}'",
            )?;
            Ok(())
        })
        .await;
        let found = found.unwrap();
        let mut ids = found_ids(&found.results);
        ids.retain(|id| *id != "linked");
        ids.sort_unstable();
        assert_eq!(ids, expected, "{principal}");
        if principal == "alice" {
            assert!(
                !found_ids(&found.results).contains(&"linked"),
                "{principal}"
            );
        }
    }
}
