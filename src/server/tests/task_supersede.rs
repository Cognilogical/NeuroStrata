//! Tests of superseding a task: the task locks it holds and the replaced-task refusals.

use super::*;

/// Awaits one step of a test that holds calls at a gate. A step that waits
/// on a lock it should not need fails here instead of hanging the run.
async fn bounded<T>(step: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(60), step)
        .await
        .expect("a gated step did not finish within 60 seconds")
}

async fn task_titled(store: &Arc<dyn VectorStore>, title: &str) -> String {
    let reply = crate::task::handle_task_create(
        serde_json::json!({ "namespace": "probe", "title": title }),
        Arc::new(StubEmbedder),
        store.clone(),
    )
    .await;
    let reply: Value = serde_json::from_str(&reply).expect("create replies with json");
    reply["id"].as_str().expect("id").to_string()
}

async fn claim_as(store: Arc<dyn VectorStore>, id: String, session: &str) -> String {
    crate::task::handle_task_claim(
        serde_json::json!({ "namespace": "probe", "id": id, "session_id": session }),
        store,
    )
    .await
}

/// The session that holds the task, as its row records it.
async fn holder_of(store: &Arc<dyn VectorStore>, id: &str) -> Option<String> {
    let (_, row) = store.get("probe", id).await.unwrap().unwrap();
    crate::task::claim::legacy_view_of(row.metadata.get("task"))
        .session_id
        .map(String::from)
}

/// Embeds only once released, so a test can act while a call waits on it.
struct GateEmbedder {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Embedder for GateEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        self.started.notify_one();
        self.release.notified().await;
        StubEmbedder.embed(text).await
    }
    fn dimensions(&self) -> usize {
        StubEmbedder.dimensions()
    }
}

/// Holds the write of a supersede's replacement until released: that
/// write runs after the supersede's locked read and before the retirement.
struct GateStore {
    inner: Arc<dyn VectorStore>,
    armed: std::sync::atomic::AtomicBool,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    fail_next_get: std::sync::atomic::AtomicBool,
    /// `(legacy, canonical, misses)`: while set, the row stored at
    /// `canonical` reads as if an older binary had left it at `legacy`,
    /// and the next `misses` reads of `canonical` find nothing.
    legacy_spelling: std::sync::Mutex<Option<(String, String, usize)>>,
    /// Reads of this id fail.
    unreadable: std::sync::Mutex<Option<String>>,
}

impl GateStore {
    fn around(
        inner: Arc<dyn VectorStore>,
    ) -> (
        Arc<dyn VectorStore>,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let store: Arc<dyn VectorStore> = Arc::new(GateStore {
            inner,
            armed: std::sync::atomic::AtomicBool::new(true),
            started: started.clone(),
            release: release.clone(),
            fail_next_get: std::sync::atomic::AtomicBool::new(false),
            legacy_spelling: std::sync::Mutex::new(None),
            unreadable: std::sync::Mutex::new(None),
        });
        (store, started, release)
    }
}

