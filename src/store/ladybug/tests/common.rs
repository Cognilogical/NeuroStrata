use super::*;
pub(in crate::store::ladybug::tests) use ontology_projection::{
    generation_row_count, registry_payload, rule_payload,
};
use serde_json::json;
use std::time::Duration;
pub(in crate::store::ladybug::tests) use store_migration::{
    DIMS, FaultGuard, alias_target, count_memory, insert_row, insert_row_with_location, memory_ddl,
    open, publication_fixture, query_count, rel_table_ddl, row_location, row_payload, seed,
    seed_config, seed_legacy_row, stored_int, stored_metadata, stored_namespace,
};

mod ontology_projection;
mod store_migration;

/// The canonical source key used by the relink/publish seed helpers. A real
/// ingest derives it from the directory path (`source_key_for`); the unit
/// tests pin a stable literal so the source-scoped pointer is deterministic.
pub(in crate::store::ladybug::tests) const PROBE_SOURCE: &str = "/worktrees/probe";

/// The resolution rule as every caller now reaches it: build the index
/// once, then ask it.
pub(in crate::store::ladybug::tests) fn resolve(
    declared: &str,
    known: &[String],
) -> Option<String> {
    KnownIds::new(known.iter().map(|id| id.as_str())).resolve(declared)
}

pub(crate) static RETENTION_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(in crate::store::ladybug::tests) async fn retired_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-retired-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let mut store = LadybugStore::for_testing(dir.join("db"), 4).expect("open temp database");
    store.test_cleanup_dir = Some(TestCleanupDir(dir));
    store.init("probe").await.expect("create the schema");
    store
}

pub(in crate::store::ladybug::tests) const SCAN_FORM_A: &str = "src/l'ib.rs";

pub(in crate::store::ladybug::tests) const SCAN_FORM_B: &str = "/tmp/ns-scan/src/l'ib.rs";

pub(in crate::store::ladybug::tests) fn create_form_scan_row(
    conn: &Connection,
    id: &str,
    kind: &str,
    location: &str,
    metadata: Value,
) -> Result<()> {
    conn.query(&format!(
            "CREATE (:Memory {{id: '{}', namespace: 'probe', content: '{}', memory_type: '{kind}', location: '{}', metadata: '{}'}})",
            escape_ladybug_string(id), escape_ladybug_string(id),
            escape_ladybug_string(location), escape_ladybug_string(&metadata.to_string()),
        ))?;
    Ok(())
}

pub(in crate::store::ladybug::tests) fn create_form_scan_edge(
    conn: &Connection,
    from: &str,
    to: &str,
    edge: &str,
) -> Result<()> {
    conn.query(&format!(
        "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) CREATE (a)-[:{edge}]->(b)",
        escape_ladybug_string(from),
        escape_ladybug_string(to),
    ))?;
    Ok(())
}

pub(in crate::store::ladybug::tests) async fn seed_form_scan_fixture(store: &LadybugStore) {
    store
        .with_conn(|conn| {
            for (id, kind, location, metadata) in [
                ("probe::src/l'ib.rs", "file", SCAN_FORM_A, json!({})),
                (
                    "probe::/tmp/ns-scan/src/l'ib.rs",
                    "file",
                    SCAN_FORM_B,
                    json!({}),
                ),
                ("probe::src", "directory", "src", json!({})),
                (
                    "probe::/tmp/ns-scan/src",
                    "directory",
                    "/tmp/ns-scan/src",
                    json!({}),
                ),
                ("exact-a", "rule", "", json!({})),
                ("exact-b", "rule", "", json!({})),
                ("directory-a", "rule", "", json!({})),
                ("directory-b", "rule", "", json!({})),
                ("fallback-a", "fact", "", json!({"governs": [SCAN_FORM_A]})),
                ("fallback-b", "fact", "", json!({"governs": [SCAN_FORM_B]})),
            ] {
                create_form_scan_row(conn, id, kind, location, metadata)?;
            }
            for (from, to) in [
                ("exact-a", "probe::src/l'ib.rs"),
                ("exact-b", "probe::/tmp/ns-scan/src/l'ib.rs"),
                ("directory-a", "probe::src"),
                ("directory-b", "probe::/tmp/ns-scan/src"),
            ] {
                create_form_scan_edge(conn, from, to, "GOVERNS")?;
            }
            Ok(())
        })
        .await
        .unwrap();
}

