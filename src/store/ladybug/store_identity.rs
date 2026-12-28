use super::*;
use crate::traits::EmbeddingDescriptor;
use serde_json::json;

struct Fixture {
    root: PathBuf,
    db: PathBuf,
    config_dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // The root holds ladybug.db: never remove that directory. Only
        // the fixture's own config directory is cleaned up; the DB
        // directory is left intact (#457 re-review).
        let temp_root = std::env::temp_dir();
        let name = self
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if self.root.parent() == Some(temp_root.as_path())
            && name.starts_with("ns-store-identity-")
            && self.root != temp_root
        {
            let _ = std::fs::remove_dir_all(&self.config_dir);
        }
    }
}

fn fixture(tag: &str) -> Fixture {
    let root =
        std::env::temp_dir().join(format!("ns-store-identity-{tag}-{}", uuid::Uuid::new_v4()));
    let config_dir = root.join("config");
    std::fs::create_dir_all(&config_dir).expect("create fixture config dir");
    std::fs::write(
        config_dir.join("embedders.json"),
        "[{\"model_name\":\"BGESmallENV15\",\"dimensions\":4}]",
    )
    .expect("write fixture embedders.json");
    Fixture {
        db: root.join("ladybug.db"),
        root,
        config_dir,
    }
}

/// The serving descriptor a process that loaded `model` at the given
/// width binds (`FastEmbedder::embedding_descriptor`'s local shape).
fn serving_with_dims(model: &str, dims: usize) -> EmbeddingDescriptor {
    EmbeddingDescriptor {
        provider: "fastembed".into(),
        model: model.into(),
        revision: "onnx".into(),
        dims,
        normalization: "unknown".into(),
        preprocessing: "unknown".into(),
        distance_metric: "cosine".into(),
    }
}

fn serving(model: &str) -> EmbeddingDescriptor {
    serving_with_dims(model, 4)
}

fn open(fx: &Fixture, model: &str) -> LadybugStore {
    LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving(model)))
}

fn open_with_dims(fx: &Fixture, model: &str, dims: usize) -> LadybugStore {
    LadybugStore::for_testing(&fx.db, dims)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_with_dims(model, dims)))
}

/// Rewrite the fixture's configured model (the setup pick this process
/// re-reads), keeping it serving-comparable.
fn write_embedders(fx: &Fixture, model: &str, dimensions: usize) {
    std::fs::write(
        fx.config_dir.join("embedders.json"),
        format!("[{{\"model_name\":\"{model}\",\"dimensions\":{dimensions}}}]"),
    )
    .expect("rewrite fixture embedders.json");
}

fn payload(user_id: &str) -> MemoryPayload {
    MemoryPayload {
        content: "a 409 row".into(),
        user_id: user_id.into(),
        memory_type: "fact".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    }
}

fn vector() -> Vec<f32> {
    vec![0.1, 0.2, 0.3, 0.4]
}

async fn row_count(store: &LadybugStore) -> i64 {
    store
        .with_conn(|conn| {
            let mut rows = conn.query("MATCH (m:Memory) RETURN count(m)")?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::Int64(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1))
        })
        .await
        .expect("row count query")
}

async fn store_identity_row_ids(store: &LadybugStore) -> Vec<String> {
    store
        .with_conn(|conn| {
            let rows = conn.query("MATCH (s:StoreIdentity) RETURN s.id ORDER BY s.id")?;
            let mut ids = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                match row.first() {
                    Some(lbug::Value::String(id)) => ids.push(id.clone()),
                    other => anyhow::bail!("StoreIdentity.id is not a string: {other:?}"),
                }
            }
            Ok(ids)
        })
        .await
        .expect("StoreIdentity rows query")
}

fn marker_for_model(model: &str) -> StoreIdentityMarker {
    StoreIdentityMarker {
        marker_version: STORE_IDENTITY_MARKER_VERSION,
        provider: "fastembed".into(),
        model: model.into(),
        revision: "onnx".into(),
        dims: 4,
        normalization: "unknown".into(),
        preprocessing: "unknown".into(),
        distance_metric: "cosine".into(),
        recorded_at: "2026-12-24T00:00:00Z".into(),
        adopted_from_provider: None,
        adopted_from_model: None,
        adopted_from_dims: None,
        adopted_at: None,
    }
}

