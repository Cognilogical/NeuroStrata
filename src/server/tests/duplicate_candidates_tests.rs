//! find_duplicate_candidates: which rows it may pair, and how pairs are kept.

use super::super::*;
use super::payload;

const TEXT: &str = "always run the migration before the release build starts";

fn mock() -> (Arc<crate::guard::testkit::MockStore>, Arc<dyn VectorStore>) {
    let mock = Arc::new(crate::guard::testkit::MockStore::new());
    let store: Arc<dyn VectorStore> = mock.clone();
    (mock, store)
}

async fn seed(store: &Arc<dyn VectorStore>, id: &str, edit: impl FnOnce(&mut MemoryPayload)) {
    let mut row = payload(TEXT);
    edit(&mut row);
    store
        .upsert("probe", id, vec![0.1, 0.2, 0.3, 0.4], row)
        .await
        .expect("seed row");
}

async fn reply_as(principal: &str, arguments: Value, store: &Arc<dyn VectorStore>) -> Value {
    let text = crate::server::with_authenticated_principal(
        principal,
        handle_find_duplicate_candidates(arguments, store.clone()),
    )
    .await;
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("valid JSON: {text}"))
}

fn pairs_of(reply: &Value) -> Vec<(String, String)> {
    reply["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .map(|c| {
            (
                c["memory_a"].as_str().unwrap().to_string(),
                c["memory_b"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

async fn pairs_as(principal: &str, store: &Arc<dyn VectorStore>) -> Vec<(String, String)> {
    pairs_of(
        &reply_as(
            principal,
            serde_json::json!({ "namespace": "probe" }),
            store,
        )
        .await,
    )
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.to_string(), b.to_string())
}

fn sorted(mut pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    pairs.sort();
    pairs
}

/// Every type the tool leaves out, written out here rather than read from the
/// helper, so a type dropped from the list shows up as a pair.
const EXCLUDED_TYPES: [&str; 20] = [
    "directory",
    "file",
    "markdown",
    "freshness_flag",
    "guard_event",
    "community_summary",
    "digital_twin",
    "digital_twin_schema",
    "action_type",
    "action_receipt",
    "task",
    "procedure",
    "symbol",
    "code_ast",
    "doc_section",
    "guard_event_drop",
    "guard_event_quarantine",
    "event_outbox",
    "data_pointer",
    "action_type_candidate",
];

fn failed_attempt() -> Value {
    serde_json::json!({
        "approach": "retry the build",
        "outcome": "failed",
        "failure_mode": "timeout",
        "context": "release"
    })
}

type Edit = Box<dyn Fn(&mut MemoryPayload)>;

/// Seeds two identical rows of each dead kind, plus two live rows, a row
/// whose `valid_to` is still ahead and a malformed attempt. Only the last four
/// may pair.
async fn seed_dead_and_live(store: &Arc<dyn VectorStore>) {
    let kinds: Vec<(&str, Edit)> = vec![
        (
            "retired",
            Box::new(|r| r.metadata = serde_json::json!({ "retired": true })),
        ),
        (
            "superseded",
            Box::new(|r| r.metadata = serde_json::json!({ "superseded_by": "live-1" })),
        ),
        (
            "archived",
            Box::new(|r| r.metadata = serde_json::json!({ "archived": true })),
        ),
        (
            "archived-text",
            Box::new(|r| r.metadata = serde_json::json!({ "archived": "true" })),
        ),
        (
            "conflicting",
            Box::new(|r| r.metadata = serde_json::json!({ "mesh": { "conflict": true } })),
        ),
        (
            "expired",
            Box::new(|r| r.metadata = serde_json::json!({ "valid_to": "2000-01-01T00:00:00Z" })),
        ),
        (
            "attempt",
            Box::new(|r| r.metadata = serde_json::json!({ "attempt": failed_attempt() })),
        ),
        (
            "ingested",
            Box::new(|r| r.user_id = "auto-ingestor".to_string()),
        ),
        (
            "registry",
            Box::new(|r| r.metadata = serde_json::json!({ "domain_registry": {} })),
        ),
    ];
    for (kind, edit) in &kinds {
        for n in 1..=2 {
            seed(store, &format!("{kind}-{n}"), |row| edit(row)).await;
        }
    }
    seed(store, "live-1", |_| {}).await;
    seed(store, "live-2", |_| {}).await;
    seed(store, "future", |row| {
        row.metadata = serde_json::json!({ "valid_to": "2999-01-01T00:00:00Z" });
    })
    .await;
    seed(store, "malformed-attempt", |row| {
        row.metadata = serde_json::json!({ "attempt": "not an object" });
    })
    .await;
}

fn live_pairs() -> Vec<(String, String)> {
    let live = ["future", "live-1", "live-2", "malformed-attempt"];
    let mut out = Vec::new();
    for (i, a) in live.iter().enumerate() {
        for b in &live[i + 1..] {
            out.push(pair(a, b));
        }
    }
    out
}

async fn seed_excluded_types(store: &Arc<dyn VectorStore>) {
    for kind in EXCLUDED_TYPES {
        for n in 1..=2 {
            seed(store, &format!("{kind}-{n}"), |row| {
                row.memory_type = kind.to_string()
            })
            .await;
        }
    }
}

/// A caller is never shown a pair that names a row it may not read.
#[tokio::test]
async fn a_pair_never_names_a_row_the_caller_may_not_read() {
    let (_, store) = mock();
    seed(&store, "open-a", |_| {}).await;
    seed(&store, "open-b", |_| {}).await;
    seed(&store, "secret", |row| {
        row.user_id = "owner-user".to_string();
        row.metadata = serde_json::json!({ "visible_to": ["owner-user"] });
    })
    .await;

    assert_eq!(
        pairs_as("stranger", &store).await,
        vec![pair("open-a", "open-b")]
    );
    assert_eq!(
        sorted(pairs_as("owner-user", &store).await),
        vec![
            pair("open-a", "open-b"),
            pair("open-a", "secret"),
            pair("open-b", "secret")
        ],
        "the owner still sees its own row paired"
    );
}

/// `principal` cannot widen what a non-admin reads; an admin may delegate to
/// a narrower principal.
#[tokio::test]
async fn principal_is_honored_only_for_admin() {
    let (_, store) = mock();
    seed(&store, "open-a", |_| {}).await;
    seed(&store, "open-b", |_| {}).await;
    seed(&store, "secret", |row| {
        row.user_id = "owner-user".to_string();
        row.metadata = serde_json::json!({ "visible_to": ["owner-user"] });
    })
    .await;

    let widened = reply_as(
        "stranger",
        serde_json::json!({ "namespace": "probe", "principal": "admin" }),
        &store,
    )
    .await;
    assert_eq!(pairs_of(&widened), vec![pair("open-a", "open-b")]);

    let delegated = reply_as(
        "admin",
        serde_json::json!({ "namespace": "probe", "principal": "stranger" }),
        &store,
    )
    .await;
    assert_eq!(pairs_of(&delegated), vec![pair("open-a", "open-b")]);
}

/// Dead rows, ingested rows, registry rows and failed attempts are never
/// paired; a malformed attempt and a row whose expiry is ahead still are.
#[tokio::test]
async fn retired_archived_and_conflicting_rows_are_not_paired() {
    let (_, store) = mock();
    seed_dead_and_live(&store).await;
    assert_eq!(sorted(pairs_as("admin", &store).await), live_pairs());
}

/// The handler reads through `list_excluding_types` with every excluded type,
/// not through a plain `list`.
#[tokio::test]
async fn excluded_types_are_never_paired_and_are_filtered_by_the_store() {
    let (mock, store) = mock();
    seed_excluded_types(&store).await;
    seed(&store, "live-1", |_| {}).await;
    seed(&store, "live-2", |_| {}).await;

    assert_eq!(
        pairs_as("admin", &store).await,
        vec![pair("live-1", "live-2")]
    );
    let calls = mock.excluding_types_calls();
    assert_eq!(calls.len(), 1, "one filtered read: {calls:?}");
    assert_eq!(mock.list_calls(), 1, "and no other read of the namespace");
    let mut asked: Vec<String> = calls[0].clone();
    asked.sort();
    let mut expected: Vec<String> = EXCLUDED_TYPES.iter().map(|t| t.to_string()).collect();
    expected.sort();
    assert_eq!(asked, expected);
}

/// A failed read is reported, never shown as "no duplicates".
#[tokio::test]
async fn a_listing_error_is_reported_not_shown_as_no_pairs() {
    let (mock, store) = mock();
    seed(&store, "live-1", |_| {}).await;
    seed(&store, "live-2", |_| {}).await;
    mock.set_excluding_types_fails(true);
    let text =
        handle_find_duplicate_candidates(serde_json::json!({ "namespace": "probe" }), store).await;
    assert!(text.starts_with("Failed to list memories:"), "{text}");
}

/// A listing failure armed for a type this read includes reaches the tool and
/// is reported; one armed for a left-out type does not fire.
#[tokio::test]
async fn an_armed_listing_failure_reaches_the_tools_read() {
    use crate::guard::testkit::ListFailure;
    let (mock, store) = mock();
    seed(&store, "live-1", |_| {}).await;
    seed(&store, "live-2", |_| {}).await;

    mock.fail_list("probe", "task", ListFailure::Other, 1);
    assert_eq!(
        pairs_as("admin", &store).await,
        vec![pair("live-1", "live-2")]
    );

    mock.fail_list("probe", "rule", ListFailure::Busy, 1);
    let text = handle_find_duplicate_candidates(
        serde_json::json!({ "namespace": "probe" }),
        store.clone(),
    )
    .await;
    assert!(text.starts_with("Failed to list memories:"), "{text}");
}

/// The mock's filtered read also fails for an excluded type when a metadata
/// exemption can bring rows of that type back, as the real read would list them.
#[tokio::test]
async fn an_armed_listing_failure_fires_for_a_metadata_exempt_type() {
    use crate::guard::testkit::ListFailure;
    let (mock, store) = mock();
    seed(&store, "pinned", |row| {
        row.memory_type = "code_ast".to_string();
        row.metadata = serde_json::json!({ "pinned": true });
    })
    .await;

    mock.fail_list("probe", "code_ast", ListFailure::Busy, 1);
    assert!(
        store
            .list_excluding_types("probe", &["code_ast"], &["pinned"])
            .await
            .is_err()
    );

    mock.fail_list("probe", "code_ast", ListFailure::Busy, 1);
    let rows = store
        .list_excluding_types("probe", &["code_ast"], &[])
        .await
        .expect("no exemption, so the excluded type is not read");
    assert!(rows.is_empty());
}

/// A legacy registry row (canonical id and registry text, no mark) is not
/// paired; an ordinary row that reuses the canonical id is.
#[tokio::test]
async fn legacy_registry_rows_are_not_paired_but_the_canonical_id_alone_is_not_trusted() {
    let registry_id = crate::registry::registry_row_id("probe");
    let registry_text = crate::registry::registry_content("probe");

    let (_, store) = mock();
    seed(&store, &registry_id, |row| {
        row.content = registry_text.clone()
    })
    .await;
    seed(&store, "copy", |row| row.content = registry_text.clone()).await;
    seed(&store, "other", |row| row.content = registry_text.clone()).await;
    assert_eq!(pairs_as("admin", &store).await, vec![pair("copy", "other")]);

    let (_, store) = mock();
    seed(&store, &registry_id, |_| {}).await;
    seed(&store, "ordinary", |_| {}).await;
    assert_eq!(
        pairs_as("admin", &store).await.len(),
        1,
        "a row on the canonical id with other text is an ordinary row"
    );
}

/// The pairs returned do not depend on the order rows come back from the
/// store.
#[tokio::test]
async fn every_pair_comes_back_whatever_the_id_order() {
    let (_, store) = mock();
    for id in ["c", "b", "a"] {
        seed(&store, id, |_| {}).await;
    }
    assert_eq!(
        sorted(pairs_as("admin", &store).await),
        vec![pair("a", "b"), pair("a", "c"), pair("b", "c")]
    );
}

/// The text-only reply keeps its fields, and a pair exactly at the threshold
/// is admitted.
#[tokio::test]
async fn the_text_only_reply_keeps_its_fields_and_the_threshold_is_inclusive() {
    let (_, store) = mock();
    seed(&store, "a", |_| {}).await;
    seed(&store, "b", |_| {}).await;
    let reply = reply_as(
        "admin",
        serde_json::json!({ "namespace": "probe", "threshold": 1.0 }),
        &store,
    )
    .await;
    let candidate = &reply["candidates"][0];
    let mut keys: Vec<&str> = candidate
        .as_object()
        .expect("candidate object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "combined_score",
            "memory_a",
            "memory_b",
            "review_only",
            "structural_distance",
            "text_similarity"
        ]
    );
    assert_eq!(candidate["memory_a"], "a");
    assert_eq!(candidate["memory_b"], "b");
}

fn scored(score: f64, a: &str, b: &str) -> Value {
    serde_json::json!({ "combined_score": score, "memory_a": a, "memory_b": b })
}

/// The accumulator never holds more than `limit`, and keeps exactly what a
/// full sort would: unequal scores across types, a better pair seen late, and
/// ties across the cutoff.
#[test]
fn top_candidates_holds_at_most_limit_and_matches_a_full_sort() {
    let stream = vec![
        scored(0.90, "rule-a", "rule-b"),
        scored(0.95, "fact-a", "fact-b"),
        scored(0.90, "rule-a", "rule-c"),
        scored(0.90, "fact-c", "fact-d"),
        scored(0.85, "rule-b", "rule-c"),
        scored(0.99, "rule-x", "rule-y"),
        scored(0.90, "fact-a", "fact-c"),
    ];
    for limit in 1..=stream.len() + 1 {
        let mut top = TopCandidates::new(limit);
        for candidate in &stream {
            top.push(candidate.clone());
            assert!(
                top.kept.len() <= limit,
                "held {} with limit {limit}",
                top.kept.len()
            );
        }
        let mut full = stream.clone();
        full.sort_by(duplicate_candidate_order);
        full.truncate(limit);
        assert_eq!(top.kept, full, "limit {limit}");
    }

    // The order itself, written out rather than taken from the comparator:
    // highest score first, then ids, so a tie at the cutoff keeps the smaller
    // ids and a better pair seen late still wins.
    let mut top = TopCandidates::new(4);
    for candidate in &stream {
        top.push(candidate.clone());
    }
    assert_eq!(
        top.kept,
        vec![
            scored(0.99, "rule-x", "rule-y"),
            scored(0.95, "fact-a", "fact-b"),
            scored(0.90, "fact-a", "fact-c"),
            scored(0.90, "fact-c", "fact-d"),
        ]
    );
}

const NINE: &str = "alpha bravo charlie delta echo foxtrot golf hotel india";
const TEN: &str = "alpha bravo charlie delta echo foxtrot golf hotel india juliet";

/// Without a model, a pair whose similarity is exactly the threshold (9 of 10
/// tokens at 0.9) is admitted; one just below the threshold is not.
#[tokio::test]
async fn the_threshold_is_inclusive_and_exact_without_a_model() {
    let (_, store) = mock();
    seed(&store, "nine", |row| row.content = NINE.to_string()).await;
    seed(&store, "ten", |row| row.content = TEN.to_string()).await;
    let at = reply_as(
        "admin",
        serde_json::json!({ "namespace": "probe", "threshold": 0.9 }),
        &store,
    )
    .await;
    assert_eq!(pairs_of(&at), vec![pair("nine", "ten")], "{at}");
    assert_eq!(
        at["candidates"][0]["combined_score"].as_f64(),
        Some(0.9),
        "an admitted pair shows the score that admitted it: {at}"
    );
    assert_eq!(at["candidates"][0]["text_similarity"].as_f64(), Some(0.9));

    let (_, store) = mock();
    seed(&store, "half", |row| {
        row.content = "alpha bravo".to_string()
    })
    .await;
    seed(&store, "one", |row| row.content = "alpha".to_string()).await;
    let above = reply_as(
        "admin",
        serde_json::json!({ "namespace": "probe", "threshold": 0.50000001 }),
        &store,
    )
    .await;
    assert!(
        pairs_of(&above).is_empty(),
        "0.5 is below 0.50000001: {above}"
    );
}

async fn ladybug(dir: &std::path::Path) -> Arc<dyn VectorStore> {
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::LadybugStore::for_testing(dir.join("db"), 4).expect("open temp store"),
    );
    store.init("probe").await.expect("create the schema");
    store
}

/// On the real store, where the type filter runs in the query, dead rows and
/// excluded types are left out too.
#[tokio::test]
async fn the_real_store_leaves_out_the_same_rows() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = ladybug(dir.path()).await;
    seed_dead_and_live(&store).await;
    seed_excluded_types(&store).await;
    assert_eq!(sorted(pairs_as("admin", &store).await), live_pairs());
}

