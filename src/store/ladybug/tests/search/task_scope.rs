use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

// ---- Task scope for the nearest-distance lookup ----

fn task_scope_query(limit: usize) -> crate::traits::RawDistanceQuery {
    crate::traits::RawDistanceQuery {
        limit,
        scope: crate::traits::DedupCandidateScope::Task,
        exclude_ids: Vec::new(),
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
        .nearest_by_raw_distance("probe", v, task_scope_query(20))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open"]);
}

#[tokio::test]
async fn task_scope_returns_stored_norm_for_every_row() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-unit", vec![1.0, 0.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-far", vec![0.0, 2.0, 0.0, 0.0], json!({})).await;

    let page = store
        .nearest_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(20))
        .await
        .expect("task lookup answers");
    assert_eq!(page.len(), 2);
    for row in &page {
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
        .nearest_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(20))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-a", "t-b", "t-mid", "t-far"]);
    let distances: Vec<f32> = page.iter().map(|r| r.raw_distance).collect();
    assert!(
        distances.windows(2).all(|w| w[0] <= w[1]),
        "distances ascend: {distances:?}"
    );
}

#[tokio::test]
async fn task_scope_stops_at_the_limit() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    for i in 0..30 {
        put_task_row(&store, &format!("t-{i:02}"), v.clone(), json!({})).await;
    }
    let page = store
        .nearest_by_raw_distance("probe", v.clone(), task_scope_query(20))
        .await
        .unwrap();
    assert_eq!(page.len(), 20);
    let page = store
        .nearest_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .unwrap();
    assert_eq!(
        page.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["t-00", "t-01"]
    );
}

#[tokio::test]
async fn task_scope_reads_past_rows_the_store_filters() {
    let store = retired_test_store().await;
    let near = vec![1.0, 0.0, 0.0, 0.0];
    // limit 2 -> the first slice is 2 rows. 250 retired and 10 archived open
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
        .nearest_by_raw_distance("probe", near.clone(), task_scope_query(2))
        .await
        .unwrap();
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open-a", "t-open-b"]);

    let page = store
        .nearest_by_raw_distance("probe", near, task_scope_query(1))
        .await
        .unwrap();
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open-a"]);
}

#[tokio::test]
async fn task_scope_applies_every_store_filter() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    store
        .publish_generation("probe", "source-a", 2)
        .await
        .unwrap();
    put_task_row(
        &store,
        "t-plain",
        vec![0.6, 0.8, 0.0, 0.0],
        json!({"status": "open"}),
    )
    .await;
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
    // A rule row with a task-shaped id is not a task.
    store
        .upsert(
            "probe",
            "t-rule",
            v.clone(),
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();

    let page = store
        .nearest_by_raw_distance("probe", v, task_scope_query(20))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-plain"], "every nearer row is filtered out");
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
                exclude_ids: Vec::new(),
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
                exclude_ids: Vec::new(),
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
        .nearest_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(5))
        .await
        .expect_err("a store without the lookup refuses the task scope");
    assert_eq!(err.to_string(), crate::traits::TASK_LOOKUP_UNSUPPORTED);
    assert!(err
        .downcast_ref::<crate::traits::TaskLookupUnsupported>()
        .is_some());
}

#[test]
fn unsupported_scope_is_typed() {
    let refused = crate::traits::refuse_task_scope(&crate::traits::DedupCandidateScope::Task)
        .expect_err("the task scope is refused");
    assert!(refused
        .downcast_ref::<crate::traits::TaskLookupUnsupported>()
        .is_some());
    assert_eq!(refused.to_string(), crate::traits::TASK_LOOKUP_UNSUPPORTED);
    let wrapped = refused.context("while checking for duplicates");
    assert!(
        wrapped
            .downcast_ref::<crate::traits::TaskLookupUnsupported>()
            .is_some(),
        "a wrapped refusal still downcasts"
    );
    let lookalike = anyhow::anyhow!(crate::traits::TASK_LOOKUP_UNSUPPORTED);
    assert!(
        lookalike
            .downcast_ref::<crate::traits::TaskLookupUnsupported>()
            .is_none(),
        "an ordinary error with the same text is not the refusal"
    );
}