/// Seed one row (which writes the vector marker) and return the fixture
/// with the store dropped, so the next open is a fresh process-equivalent
/// instance.
async fn seeded_store(fx: &Fixture, id: &str, user_id: &str) {
    let store = open(fx, "BGESmallENV15");
    store.init("probe").await.expect("init seeded store");
    store
        .upsert("probe", id, vector(), payload(user_id))
        .await
        .expect("seed upsert");
    drop(store);
}

/// Build a data-bearing legacy store additively: init creates only the
/// schema, a directly inserted row carries a real vector, and the
/// sidecar records data-bearing identity. No persisted marker is ever
/// written, so no destructive SQL `DELETE` is needed to simulate the
/// pre-marker store the adoption path must record (#457 re-review).
async fn legacy_data_bearing_store(fx: &Fixture, id: &str, user_id: &str, dims: usize) {
    let store = open_with_dims(fx, "BGESmallENV15", dims);
    store.init("probe").await.expect("init the legacy fixture");
    let components = vec!["0.2"; dims].join(", ");
    let query = format!(
            "CREATE (m:Memory {{id: '{id}', namespace: 'probe', content: 'a 409 row', user_id: '{user_id}', memory_type: 'fact', agent_name: 'a', location: '', location_lines: '', metadata: '{{}}', embedding: [{components}]}})"
        );
    store
        .with_conn(move |conn| {
            conn.query(&query)?;
            Ok(())
        })
        .await
        .expect("insert the legacy data-bearing row");
    drop(store);
    crate::model_choice::write_store_state_identity(
        &fx.db,
        &crate::model_choice::StoreState::new(true, serving_with_dims("BGESmallENV15", dims)),
    )
    .expect("record the legacy data-bearing sidecar");
}

#[tokio::test]
async fn the_embedding_marker_is_recorded_with_the_first_vector() {
    let fx = fixture("first-vector");
    let store = open(&fx, "BGESmallENV15");
    assert!(
        store
            .read_store_identity_marker()
            .await
            .expect("read marker before init")
            .is_none(),
        "a store that has not reached init has no marker table to read"
    );
    store.init("probe").await.expect("init");
    assert!(
        store
            .read_store_identity_marker()
            .await
            .expect("read marker before first write")
            .is_none(),
        "init alone records no marker: the identity is written with the first vector"
    );

    store
        .upsert("probe", "m1", vector(), payload("owner"))
        .await
        .expect("first upsert");

    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker after first write")
        .expect("the first vector records the store's embedding marker");
    assert_eq!(marker.marker_version, 1);
    assert_eq!(marker.descriptor(), serving("BGESmallENV15"));
    assert!(
        marker.adopted_from_model.is_none() && marker.adopted_at.is_none(),
        "a fresh store records its own identity, not an adoption provenance"
    );
    assert!(
        store
            .get("probe", "m1")
            .await
            .expect("read the first vector row")
            .is_some(),
        "the marker and the first vector commit together, not the marker alone"
    );
}

#[tokio::test]
async fn a_marker_write_failure_refuses_the_first_vector() {
    let fx = fixture("write-failure");
    let store = open(&fx, "BGESmallENV15");
    store.init("probe").await.expect("init");
    store.fail_store_identity_write_for_test();

    let error = store
        .upsert("probe", "m1", vector(), payload("owner"))
        .await
        .expect_err("a marker write failure refuses the first vector");
    assert!(
        format!("{error:#}").contains("StoreIdentity"),
        "the refusal names the marker write: {error:#}"
    );
    assert_eq!(
        row_count(&store).await,
        0,
        "a refused marker write lands zero vectors"
    );
    assert!(
        store
            .read_store_identity_marker()
            .await
            .expect("read marker after refusal")
            .is_none(),
        "the refused write records no marker"
    );
}

#[tokio::test]
async fn a_vector_write_with_no_resolvable_identity_is_refused() {
    let fx = fixture("no-embedder-identity");
    // A config path beneath the DB file cannot be created, so this
    // process resolves neither a serving nor a configured descriptor.
    let unreachable_config = fx.db.join("config");
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&unreachable_config);
    store.init("probe").await.expect("init");

    let error = store
        .upsert("probe", "m1", vector(), payload("owner"))
        .await
        .expect_err("vectors whose space cannot be named are refused");
    assert!(
        format!("{error:#}").contains("no embedding identity"),
        "the refusal names the missing identity: {error:#}"
    );
    assert_eq!(row_count(&store).await, 0, "no unidentified vector lands");
}