/// On the real store a row of an unpublished generation is not paired, while
/// the published row it would replace is. The store's generation filter does
/// this, and it passed on main too; the test checks that the tool's read
/// through `list_excluding_types` keeps that filter.
#[tokio::test]
async fn the_real_store_pairs_only_published_generation_rows() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = ladybug(dir.path()).await;
    let source = "/worktrees/probe";
    let scoped = |generation: u64, path: &str| {
        crate::parser::ingest::generation_scoped_id("probe", generation, path)
    };
    let generation_row = || {
        let mut row = payload(TEXT);
        row.metadata = serde_json::json!({ "source_identity": { "worktree_id": source } });
        row
    };

    let published = store.begin_generation("probe", source).await.unwrap();
    store
        .upsert(
            "probe",
            &scoped(published, "p.md"),
            vec![0.1; 4],
            generation_row(),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", source, published)
        .await
        .unwrap();

    let staged = store.begin_generation("probe", source).await.unwrap();
    for path in ["p.md", "q.md"] {
        store
            .upsert(
                "probe",
                &scoped(staged, path),
                vec![0.1; 4],
                generation_row(),
            )
            .await
            .unwrap();
    }
    seed(&store, "live", |_| {}).await;

    let published_id = scoped(published, "p.md");
    let expected = if published_id.as_str() < "live" {
        pair(&published_id, "live")
    } else {
        pair("live", &published_id)
    };
    assert_eq!(pairs_as("admin", &store).await, vec![expected]);
}