impl crate::traits::AsAny for GateStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl VectorStore for GateStore {
    async fn init(&self, ns: &str) -> anyhow::Result<()> {
        self.inner.init(ns).await
    }
    async fn reconcile_declared_edges(
        &self,
        ns: &str,
        id: &str,
        rel_type: &str,
        keep: &[String],
    ) -> anyhow::Result<usize> {
        self.inner
            .reconcile_declared_edges(ns, id, rel_type, keep)
            .await
    }
    async fn reconcile_contains_parents(
        &self,
        ns: &str,
        child: &str,
        keep: &[String],
    ) -> anyhow::Result<usize> {
        self.inner.reconcile_contains_parents(ns, child, keep).await
    }
    async fn list_task_row_candidates(
        &self,
        ns: &str,
        keep_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        self.inner
            .list_task_row_candidates(ns, keep_id, limit)
            .await
    }
    async fn list_marked_registry_rows(
        &self,
        ns: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        self.inner.list_marked_registry_rows(ns, limit).await
    }
    async fn active_generation_snapshot(
        &self,
        ns: &str,
    ) -> anyhow::Result<Vec<(String, u64, u64)>> {
        self.inner.active_generation_snapshot(ns).await
    }
    async fn commit_action_batch(
        &self,
        ns: &str,
        batch: crate::rdf::action::ActionWriteSet,
    ) -> std::result::Result<(), crate::rdf::action::ActionError> {
        self.inner.commit_action_batch(ns, batch).await
    }
    async fn upsert(
        &self,
        ns: &str,
        id: &str,
        v: Vec<f32>,
        p: crate::traits::MemoryPayload,
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        if p.metadata.get("supersedes").is_some()
            && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.started.notify_one();
            self.release.notified().await;
        }
        self.inner.upsert(ns, id, v, p).await
    }
    async fn search(
        &self,
        ns: &str,
        v: Vec<f32>,
        l: usize,
        it: bool,
        ia: bool,
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        self.inner.search(ns, v, l, it, ia).await
    }
    async fn delete(&self, ns: &str, id: &str) -> anyhow::Result<()> {
        self.inner.delete(ns, id).await
    }
    async fn clear_ingested(&self, ns: &str) -> anyhow::Result<()> {
        self.inner.clear_ingested(ns).await
    }
    async fn relink_edges(&self, ns: &str, sk: &str) -> anyhow::Result<usize> {
        self.inner.relink_edges(ns, sk).await
    }
    async fn list(
        &self,
        ns: &str,
        u: Option<&str>,
        mt: Option<&str>,
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        self.inner.list(ns, u, mt).await
    }
    async fn get(
        &self,
        ns: &str,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, crate::traits::MemoryPayload)>> {
        if self
            .fail_next_get
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected read failure");
        }
        if self.unreadable.lock().unwrap().as_deref() == Some(id) {
            anyhow::bail!("injected read failure");
        }
        let mapped = {
            let mut spelling = self.legacy_spelling.lock().unwrap();
            match spelling.as_mut() {
                Some((_, canonical, misses)) if id == canonical.as_str() && *misses > 0 => {
                    *misses -= 1;
                    return Ok(None);
                }
                Some((legacy, canonical, _)) if id == legacy.as_str() => Some(canonical.clone()),
                _ => None,
            }
        };
        if let Some(canonical) = mapped {
            return self.inner.get(ns, &canonical).await;
        }
        self.inner.get(ns, id).await
    }
    async fn relocate(
        &self,
        id: &str,
        from: &str,
        to: &str,
    ) -> anyhow::Result<crate::traits::RelocateOutcome> {
        self.inner.relocate(id, from, to).await
    }
    async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
        self.inner.list_namespaces().await
    }
    async fn export_graph(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> anyhow::Result<serde_json::Value> {
        self.inner
            .export_graph(
                include_retired,
                include_archived,
                project_contexts,
                anchor_override,
            )
            .await
    }
    async fn increment_access_count(&self, ns: &str, id: &str) -> anyhow::Result<()> {
        self.inner.increment_access_count(ns, id).await
    }
    async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
        self.inner.export_database(dir).await
    }
    async fn checkpoint(&self) -> anyhow::Result<()> {
        self.inner.checkpoint().await
    }
}

