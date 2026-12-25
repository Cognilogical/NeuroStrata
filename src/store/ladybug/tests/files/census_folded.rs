use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::store::ladybug::tests::files::support::{census_fixture, fallback_corpus};
use serde_json::json;

/// The engine capability the folded census rests on: a statement may join
/// a hit with its own fan-out, so the `linked_files` count comes back with
/// the hit instead of costing a second query per batch of hit ids.
///
/// Two spellings are probed, because the fold only needs one of them: the
/// two-clause form (the second `MATCH` reuses the variable the first one
/// bound) and the comma form (one `MATCH` with two pattern parts). The
/// test pins the two-clause form, which is the one the fold uses.
#[tokio::test]
async fn the_engine_joins_a_hit_with_its_own_fan_out() {
    let store = retired_test_store().await;
    for path in ["src/a.rs", "src/b.rs"] {
        let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
        file_payload.location = path.to_string();
        store
            .upsert(
                "probe",
                &format!("probe::{path}"),
                vec![0.0; 4],
                file_payload,
            )
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "fanout-rule",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": ["probe::src/a.rs", "probe::src/b.rs"],
                    "valid_from": 1_700_000_000,
                }),
            ),
        )
        .await
        .unwrap();

    let two_clause = store
            .with_conn(|conn| {
                let query = "MATCH (m:Memory)-[:GOVERNS]->(t:Memory) WHERE t.id IN ['probe::src/a.rs'] AND m.namespace = 'probe' MATCH (m:Memory)-[:GOVERNS|RELATES_TO]-(fan:Memory) RETURN t.id, m.id, fan.id";
                let rows = conn.query(query)?;
                let mut out = Vec::new();
                for row in rows {
                    let row = row.row_result()?;
                    out.push(format!("{}|{}|{}", row[0], row[1], row[2]));
                }
                Ok(out)
            })
            .await
            .expect("the two-clause fan-out join runs");

    assert_eq!(
        two_clause,
        vec![
            "probe::src/a.rs|fanout-rule|probe::src/a.rs".to_string(),
            "probe::src/a.rs|fanout-rule|probe::src/b.rs".to_string(),
        ],
        "the hit comes back with each of its fan-out targets"
    );
}

/// The folded census and the batched oracle must agree exactly: the fold
/// is allowed to change the cost of the census, never the count.
#[tokio::test]
async fn the_folded_census_counts_exactly_like_the_batched_oracle() {
    let store = retired_test_store().await;
    census_fixture(&store).await;

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 10,
        })
        .await
        .expect("graph read succeeds");
    assert_eq!(
        hits.len(),
        3,
        "the three rules reach the file: {:?}",
        hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>()
    );

    // The oracle: the same counts, read the old way.
    let mut oracle_hits = hits.clone();
    let oracle_hits = store
        .with_conn(move |conn| {
            set_linked_files(conn, &mut oracle_hits)?;
            Ok(oracle_hits)
        })
        .await
        .expect("the oracle census succeeds");

    let folded: Vec<(String, usize)> = hits
        .iter()
        .map(|h| (h.id.clone(), h.linked_files))
        .collect();
    let oracle: Vec<(String, usize)> = oracle_hits
        .iter()
        .map(|h| (h.id.clone(), h.linked_files))
        .collect();
    assert_eq!(
        folded, oracle,
        "the fold and the oracle count the same files"
    );

    // The counts themselves: a directory link counts ten, a file link one,
    // and the same relative path under two namespaces is two files.
    let by_id: std::collections::HashMap<&str, usize> = hits
        .iter()
        .map(|h| (h.id.as_str(), h.linked_files))
        .collect();
    assert_eq!(
        by_id.get("dir_rule"),
        Some(&11),
        "one file and one directory"
    );
    assert_eq!(
        by_id.get("cross_rule"),
        Some(&2),
        "two namespaces, two files"
    );
    assert_eq!(by_id.get("rel_rule"), Some(&1), "one related file");
}

/// The census is folded into the candidate queries, so the total work no
/// longer grows with the hit set: a file governed by more memories than
/// fit in one batch costs no census query at all, while the batched oracle
/// would have needed one query per batch.
#[tokio::test]
async fn the_folded_census_costs_no_query_for_the_hits_it_reads() {
    let store = retired_test_store().await;
    let hit_count = LINKED_FILES_ID_BATCH + 3;
    for path in ["src/a.rs", "src/b.rs"] {
        let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
        file_payload.location = path.to_string();
        store
            .upsert(
                "probe",
                &format!("probe::{path}"),
                vec![0.0; 4],
                file_payload,
            )
            .await
            .unwrap();
    }
    for i in 0..hit_count {
        store
            .upsert(
                "probe",
                &format!("boundary-{i:03}"),
                vec![0.0; 4],
                retired_test_payload(
                    "rule",
                    "agent",
                    json!({
                        "governs": ["probe::src/a.rs", "probe::src/b.rs"],
                        "valid_from": 1_700_000_000,
                    }),
                ),
            )
            .await
            .unwrap();
    }

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    assert_eq!(hits.len(), 5, "the page is bounded by the limit");
    for hit in &hits {
        assert_eq!(hit.linked_files, 2, "id {}", hit.id);
    }
    assert_eq!(
        store.census_reads(),
        0,
        "the folded census ran no query of its own, however many hits there were"
    );
}

/// The ranking consumes the census counts, so the fold must not move a
/// hit: the order the folded census produces is the order the oracle's
/// counts produce.
#[tokio::test]
async fn the_ranking_order_is_the_same_with_the_folded_census() {
    let store = retired_test_store().await;
    census_fixture(&store).await;

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 10,
        })
        .await
        .expect("graph read succeeds");
    let folded_order: Vec<String> = hits.iter().map(|h| h.id.clone()).collect();

    let mut oracle_hits = hits.clone();
    let mut oracle_hits = store
        .with_conn(move |conn| {
            set_linked_files(conn, &mut oracle_hits)?;
            Ok(oracle_hits)
        })
        .await
        .expect("the oracle census succeeds");
    crate::graph_read::memories_for_file::rank_hits(&mut oracle_hits);
    let oracle_order: Vec<String> = oracle_hits.iter().map(|h| h.id.clone()).collect();

    assert_eq!(
        folded_order, oracle_order,
        "the fold does not move a hit in the ranking"
    );
    assert!(
        !folded_order.is_empty(),
        "the fixture produces hits to rank"
    );
}

/// The fallback's census costs the same however many fallback hits there
/// are.
///
/// The fallback's fan-out used to be read in batches of 128 hit ids, so a
/// corpus of 130 fallback hits cost two reads and a corpus of 260 cost
/// three: the total work grew with the hit count. The fallback reads its
/// fan-out in one query now, so both corpora cost the same.
#[tokio::test]
async fn the_fallback_census_costs_the_same_however_many_fallback_hits_there_are() {
    let small = retired_test_store().await;
    fallback_corpus(&small, 130).await;
    let small_hits = small
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    assert_eq!(small_hits.len(), 20, "the page is bounded by the limit");

    let big = retired_test_store().await;
    fallback_corpus(&big, 260).await;
    let big_hits = big
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 20,
        })
        .await
        .expect("graph read succeeds");
    assert_eq!(big_hits.len(), 20, "the page is bounded by the limit");

    assert_eq!(
        small.census_reads(),
        big.census_reads(),
        "the fallback census costs the same however many fallback hits there are"
    );
    assert!(
        small.census_reads() <= 1,
        "the fallback census costs one read, not one per batch of hits: {}",
        small.census_reads()
    );
}