pub(in crate::store::ladybug::tests) fn retired_test_payload(
    memory_type: &str,
    user_id: &str,
    metadata: Value,
) -> MemoryPayload {
    MemoryPayload {
        content: format!("a {} row", memory_type),
        user_id: user_id.to_string(),
        memory_type: memory_type.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

pub(in crate::store::ladybug::tests) fn cap_test_limits(max_db_bytes: u64) -> StoreLimits {
    StoreLimits {
        buffer_pool_bytes: 64 * 1024 * 1024,
        max_db_bytes,
    }
}

pub(in crate::store::ladybug::tests) async fn capped_test_store(
    path: &std::path::Path,
    max_db_bytes: u64,
) -> LadybugStore {
    let limits = cap_test_limits(max_db_bytes);
    let cfg = engine_config_for(limits, current_store_bytes_at(path));
    let store =
        LadybugStore::with_system_config_and_limits(path, 4, cfg, limits).expect("open store");
    store.init("probe").await.expect("create the schema");
    store
}

/// Write one row straight into the engine under the exact `id` spelling
/// given, in `namespace`, bypassing the current write gate: the row's id
/// may carry a foreign, differently-cased, or otherwise non-canonical
/// prefix (or a legacy shape the strict gate refuses today), exactly as
/// an earlier binary or a foreign import left it behind. The payload's
/// content, user_id, memory_type, and metadata land verbatim, so a later
/// read through the public API returns the seeded row under its raw
/// spelling.
pub(in crate::store::ladybug::tests) async fn seed_foreign_prefixed_row(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
) {
    let query = format!(
        "CREATE (:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '', location: '', location_lines: '', metadata: '{}'}})",
        escape_ladybug_string(id),
        escape_ladybug_string(namespace),
        escape_ladybug_string(&payload.content),
        escape_ladybug_string(&payload.user_id),
        escape_ladybug_string(&payload.memory_type),
        escape_ladybug_string(&payload.metadata.to_string()),
    );
    store
        .with_conn(move |conn| {
            conn.query(&query)?;
            Ok(())
        })
        .await
        .expect("seed the foreign-prefixed row");
}

pub(in crate::store::ladybug::tests) async fn delete_row_raw(
    store: &LadybugStore,
    namespace: &str,
    id: &str,
) {
    let query = format!(
        "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' DELETE m",
        escape_ladybug_string(id),
        escape_ladybug_string(namespace),
    );
    store
        .with_conn(move |conn| {
            conn.query(&query)?;
            Ok(())
        })
        .await
        .expect("delete the seeded row");
}

pub(in crate::store::ladybug::tests) async fn governs_edges_from(
    store: &LadybugStore,
    id: &str,
) -> usize {
    let id = escape_ladybug_string(id);
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&format!(
                "MATCH (a:Memory {{id: '{}'}})-[:GOVERNS]->(:Memory) RETURN count(*)",
                id
            ))?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .map(|row| format!("{}", row[0]).parse().unwrap_or(0))
                .unwrap_or(0))
        })
        .await
        .expect("count GOVERNS edges")
}

/// A chain written without `valid_to` (an older daemon, a hand edit or an
/// import): A was replaced by B, B by C.
pub(in crate::store::ladybug::tests) async fn superseded_chain_store() -> LadybugStore {
    let store = retired_test_store().await;
    let file = "probe::src/a.rs";
    let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
    file_payload.location = "src/a.rs".to_string();
    store
        .upsert("probe", file, vec![0.0; 4], file_payload)
        .await
        .unwrap();
    for (id, metadata) in [
        (
            "rule-a",
            json!({ "governs": [file], "superseded_by": "rule-b" }),
        ),
        (
            "rule-b",
            json!({ "governs": [file], "superseded_by": "rule-c" }),
        ),
        ("rule-c", json!({ "governs": [file] })),
    ] {
        store
            .upsert(
                "probe",
                id,
                vec![0.1, 0.2, 0.3, 0.4],
                retired_test_payload("rule", "agent", metadata),
            )
            .await
            .unwrap();
    }
    store
}