/// A failed first read ends the supersede: it never goes on unlocked
/// because a second read worked.
#[tokio::test]
async fn a_failed_first_read_stops_a_task_supersede() {
    let (inner, _) = store_with_one_rule("probe").await;
    let gate = Arc::new(GateStore {
        inner,
        armed: std::sync::atomic::AtomicBool::new(false),
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail_next_get: std::sync::atomic::AtomicBool::new(false),
        legacy_spelling: std::sync::Mutex::new(None),
        unreadable: std::sync::Mutex::new(None),
    });
    let store: Arc<dyn VectorStore> = gate.clone();
    let id = task_titled(&store, "the task").await;
    gate.fail_next_get
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let reply = handle_supersede_memory(
        serde_json::json!({ "id": id, "namespace": "probe", "content": "the task, reworded" }),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    assert!(reply.starts_with("Failed to read memory"), "{reply}");
    let (_, row) = store.get("probe", &id).await.unwrap().unwrap();
    assert!(
        row.metadata.get("superseded_by").is_none(),
        "{}",
        row.metadata
    );
}

/// A task supersede copies the parent, then retires the old row in favor
/// of the new one. Parent moves in between could leave a loop once the
/// old id maps to the new, or hang the retired row under a live parent;
/// they wait for the supersede instead.
#[tokio::test]
async fn parent_moves_wait_for_a_task_supersede() {
    let (inner, _) = store_with_one_rule("probe").await;
    let (store, started, release) = GateStore::around(inner);
    let create = |title: &str, extra: Value| {
        let mut args = serde_json::json!({ "namespace": "probe", "title": title });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        crate::task::handle_task_create(args, Arc::new(StubEmbedder), store.clone())
    };
    let id_of = |reply: String| {
        let reply: Value = serde_json::from_str(&reply).expect("create replies with json");
        reply["id"].as_str().expect("id").to_string()
    };
    let a = id_of(create("the parent", serde_json::json!({})).await);
    let b = id_of(create("the subtask", serde_json::json!({ "parent_id": a })).await);

    let args =
        serde_json::json!({ "id": b, "namespace": "probe", "content": "the subtask, reworded" });
    let supersede = tokio::spawn(handle_supersede_memory(
        args,
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    ));
    bounded(started.notified()).await;

    // A move of two other tasks waits on the namespace lock alone.
    let c = id_of(create("another task", serde_json::json!({})).await);
    let d = id_of(create("another parent", serde_json::json!({})).await);
    let other = tokio::spawn(crate::task::handle_task_update(
        serde_json::json!({ "namespace": "probe", "id": c, "parent_id": d }),
        Arc::new(StubEmbedder),
        store.clone(),
    ));

    // Take B out of A, then put A under B.
    let (moves_store, a_moved, b_moved) = (store.clone(), a.clone(), b.clone());
    let moves = tokio::spawn(async move {
        let update = |id: &str, parent: &str| {
            crate::task::handle_task_update(
                serde_json::json!({ "namespace": "probe", "id": id, "parent_id": parent }),
                Arc::new(StubEmbedder),
                moves_store.clone(),
            )
        };
        let out = update(&b_moved, "").await;
        let under = update(&a_moved, &b_moved).await;
        (out, under)
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !moves.is_finished(),
        "a parent move ran during the supersede"
    );
    assert!(
        !other.is_finished(),
        "a parent move of another task ran during the supersede"
    );
    release.notify_one();
    let other = bounded(other).await.unwrap();
    assert!(!other.starts_with("ERROR"), "{other}");
    let reply = bounded(supersede).await.unwrap();
    let b_new = new_id_from(&reply);
    let (out, under) = bounded(moves).await.unwrap();

    // B was replaced while its move waited: the move is refused and
    // names the replacement, and B stays retired.
    assert_eq!(
        out,
        format!("ERROR: task {b} was replaced by {b_new}. Update {b_new} instead.")
    );
    let (_, b_row) = store.get("probe", &b).await.unwrap().unwrap();
    assert_eq!(b_row.metadata["superseded_by"], b_new.as_str());
    assert!(
        b_row.metadata.get("valid_to").is_some(),
        "{}",
        b_row.metadata
    );
    // B's replacement is under A, so A cannot go under it.
    assert!(under.starts_with("ERROR"), "{under}");

    // Follow each task's live parent: no chain comes back to its start.
    async fn live_parent(store: &Arc<dyn VectorStore>, id: &str) -> Option<String> {
        let (_, row) = store.get("probe", id).await.unwrap()?;
        let parent = row.metadata["contained_by"][0].as_str()?.to_string();
        let (_, parent_row) = store.get("probe", &parent).await.unwrap()?;
        let live = parent_row.metadata["superseded_by"].as_str();
        Some(live.map(String::from).unwrap_or(parent))
    }
    for start in [&a, &b_new] {
        let mut at = start.clone();
        for _ in 0..4 {
            let Some(parent) = live_parent(&store, &at).await else {
                break;
            };
            assert_ne!(&parent, start, "a loop through {start}");
            at = parent;
        }
    }
}

/// The replacement copies the task's claim. A claim that arrives between
/// that copy and the retirement waits, then is refused and names the
/// replacement; it must not succeed on the row that becomes history.
#[tokio::test]
async fn a_claim_during_a_task_supersede_is_sent_to_the_replacement() {
    let (inner, _) = store_with_one_rule("probe").await;
    let (store, started, release) = GateStore::around(inner);
    let id = task_titled(&store, "the task").await;
    let supersede = tokio::spawn(handle_supersede_memory(
        serde_json::json!({ "id": id, "namespace": "probe", "content": "the task, reworded" }),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    ));
    bounded(started.notified()).await;
    let claim = tokio::spawn(claim_as(store.clone(), id.clone(), "ses_b"));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!claim.is_finished(), "a claim ran during the supersede");
    release.notify_one();
    let new_id = new_id_from(&bounded(supersede).await.unwrap());
    let refusal = format!("ERROR: task {id} was replaced by {new_id}. Claim {new_id} instead.");
    assert_eq!(bounded(claim).await.unwrap(), refusal);

    // A move to in progress is refused too, with a session or without.
    let (_, before) = store.get("probe", &id).await.unwrap().unwrap();
    for caller in [
        serde_json::json!({ "session_id": "ses_b" }),
        serde_json::json!({ "assignee": "agent-v" }),
    ] {
        let mut args =
            serde_json::json!({ "namespace": "probe", "id": id, "status": "in_progress" });
        args.as_object_mut()
            .unwrap()
            .extend(caller.as_object().unwrap().clone());
        let moved =
            crate::task::handle_task_update(args, Arc::new(StubEmbedder), store.clone()).await;
        assert_eq!(moved, refusal, "{caller}");
    }
    let (_, after) = store.get("probe", &id).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);

    let reply = claim_as(store.clone(), new_id.clone(), "ses_b").await;
    let reply: Value = serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{reply}"));
    assert_eq!(reply["claimed"], true);
    assert_eq!(holder_of(&store, &new_id).await.as_deref(), Some("ses_b"));
}

