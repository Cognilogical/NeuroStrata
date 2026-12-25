//! File-touch and memories_for_file lookup handler tests.

use super::super::*;
use super::{payload, recording_bus, store_with_one_rule, StubEmbedder};

/// Regression for #383: a successful memories_for_file lookup must write a
/// queries[] row (the pre-commit Graph-First check reads only queries[]).
/// The post-dispatch events[] receipt keeps digests only, so it cannot
/// substitute for it. The lookup leaves the active task row unchanged.
#[cfg(test)]
#[tokio::test]
async fn memories_for_file_records_query_row_and_leaves_the_task_unchanged() {
    let (store, _rule_id) = store_with_one_rule("probe").await;
    let vector = StubEmbedder.embed("task").await.unwrap();
    let mut task_payload = payload("task");
    task_payload.memory_type = "task".to_string();
    task_payload.metadata = serde_json::json!({
        "task": { "status": "in_progress", "title": "active" }
    });
    store
        .upsert("probe", "task-active", vector, task_payload)
        .await
        .expect("seed active task");
    let before = store
        .get("probe", "task-active")
        .await
        .unwrap()
        .unwrap()
        .1
        .metadata;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
    let ledger = root.join(".NeuroStrata/session_queries.json");

    let arguments = serde_json::json!({
        "namespace": "probe",
        "path": "src/lib.rs",
        "project_root": root.to_string_lossy(),
        "session_id": "sess-direct",
    });
    let text = handle_memories_for_file(arguments, store.clone()).await;
    let parsed: Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(parsed["unsupported"], serde_json::json!(false), "{text}");

    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger).expect("session ledger written"))
            .expect("valid ledger JSON");
    let rows = doc["queries"].as_array().expect("queries[] exists");
    let row = rows
        .iter()
        .find(|q| q["tool"] == "neurostrata_memories_for_file")
        .unwrap_or_else(|| panic!("memories_for_file query row missing: {doc}"));
    assert_eq!(row["query"], serde_json::json!("src/lib.rs"));
    assert_eq!(row["governed_prefixes"], serde_json::json!(["src/lib.rs"]));
    assert_eq!(
        row["session_id"],
        serde_json::json!("sess-direct"),
        "the lookup's session names its ledger row: {doc}"
    );

    let (_, task) = store
        .get("probe", "task-active")
        .await
        .unwrap()
        .expect("active task still present");
    assert_eq!(
        task.metadata, before,
        "a file lookup leaves the task row unchanged"
    );
}

/// A file touch records each looked-up file in the session ledger, one row
/// per file, as memories_for_file does, and adds nothing to the task's
/// lookup count; a control call with no files records nothing.
#[cfg(test)]
#[tokio::test]
async fn file_touch_records_each_file_in_the_ledger_and_counts_nothing() {
    let (store, _rule_id) = store_with_one_rule("probe").await;
    let vector = StubEmbedder.embed("task").await.unwrap();
    let mut task_payload = payload("task");
    task_payload.memory_type = "task".to_string();
    task_payload.metadata = serde_json::json!({
        "task": { "status": "in_progress", "title": "active" }
    });
    store
        .upsert("probe", "task-active", vector, task_payload)
        .await
        .expect("seed active task");
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
    let ledger = tmp.path().join(".NeuroStrata/session_queries.json");
    let lookup_rows = || {
        std::fs::read_to_string(&ledger)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|doc| doc["queries"].as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|q| q["tool"] == "neurostrata_memories_for_file")
            .collect::<Vec<_>>()
    };
    let touched = ["src/lib.rs", "src/main.rs"];
    for files in [touched.to_vec(), vec![]] {
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "tools/call".to_string(),
            params: Some(serde_json::json!({
                "name": "neurostrata_context_plan",
                "arguments": {
                    "namespace": "probe", "trigger": "file_touch", "files": files,
                    "project_root": tmp.path().to_string_lossy(),
                }
            })),
        };
        let ingests = Arc::new(crate::ingest_jobs::IngestJobs::new());
        let (bus, _seen) = recording_bus();
        let reply = process_mcp_request(
            request,
            Arc::new(StubEmbedder),
            store.clone(),
            ingests,
            None,
            bus,
        )
        .await;
        let rows = lookup_rows();
        assert_eq!(rows.len(), touched.len(), "one row per file: {reply}");
        for file in touched {
            let n = rows.iter().filter(|q| q["query"] == file).count();
            assert_eq!(n, 1, "{file} is recorded once: {rows:?}");
        }
        let (_, task) = store.get("probe", "task-active").await.unwrap().unwrap();
        let stamps = &task.metadata["task"];
        assert!(stamps.get("graph_queries_count").is_none(), "{stamps}");
        assert!(stamps.get("graph_queried").is_none(), "{stamps}");
        assert!(stamps.get("recent_queries").is_none(), "{stamps}");
    }
}

