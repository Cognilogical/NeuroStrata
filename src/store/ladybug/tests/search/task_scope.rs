use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

// ---- Task scope for the nearest-distance lookup ----

fn task_scope_query(limit: usize) -> crate::traits::RawDistanceQuery {
    crate::traits::RawDistanceQuery {
        limit,
        scope: crate::traits::DedupCandidateScope::Task,
    }
}

async fn put_task_row(store: &LadybugStore, id: &str, vector: Vec<f32>, metadata: Value) {
    store
        .upsert(
            "probe",
            id,
            vector,
            retired_test_payload("task", "agent", metadata),
        )
        .await
        .expect("task row lands");
}

#[tokio::test]
async fn task_scope_returns_only_live_task_rows() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    store
        .upsert(
            "probe",
            "a-rule",
            v.clone(),
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    put_task_row(&store, "t-open", v.clone(), json!({"status": "open"})).await;
    put_task_row(
        &store,
        "t-retired",
        v.clone(),
        json!({"status": "open", "valid_to": 1}),
    )
    .await;
    put_task_row(
        &store,
        "t-archived",
        v.clone(),
        json!({"status": "open", "archived": true}),
    )
    .await;

    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(20))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open"]);
}

#[tokio::test]
async fn task_scope_returns_stored_norm_for_every_row() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-unit", vec![1.0, 0.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-far", vec![0.0, 2.0, 0.0, 0.0], json!({})).await;

    let page = store
        .nearest_page_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(20))
        .await
        .expect("task lookup answers");
    assert_eq!(page.rows.len(), 2);
    for row in &page.rows {
        let want = if row.id == "t-unit" { 1.0 } else { 2.0 };
        let got = row.stored_norm.expect("task rows carry their norm");
        assert!((got - want).abs() < 1e-5, "{}: {got} vs {want}", row.id);
    }
}

#[tokio::test]
async fn task_scope_orders_by_distance_then_id() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-far", vec![0.0, 1.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-mid", vec![1.0, 1.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-b", vec![1.0, 0.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-a", vec![1.0, 0.0, 0.0, 0.0], json!({})).await;

    let page = store
        .nearest_page_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(20))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-a", "t-b", "t-mid", "t-far"]);
    let distances: Vec<f32> = page.rows.iter().map(|r| r.raw_distance).collect();
    assert!(
        distances.windows(2).all(|w| w[0] <= w[1]),
        "distances ascend: {distances:?}"
    );
}

#[tokio::test]
async fn task_scope_exhaustion_needs_both_conditions() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    for i in 0..3 {
        put_task_row(&store, &format!("t-{i:02}"), v.clone(), json!({})).await;
    }
    let page = store
        .nearest_page_by_raw_distance("probe", v.clone(), task_scope_query(20))
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 3);
    assert!(page.exhausted, "3 rows, limit 20: nothing was left behind");
    let page = store
        .nearest_page_by_raw_distance("probe", v.clone(), task_scope_query(3))
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 3);
    assert!(
        page.exhausted,
        "3 rows, limit 3: the limit was reached on the last row, nothing left"
    );

    for i in 3..21 {
        put_task_row(&store, &format!("t-{i:02}"), v.clone(), json!({})).await;
    }
    let page = store
        .nearest_page_by_raw_distance("probe", v.clone(), task_scope_query(20))
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 20);
    assert!(
        !page.exhausted,
        "21 rows, limit 20: SQL was short of its cap but the store cut at the limit"
    );

    for i in 21..30 {
        put_task_row(&store, &format!("t-{i:02}"), v.clone(), json!({})).await;
    }
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 2);
    assert!(
        !page.exhausted,
        "30 rows, limit 2: the row limit cut the scan"
    );
}