/// The holder check would tell the caller to wait for the holder of a
/// task that is history; the replacement is the answer instead.
#[tokio::test]
async fn a_held_task_that_was_replaced_names_its_replacement() {
    let (store, _) = store_with_one_rule("probe").await;
    let id = task_titled(&store, "the task").await;
    let update = |args: Value| {
        let mut all = serde_json::json!({ "namespace": "probe", "id": id });
        all.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        crate::task::handle_task_update(all, Arc::new(StubEmbedder), store.clone())
    };
    claim_as(store.clone(), id.clone(), "ses_a").await;
    // A blocked row that still carries ses_a's live claim: the move to
    // blocked would release it, so the status is set on the row itself.
    let (vector, mut row) = store.get("probe", &id).await.unwrap().unwrap();
    row.metadata["task"]["status"] = serde_json::json!("blocked");
    store.upsert("probe", &id, vector, row).await.unwrap();
    assert_eq!(holder_of(&store, &id).await.as_deref(), Some("ses_a"));
    let held = update(serde_json::json!({ "status": "open", "session_id": "ses_b" })).await;
    assert!(
        held.starts_with("ERROR") && !held.contains("replaced"),
        "{held}"
    );
    let reply = handle_supersede_memory(
        serde_json::json!({ "id": id, "namespace": "probe", "content": "the task, reworded" }),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    let new_id = new_id_from(&reply);
    let (_, before) = store.get("probe", &id).await.unwrap().unwrap();
    for caller in [
        serde_json::json!({ "status": "in_progress", "session_id": "ses_b" }),
        serde_json::json!({ "status": "in_progress" }),
    ] {
        assert_eq!(
            update(caller.clone()).await,
            format!("ERROR: task {id} was replaced by {new_id}. Claim {new_id} instead."),
            "{caller}"
        );
    }
    let (_, after) = store.get("probe", &id).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}

/// The supersede closes the old row: every later write, the holder's own
/// release and notes included, is refused and names the replacement, so
/// the replacement keeps the claim and the work.
#[tokio::test]
async fn every_write_to_a_replaced_task_names_its_replacement() {
    let (store, _) = store_with_one_rule("probe").await;
    let id = task_titled(&store, "the task").await;
    let other = task_titled(&store, "another task").await;
    claim_as(store.clone(), id.clone(), "ses_a").await;
    let reply = handle_supersede_memory(
        serde_json::json!({ "id": id, "namespace": "probe", "content": "the task, reworded" }),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    let new_id = new_id_from(&reply);
    let (_, before) = store.get("probe", &id).await.unwrap().unwrap();
    let refusal = format!("ERROR: task {id} was replaced by {new_id}. Update {new_id} instead.");
    for change in [
        serde_json::json!({ "status": "open" }),
        serde_json::json!({ "status": "blocked", "note": "waiting" }),
        serde_json::json!({ "note": "a handoff" }),
        serde_json::json!({ "title": "a new title" }),
        serde_json::json!({ "priority": 0 }),
        serde_json::json!({ "assignee": "someone" }),
        serde_json::json!({ "add_labels": ["x"] }),
        serde_json::json!({ "blocked_by": [other] }),
        serde_json::json!({ "parent_id": other }),
        serde_json::json!({ "parent_id": "" }),
    ] {
        for session in [Some("ses_a"), Some("ses_b"), None] {
            let mut args = serde_json::json!({ "namespace": "probe", "id": id });
            args.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            if let Some(s) = session {
                args["session_id"] = serde_json::json!(s);
            }
            let updated =
                crate::task::handle_task_update(args, Arc::new(StubEmbedder), store.clone()).await;
            assert_eq!(updated, refusal, "{change} as {session:?}");
        }
    }
    let completed = crate::task::handle_task_complete(
        serde_json::json!({
            "namespace": "probe",
            "id": id,
            "session_id": "ses_a",
            "memory": { "content": "the lesson of this work" }
        }),
        Arc::new(StubEmbedder),
        store.clone(),
        None,
        quiet_bus(),
    )
    .await;
    assert_eq!(
        completed,
        Err(format!(
            "ERROR: task {id} was replaced by {new_id}. Complete {new_id} instead."
        ))
    );
    let (_, after) = store.get("probe", &id).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
    let (_, replacement) = store.get("probe", &new_id).await.unwrap().unwrap();
    assert_eq!(replacement.metadata["task"]["status"], "in_progress");
    assert_eq!(holder_of(&store, &new_id).await.as_deref(), Some("ses_a"));
}

/// The supersede locks the row its first read found. If the id resolves to
/// a different row after the embed (a row an older binary left under
/// another spelling, then the canonical row), it stops: that row's claims
/// are not held.
#[tokio::test]
async fn a_task_supersede_stops_when_its_id_resolves_to_another_row() {
    let (inner, _) = store_with_one_rule("probe").await;
    let gate = Arc::new(GateStore {
        inner,
        armed: std::sync::atomic::AtomicBool::new(false),
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail_next_get: std::sync::atomic::AtomicBool::new(false),
        legacy_spelling: std::sync::Mutex::new(None),
        unreadable: std::sync::Mutex::new(None),
    });
    let store: Arc<dyn VectorStore> = gate.clone();
    let seed = task_titled(&store, "the task").await;
    let (vector, row) = store.get("probe", &seed).await.unwrap().unwrap();
    let canonical = "probe::t".to_string();
    let legacy = "PROBE::t".to_string();
    store
        .upsert("probe", &canonical, vector, row)
        .await
        .unwrap();
    let (_, before) = store.get("probe", &canonical).await.unwrap().unwrap();
    *gate.legacy_spelling.lock().unwrap() = Some((legacy.clone(), canonical.clone(), usize::MAX));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let supersede = tokio::spawn(handle_supersede_memory(
        serde_json::json!({ "id": legacy, "namespace": "probe", "content": "the task, reworded" }),
        Arc::new(GateEmbedder {
            started: started.clone(),
            release: release.clone(),
        }),
        store.clone(),
        quiet_bus(),
    ));
    bounded(started.notified()).await;
    // The canonical row is readable now, under its own lock.
    *gate.legacy_spelling.lock().unwrap() = None;
    release.notify_one();
    let reply = bounded(supersede).await.unwrap();
    assert_eq!(
        reply,
        format!(
            "Memory {legacy} changed while it was read; nothing was changed. Retry the supersede."
        )
    );
    let (_, after) = store.get("probe", &canonical).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}

/// The supersede reads the task again after its embed, so a claim made
/// meanwhile is on the replacement.
#[tokio::test]
async fn a_claim_made_during_the_embed_is_on_the_replacement() {
    let (store, _) = store_with_one_rule("probe").await;
    let id = task_titled(&store, "the task").await;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let supersede = tokio::spawn(handle_supersede_memory(
        serde_json::json!({ "id": id, "namespace": "probe", "content": "the task, reworded" }),
        Arc::new(GateEmbedder {
            started: started.clone(),
            release: release.clone(),
        }),
        store.clone(),
        quiet_bus(),
    ));
    bounded(started.notified()).await;
    let reply = bounded(claim_as(store.clone(), id.clone(), "ses_b")).await;
    let reply: Value = serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{reply}"));
    assert_eq!(reply["claimed"], true);
    release.notify_one();
    let new_id = new_id_from(&bounded(supersede).await.unwrap());
    assert_eq!(holder_of(&store, &new_id).await.as_deref(), Some("ses_b"));
}

/// The embed runs before the locks, so the row can be replaced meanwhile;
/// the locked read then finds it retired and refuses it as history
/// instead of giving it a second successor.
#[tokio::test]
async fn a_task_replaced_during_the_embed_is_not_superseded_again() {
    let (store, _) = store_with_one_rule("probe").await;
    let id = task_titled(&store, "the task").await;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(GateEmbedder {
        started: started.clone(),
        release: release.clone(),
    });
    let args = |text: &str| serde_json::json!({ "id": id, "namespace": "probe", "content": text });
    let slow = tokio::spawn(handle_supersede_memory(
        args("the slow wording"),
        gate,
        store.clone(),
        quiet_bus(),
    ));
    bounded(started.notified()).await;
    let first = bounded(handle_supersede_memory(
        args("the first wording"),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    ))
    .await;
    let first_id = new_id_from(&first);
    release.notify_one();
    let refused = bounded(slow).await.unwrap();
    assert!(refused.contains("was already superseded"), "{refused}");
    let (_, row) = store.get("probe", &id).await.unwrap().unwrap();
    assert_eq!(row.metadata["superseded_by"], first_id.as_str());
}

/// A task supersede refuses a parent change before it embeds, so a
/// failing embedder never hides the refusal.
#[tokio::test]
async fn a_task_supersede_refuses_a_parent_change_before_embedding() {
    struct FailEmbedder;
    #[async_trait::async_trait]
    impl Embedder for FailEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            anyhow::bail!("the embedder is down")
        }
        fn dimensions(&self) -> usize {
            StubEmbedder.dimensions()
        }
    }
    let (store, _) = store_with_one_rule("probe").await;
    let id = task_titled(&store, "the task").await;
    let reply = handle_supersede_memory(
        serde_json::json!({
            "id": id,
            "namespace": "probe",
            "content": "new text",
            "contained_by": ["epic-2"],
        }),
        Arc::new(FailEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    assert!(reply.contains("cannot change a task's parent"), "{reply}");
}

/// Rows the supersede refuses are not embedded first: with the embedder
/// down, a retired task and a task the caller may not write each get
/// their own refusal, the last one in the words a missing id gets.
#[tokio::test]
async fn task_rows_the_supersede_refuses_are_not_embedded() {
    struct FailEmbedder;
    #[async_trait::async_trait]
    impl Embedder for FailEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            anyhow::bail!("the embedder is down")
        }
        fn dimensions(&self) -> usize {
            StubEmbedder.dimensions()
        }
    }
    let (store, _) = store_with_one_rule("probe").await;
    let supersede = |id: &str| {
        handle_supersede_memory(
            serde_json::json!({ "id": id, "namespace": "probe", "content": "new text" }),
            Arc::new(FailEmbedder),
            store.clone(),
            quiet_bus(),
        )
    };

    let retired = task_titled(&store, "a replaced task").await;
    let first = handle_supersede_memory(
        serde_json::json!({ "id": retired, "namespace": "probe", "content": "reworded" }),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    new_id_from(&first);
    let reply = supersede(&retired).await;
    assert!(reply.contains("was already superseded"), "{reply}");

    let mut restricted = payload("a restricted task");
    restricted.memory_type = "task".to_string();
    restricted.user_id = "owner-user".to_string();
    restricted.metadata = serde_json::json!({
        "task": { "status": "open" },
        "visible_to": ["viewer-user"]
    });
    store
        .upsert(
            "probe",
            "task-restricted",
            vec![0.0; StubEmbedder.dimensions()],
            restricted,
        )
        .await
        .unwrap();
    let reply = with_authenticated_principal("viewer-user", supersede("task-restricted")).await;
    assert_eq!(
        reply,
        "No memory with id task-restricted in namespace probe."
    );
}

/// A replaced row that still reads in progress is history, not active
/// work: guard validation does not let it pass Zero-Action Start.
#[tokio::test(flavor = "multi_thread")]
async fn guard_validate_does_not_count_a_replaced_task() {
    let (store, _) = store_with_one_rule("probe").await;
    let vector = StubEmbedder.embed("task").await.unwrap();
    let mut old = payload("task-old");
    old.memory_type = "task".to_string();
    old.metadata = serde_json::json!({
        "task": { "status": "in_progress", "assignee": "a", "session_id": "ses_A" }
    });
    store
        .upsert("probe", "task-old", vector.clone(), old.clone())
        .await
        .unwrap();
    let guard = |store: Arc<dyn VectorStore>| async move {
        handle_guard_validate(
            serde_json::json!({
                "namespace": "probe",
                "action_type": "bash",
                "payload": serde_json::json!({ "command": "rm x" }).to_string(),
                "cwd": "/wt/a",
                "session_id": "ses_A",
                "worktree": "/wt/a"
            }),
            store,
            Arc::new(StubEmbedder),
            recording_bus().0,
        )
        .await
    };
    let live = guard(store.clone()).await;
    assert!(!live.contains("Zero-Action Start: no claimed"), "{live}");

    old.metadata["valid_to"] = serde_json::json!(chrono::Utc::now().timestamp() - 60);
    old.metadata["superseded_by"] = serde_json::json!("task-new");
    store
        .upsert("probe", "task-old", vector.clone(), old)
        .await
        .unwrap();
    let replaced = guard(store.clone()).await;
    assert!(
        replaced.contains("Zero-Action Start: no claimed"),
        "{replaced}"
    );

    // With a live task of another session in the namespace, naming the
    // replaced row does not bind it as the caller's active task.
    let mut bystander = payload("task-live");
    bystander.memory_type = "task".to_string();
    bystander.metadata = serde_json::json!({
        "task": { "status": "in_progress", "assignee": "b", "session_id": "ses_B", "worktree": "/wt/b" }
    });
    store
        .upsert("probe", "task-live", vector.clone(), bystander)
        .await
        .unwrap();
    let named = |store: Arc<dyn VectorStore>| async move {
        handle_guard_validate(
            serde_json::json!({
                "namespace": "probe",
                "action_type": "bash",
                "payload": serde_json::json!({ "command": "rm x" }).to_string(),
                "cwd": "/wt/a",
                "session_id": "ses_A",
                "worktree": "/wt/a",
                "active_task_id": "task-old"
            }),
            store,
            Arc::new(StubEmbedder),
            recording_bus().0,
        )
        .await
    };
    let bound = named(store.clone()).await;
    assert_eq!(guard_bucket(&bound), "DeterministicReject", "{bound}");

    // An expired row with no replacement is not active work either.
    let mut expired = payload("task-old");
    expired.memory_type = "task".to_string();
    expired.metadata = serde_json::json!({
        "task": { "status": "in_progress", "assignee": "a", "session_id": "ses_A" },
        "valid_to": chrono::Utc::now().timestamp() - 60
    });
    store.delete("probe", "task-live").await.unwrap();
    store
        .upsert("probe", "task-old", vector, expired)
        .await
        .unwrap();
    let lapsed = guard(store.clone()).await;
    assert!(lapsed.contains("Zero-Action Start: no claimed"), "{lapsed}");
}

/// A supersede whose first read finds no task, while the second finds a live
/// one (stored meanwhile), holds no task locks for it: it refuses and
/// changes nothing.
#[tokio::test]
async fn a_task_found_only_on_the_second_read_is_not_superseded() {
    let (inner, _) = store_with_one_rule("probe").await;
    let gate = Arc::new(GateStore {
        inner,
        armed: std::sync::atomic::AtomicBool::new(false),
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail_next_get: std::sync::atomic::AtomicBool::new(false),
        legacy_spelling: std::sync::Mutex::new(None),
        unreadable: std::sync::Mutex::new(None),
    });
    let store: Arc<dyn VectorStore> = gate.clone();
    let id = task_titled(&store, "the task").await;
    let canonical =
        crate::domain::canonicalize_id_for_namespace(&id, "probe").unwrap_or(id.clone());
    *gate.legacy_spelling.lock().unwrap() =
        Some(("unused-spelling".to_string(), canonical.clone(), 1));
    let reply = handle_supersede_memory(
        serde_json::json!({ "id": id, "namespace": "probe", "content": "the task, reworded" }),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    assert!(reply.contains("changed while it was read"), "{reply}");
    let (_, row) = store.get("probe", &id).await.unwrap().unwrap();
    assert!(
        row.metadata.get("superseded_by").is_none(),
        "{}",
        row.metadata
    );
}

/// An explicit null parent on a task supersede keeps the task's parent: only
/// task_update changes it.
#[tokio::test]
async fn a_null_parent_on_a_task_supersede_keeps_the_parent() {
    let (store, _) = store_with_one_rule("probe").await;
    let id = task_titled(&store, "the child").await;
    let (vector, mut row) = store.get("probe", &id).await.unwrap().unwrap();
    row.metadata["contained_by"] = serde_json::json!(["epic-1"]);
    store.upsert("probe", &id, vector, row).await.unwrap();
    let reply = handle_supersede_memory(
        serde_json::json!({
            "id": id, "namespace": "probe", "content": "the child, reworded", "contained_by": null
        }),
        Arc::new(StubEmbedder),
        store.clone(),
        quiet_bus(),
    )
    .await;
    let (_, old) = store.get("probe", &id).await.unwrap().unwrap();
    let new_id = old.metadata["superseded_by"]
        .as_str()
        .unwrap_or_else(|| panic!("superseded: {reply}"))
        .to_string();
    let (_, new) = store.get("probe", &new_id).await.unwrap().unwrap();
    assert_eq!(
        new.metadata["contained_by"],
        serde_json::json!(["epic-1"]),
        "{reply}"
    );
}

/// A snapshot names and renews the replacement of a session's task, never
/// the replaced row, even when the retired row reads newer: the snapshot
/// drops retired rows before it picks the active task.
#[tokio::test]
async fn a_snapshot_renews_the_replacement_not_the_replaced_row() {
    use super::context_plan_tests::{handoff_root, handoff_snapshot_store};
    let (_tmp, root) = handoff_root();
    let note = "handoff (compact, 2026-12-08T10:00:00Z): status in_progress.";
    let store = handoff_snapshot_store(&root, &[("task-a", "ses-a", false, note)]).await;
    let old_seen = (chrono::Utc::now()
        - chrono::Duration::seconds(crate::task::claim::SEEN_AT_REFRESH_SECS + 60))
    .format("%Y-%m-%dT%H:%M:%SZ")
    .to_string();
    let (vector, mut row) = store.get("probe", "task-a").await.unwrap().unwrap();
    let mut task = row.metadata["task"].as_object().unwrap().clone();
    let mut c = crate::task::claim::read_claim(&row.metadata["task"]).unwrap();
    c.seen_at = Some(old_seen.clone());
    crate::task::claim::write_claim(&mut task, &c, Some("agent"));
    row.metadata["task"] = serde_json::Value::Object(task);
    let new_id = "0a1b2c3d-0000-4000-8000-000000000001";
    store
        .upsert("probe", new_id, vector.clone(), row.clone())
        .await
        .unwrap();
    row.metadata["valid_to"] = serde_json::json!(chrono::Utc::now().timestamp() - 10);
    row.metadata["superseded_by"] = serde_json::json!(new_id);
    // The retired row reads newer, so only the retirement check keeps it out.
    row.metadata["task"]["updated_at"] = serde_json::json!((chrono::Utc::now()
        + chrono::Duration::seconds(60))
    .format("%Y-%m-%dT%H:%M:%SZ")
    .to_string());
    store.upsert("probe", "task-a", vector, row).await.unwrap();

    handle_get_snapshot(
        serde_json::json!({
            "namespace": "probe",
            "project_root": root.to_string_lossy(),
            "session_id": "ses-a",
        }),
        store.clone(),
    )
    .await
    .expect("snapshot");
    let seen = |id: &'static str| {
        let store = store.clone();
        async move {
            let (_, row) = store.get("probe", id).await.unwrap().unwrap();
            crate::task::claim::read_claim(&row.metadata["task"])
                .unwrap()
                .seen_at
        }
    };
    assert_ne!(
        seen(new_id).await,
        Some(old_seen.clone()),
        "the replacement is renewed"
    );
    assert_eq!(
        seen("task-a").await,
        Some(old_seen),
        "the replaced row is not"
    );
}

/// A task an older binary left under the legacy spelling `PROBE::<suffix>`,
/// with its canonical row `probe::<suffix>` hidden until the test reveals
/// it. `held` claims it for `ses_a` first.
async fn task_behind_a_legacy_spelling(
    suffix: &str,
    held: bool,
) -> (
    Arc<GateStore>,
    Arc<dyn VectorStore>,
    String,
    String,
    crate::traits::MemoryPayload,
) {
    let (inner, _) = store_with_one_rule("probe").await;
    let gate = Arc::new(GateStore {
        inner,
        armed: std::sync::atomic::AtomicBool::new(false),
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail_next_get: std::sync::atomic::AtomicBool::new(false),
        legacy_spelling: std::sync::Mutex::new(None),
        unreadable: std::sync::Mutex::new(None),
    });
    let store: Arc<dyn VectorStore> = gate.clone();
    let seed = task_titled(&store, "the task").await;
    if held {
        claim_as(store.clone(), seed.clone(), "ses_a").await;
    }
    let (vector, row) = store.get("probe", &seed).await.unwrap().unwrap();
    let canonical = format!("probe::{suffix}");
    let legacy = format!("PROBE::{suffix}");
    store
        .upsert("probe", &canonical, vector, row)
        .await
        .unwrap();
    let (_, before) = store.get("probe", &canonical).await.unwrap().unwrap();
    *gate.legacy_spelling.lock().unwrap() = Some((legacy.clone(), canonical.clone(), usize::MAX));
    (gate, store, canonical, legacy, before)
}

/// Runs `call` until it waits on `legacy`'s claim lock, then makes the
/// canonical row readable and lets the call go on: its locked read now
/// resolves to a row that lock does not cover.
async fn when_the_canonical_row_appears_under_the_lock<T: Send + 'static>(
    gate: &GateStore,
    legacy: &str,
    call: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    let lock = crate::task::claim_lock(legacy);
    let guard = lock.lock().await;
    let call = tokio::spawn(call);
    bounded(async {
        while Arc::strong_count(&lock) < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    *gate.legacy_spelling.lock().unwrap() = None;
    drop(guard);
    bounded(call).await.unwrap()
}

#[tokio::test]
async fn a_claim_whose_locked_read_resolves_to_another_row_writes_nothing() {
    let (gate, store, canonical, legacy, before) =
        task_behind_a_legacy_spelling("lr-claim", false).await;
    let reply = when_the_canonical_row_appears_under_the_lock(
        &gate,
        &legacy,
        claim_as(store.clone(), legacy.clone(), "ses_b"),
    )
    .await;
    assert_eq!(
        reply,
        format!("Task {legacy} changed while it was read; nothing was changed. Retry the claim.")
    );
    let (_, after) = store.get("probe", &canonical).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}

#[tokio::test]
async fn an_update_whose_locked_read_resolves_to_another_row_writes_nothing() {
    let (gate, store, canonical, legacy, before) =
        task_behind_a_legacy_spelling("lr-update", true).await;
    let reply = when_the_canonical_row_appears_under_the_lock(
        &gate,
        &legacy,
        crate::task::handle_task_update(
            serde_json::json!({
                "namespace": "probe", "id": legacy, "session_id": "ses_a", "note": "a handoff"
            }),
            Arc::new(StubEmbedder),
            store.clone(),
        ),
    )
    .await;
    assert_eq!(
        reply,
        format!("Task {legacy} changed while it was read; nothing was changed. Retry the update.")
    );
    let (_, after) = store.get("probe", &canonical).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}

#[tokio::test]
async fn a_completion_whose_locked_read_resolves_to_another_row_writes_nothing() {
    let (gate, store, canonical, legacy, before) =
        task_behind_a_legacy_spelling("lr-done", true).await;
    let reply = when_the_canonical_row_appears_under_the_lock(
        &gate,
        &legacy,
        crate::task::handle_task_complete(
            serde_json::json!({
                "namespace": "probe",
                "id": legacy,
                "session_id": "ses_a",
                "memory": { "content": "the lesson of this work" }
            }),
            Arc::new(StubEmbedder),
            store.clone(),
            None,
            quiet_bus(),
        ),
    )
    .await;
    assert_eq!(
        reply,
        Err(format!(
            "Task {legacy} changed while it was read; nothing was changed. Retry the completion."
        ))
    );
    let (_, after) = store.get("probe", &canonical).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}