/// The tasks `seed_lookup_claims` writes, lowest id first.
const LOOKUP_TASKS: [&str; 3] = ["task-0-bystander", "task-a-older", "task-b-newer"];

/// Seeds three due claims (`seen_at` ten minutes old) and returns that
/// stamp: `sess-caller` holds an older claim in `a` and a newer one in `b`;
/// `sess-bystander` holds the lowest id, in `a`. `b` is registered as the
/// probe namespace's project root, so a relative lookup with no
/// `project_root` writes its ledger row there, never to the checkout
/// running the tests.
#[cfg(test)]
async fn seed_lookup_claims(
    store: &Arc<dyn VectorStore>,
    a: &std::path::Path,
    b: &std::path::Path,
) -> String {
    let ago = |secs: i64| {
        (chrono::Utc::now() - chrono::Duration::seconds(secs))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let aged = ago(600);
    for (id, session, root, claimed) in [
        ("task-0-bystander", "sess-bystander", a, ago(1200)),
        ("task-a-older", "sess-caller", a, ago(1200)),
        ("task-b-newer", "sess-caller", b, ago(900)),
    ] {
        let mut task = serde_json::Map::new();
        task.insert("status".into(), serde_json::json!("in_progress"));
        task.insert("title".into(), serde_json::json!(id));
        task.insert("updated_at".into(), serde_json::json!(aged));
        let c = crate::task::claim::Claim {
            holder: crate::task::claim::Holder {
                session_id: session.to_string(),
                agent_id: None,
            },
            worktree: Some(root.to_string_lossy().into_owned()),
            branch: None,
            claimed_at: Some(claimed),
            last_claimed_at: None,
            earlier_claims: vec![],
            seen_at: Some(aged.clone()),
            ended: None,
            revived_at: None,
            end_event_ids: vec![],
            history: vec![],
            legacy: false,
            corrupt_downgraded: false,
        };
        crate::task::claim::write_claim(&mut task, &c, Some("agent"));
        let mut p = payload(id);
        p.memory_type = "task".to_string();
        p.metadata = serde_json::json!({ "task": task });
        store
            .upsert("probe", id, StubEmbedder.embed(id).await.unwrap(), p)
            .await
            .expect("seed claimed task");
    }
    let mut p = payload("Domain registry for probe");
    p.memory_type = "fact".to_string();
    p.metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    p.metadata["project_root"] = serde_json::json!(b.to_string_lossy());
    store
        .upsert(
            "probe",
            &crate::registry::registry_row_id("probe"),
            StubEmbedder
                .embed("Domain registry for probe")
                .await
                .unwrap(),
            p,
        )
        .await
        .expect("seed the registry row");
    aged
}

/// The `queries[]` rows in `root`'s session ledger.
#[cfg(test)]
fn ledger_queries_in(root: &std::path::Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(root.join(".NeuroStrata/session_queries.json")) else {
        return Vec::new();
    };
    let doc: Value = serde_json::from_str(&text).expect("valid ledger JSON");
    doc["queries"].as_array().cloned().unwrap_or_default()
}

/// A file lookup counts nothing on a task, so the claim heartbeat rests on
/// the dispatch receipt alone. The receipt renews the named session's due
/// claim in the folder the call names as `project_root`; naming none, it
/// renews the claim a call naming no folder picks and also the session's
/// claim in the stdio proxy's `cwd`, to which the `events[]` receipt is
/// attributed. The ledger row goes to `project_root`, else the registered
/// root. Every task row the receipt does not renew is left as it was.
#[cfg(test)]
#[tokio::test]
async fn file_lookup_receipt_renews_the_project_root_or_caller_folder_claims() {
    const MFF: &str = "neurostrata_memories_for_file";
    const PLAN: &str = "neurostrata_context_plan";
    type ArgsFor = fn(&[String; 3]) -> Value;
    // (tool, arguments over roots [a, b (registered), c], renewed tasks,
    // root index holding the ledger row)
    let cases: [(&str, ArgsFor, &[&str], usize); 6] = [
        (
            MFF,
            |r| serde_json::json!({ "path": "src/lib.rs", "project_root": r[0] }),
            &["task-a-older"],
            0,
        ),
        (
            PLAN,
            |r| serde_json::json!({ "files": ["src/lib.rs"], "project_root": r[0] }),
            &["task-a-older"],
            0,
        ),
        (
            PLAN,
            |r| {
                serde_json::json!({
                    "files": ["src/lib.rs"], "project_root": r[0], "stateless": true,
                })
            },
            &["task-a-older"],
            0,
        ),
        (
            MFF,
            |r| serde_json::json!({ "path": "src/lib.rs", "cwd": r[0] }),
            &["task-a-older", "task-b-newer"],
            1,
        ),
        (
            PLAN,
            |r| serde_json::json!({ "files": ["src/lib.rs"], "cwd": r[0] }),
            &["task-a-older", "task-b-newer"],
            1,
        ),
        (
            MFF,
            |r| serde_json::json!({ "path": "src/lib.rs", "project_root": r[2] }),
            &[],
            2,
        ),
    ];
    for (tool, arguments, renewed, ledger_at) in cases {
        let db = tempfile::tempdir().unwrap();
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&db.path().join("db"), 4)
                .expect("open temp database"),
        );
        store.init("probe").await.expect("create the schema");
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        for d in &dirs {
            std::fs::create_dir_all(d.path().join(".NeuroStrata")).unwrap();
        }
        let aged = seed_lookup_claims(&store, dirs[0].path(), dirs[1].path()).await;
        let mut before = Vec::new();
        for id in LOOKUP_TASKS {
            before.push(store.get("probe", id).await.unwrap().unwrap().1.metadata);
        }

        let roots = [0, 1, 2].map(|i| dirs[i].path().to_string_lossy().into_owned());
        let mut args = arguments(&roots);
        args["namespace"] = serde_json::json!("probe");
        args["session_id"] = serde_json::json!("sess-caller");
        if tool == PLAN {
            args["trigger"] = serde_json::json!("file_touch");
        }
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "tools/call".to_string(),
            params: Some(serde_json::json!({ "name": tool, "arguments": args })),
        };
        let (bus, _seen) = recording_bus();
        let reply = process_mcp_request(
            request,
            Arc::new(StubEmbedder),
            store.clone(),
            Arc::new(crate::ingest_jobs::IngestJobs::new()),
            None,
            bus,
        )
        .await;

        let aged_at = chrono::DateTime::parse_from_rfc3339(&aged).unwrap();
        for (id, was) in LOOKUP_TASKS.into_iter().zip(before) {
            let now = store.get("probe", id).await.unwrap().unwrap().1.metadata;
            if !renewed.contains(&id) {
                assert_eq!(now, was, "{tool} {args}: {id} is left as it was: {reply}");
                continue;
            }
            let seen = crate::task::claim::read_claim(&now["task"])
                .and_then(|c| c.seen_at)
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
                .unwrap_or_else(|| panic!("{tool} {args}: {id} keeps a seen_at: {reply}"));
            assert!(
                seen > aged_at && seen.timestamp() <= chrono::Utc::now().timestamp(),
                "{tool} {args}: the receipt renews {id}: {seen} vs {aged}: {reply}"
            );
            for field in ["graph_queries_count", "graph_queried", "recent_queries"] {
                assert!(now["task"].get(field).is_none(), "{tool} {args}: {now}");
            }
        }
        for (i, d) in dirs.iter().enumerate() {
            let rows: Vec<Value> = ledger_queries_in(d.path())
                .into_iter()
                .filter(|q| q["tool"] == MFF)
                .collect();
            assert_eq!(
                rows.len(),
                usize::from(i == ledger_at),
                "{tool} {args} root {i}"
            );
            for row in rows {
                assert_eq!(row["session_id"], "sess-caller", "{tool} {args}: {row}");
            }
        }
        // A call in the proxy's `cwd` attributes its receipt to the
        // session's claim there, in that folder's ledger.
        if args.get("cwd").is_some() {
            let events = |d: &tempfile::TempDir| -> Vec<Value> {
                std::fs::read_to_string(d.path().join(".NeuroStrata/session_queries.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .and_then(|doc| doc["events"].as_array().cloned())
                    .unwrap_or_default()
            };
            let here = events(&dirs[0]);
            assert_eq!(here.len(), 1, "{tool} {args}: {here:?}");
            assert_eq!(
                here[0]["task_id"], "task-a-older",
                "{tool} {args}: {here:?}"
            );
            assert_eq!(here[0]["tool"], MFF, "{tool} {args}: {here:?}");
            for d in &dirs[1..] {
                assert!(events(d).is_empty(), "{tool} {args}: {:?}", events(d));
            }
        }
    }
}