fn task_scope_query_excluding(limit: usize, exclude: &[&str]) -> crate::traits::RawDistanceQuery {
    crate::traits::RawDistanceQuery {
        limit,
        scope: crate::traits::DedupCandidateScope::Task,
        exclude_ids: exclude.iter().map(|id| id.to_string()).collect(),
    }
}

#[tokio::test]
async fn exclude_ids_cut_rows_before_limit() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-1", vec![1.0, 0.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-2", vec![1.0, 0.1, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-3", vec![1.0, 0.2, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-4", vec![1.0, 0.3, 0.0, 0.0], json!({})).await;

    let page = store
        .nearest_by_raw_distance(
            "probe",
            vec![1.0, 0.0, 0.0, 0.0],
            task_scope_query_excluding(2, &["t-1", "t-2"]),
        )
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-3", "t-4"], "excluded rows never take a slot");
}

#[tokio::test]
async fn exclude_ids_encode_odd_ids() {
    let store = retired_test_store().await;
    let long = format!("probe::{}", "p".repeat(200));
    for id in ["probe::a [b] c", long.as_str(), "legacy-bare.1", "t-kept"] {
        put_task_row(&store, id, vec![1.0, 0.0, 0.0, 0.0], json!({})).await;
    }
    let page = store
        .nearest_by_raw_distance(
            "probe",
            vec![1.0, 0.0, 0.0, 0.0],
            task_scope_query_excluding(10, &["probe::a [b] c", long.as_str(), "legacy-bare.1"]),
        )
        .await
        .expect("odd ids do not break the query");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-kept"]);
}

#[tokio::test]
async fn empty_exclude_ids_change_nothing() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-1", vec![1.0, 0.0, 0.0, 0.0], json!({})).await;
    let page = store
        .nearest_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(10))
        .await
        .expect("task lookup answers");
    assert_eq!(page.len(), 1);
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
            .find_active_exact_content("probe", "x", DedupCandidateScope::Task)
            .await
            .expect_err("exact-content default refuses Task")
    ));
    let domain = RawDistanceQuery {
        limit: 5,
        scope: DedupCandidateScope::Domain,
        exclude_ids: Vec::new(),
    };
    assert!(store
        .nearest_by_raw_distance("probe", v, domain)
        .await
        .unwrap()
        .is_empty());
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
async fn a_task_row_without_an_embedding_is_skipped_by_the_lookup() {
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
        .nearest_by_raw_distance("probe", v, task_scope_query(5))
        .await
        .expect("task lookup answers");
    assert!(page.is_empty(), "a row with no distance is not a candidate");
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
async fn task_lookup_stays_inside_its_namespace() {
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
        .nearest_by_raw_distance("probe", v, task_scope_query(20))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-here"], "a nearer task elsewhere is not listed");
}

#[tokio::test]
async fn task_scope_distance_is_euclidean_and_zero_vectors_report_zero_norm() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-orth", vec![0.0, 1.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-zero", vec![0.0, 0.0, 0.0, 0.0], json!({})).await;
    let page = store
        .nearest_by_raw_distance("probe", vec![1.0, 0.0, 0.0, 0.0], task_scope_query(20))
        .await
        .expect("task lookup answers");
    let orth = page
        .iter()
        .find(|r| r.id == "t-orth")
        .expect("orthogonal row");
    assert!(
        (orth.raw_distance - std::f32::consts::SQRT_2).abs() < 1e-4,
        "L2, not squared: {}",
        orth.raw_distance
    );
    let zero = page
        .iter()
        .find(|r| r.id == "t-zero")
        .expect("zero-vector row is returned");
    assert_eq!(zero.stored_norm, Some(0.0));
}

#[tokio::test]
async fn task_rows_with_damaged_metadata_are_skipped_by_the_lookup() {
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
        .nearest_by_raw_distance("probe", v, task_scope_query(5))
        .await
        .expect("task lookup answers");
    assert!(
        page.is_empty(),
        "a task with unreadable metadata is not offered"
    );
}

#[tokio::test]
async fn task_scope_limit_zero_is_empty() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    put_task_row(&store, "t-one", v.clone(), json!({})).await;
    let page = store
        .nearest_by_raw_distance("probe", v, task_scope_query(0))
        .await
        .expect("task lookup answers");
    assert!(page.is_empty());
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
        .nearest_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["t-open"],
        "nearer done tasks do not use up the limit"
    );
}