/// Saves a 4-dimensional model for scope "probe" beside the store's database,
/// where the handler looks first, and checks that it loads.
fn save_model(store: &Arc<dyn VectorStore>, ids: &[&str], entity_embeddings: Vec<f32>) {
    let db_path = crate::traits::VectorStore::as_any(store.as_ref())
        .downcast_ref::<crate::store::LadybugStore>()
        .expect("ladybug store")
        .local_path()
        .to_path_buf();
    let dim = 4usize;
    let mut relation_embeddings = vec![0.0f32; 5 * dim];
    relation_embeddings[crate::kge::EdgeType::RelatesTo as usize * dim] = 1.0;
    let model = crate::kge::KgeModel {
        entity_embeddings,
        relation_embeddings,
        entity_ids: ids.iter().map(|id| id.to_string()).collect(),
        entity_index: (0..ids.len()).collect(),
        relation_types: (0..5).map(|i| format!("R{i}")).collect(),
        relation_index: (0..5).collect(),
        dim: dim as u32,
        version: "1.0".into(),
        trained_at: "2026-01-01T00:00:00Z".into(),
        triple_count: 1,
        entity_count: ids.len() as u32,
        scope: "probe".into(),
        epochs: 1,
        seed: 42,
        structural_scale: 1.0,
        final_loss: 0.0,
        kge_weight: 0.15,
    };
    let (model_path, meta_path) = crate::kge::artifact_paths(&db_path, "probe");
    model
        .save(&model_path, &meta_path, 1, 1, 0.0, Some(0.15))
        .expect("save model");
    assert!(
        crate::kge::load_for_scope(&db_path, "probe").is_some(),
        "the test artifact loads"
    );
}