/// The file-lookup recorder lists no tasks and writes no task row, so a
/// due claim is left to the dispatch receipt: a handler-side renewal or a
/// task listing brought back would fail here. Control: a counting lookup
/// lists the tasks and counts on one, and when that listing fails it still
/// writes its ledger row.
#[cfg(test)]
#[tokio::test]
async fn file_lookup_recorder_lists_no_tasks_and_leaves_a_due_claim_to_the_receipt() {
    use crate::guard::testkit::{ListFailure, MockStore};
    let mock = Arc::new(MockStore::new());
    let store: Arc<dyn VectorStore> = mock.clone();
    let dirs = [(); 2].map(|_| tempfile::tempdir().unwrap());
    for d in &dirs {
        std::fs::create_dir_all(d.path().join(".NeuroStrata")).unwrap();
    }
    let (a, b) = (dirs[0].path(), dirs[1].path());
    seed_lookup_claims(&store, a, b).await;
    let mut before = Vec::new();
    for id in LOOKUP_TASKS {
        before.push(store.get("probe", id).await.unwrap().unwrap().1.metadata);
    }
    let lists_before = mock.list_calls();

    let root = a.to_string_lossy().into_owned();
    for tool in ["neurostrata_memories_for_file", "neurostrata_context_plan"] {
        record_graph_query_for_caller_root(
            &store,
            "probe",
            tool,
            "src/lib.rs",
            Some(&root),
            Some("sess-caller"),
        )
        .await;
    }
    assert_eq!(
        mock.list_calls(),
        lists_before,
        "the recorder lists no tasks"
    );
    for (id, was) in LOOKUP_TASKS.into_iter().zip(before) {
        let now = store.get("probe", id).await.unwrap().unwrap().1.metadata;
        assert_eq!(now, was, "{id}: the recorder leaves the task row as it was");
    }
    let rows = ledger_queries_in(a);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|q| q["session_id"] == "sess-caller"),
        "{rows:?}"
    );

    let count = || {
        mock.metadata_of("probe", "task-0-bystander").unwrap()["task"]["graph_queries_count"]
            .clone()
    };
    crate::task::record_graph_query_with_root(
        &store,
        "probe",
        "neurostrata_locate",
        "q",
        Some(&root),
    )
    .await;
    assert!(
        mock.list_calls() > lists_before,
        "a counted lookup lists the tasks"
    );
    assert_eq!(
        count(),
        serde_json::json!(1),
        "a counted lookup counts once"
    );

    mock.fail_list("probe", "task", ListFailure::Other, 1);
    let lists = mock.list_calls();
    crate::task::record_graph_query_with_root(
        &store,
        "probe",
        "neurostrata_locate",
        "src/main.rs",
        Some(&root),
    )
    .await;
    assert_eq!(mock.list_calls(), lists + 1, "the task listing was tried");
    let rows = ledger_queries_in(a);
    assert_eq!(
        rows.len(),
        4,
        "a failed listing still writes the row: {rows:?}"
    );
    assert_eq!(rows[3]["query"], "src/main.rs", "{rows:?}");
    assert_eq!(
        count(),
        serde_json::json!(1),
        "a failed listing counts nothing"
    );
}