pub(in crate::store::ladybug::tests) async fn governs_count(store: &LadybugStore) -> usize {
    store
        .with_conn(|conn| {
            let result = conn.query("MATCH (:Memory)-[:GOVERNS]->(:Memory) RETURN count(*)")?;
            let mut count = 0usize;
            for row in result {
                let row = row.row_result()?;
                count += format!("{}", row[0]).parse::<usize>().unwrap_or(0);
            }
            Ok(count)
        })
        .await
        .expect("count the edges")
}

/// Build a probe namespace with symbol contained_by file, rule governs file.
pub(in crate::store::ladybug::tests) async fn evidence_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-evidence-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    // File node (structural, zero vector)
    store
        .upsert(
            "probe",
            "probe::src/a.rs",
            vec![0.1; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();

    // Symbol contained_by file (vector close to query)
    store
        .upsert(
            "probe",
            "probe::src/a.rs::run",
            vec![1.1, 0.0, 0.0, 0.0],
            retired_test_payload(
                "code_ast",
                "auto-ingestor",
                json!({ "contained_by": ["probe::src/a.rs"] }),
            ),
        )
        .await
        .unwrap();

    // Rule governs file (vector orthogonal to query)
    store
        .upsert(
            "probe",
            "rule-1",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({ "governs": ["probe::src/a.rs"] })),
        )
        .await
        .unwrap();

    store
}

/// Test helper for search with filters
pub(in crate::store::ladybug::tests) async fn search_with_filters(
    store: &LadybugStore,
    namespace: &str,
    vector: Vec<f32>,
    limit: usize,
    include_tasks: bool,
    include_archived: bool,
) -> Vec<SearchResult> {
    // This will be the new signature after the fix
    store
        .search(namespace, vector, limit, include_tasks, include_archived)
        .await
        .unwrap()
}

/// Build a test store with task, archived, and mesh-conflicting rows
pub(in crate::store::ladybug::tests) async fn filter_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-filter-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let _zero = [0.0f32; 4];
    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    // Primary: a fact that matches the query
    store
        .upsert(
            "probe",
            "primary-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    // Task row (should be excluded by default)
    store
        .upsert(
            "probe",
            "task-row",
            query_vec.clone(),
            retired_test_payload("task", "agent", json!({})),
        )
        .await
        .unwrap();

    // Archived row (should be excluded by default)
    store
        .upsert(
            "probe",
            "archived-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "archived": true })),
        )
        .await
        .unwrap();

    // Mesh-conflicting row (should be excluded by default)
    store
        .upsert(
            "probe",
            "conflict-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "mesh": { "conflict": true } })),
        )
        .await
        .unwrap();

    // A rule that governs the primary (expansion candidate)
    store
        .upsert(
            "probe",
            "governs-rule",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({ "governs": ["primary-fact"] })),
        )
        .await
        .unwrap();

    // A task that governs something (should NOT seed expansions)
    store
        .upsert(
            "probe",
            "task-governs",
            vec![0.0, 0.0, 1.1, 0.0],
            retired_test_payload("task", "agent", json!({ "governs": ["primary-fact"] })),
        )
        .await
        .unwrap();

    store
}