/// With a model loaded, a pair exactly at the threshold is still admitted
/// (by its text similarity), as it is without one.
#[tokio::test]
async fn the_threshold_is_inclusive_with_a_model() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = ladybug(dir.path()).await;
    save_model(&store, &["elsewhere"], vec![0.0, 0.0, 0.0, 0.0]);
    seed(&store, "nine", |row| row.content = NINE.to_string()).await;
    seed(&store, "ten", |row| row.content = TEN.to_string()).await;
    let reply = reply_as(
        "admin",
        serde_json::json!({ "namespace": "probe", "threshold": 0.9 }),
        &store,
    )
    .await;
    assert_eq!(pairs_of(&reply), vec![pair("nine", "ten")], "{reply}");
    assert!(
        reply["candidates"][0].get("duplicate_score").is_some(),
        "the model was used: {reply}"
    );
    assert_eq!(
        reply["candidates"][0]["text_similarity"].as_f64(),
        Some(0.9),
        "the model path shows the f64 similarity: {reply}"
    );
}

/// With a model, a pair can be admitted by its combined score alone: half the
/// words shared (0.5) and identical embeddings give 0.5 * 0.5 + 0.5 = 0.75.
#[tokio::test]
async fn a_model_can_admit_a_pair_on_its_combined_score_alone() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = ladybug(dir.path()).await;
    save_model(&store, &["full", "half"], vec![0.0; 8]);
    seed(&store, "half", |row| {
        row.content = "alpha bravo".to_string()
    })
    .await;
    seed(&store, "full", |row| {
        row.content = "alpha bravo charlie delta".to_string()
    })
    .await;
    let at = reply_as(
        "admin",
        serde_json::json!({ "namespace": "probe", "threshold": 0.75 }),
        &store,
    )
    .await;
    assert_eq!(pairs_of(&at), vec![pair("full", "half")], "{at}");
    let above = reply_as(
        "admin",
        serde_json::json!({ "namespace": "probe", "threshold": 0.76 }),
        &store,
    )
    .await;
    assert!(pairs_of(&above).is_empty(), "{above}");
}