#[tokio::test]
async fn task_scope_reads_past_rows_the_store_filters() {
    let store = retired_test_store().await;
    let near = vec![1.0, 0.0, 0.0, 0.0];
    // limit 2 -> the first slice is 3 rows. 250 retired and 10 archived open
    // tasks sit nearer than the two eligible ones; the store reads on, in the
    // same turn, until the page is full.
    for i in 0..250 {
        put_task_row(
            &store,
            &format!("t-retired-{i:03}"),
            near.clone(),
            json!({"valid_to": 1}),
        )
        .await;
    }
    for i in 0..10 {
        put_task_row(
            &store,
            &format!("t-archived-{i:02}"),
            near.clone(),
            json!({"archived": true, "task": {"status": "open"}}),
        )
        .await;
    }
    put_task_row(&store, "t-open-a", vec![0.8, 0.6, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-open-b", vec![0.6, 0.8, 0.0, 0.0], json!({})).await;

    let page = store
        .nearest_page_by_raw_distance("probe", near.clone(), task_scope_query(2))
        .await
        .unwrap();
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open-a", "t-open-b"]);
    assert!(page.exhausted, "the read reached the end of the rows");

    let page = store
        .nearest_page_by_raw_distance("probe", near, task_scope_query(1))
        .await
        .unwrap();
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open-a"]);
    assert!(!page.exhausted, "a row past the limit was left behind");
}

#[tokio::test]
async fn task_row_still_eligible_applies_store_filters() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    store
        .publish_generation("probe", "source-a", 2)
        .await
        .unwrap();

    put_task_row(&store, "t-plain", v.clone(), json!({"status": "open"})).await;
    let (vec_back, payload) = store
        .task_row_still_eligible("probe", "t-plain")
        .await
        .unwrap()
        .expect("a plain open task is eligible");
    assert_eq!(vec_back.len(), 4);
    assert_eq!(payload.memory_type, "task");
    assert!(store
        .task_row_still_eligible("probe", "t-missing")
        .await
        .unwrap()
        .is_none());

    put_task_row(
        &store,
        "t-conflict",
        v.clone(),
        json!({"mesh": {"conflict": true}}),
    )
    .await;
    put_task_row(
        &store,
        "t-registry",
        v.clone(),
        json!({"domain_registry": {}}),
    )
    .await;
    put_task_row(
        &store,
        "probe::1::t-gen",
        v.clone(),
        json!({"source_key": "source-a"}),
    )
    .await;
    store
        .upsert(
            "probe",
            "t-ingestor",
            v.clone(),
            retired_test_payload("task", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    put_task_row(&store, "t-retired", v.clone(), json!({"valid_to": 1})).await;
    put_task_row(&store, "t-archived", v.clone(), json!({"archived": true})).await;

    for id in [
        "t-conflict",
        "t-registry",
        "probe::1::t-gen",
        "t-ingestor",
        "t-retired",
        "t-archived",
    ] {
        assert!(
            store
                .task_row_still_eligible("probe", id)
                .await
                .unwrap()
                .is_none(),
            "{id} must be filtered out"
        );
    }

    // A rule row with a task-shaped id is not a task.
    store
        .upsert(
            "probe",
            "a-rule",
            v,
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    assert!(store
        .task_row_still_eligible("probe", "a-rule")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn domain_and_procedure_scopes_unchanged() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    store
        .upsert(
            "probe",
            "a-rule",
            v.clone(),
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    put_task_row(&store, "t-open", v.clone(), json!({})).await;
    store
        .upsert(
            "probe",
            "a-proc",
            v.clone(),
            retired_test_payload("procedure", "agent", json!({"trigger": "before-edit"})),
        )
        .await
        .unwrap();

    let domain = store
        .nearest_by_raw_distance(
            "probe",
            v.clone(),
            crate::traits::RawDistanceQuery {
                limit: 20,
                scope: crate::traits::DedupCandidateScope::Domain,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        domain.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["a-rule"]
    );
    assert!(domain.iter().all(|r| r.stored_norm.is_none()));

    let procedure = store
        .nearest_by_raw_distance(
            "probe",
            v,
            crate::traits::RawDistanceQuery {
                limit: 20,
                scope: crate::traits::DedupCandidateScope::Procedure {
                    trigger: "before-edit".into(),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        procedure.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["a-proc"]
    );
    assert!(procedure.iter().all(|r| r.stored_norm.is_none()));
}

#[tokio::test]
async fn trait_default_task_scope_is_unsupported() {
    let store = crate::guard::testkit::MockStore::new();
    let err = store
        .nearest_page_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(5))
        .await
        .expect_err("a store without the lookup refuses the task scope");
    assert_eq!(err.to_string(), crate::traits::TASK_LOOKUP_UNSUPPORTED);
    let err = store
        .task_row_still_eligible("probe", "t")
        .await
        .expect_err("the point read is unsupported by default");
    assert_eq!(err.to_string(), crate::traits::TASK_LOOKUP_UNSUPPORTED);
    // The page default hands other scopes to `nearest_by_raw_distance`, so a
    // store that overrides only that method keeps its candidates.
    store
        .upsert(
            "probe",
            "a-rule",
            vec![1.0, 0.0, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    let page = store
        .nearest_page_by_raw_distance(
            "probe",
            vec![1.0, 0.0, 0.0, 0.0],
            crate::traits::RawDistanceQuery {
                limit: 5,
                scope: crate::traits::DedupCandidateScope::Domain,
            },
        )
        .await
        .expect("domain scope answers through nearest_by_raw_distance");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["a-rule"]);
    assert!(!page.exhausted);
}

/// A store that implements only the required methods, so every optional
/// method answers with its trait default.
struct DefaultsOnlyStore;

impl crate::traits::AsAny for DefaultsOnlyStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl crate::traits::VectorStore for DefaultsOnlyStore {
    async fn init(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn active_generation_snapshot(&self, _: &str) -> Result<Vec<(String, u64, u64)>> {
        unreachable!()
    }
    async fn upsert(
        &self,
        _: &str,
        _: &str,
        _: Vec<f32>,
        _: MemoryPayload,
    ) -> Result<crate::traits::UpsertReport> {
        unreachable!()
    }
    async fn search(
        &self,
        _: &str,
        _: Vec<f32>,
        _: usize,
        _: bool,
        _: bool,
    ) -> Result<Vec<crate::traits::SearchResult>> {
        unreachable!()
    }
    async fn delete(&self, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn clear_ingested(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn relink_edges(&self, _: &str, _: &str) -> Result<usize> {
        unreachable!()
    }
    async fn list(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Vec<crate::traits::SearchResult>> {
        unreachable!()
    }
    async fn get(&self, _: &str, _: &str) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        unreachable!()
    }
    async fn relocate(&self, _: &str, _: &str, _: &str) -> Result<crate::traits::RelocateOutcome> {
        unreachable!()
    }
    async fn list_namespaces(&self) -> Result<Vec<String>> {
        unreachable!()
    }
    async fn export_graph(
        &self,
        _: bool,
        _: bool,
        _: &std::collections::HashMap<String, std::path::PathBuf>,
        _: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> Result<Value> {
        unreachable!()
    }
    async fn increment_access_count(&self, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn export_database(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn checkpoint(&self) -> Result<()> {
        unreachable!()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn trait_defaults_refuse_only_the_task_scope() {
    use crate::traits::{DedupCandidateScope, RawDistanceQuery, VectorStore};
    let store = DefaultsOnlyStore;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    let unsupported =
        |err: anyhow::Error| err.to_string() == crate::traits::TASK_LOOKUP_UNSUPPORTED;
    assert!(unsupported(
        store
            .nearest_by_raw_distance("probe", v.clone(), task_scope_query(5))
            .await
            .expect_err("legacy default refuses Task")
    ));
    assert!(unsupported(
        store
            .nearest_page_by_raw_distance("probe", v.clone(), task_scope_query(5))
            .await
            .expect_err("page default refuses Task")
    ));
    assert!(unsupported(
        store
            .find_active_exact_content("probe", "x", DedupCandidateScope::Task)
            .await
            .expect_err("exact-content default refuses Task")
    ));
    assert!(unsupported(
        store
            .task_row_still_eligible("probe", "t")
            .await
            .expect_err("re-read default refuses")
    ));
    let domain = RawDistanceQuery {
        limit: 5,
        scope: DedupCandidateScope::Domain,
    };
    assert!(store
        .nearest_by_raw_distance("probe", v.clone(), domain.clone())
        .await
        .unwrap()
        .is_empty());
    assert!(
        !store
            .nearest_page_by_raw_distance("probe", v, domain)
            .await
            .unwrap()
            .exhausted
    );
    assert!(store
        .find_active_exact_content("probe", "x", DedupCandidateScope::Domain)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn exact_content_lookup_refuses_the_task_scope() {
    let store = retired_test_store().await;
    put_task_row(
        &store,
        "t-same",
        vec![1.0, 0.0, 0.0, 0.0],
        json!({"status": "open"}),
    )
    .await;
    let err = store
        .find_active_exact_content("probe", "x", crate::traits::DedupCandidateScope::Task)
        .await
        .expect_err("the exact-content lookup has no task filter");
    assert_eq!(err.to_string(), crate::traits::TASK_LOOKUP_UNSUPPORTED);
}

#[test]
fn is_unit_norm_uses_the_store_tolerance() {
    use crate::store::ladybug::search::is_unit_norm;
    assert!(is_unit_norm(1.0));
    assert!(is_unit_norm(1.0009));
    assert!(!is_unit_norm(1.002));
    assert!(!is_unit_norm(0.0));
    assert!(crate::store::ladybug::search::is_unit_vector(&[
        1.0, 0.0, 0.0, 0.0
    ]));
}

#[tokio::test]
async fn a_task_row_without_an_embedding_is_skipped_by_both_reads() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    put_task_row(&store, "t-null", v.clone(), json!({"status": "open"})).await;
    store
        .with_conn(|conn| {
            conn.query("MATCH (m:Memory) WHERE m.id = 't-null' SET m.embedding = NULL")?;
            Ok(())
        })
        .await
        .expect("clear the embedding");
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(5))
        .await
        .expect("task lookup answers");
    assert!(
        page.rows.is_empty(),
        "a row with no distance is not a candidate"
    );
    assert!(
        store
            .task_row_still_eligible("probe", "t-null")
            .await
            .expect("re-read answers")
            .is_none(),
        "the re-read skips the row the lookup skips"
    );
}

#[tokio::test]
async fn mock_store_overrides_refuse_the_task_scope() {
    use crate::traits::{DedupCandidateScope, VectorStore};
    let store = crate::guard::testkit::MockStore::new();
    store
        .upsert(
            "probe",
            "a-rule",
            vec![1.0, 0.0, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    let err = store
        .nearest_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(5))
        .await
        .expect_err("the mock does not serve the task scope");
    assert_eq!(err.to_string(), crate::traits::TASK_LOOKUP_UNSUPPORTED);
    let content = retired_test_payload("rule", "agent", json!({})).content;
    let err = store
        .find_active_exact_content("probe", &content, DedupCandidateScope::Task)
        .await
        .expect_err("the mock does not serve the task scope");
    assert_eq!(err.to_string(), crate::traits::TASK_LOOKUP_UNSUPPORTED);
}

#[tokio::test]
async fn task_reads_stay_inside_their_namespace() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    put_task_row(&store, "t-here", vec![1.0, 1.0, 0.0, 0.0], json!({})).await;
    store
        .upsert(
            "other",
            "t-there",
            v.clone(),
            retired_test_payload("task", "agent", json!({})),
        )
        .await
        .expect("task row lands in another namespace");

    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(20))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-here"], "a nearer task elsewhere is not listed");
    assert!(
        store
            .task_row_still_eligible("probe", "t-there")
            .await
            .expect("re-read answers")
            .is_none(),
        "the re-read does not reach another namespace"
    );
}

#[tokio::test]
async fn task_scope_distance_is_euclidean_and_zero_vectors_report_zero_norm() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-orth", vec![0.0, 1.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-zero", vec![0.0, 0.0, 0.0, 0.0], json!({})).await;
    let page = store
        .nearest_page_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(20))
        .await
        .expect("task lookup answers");
    let orth = page
        .rows
        .iter()
        .find(|r| r.id == "t-orth")
        .expect("orthogonal row");
    assert!(
        (orth.raw_distance - std::f32::consts::SQRT_2).abs() < 1e-4,
        "L2, not squared: {}",
        orth.raw_distance
    );
    let zero = page
        .rows
        .iter()
        .find(|r| r.id == "t-zero")
        .expect("zero-vector row is returned");
    assert_eq!(zero.stored_norm, Some(0.0));
}

#[tokio::test]
async fn task_scope_short_fetch_of_only_filtered_rows_is_exhausted() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    for i in 0..3 {
        put_task_row(
            &store,
            &format!("t-gone-{i}"),
            v.clone(),
            json!({"status": "open", "archived": true}),
        )
        .await;
    }
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(20))
        .await
        .expect("task lookup answers");
    assert!(page.rows.is_empty());
    assert!(
        page.exhausted,
        "SQL came back short and every row was filtered: nothing further"
    );
}

#[tokio::test]
async fn task_rows_with_damaged_metadata_are_skipped_by_both_reads() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    put_task_row(&store, "t-damaged", v.clone(), json!({"status": "open"})).await;
    store
        .with_conn(|conn| {
            conn.query(
                "MATCH (m:Memory) WHERE m.id = 't-damaged' SET m.metadata = '{\"status\": \"op'",
            )?;
            Ok(())
        })
        .await
        .expect("damage the metadata");
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(5))
        .await
        .expect("task lookup answers");
    assert!(
        page.rows.is_empty(),
        "a task with unreadable metadata is not offered"
    );
    assert!(store
        .task_row_still_eligible("probe", "t-damaged")
        .await
        .expect("re-read answers")
        .is_none());
}

#[tokio::test]
async fn task_scope_limit_zero_is_empty_and_exhausted_only_without_rows() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    let page = store
        .nearest_page_by_raw_distance("probe", v.clone(), task_scope_query(0))
        .await
        .expect("task lookup answers");
    assert!(
        page.rows.is_empty() && page.exhausted,
        "no rows: nothing further"
    );
    put_task_row(&store, "t-one", v.clone(), json!({})).await;
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(0))
        .await
        .expect("task lookup answers");
    assert!(page.rows.is_empty());
    assert!(!page.exhausted, "a row exists past a zero limit");
}

#[tokio::test]
async fn task_scope_skips_done_tasks_before_the_limit() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    for i in 0..5 {
        put_task_row(
            &store,
            &format!("t-done-{i}"),
            v.clone(),
            json!({"task": {"status": "done"}}),
        )
        .await;
    }
    put_task_row(
        &store,
        "t-open",
        vec![0.9, 0.1, 0.0, 0.0],
        json!({"task": {"status": "open"}}),
    )
    .await;
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["t-open"],
        "nearer done tasks do not use up the limit"
    );
    assert!(store
        .task_row_still_eligible("probe", "t-done-0")
        .await
        .expect("re-read answers")
        .is_none());
}

#[tokio::test]
async fn task_scope_query_drops_done_tasks_before_its_limit() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    // limit 2 -> the query reads 3 rows. 30 done tasks sit nearer than the
    // open one; a filter after the read would see only done rows.
    for i in 0..30 {
        put_task_row(
            &store,
            &format!("t-done-{i:02}"),
            v.clone(),
            json!({"task": {"status": "done", "priority": 1}}),
        )
        .await;
    }
    put_task_row(
        &store,
        "t-open",
        vec![0.6, 0.8, 0.0, 0.0],
        json!({"task": {"status": "open"}}),
    )
    .await;
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open"], "the done rows did not fill the page");
    assert!(
        page.exhausted,
        "the one row that is not done was all there was"
    );

    // The query condition itself leaves the done rows out, so they never
    // reach the Rust filters (which would also drop them).
    let condition = crate::store::ladybug::search::task_not_done_sql();
    let (all_tasks, not_done) = store
        .with_conn(move |conn| {
            let count = |query: &str| -> Result<usize> {
                let mut count = 0usize;
                for row in conn.query(query)? {
                    row.row_result()?;
                    count += 1;
                }
                Ok(count)
            };
            Ok((
                count("MATCH (m:Memory) WHERE m.namespace = 'probe' AND m.memory_type = 'task' RETURN m.id")?,
                count(&format!(
                    "MATCH (m:Memory) WHERE m.namespace = 'probe' AND m.memory_type = 'task' AND {condition} RETURN m.id"
                ))?,
            ))
        })
        .await
        .expect("count task rows");
    assert_eq!(all_tasks, 31);
    assert_eq!(not_done, 1, "the query condition drops every done row");
}

#[tokio::test]
async fn task_scope_drops_a_damaged_status_and_keeps_a_missing_one() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    put_task_row(&store, "t-missing", v.clone(), json!({})).await;
    put_task_row(
        &store,
        "t-unknown",
        v.clone(),
        json!({"task": {"status": "bogus"}}),
    )
    .await;
    put_task_row(
        &store,
        "t-number",
        v.clone(),
        json!({"task": {"status": 42}}),
    )
    .await;
    put_task_row(
        &store,
        "t-null",
        v.clone(),
        json!({"task": {"status": null}}),
    )
    .await;
    put_task_row(&store, "t-task-number", v.clone(), json!({"task": 42})).await;
    put_task_row(&store, "t-task-null", v.clone(), json!({"task": null})).await;
    // The done text inside a string value is escaped when stored, so the
    // query's text match does not drop this open task.
    put_task_row(
        &store,
        "t-quoted",
        v.clone(),
        json!({"task": {"status": "open", "note": "\"status\":\"done\""}}),
    )
    .await;
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(10))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-missing", "t-quoted"]);
    for id in [
        "t-unknown",
        "t-number",
        "t-null",
        "t-task-number",
        "t-task-null",
    ] {
        assert!(
            store
                .task_row_still_eligible("probe", id)
                .await
                .expect("re-read answers")
                .is_none(),
            "{id}: a damaged status is not open"
        );
    }
    assert!(store
        .task_row_still_eligible("probe", "t-quoted")
        .await
        .expect("re-read answers")
        .is_some());
}

#[test]
fn done_metadata_text_matches_how_the_store_writes_metadata() {
    let stored =
        serde_json::to_string(&json!({"task": {"history": [], "priority": 1, "status": "done"}}))
            .unwrap();
    assert!(stored.contains(&crate::task::machine::Status::Done.metadata_text()));
}

#[tokio::test]
async fn task_scope_drops_done_text_under_another_key_as_documented() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    put_task_row(
        &store,
        "t-other-key",
        v.clone(),
        json!({"task": {"status": "open"}, "review": {"status": "done"}}),
    )
    .await;
    put_task_row(
        &store,
        "t-open",
        v.clone(),
        json!({"task": {"status": "open"}}),
    )
    .await;
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(10))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["t-open"],
        "the text match is not scoped to task.status"
    );
    assert!(store
        .task_row_still_eligible("probe", "t-other-key")
        .await
        .expect("re-read answers")
        .is_none());
}

#[tokio::test]
async fn task_scope_full_slice_that_fills_the_page_is_not_exhausted() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    // limit 2 -> a 3-row slice: one archived row, then two eligible rows fill
    // the page on the slice's last row; a fourth eligible row is left behind.
    put_task_row(&store, "t-a-archived", v.clone(), json!({"archived": true})).await;
    put_task_row(&store, "t-b", vec![0.9, 0.1, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-c", vec![0.8, 0.2, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-d", vec![0.7, 0.3, 0.0, 0.0], json!({})).await;
    let page = store
        .nearest_page_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-b", "t-c"]);
    assert!(!page.exhausted, "a full slice may hide more rows");
}