/// Build a test store with a task and multiple lessons extracted from it.
pub(in crate::store::ladybug::tests) async fn episode_sibling_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-episode-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let zero = vec![0.0f32; 4];

    // Task row MUST be created FIRST so EXTRACTED_FROM edges materialize
    store
        .upsert(
            "probe",
            "task-1",
            zero.clone(),
            retired_test_payload("task", "agent", json!({})),
        )
        .await
        .unwrap();

    // Primary: a fact that matches the query
    store
        .upsert(
            "probe",
            "primary-lesson",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();

    // Sibling lesson 1: extracted from same task
    store
        .upsert(
            "probe",
            "sibling-lesson-1",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();

    // Sibling lesson 2: extracted from same task
    store
        .upsert(
            "probe",
            "sibling-lesson-2",
            vec![0.0, 0.0, 1.1, 0.0],
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();

    // Another task with many lessons (for family independence test)
    store
        .upsert(
            "probe",
            "task-many",
            zero.clone(),
            retired_test_payload("task", "agent", json!({})),
        )
        .await
        .unwrap();
    for i in 0..5 {
        store
            .upsert(
                "probe",
                &format!("many-lesson-{}", i),
                vec![0.1 * (i + 1) as f32, 0.1, 0.1, 0.1],
                retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-many"] })),
            )
            .await
            .unwrap();
    }

    // One-hop neighbor for family independence test
    store
        .upsert(
            "probe",
            "one-hop-neighbor",
            vec![0.9, 0.1, 0.1, 0.1],
            retired_test_payload("fact", "agent", json!({ "related_to": ["primary-lesson"] })),
        )
        .await
        .unwrap();

    store
}

pub(in crate::store::ladybug::tests) struct StoreStateFixture {
    pub(in crate::store::ladybug::tests) root: std::path::PathBuf,
    pub(in crate::store::ladybug::tests) db: std::path::PathBuf,
    pub(in crate::store::ladybug::tests) config_dir: std::path::PathBuf,
}

pub(in crate::store::ladybug::tests) fn write_embedders_config(
    config_dir: &std::path::Path,
    model: &str,
) {
    std::fs::write(
        config_dir.join("embedders.json"),
        format!("[{{\"model_name\":\"{model}\",\"dimensions\":4}}]"),
    )
    .expect("write fixture embedders.json");
}

/// A temp root holding one store db plus a config dir whose
/// embedders.json names `model` — the configured model the store
/// resolves through the `embed::configured_model_in` seam.
pub(in crate::store::ladybug::tests) fn store_state_fixture(
    tag: &str,
    model: &str,
) -> StoreStateFixture {
    let root = std::env::temp_dir().join(format!("ns-storestate-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("create fixture root");
    let config_dir = root.join("config");
    std::fs::create_dir_all(&config_dir).expect("create fixture config dir");
    write_embedders_config(&config_dir, model);
    StoreStateFixture {
        db: root.join("ladybug.db"),
        root,
        config_dir,
    }
}

pub(in crate::store::ladybug::tests) fn read_sidecar(db: &std::path::Path) -> serde_json::Value {
    let content =
        std::fs::read_to_string(crate::model_choice::store_state_path(db)).expect("sidecar exists");
    serde_json::from_str(&content).expect("sidecar parses")
}

/// NEUROSTRATA_MODEL would override the file's first entry; the
/// file-based tests pin it out of the way and restore it after.
pub(crate) fn without_model_env() -> Option<String> {
    let previous = std::env::var("NEUROSTRATA_MODEL").ok();
    unsafe { std::env::remove_var("NEUROSTRATA_MODEL") };
    previous
}

pub(crate) fn restore_model_env(previous: Option<String>) {
    match previous {
        Some(value) => unsafe { std::env::set_var("NEUROSTRATA_MODEL", value) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_MODEL") },
    }
}

pub(in crate::store::ladybug::tests) fn store_state_payload() -> MemoryPayload {
    retired_test_payload("fact", "owner", json!({}))
}

/// The serving descriptor of a process that built its embedder for
/// `model` at the fixture width: the shape
/// `FastEmbedder::embedding_descriptor` produces for the model the
/// fixture's `embedders.json` selects, which is also the shape
/// `configured_embedding_descriptor` synthesizes for the same model.
pub(in crate::store::ladybug::tests) fn serving_descriptor_for(
    model: &str,
) -> crate::traits::EmbeddingDescriptor {
    serving_descriptor_dims(model, 4)
}

/// [`serving_descriptor_for`] at an explicit width.
pub(in crate::store::ladybug::tests) fn serving_descriptor_dims(
    model: &str,
    dims: usize,
) -> crate::traits::EmbeddingDescriptor {
    crate::traits::EmbeddingDescriptor {
        provider: "fastembed".into(),
        model: model.into(),
        revision: "onnx".into(),
        dims,
        normalization: "unknown".into(),
        preprocessing: "unknown".into(),
        distance_metric: "cosine".into(),
    }
}

/// Leave `rows` Memory writes in an uncheckpointed WAL beside
/// `db`, then corrupt the WAL in place. The writes are made
/// through a raw engine handle closed with
/// `force_checkpoint_on_close=false`: a default close would
/// checkpoint the WAL into the main file, and the rows must exist
/// *only* in the WAL.
/// With `delete_rows`, each row is deleted again inside the same
/// WAL, so the table the WAL describes is genuinely empty.
/// Corrupting every WAL byte makes the verified replay fail with
/// a checksum error while the unverified replay still opens —
/// presenting an empty table (the recovery shape of upstream
/// issue #69, measured recovering 0 of 6 WAL-only records).
pub(crate) fn plant_corrupted_uncheckpointed_wal(
    db: &std::path::Path,
    rows: usize,
    delete_rows: bool,
) {
    let mut wal_os = db.to_path_buf().into_os_string();
    wal_os.push(".wal");
    let wal = std::path::PathBuf::from(wal_os);

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");

    // Commit a valid prefix transaction that inserts and deletes a sentinel
    // row so `WALReplayer::dryReplay` advances `offsetDeserialized > 0`
    // (avoiding a zero-record replay refusal under #189) while still leaving
    // 0 rows in `Memory` when the corrupted tail is truncated.
    conn.query(
            "CREATE (m:Memory {id: 'wal-prefix-sentinel', namespace: 'probe', content: 'sentinel', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})",
        )
        .expect("seed prefix sentinel");
    conn.query("MATCH (m:Memory) WHERE m.id = 'wal-prefix-sentinel' DELETE m")
        .expect("delete prefix sentinel");

    let mut valid_len = std::fs::metadata(&wal)
        .expect("WAL flushed after prefix sentinel")
        .len() as usize;
    assert!(
        valid_len > 25,
        "prefix transaction must advance WAL beyond 25-byte header"
    );

    for i in 0..rows {
        conn.query(&format!(
                "CREATE (m:Memory {{id: 'wal-only-{i}', namespace: 'probe', content: 'wal row {i}', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]}})"
            ))
            .expect("seed a WAL-only row");
        if delete_rows {
            conn.query(&format!(
                "MATCH (m:Memory) WHERE m.id = 'wal-only-{i}' DELETE m"
            ))
            .expect("delete the seeded row inside the same WAL");
        }
    }
    if delete_rows {
        valid_len = std::fs::metadata(&wal)
            .expect("WAL flushed after delete_rows")
            .len() as usize;
        conn.query(
                "CREATE (m:Memory {id: 'wal-tail-corrupt', namespace: 'probe', content: 'corrupt tail', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})",
            )
            .expect("seed tail record to corrupt");
    }

    // Close normally but skip the checkpoint the destructor would
    // otherwise run, so the rows stay only in the WAL and the engine's
    // file lock is released (a leaked handle keeps it on Windows).
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off the checkpoint on close");
    drop(conn);
    drop(raw);

    let mut wal_bytes = std::fs::read(&wal).expect("read uncheckpointed WAL");
    assert!(
        wal_bytes.len() > valid_len,
        "tail writes must extend WAL beyond valid prefix ({} <= {})",
        wal_bytes.len(),
        valid_len
    );
    wal_bytes[valid_len..].fill(0xFF);
    std::fs::write(&wal, &wal_bytes).expect("corrupt the WAL tail in place");
}

/// Seed `rows` committed `wal-only-{i}` rows in the valid prefix of `<db>.wal`,
/// followed by one extra tail transaction whose bytes are corrupted in place.
/// Verified replay (`throw_on_wal_replay_failure(true)`) fails on the corrupted
/// tail, while lenient replay (`unverified_replay_config_for`) recovers all
/// `rows` committed rows and truncates only the corrupted tail (#189, #192).
pub(in crate::store::ladybug::tests) fn plant_recoverable_wal_with_corrupted_tail(
    db: &std::path::Path,
    rows: usize,
) {
    let mut wal_os = db.to_path_buf().into_os_string();
    wal_os.push(".wal");
    let wal = std::path::PathBuf::from(wal_os);

    let cfg = SystemConfig::default()
        .max_db_size(512 * 1024 * 1024)
        .buffer_pool_size(64 * 1024 * 1024)
        .throw_on_wal_replay_failure(true);
    let raw = Database::new(db, cfg).expect("raw open to seed the WAL");
    let conn = Connection::new(&raw).expect("raw connection");
    for i in 0..rows {
        conn.query(&format!(
                "CREATE (m:Memory {{id: 'wal-only-{i}', namespace: 'probe', content: 'wal row {i}', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]}})"
            ))
            .expect("seed a committed WAL-only row");
    }
    let valid_len = std::fs::metadata(&wal)
        .expect("WAL flushed after committed rows")
        .len() as usize;
    assert!(valid_len > 25, "committed rows must be flushed to WAL");

    conn.query(
            "CREATE (m:Memory {id: 'wal-tail-corrupt', namespace: 'probe', content: 'corrupt tail', user_id: '', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}', embedding: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]})",
        )
        .expect("seed tail record to corrupt");
    conn.query("CALL force_checkpoint_on_close=false")
        .expect("turn off checkpoint on close");
    drop(conn);
    drop(raw);

    let mut wal_bytes = std::fs::read(&wal).expect("read uncheckpointed WAL");
    assert!(wal_bytes.len() > valid_len, "tail record must extend WAL");
    wal_bytes[valid_len..].fill(0xFF);
    std::fs::write(&wal, &wal_bytes).expect("corrupt the WAL tail in place");
}

/// Opt this process into the unverified-WAL recovery fallback
/// (the operator opt-in the WAL-discard/unverified arms require),
/// returning the previous values for restoration.
/// Serializes the env-mutating sections of the three WAL
/// recovery tests: they all set NEUROSTRATA_STRICT_WAL=0 and
/// restore it afterwards, and a restore racing another test's
/// read makes the strict verifier fire on a variable the test
/// just set. tokio's mutex so the guard may be held across the
/// engine calls inside the guarded section.
pub(crate) static WAL_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serializes tests that set `NEUROSTRATA_MAX_DB_BYTES`: the variable
/// is process-wide and every store open resolves limits from it, so an
/// unguarded temporary cap leaks into concurrent store tests. Same
/// pattern as [`WAL_ENV_LOCK`]; tokio's mutex so the guard may be held
/// across engine calls.
pub(in crate::store::ladybug::tests) static CAP_ENV_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

pub(crate) fn allow_unverified_wal_recovery() -> (Option<String>, Option<String>) {
    let previous = (
        std::env::var("NEUROSTRATA_STRICT_WAL").ok(),
        std::env::var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL").ok(),
    );
    unsafe { std::env::remove_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL") };
    unsafe { std::env::set_var("NEUROSTRATA_STRICT_WAL", "0") };
    previous
}

pub(crate) fn restore_wal_env(previous: (Option<String>, Option<String>)) {
    match previous.0 {
        Some(value) => unsafe { std::env::set_var("NEUROSTRATA_STRICT_WAL", value) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_STRICT_WAL") },
    }
    match previous.1 {
        Some(value) => unsafe { std::env::set_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL", value) },
        None => unsafe { std::env::remove_var("NEUROSTRATA_ALLOW_UNVERIFIED_WAL") },
    }
}

pub(in crate::store::ladybug::tests) fn generation_payload(
    content: &str,
    source: &str,
    extra: Value,
) -> MemoryPayload {
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        "source_identity".to_string(),
        json!({"worktree_id": source}),
    );
    if let Value::Object(fields) = extra {
        for (key, value) in fields {
            metadata.insert(key, value);
        }
    }
    MemoryPayload {
        content: content.to_string(),
        user_id: "ingest-owner".to_string(),
        memory_type: "memory".to_string(),
        agent_name: None,
        location: "/src/a.rs".to_string(),
        location_lines: String::new(),
        metadata: Value::Object(metadata),
    }
}

/// Stage `rows` (path, content) as one generation and publish it. Returns
/// the generation the store allocated.
pub(in crate::store::ladybug::tests) async fn publish_fixture_generation(
    store: &LadybugStore,
    namespace: &str,
    source: &str,
    rows: &[(&str, &str)],
) -> u64 {
    let generation = store.begin_generation(namespace, source).await.unwrap();
    for (path, content) in rows {
        let id = crate::parser::ingest::generation_scoped_id(namespace, generation, path);
        store
            .upsert(
                namespace,
                &id,
                vec![0.0; 4],
                generation_payload(content, source, json!({})),
            )
            .await
            .unwrap();
    }
    store
        .publish_generation(namespace, source, generation)
        .await
        .unwrap();
    generation
}

pub(in crate::store::ladybug::tests) fn result_ids(results: &[SearchResult]) -> Vec<String> {
    results.iter().map(|result| result.id.clone()).collect()
}

pub(in crate::store::ladybug::tests) async fn fresh_store() -> (tempfile::TempDir, LadybugStore) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
    (dir, store)
}

pub(in crate::store::ladybug::tests) fn search_row(
    memory_type: &str,
    content: &str,
    metadata: Value,
) -> MemoryPayload {
    let mut payload = retired_test_payload(memory_type, "owner", metadata);
    payload.content = content.to_string();
    payload
}

/// A store that may be searched: its first embedded write, here in
/// another namespace, records which model its vectors belong to.
pub(in crate::store::ladybug::tests) async fn searchable_store() -> (tempfile::TempDir, LadybugStore)
{
    let (dir, store) = fresh_store().await;
    store.init("probe").await.unwrap();
    let row = search_row("fact", "elsewhere", json!({}));
    store
        .upsert("elsewhere", "marker", vec![1.0, 0.0, 0.0, 0.0], row)
        .await
        .unwrap();
    (dir, store)
}

/// `seed` matches the query vector and `linked` hangs off it.
pub(in crate::store::ladybug::tests) async fn store_with_a_linked_row()
-> (tempfile::TempDir, LadybugStore) {
    let (dir, store) = fresh_store().await;
    store.init("probe").await.unwrap();
    for (id, vector, metadata) in [
        ("linked", vec![-1.0, 0.0, 0.0, 0.0], json!({})),
        ("other", vec![0.0, 1.0, 0.0, 0.0], json!({})),
        (
            "seed",
            vec![1.0, 0.0, 0.0, 0.0],
            json!({"related_to": ["linked"]}),
        ),
    ] {
        store
            .upsert("probe", id, vector, search_row("rule", id, metadata))
            .await
            .unwrap();
    }
    (dir, store)
}

/// Runs a search with a write queued directly behind its first turn.
/// The turn is handed out in arrival order, so a search that gives it
/// up before expanding must let this write in first. The search waits as
/// long as that takes, unless the test set its own `TURN_WAIT`.
pub(in crate::store::ladybug::tests) async fn search_with_a_write_behind_it(
    store: &LadybugStore,
    limit: usize,
    write: impl Fn(&Connection) -> Result<()> + Clone + Send + 'static,
) -> (Result<DomainSearchOutcome>, Vec<&'static str>) {
    request_with_a_write_behind_it(store, probe_search(limit), write).await
}

pub(in crate::store::ladybug::tests) fn probe_search(limit: usize) -> SearchInnerRequest<'static> {
    SearchInnerRequest {
        principal: "admin",
        namespace: "probe",
        vector: vec![1.0, 0.0, 0.0, 0.0],
        limit,
        include_tasks: false,
        include_archived: false,
        include_code_ast: true,
        domain_keys: HashSet::new(),
        query_text: None,
        exact: true,
        search_mode: crate::traits::SearchMode::Default,
        shown: None,
        keeps: None,
        asked_domain_keys: None,
    }
}

pub(in crate::store::ladybug::tests) async fn request_with_a_write_behind_it(
    store: &LadybugStore,
    request: SearchInnerRequest<'_>,
    write: impl Fn(&Connection) -> Result<()> + Clone + Send + 'static,
) -> (Result<DomainSearchOutcome>, Vec<&'static str>) {
    let patient = Duration::from_secs(60);
    let wait = TURN_WAIT.try_with(|wait| *wait).unwrap_or(patient);
    let (reached, go_on) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let search = SEARCH_PAUSE.scope(
        (reached.clone(), go_on.clone()),
        TURN_WAIT.scope(wait, search_inner(store, request)),
    );
    let finished = std::sync::Mutex::new(Vec::new());
    let (found, ()) = tokio::join!(
        async {
            let found = search.await;
            finished.lock().unwrap().push("search");
            found
        },
        async {
            tokio::time::timeout(patient, reached.notified())
                .await
                .expect("the search never came to its first turn");
            let held = store.hold_turn_for_tests().await;
            go_on.notify_one();
            // The search queues for its first turn, then the write.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let write = store.write_with_deadline("writing between", write);
            tokio::join!(
                async {
                    TURN_WAIT.scope(patient, write).await.unwrap();
                    finished.lock().unwrap().push("write");
                },
                async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    drop(held);
                }
            );
        }
    );
    (found, finished.into_inner().unwrap())
}

pub(in crate::store::ladybug::tests) fn found_ids(found: &[SearchResult]) -> Vec<&str> {
    found.iter().map(|r| r.id.as_str()).collect()
}