#[tokio::test]
async fn task_scope_query_drops_done_tasks_before_its_limit() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    // limit 2 -> the query reads 2 rows. 30 done tasks sit nearer than the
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
        .nearest_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-open"], "the done rows did not fill the page");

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
        .nearest_by_raw_distance("probe", v, task_scope_query(10))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-missing", "t-quoted"]);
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
        .nearest_by_raw_distance("probe", v, task_scope_query(10))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["t-open"],
        "the text match is not scoped to task.status"
    );
}

#[tokio::test]
async fn task_scope_reads_on_when_the_first_slice_has_a_filtered_row() {
    let store = retired_test_store().await;
    let v = vec![1.0, 0.0, 0.0, 0.0];
    // limit 2 -> a 2-row slice: one archived row and one eligible row, so the
    // store reads the next slice in the same turn to fill the page.
    put_task_row(&store, "t-a-archived", v.clone(), json!({"archived": true})).await;
    put_task_row(&store, "t-b", vec![0.9, 0.1, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-c", vec![0.8, 0.2, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-d", vec![0.7, 0.3, 0.0, 0.0], json!({})).await;
    let page = store
        .nearest_by_raw_distance("probe", v, task_scope_query(2))
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["t-b", "t-c"]);
}

// ---- The readable-rows helper the duplicate check uses ----

async fn put_tasks_for_readability(store: &LadybugStore, unreadable: usize) {
    // `unreadable` restricted rows nearest the query, then public rows,
    // ten rows in all.
    for i in 0..10 {
        let metadata = if i < unreadable {
            json!({"visible_to": ["alice"]})
        } else {
            json!({})
        };
        let id = format!("t-{i:02}");
        put_task_row(
            store,
            &id,
            vec![1.0, 0.01 * (i as f32 + 1.0), 0.0, 0.0],
            metadata,
        )
        .await;
    }
}

#[tokio::test]
async fn nearest_readable_drops_unreadable_rows() {
    for (unreadable, readable) in [(7usize, 3usize), (8, 2), (10, 0)] {
        let store = retired_test_store().await;
        put_tasks_for_readability(&store, unreadable).await;
        let rows = crate::task::similar_tasks::nearest_readable(
            &store,
            "probe",
            &[1.0, 0.0, 0.0, 0.0],
            task_scope_query(10),
            "bob",
        )
        .await
        .expect("the helper answers");
        assert_eq!(
            rows.len(),
            readable,
            "{unreadable} nearer unreadable rows of 10"
        );
        assert!(rows
            .windows(2)
            .all(|w| w[0].raw_distance <= w[1].raw_distance));
    }
}

async fn record_alias(store: &LadybugStore, canonical: &str, bare: &str) {
    let (canonical, bare) = (canonical.to_string(), bare.to_string());
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MERGE (a:LegacyIdAlias {{canonical_id: '{}'}}) ON CREATE SET a.id = '{}', a.namespace = 'probe'",
                escape_ladybug_string(&canonical),
                escape_ladybug_string(&bare)
            ))?;
            Ok(())
        })
        .await
        .expect("the alias lands");
}

/// The exclude list compares stored ids: a qualified id that names no row
/// itself is resolved through its legacy alias in the lookup turn, and a row
/// that carries the qualified id itself wins over the alias.
#[tokio::test]
async fn exclude_ids_resolve_a_legacy_alias_with_direct_hits_first() {
    let store = retired_test_store().await;
    put_task_row(&store, "t-parent", vec![1.0, 0.0, 0.0, 0.0], json!({})).await;
    put_task_row(&store, "t-both", vec![1.0, 0.1, 0.0, 0.0], json!({})).await;
    put_task_row(
        &store,
        "probe::t-both",
        vec![1.0, 0.2, 0.0, 0.0],
        json!({}),
    )
    .await;
    record_alias(&store, "probe::t-parent", "t-parent").await;
    record_alias(&store, "probe::t-both", "t-both").await;

    let page = store
        .nearest_by_raw_distance(
            "probe",
            vec![1.0, 0.0, 0.0, 0.0],
            task_scope_query_excluding(10, &["probe::t-parent", "probe::t-both"]),
        )
        .await
        .expect("task lookup answers");
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["t-both"],
        "the aliased bare parent is left out; the direct qualified row is the one excluded"
    );
}