/// With a trained model, the shown pair's relation distance is the forward
/// one (a + r - b for a < b) whatever order the rows were stored in, and an
/// entity the model does not know shows a null distance, as before.
#[tokio::test]
async fn a_trained_model_scores_each_pair_in_the_order_shown() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = ladybug(dir.path()).await;

    // a = 0, b = e1, RelatesTo = e1: forward |a + r - b| = 0, reverse 2.
    save_model(
        &store,
        &["a", "b"],
        vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0],
    );

    for id in ["unknown", "b", "a"] {
        seed(&store, id, |_| {}).await;
    }
    let reply = reply_as("admin", serde_json::json!({ "namespace": "probe" }), &store).await;
    let candidates = reply["candidates"].as_array().expect("candidates");
    let ab = candidates
        .iter()
        .find(|c| c["memory_a"] == "a" && c["memory_b"] == "b")
        .unwrap_or_else(|| panic!("pair (a, b) shown: {reply}"));
    let forward = ab["relation_distance"].as_f64().expect("finite distance");
    assert!(
        forward.abs() < 1e-5,
        "forward distance, not the reverse 2.0: {ab}"
    );

    let with_unknown = candidates
        .iter()
        .find(|c| c["memory_b"] == "unknown")
        .unwrap_or_else(|| panic!("a pair with the unknown entity: {reply}"));
    assert_eq!(
        with_unknown.get("relation_distance"),
        Some(&serde_json::Value::Null),
        "the field is present and null: {with_unknown}"
    );
}