#[tokio::test]
async fn the_persisted_marker_refuses_a_different_embedding_space_without_the_sidecar() {
    let fx = fixture("different-space");
    seeded_store(&fx, "m1", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("remove the sidecar to prove the marker alone carries identity");

    let store = open(&fx, "NomicEmbedTextV15");
    store
        .init("probe")
        .await
        .expect("a marker mismatch never blocks the open");

    let error = store
        .upsert("probe", "m2", vector(), payload("owner"))
        .await
        .expect_err("a different embedding space is refused on write");
    assert!(
        format!("{error:#}").contains("persisted embedding marker"),
        "the write refusal names the persisted marker: {error:#}"
    );

    let error = store
        .search("probe", vector(), 5, false, false)
        .await
        .expect_err("a different embedding space is refused on search");
    assert!(
        format!("{error:#}").contains("persisted embedding marker"),
        "the search refusal names the persisted marker: {error:#}"
    );
    assert_eq!(
        row_count(&store).await,
        1,
        "the refused write lands no second vector"
    );
}

/// A metadata-only update preserves the row's stored embedding, so when
/// that row already holds a real vector the write is still vector work:
/// the marker gates must run and refuse a different embedding space. A
/// pointer onto a row with no real vector stays identity-free (#523).
#[tokio::test]
async fn a_metadata_only_update_of_a_vector_row_runs_the_marker_gates() {
    let fx = fixture("metadata-only-vector-row");
    seeded_store(&fx, "m1", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("remove the sidecar to prove the marker alone carries identity");

    let store = open(&fx, "NomicEmbedTextV15");
    store
        .init("probe")
        .await
        .expect("a marker mismatch never blocks the open");

    let error = store
        .upsert("probe", "m1", vec![0.0; 4], payload("owner"))
        .await
        .expect_err("a metadata-only update of a vector row is still vector work");
    assert!(
        format!("{error:#}").contains("persisted embedding marker"),
        "the refusal names the persisted marker: {error:#}"
    );
    let (vector, _) = store
        .get("probe", "m1")
        .await
        .expect("read the preserved row")
        .expect("the row still exists");
    assert!(
        vector.iter().any(|component| *component != 0.0),
        "the refused update leaves the stored embedding untouched"
    );

    // A pointer onto a row with no real vector carries no vector work: it
    // lands under any process and records no producer identity, on insert
    // and on update alike.
    store
        .upsert("probe", "pointer", vec![0.0; 4], payload("owner"))
        .await
        .expect("a metadata-only insert of a non-vector row is not vector work");
    store
        .upsert("probe", "pointer", vec![0.0; 4], payload("owner"))
        .await
        .expect("a metadata-only update of a non-vector row is not vector work");
    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker")
        .expect("the seeded vector's marker survives");
    assert_eq!(
        marker.model, "BGESmallENV15",
        "zero-vector pointers neither flip nor restamp the marker"
    );
}

#[tokio::test]
async fn the_marker_and_sidecar_disagreement_refuses_vector_ops() {
    let fx = fixture("marker-sidecar-disagree");
    seeded_store(&fx, "m1", "owner").await;

    // Rewrite the sidecar's identity as if a second embedding space had
    // stamped it. The marker still carries the model that produced the
    // stored vectors, and the two records no longer agree.
    let divergent = crate::model_choice::StoreState::new(true, serving("NomicEmbedTextV15"));
    crate::model_choice::write_store_state_identity(&fx.db, &divergent)
        .expect("rewrite the sidecar identity");

    // An unbound process has no serving descriptor to compare against, so
    // only the two persisted records can reveal the disagreement.
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    store.init("probe").await.expect("init");

    let error = store
        .search("probe", vector(), 5, false, false)
        .await
        .expect_err("disagreeing records fail vector ops closed");
    assert!(
        format!("{error:#}").contains("persisted embedding marker")
            && format!("{error:#}").contains("store-state sidecar records model"),
        "the refusal names the disagreement: {error:#}"
    );

    let error = store
        .upsert("probe", "m2", vector(), payload("owner"))
        .await
        .expect_err("disagreeing records refuse the write too");
    assert!(format!("{error:#}").contains("store-state sidecar records model"));
    assert_eq!(row_count(&store).await, 1, "no second vector lands");
}

#[tokio::test]
async fn legacy_adoption_is_recorded_as_marker_provenance() {
    let fx = fixture("legacy-adoption");
    legacy_data_bearing_store(&fx, "m1", "owner", 4).await;

    let store = open(&fx, "BGESmallENV15");
    store.init("probe").await.expect("verified open adopts");

    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read adopted marker")
        .expect("a data-bearing legacy store records its adopted identity");
    assert_eq!(marker.descriptor(), serving("BGESmallENV15"));
    assert_eq!(marker.adopted_from_provider.as_deref(), Some("fastembed"));
    assert_eq!(marker.adopted_from_model.as_deref(), Some("BGESmallENV15"));
    assert_eq!(marker.adopted_from_dims, Some(4));
    assert!(
        marker.adopted_at.is_some(),
        "the adoption is stamped with when it was recorded"
    );
}

#[tokio::test]
async fn an_adopted_marker_survives_sidecar_loss() {
    let fx = fixture("adopted-survives");
    legacy_data_bearing_store(&fx, "m1", "owner", 4).await;
    {
        let adopter = open(&fx, "BGESmallENV15");
        adopter.init("probe").await.expect("adoption open");
        assert!(
            adopter
                .read_store_identity_marker()
                .await
                .expect("read adopted marker")
                .is_some(),
            "precondition: the marker was adopted"
        );
    }

    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db)).expect("lose the sidecar");

    let store = open(&fx, "BGESmallENV15");
    store
        .init("probe")
        .await
        .expect("reopen without the sidecar");
    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker after sidecar loss")
        .expect("the adopted marker lives in the store, not the sidecar");
    assert_eq!(marker.descriptor(), serving("BGESmallENV15"));
    assert!(
        marker.adopted_at.is_some(),
        "the adopted provenance survives with the store"
    );
    store
        .search("probe", vector(), 5, false, false)
        .await
        .expect("a matching process still searches the store");
}

// removed incompatible legacy test row_identity_audit_reports_a_scoped_id_under_the_wrong_namespace after main validation merge

// removed incompatible legacy test row_identity_audit_reports_an_unqualified_ingested_row after main validation merge

// removed incompatible legacy test audit_at_init_never_blocks_open after main validation merge

// removed incompatible legacy test audit_caps_retained_findings_but_counts_them_all after main validation merge

#[tokio::test]
async fn an_edge_only_batch_ignores_a_marker_disagreement() {
    let fx = fixture("edge-only-batch");
    seeded_store(&fx, "m1", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("lose the sidecar so only the marker carries identity");

    let store = open(&fx, "NomicEmbedTextV15");
    store.init("probe").await.expect("open under another model");
    let batch = crate::rdf::action::ActionWriteSet {
        expected_heads: Vec::new(),
        writes: Vec::new(),
        edge_deltas: vec![crate::rdf::action::EdgeDelta {
            source: "m1".into(),
            relation: "RELATES_TO".into(),
            target: "m1".into(),
            existed_before: false,
            op: crate::rdf::action::EdgeMutationOp::EnsurePresent,
        }],
    };
    store
        .commit_action_batch("probe", batch)
        .await
        .expect("an edge-only batch embeds nothing and is not gated by the vector marker");
}

#[tokio::test]
async fn a_metadata_only_batch_bypasses_the_identity_gate() {
    let fx = fixture("metadata-batch");
    seeded_store(&fx, "m1", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("lose the sidecar so only the marker carries identity");

    let store = open(&fx, "NomicEmbedTextV15");
    store.init("probe").await.expect("open under another model");
    let mut batch = one_row_batch("m2");
    batch.writes[0].vector = vec![0.0; 4];
    store
        .commit_action_batch("probe", batch)
        .await
        .expect("a zero-vector batch embeds nothing and is not gated by a conflicting marker");
    assert_eq!(row_count(&store).await, 2, "the metadata row landed");
}

/// The resolve-before-probe ordering in `upsert` (#632 D-P2-1): a
/// metadata-only write addressed by a canonical id that aliases a legacy
/// row holding a real vector must still run the identity gates. A probe
/// that ran before the alias resolution would read the canonical id, find
/// nothing, decide there is no vector to preserve, and skip the marker
/// check -- and the in-turn alias resolution would then update the legacy
/// row under a marker that belongs to another embedding space.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_metadata_only_upsert_through_an_alias_is_gated_by_a_conflicting_marker() {
    let fx = fixture("alias-probe-order");
    seeded_store(&fx, "legacy-row", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("lose the sidecar so only the marker carries identity");

    let store = open(&fx, "NomicEmbedTextV15");
    store.init("probe").await.expect("open under another model");
    store
        .with_conn(|conn| {
            conn.query(
                "MERGE (a:LegacyIdAlias {canonical_id: 'probe::canonical'}) \
                     ON CREATE SET a.id = 'legacy-row', a.namespace = 'probe'",
            )?;
            Ok(())
        })
        .await
        .expect("record the alias");
    // The alias map is cached per process and loaded at init, before the
    // row above existed; bump the epoch as another handle's publication
    // would, so the next lookup revalidates instead of trusting the cache.
    store
        .legacy_alias_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);

    let (before_vector, before_payload) = store
        .get("probe", "legacy-row")
        .await
        .expect("read the legacy row")
        .expect("it exists");
    let error = store
        .upsert("probe", "probe::canonical", vec![], payload("owner"))
        .await
        .expect_err("a preserved real vector is still gated by the marker");
    assert!(
        format!("{error:#}").contains("marker"),
        "the refusal names the marker: {error:#}"
    );

    let (after_vector, after_payload) = store
        .get("probe", "legacy-row")
        .await
        .expect("read the legacy row again")
        .expect("it still exists");
    assert_eq!(before_vector, after_vector, "the embedding is preserved");
    assert_eq!(
        before_payload.content, after_payload.content,
        "and the refused write touched no field"
    );
    assert_eq!(row_count(&store).await, 1, "no second row is created");
}

#[tokio::test]
async fn a_marker_with_a_non_string_descriptor_field_refuses_vector_work() {
    let fx = fixture("malformed-marker");
    seeded_store(&fx, "m1", "owner").await;
    {
        let store = open(&fx, "BGESmallENV15");
        store
            .with_conn(|conn| {
                conn.query(&format!(
                    "MATCH (s:StoreIdentity {{id: '{}'}}) SET s.model = NULL",
                    STORE_IDENTITY_ID
                ))?;
                Ok(())
            })
            .await
            .expect("corrupt one required marker field");
    }

    let store = open(&fx, "BGESmallENV15");
    let error = store
        .search("probe", vector(), 5, false, false)
        .await
        .expect_err("a half-readable marker is not a usable identity");
    assert!(
        format!("{error:#}").contains("unreadable"),
        "the refusal names the malformed marker: {error:#}"
    );
}

#[tokio::test]
async fn a_data_bearing_store_without_identity_refuses_search() {
    let fx = fixture("unidentified-search");
    legacy_data_bearing_store(&fx, "m1", "owner", 4).await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("no sidecar and no marker");

    let store = open(&fx, "BGESmallENV15");
    let error = store
        .search("probe", vector(), 5, false, false)
        .await
        .expect_err("vectors of unknown provenance are never searched");
    assert!(
        format!("{error:#}").contains("no trustworthy sidecar identity"),
        "the refusal names the missing identity: {error:#}"
    );
}

/// A minimal one-row kinetic write set: exactly the shape
/// `commit_action_batch` commits, no expected heads required.
fn one_row_batch(id: &str) -> crate::rdf::action::ActionWriteSet {
    crate::rdf::action::ActionWriteSet {
        expected_heads: Vec::new(),
        writes: vec![crate::rdf::action::StagedMemoryWrite {
            id: id.to_string(),
            vector: vector(),
            payload: payload("owner"),
        }],
        edge_deltas: Vec::new(),
    }
}

#[tokio::test]
async fn the_first_batched_vector_write_records_the_marker() {
    let fx = fixture("batch-marker");
    let store = open(&fx, "BGESmallENV15");
    store.init("probe").await.expect("init");
    assert!(
        store
            .read_store_identity_marker()
            .await
            .expect("read marker before the batch")
            .is_none(),
        "init alone records no marker; the batched vector write must"
    );

    store
        .commit_action_batch("probe", one_row_batch("batch-m1"))
        .await
        .expect("first batched commit");

    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker after the batch")
        .expect("the first batched vector records the store's embedding marker");
    assert_eq!(marker.marker_version, STORE_IDENTITY_MARKER_VERSION);
    assert_eq!(marker.descriptor(), serving("BGESmallENV15"));
    assert!(
        marker.adopted_from_model.is_none() && marker.adopted_at.is_none(),
        "the batched first write records its own identity, not an adoption"
    );
    assert_eq!(row_count(&store).await, 1, "the batched row landed");
}

#[tokio::test]
async fn a_mismatched_marker_refuses_commit_action_batch_without_writing() {
    let fx = fixture("batch-marker-mismatch");
    seeded_store(&fx, "m1", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("remove the sidecar so the marker alone carries identity");

    let store = open(&fx, "NomicEmbedTextV15");
    store
        .init("probe")
        .await
        .expect("a marker mismatch never blocks the open");
    let before = row_count(&store).await;

    let error = store
        .commit_action_batch("probe", one_row_batch("batch-m2"))
        .await
        .expect_err("a different embedding space refuses the action batch");
    assert!(
        format!("{error:?}").contains("persisted embedding marker"),
        "the batched refusal names the persisted marker: {error:?}"
    );
    assert_eq!(
        row_count(&store).await,
        before,
        "a refused batched write lands zero rows"
    );
    assert!(
        store
            .get("probe", "batch-m2")
            .await
            .expect("read the refused row")
            .is_none(),
        "no row from the refused batch exists"
    );
}

#[tokio::test]
async fn absent_sidecar_legacy_store_records_no_guessed_identity() {
    let fx = fixture("legacy-absent-sidecar");
    legacy_data_bearing_store(&fx, "m1", "owner", 4).await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("lose the sidecar so the legacy store records nothing");

    let store = open(&fx, "BGESmallENV15");
    store
        .init("probe")
        .await
        .expect("verified open still succeeds");

    assert!(
        store
            .read_store_identity_marker()
            .await
            .expect("read marker")
            .is_none(),
        "no sidecar is no provenance: width and serving model are not identity"
    );
    let error = store
        .upsert("probe", "m2", vector(), payload("owner"))
        .await
        .expect_err("writing vectors into an unidentified data-bearing store is refused");
    assert!(
        format!("{error:#}").contains("no trustworthy"),
        "the refusal names the missing provenance: {error:#}"
    );
    assert_eq!(row_count(&store).await, 1, "no unidentified vector lands");
}

#[tokio::test]
async fn raw_distance_queries_check_the_persisted_marker() {
    let fx = fixture("raw-distance-marker");
    seeded_store(&fx, "m1", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("lose the sidecar so only the marker carries identity");

    let store = open(&fx, "NomicEmbedTextV15");
    store.init("probe").await.expect("open under another model");
    let query = crate::traits::RawDistanceQuery {
        scope: crate::traits::DedupCandidateScope::Domain,
        limit: 5,
    };
    let error = store
        .nearest_by_raw_distance("probe", vector(), query)
        .await
        .expect_err("a raw-distance query under another model is refused");
    assert!(
        format!("{error:#}").contains("persisted embedding marker"),
        "the raw-distance refusal names the marker: {error:#}"
    );
    let error = store
        .task_row_still_eligible("probe", "m1")
        .await
        .expect_err("the task-row re-read under another model is refused");
    assert!(
        format!("{error:#}").contains("persisted embedding marker"),
        "the re-read refusal names the marker: {error:#}"
    );
}

#[tokio::test]
async fn configured_model_change_is_refused_even_with_a_recorded_sidecar() {
    let fx = fixture("configured-change-recorded");
    seeded_store(&fx, "m1", "owner").await;

    // Unbound process, sidecar and marker agree on A; only the
    // configuration now names a different model.
    write_embedders(&fx, "NomicEmbedTextV15", 4);
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen")
        .with_embed_config_dir(&fx.config_dir);
    store.init("probe").await.expect("open is not blocked");
    let error = store
        .search("probe", vector(), 5, false, false)
        .await
        .expect_err("a configured model change cannot silently mix spaces");
    assert!(
        format!("{error:#}").contains("persisted embedding marker"),
        "the refusal names the marker/configured mismatch: {error:#}"
    );
}

#[tokio::test]
async fn zero_vector_pointers_do_not_pin_an_embedding_model() {
    let fx = fixture("placeholder-no-identity");
    {
        let store = open(&fx, "BGESmallENV15");
        store.init("probe").await.expect("init");
        crate::traits::OntologyStore::put_scoped_memory(
            &store,
            "probe",
            "pointer-1",
            &payload("owner"),
        )
        .await
        .expect("metadata-only pointer lands");
        assert!(
            store
                .read_store_identity_marker()
                .await
                .expect("read marker")
                .is_none(),
            "a zero vector records no producer"
        );
        assert_eq!(row_count(&store).await, 1);
    }
    // With the stale pristine sidecar gone, a real vector under a new
    // model may establish the store's identity: the pointer was not
    // treated as embedder output.
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db))
        .expect("remove pristine sidecar");
    write_embedders(&fx, "NomicEmbedTextV15", 4);
    let store = open(&fx, "NomicEmbedTextV15");
    store.init("probe").await.expect("reopen under new model");
    store
        .upsert("probe", "real-1", vector(), payload("owner"))
        .await
        .expect("the first real vector records this model");
    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker")
        .expect("real vector pins the model");
    assert_eq!(marker.model, "NomicEmbedTextV15");
}

#[tokio::test]
async fn a_lost_sidecar_and_wrong_model_does_not_synthesize_a_false_identity() {
    let fx = fixture("lost-sidecar-wrong-model");
    seeded_store(&fx, "m1", "owner").await;
    std::fs::remove_file(crate::model_choice::store_state_path(&fx.db)).expect("lose the sidecar");

    // Open as model B: configured and serving both B, so every gate that
    // only compares serving to configuration is satisfied and the #77
    // migration would happily stamp a `has_data: true` sidecar for B.
    write_embedders(&fx, "NomicEmbedTextV15", 4);
    {
        let wrong = open(&fx, "NomicEmbedTextV15");
        wrong
            .init("probe")
            .await
            .expect("a marker mismatch never blocks the open");
        assert!(
            !crate::model_choice::store_state_path(&fx.db).exists(),
            "the wrong model must not synthesize a false data-bearing sidecar"
        );
        let marker = wrong
            .read_store_identity_marker()
            .await
            .expect("read marker")
            .expect("the real marker survives");
        assert_eq!(
            marker.model, "BGESmallENV15",
            "the DB marker keeps naming the model that produced the vectors"
        );
    }

    // Reopening with the real model A still identifies the store: the
    // sidecar is synthesized from the preserved marker, not from B.
    write_embedders(&fx, "BGESmallENV15", 4);
    let store = open(&fx, "BGESmallENV15");
    store
        .init("probe")
        .await
        .expect("the real model reopens the store");
    let sidecar = crate::model_choice::read_store_state(&fx.db);
    assert!(
        matches!(sidecar, crate::model_choice::StoreStateRead::Recorded(_)),
        "the real model's open records the store's data-bearing identity"
    );
    store
        .search("probe", vector(), 5, false, false)
        .await
        .expect("the real model searches the store it produced");
}

#[tokio::test]
async fn an_unverified_recovery_open_skips_adoption() {
    let fx = fixture("recovery-skips-adoption");
    write_embedders(&fx, "BGESmallENV15", 8);

    // A data-bearing legacy store: an 8-wide row, a sidecar recording its
    // identity, and no in-store marker — exactly the store a verified
    // open would adopt from the sidecar.
    legacy_data_bearing_store(&fx, "legacy-1", "owner", 8).await;
    assert!(
        crate::model_choice::store_state_path(&fx.db).exists(),
        "precondition: the sidecar records the data-bearing identity"
    );

    let _wal_env_serial = super::tests::WAL_ENV_LOCK.lock().await;
    super::tests::plant_corrupted_uncheckpointed_wal(&fx.db, 6, false);
    let previous_wal = super::tests::allow_unverified_wal_recovery();
    {
        let recovered = open_with_dims(&fx, "BGESmallENV15", 8);
        recovered
            .init("probe")
            .await
            .expect("the recovery open succeeds");
        assert_eq!(
            recovered.open_provenance(),
            OpenProvenance::UnverifiedWalReplay,
            "the fixture must drive an unverified recovery open"
        );
        assert!(
            recovered
                .read_store_identity_marker()
                .await
                .expect("read marker")
                .is_none(),
            "an unverified recovery open must not adopt an embedding identity"
        );
    }

    // The skip is per-open: a later verified open retries and adopts.
    let verified = open_with_dims(&fx, "BGESmallENV15", 8);
    verified
        .init("probe")
        .await
        .expect("the verified reopen succeeds");
    let marker = verified
        .read_store_identity_marker()
        .await
        .expect("read marker after the verified reopen")
        .expect("a verified open adopts the legacy identity");
    assert_eq!(marker.adopted_from_model.as_deref(), Some("BGESmallENV15"));

    drop(verified);
    super::tests::restore_wal_env(previous_wal);
}

#[tokio::test]
async fn a_failed_adoption_is_non_fatal_and_retried() {
    let fx = fixture("adoption-retry");
    legacy_data_bearing_store(&fx, "m1", "owner", 4).await;

    {
        let failing = open(&fx, "BGESmallENV15");
        failing.fail_store_identity_write_for_test();
        failing
            .init("probe")
            .await
            .expect("a failed adoption is logged, never fatal to the open");
        assert!(
            failing
                .read_store_identity_marker()
                .await
                .expect("read marker after the failed adoption")
                .is_none(),
            "the failed adoption records no marker"
        );
    }

    let store = open(&fx, "BGESmallENV15");
    store
        .init("probe")
        .await
        .expect("the next open retries the adoption");
    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker after the retry")
        .expect("the retried adoption records the marker");
    assert_eq!(marker.descriptor(), serving("BGESmallENV15"));
    assert_eq!(marker.adopted_from_model.as_deref(), Some("BGESmallENV15"));
    assert_eq!(
        store_identity_row_ids(&store).await,
        vec![STORE_IDENTITY_ID.to_string()],
        "the adoption path records exactly one marker row"
    );
}

/// #409: the `StoreIdentity` table is single-row. The writer's
/// `MERGE ... ON CREATE` is idempotent, so a second write for another
/// descriptor neither adds a second row nor rewrites the first identity.
#[tokio::test]
async fn the_store_identity_marker_writer_is_idempotent_and_single_row() {
    let fx = fixture("single-marker");
    let store = open(&fx, "BGESmallENV15");
    store.init("probe").await.expect("init");
    assert!(
        store_identity_row_ids(&store).await.is_empty(),
        "init alone records no marker"
    );

    let first = marker_for_model("BGESmallENV15");
    // Every field differs, so a write keyed on any of them would not match.
    let second = StoreIdentityMarker {
        marker_version: STORE_IDENTITY_MARKER_VERSION + 1,
        provider: "ollama".into(),
        revision: "other-revision".into(),
        dims: 8,
        normalization: "l2".into(),
        preprocessing: "other-preprocessing".into(),
        distance_metric: "dot".into(),
        recorded_at: "2026-12-25T00:00:00Z".into(),
        adopted_from_provider: Some("fastembed".into()),
        adopted_from_model: Some("BGESmallENV15".into()),
        adopted_from_dims: Some(4),
        adopted_at: Some("2026-12-25T00:00:00Z".into()),
        ..marker_for_model("NomicEmbedTextV15")
    };
    store
        .with_conn(move |conn| {
            write_store_identity_marker(conn, &first)?;
            write_store_identity_marker(conn, &second)
        })
        .await
        .expect("writing the store identity marker twice succeeds");

    assert_eq!(
        store_identity_row_ids(&store).await,
        vec![STORE_IDENTITY_ID.to_string()],
        "the StoreIdentity table holds exactly one canonical marker row"
    );
    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker")
        .expect("the canonical marker stays readable");
    assert_eq!(
        marker.model, "BGESmallENV15",
        "the second write never rewrites the first recorded identity"
    );
}

/// #409: first vector upserts that race each other, alongside a row-identity
/// audit, record exactly one marker. The audit's `concurrent_writes` flag is
/// pinned in `tests.rs`; its timing here is not deterministic.
#[tokio::test]
async fn a_concurrent_row_identity_audit_and_first_upsert_keep_one_marker() {
    let fx = fixture("concurrent-audit-upsert");
    let store = open(&fx, "BGESmallENV15");
    store.init("probe").await.expect("init");
    *store.last_row_identity_audit.lock().unwrap() = None;

    let racing = async {
        tokio::join!(
            store.audit_row_identity_at_init(),
            store.upsert("probe", "m1", vector(), payload("owner")),
            store.upsert("probe", "m2", vector(), payload("owner")),
        )
    };
    // As long as it takes: a slow machine must not refuse either upsert.
    let ((), first, second) = TURN_WAIT
        .scope(std::time::Duration::from_secs(60), racing)
        .await;
    first.expect("the first upsert lands");
    second.expect("the racing upsert lands");

    assert_eq!(
        store_identity_row_ids(&store).await,
        vec![STORE_IDENTITY_ID.to_string()],
        "a concurrent audit and first upsert record only one canonical marker"
    );
    let marker = store
        .read_store_identity_marker()
        .await
        .expect("read marker")
        .expect("the first vector records the marker");
    assert_eq!(marker.descriptor(), serving("BGESmallENV15"));
    assert!(
        store.last_row_identity_audit().is_some(),
        "the concurrent audit recorded its result"
    );
}
