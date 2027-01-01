//! Tests of the golden_rules trigger. The handler is called directly, with one
//! shared ledger across calls; the helpers here serve more than one topic.

mod args;
mod concurrency;
mod delivery;
mod give_backs;
mod readers;
mod selection;
mod subagents;
mod whole_list;

use super::*;
use crate::context::delivered::{delivery_key, DeliveredLedger, EpochStart, SessionScope};
use crate::task::{golden_rule_entry, golden_rule_hook_key, golden_rule_meta_key};
use crate::traits::{MemoryPayload, SearchResult, VectorStore};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

const NS: &str = "GrNs";
const BANNER_META: &str = "not for production";

async fn temp_store() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn VectorStore> =
        Arc::new(crate::store::LadybugStore::for_testing(tmp.path().join("db"), 4).expect("open"));
    store.init("global").await.expect("init global");
    store.init(NS).await.expect("init ns");
    (tmp, store)
}

async fn put(
    store: &Arc<dyn VectorStore>,
    ns: &str,
    id: &str,
    kind: &str,
    content: &str,
    metadata: Value,
) {
    let payload = MemoryPayload {
        content: content.to_string(),
        user_id: "owner".to_string(),
        memory_type: kind.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    store
        .upsert(ns, id, vec![0.5f32; 4], payload)
        .await
        .expect("seed row");
}

/// A project Golden Rule: pinned in `NS`.
async fn pinned(store: &Arc<dyn VectorStore>, id: &str, content: &str) {
    put(store, NS, id, "rule", content, json!({"pinned": true})).await;
}

async fn global_rule(store: &Arc<dyn VectorStore>, id: &str, content: &str) {
    put(store, "global", id, "rule", content, json!({})).await;
}

/// Content of exactly `n` bytes starting with `tag`.
fn sized(tag: &str, n: usize) -> String {
    format!("{tag}{}", "x".repeat(n - tag.len()))
}

fn scope() -> SessionScope {
    SessionScope::new(NS, "s1", None)
}

/// A ledger that heard session `s1` start.
fn started() -> DeliveredLedger {
    let ledger = DeliveredLedger::default();
    ledger.begin_session_epoch(&scope(), EpochStart::Startup);
    ledger
}

fn merged(mut args: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().expect("object") {
        args[k] = v.clone();
    }
    args
}

fn args_with(extra: Value) -> Value {
    merged(json!({"trigger": "golden_rules", "namespace": NS}), extra)
}

async fn call(store: &Arc<dyn VectorStore>, ledger: &DeliveredLedger, extra: Value) -> Value {
    let reply = golden_rules_plan(&args_with(extra), store, ledger, true).await;
    serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
}

/// A tracked call on session `s1` with a fresh request id.
#[cfg(test)]
fn tracked(request: &str) -> Value {
    json!({"session_id": "s1", "request_id": request})
}

fn ids(reply: &Value, field: &str) -> Vec<String> {
    reply[field]
        .as_array()
        .unwrap_or_else(|| panic!("{field} missing: {reply}"))
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_string())
        .collect()
}

fn shown(reply: &Value) -> Vec<String> {
    ids(reply, "golden_rules")
}

fn not_shown(reply: &Value) -> Vec<String> {
    ids(reply, "not_shown")
}

fn assert_ok(reply: &Value, applied: bool) {
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["trigger"], json!("golden_rules"), "{reply}");
    assert_eq!(reply["give_backs_applied"], json!(applied), "{reply}");
}

async fn rows(store: &Arc<dyn VectorStore>) -> Vec<SearchResult> {
    crate::task::try_collect_golden_rules_shown(store, NS, crate::task::GoldenReader::Public)
        .await
        .expect("collect")
}

async fn row(store: &Arc<dyn VectorStore>, id: &str) -> SearchResult {
    rows(store)
        .await
        .into_iter()
        .find(|r| r.id == id)
        .unwrap_or_else(|| panic!("{id} is not a Golden Rule"))
}

/// Claim's untracked Golden Rule batch: shown ids and omitted ids.
async fn claim_batch(store: &Arc<dyn VectorStore>) -> (Vec<String>, Vec<String>) {
    let payload = MemoryPayload {
        content: "implement feature".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, _) =
        crate::task::build_task_graph_context(store, NS, "task-1", &[0.1f32; 4], &payload).await;
    let shown = ctx["golden_rules"]
        .as_array()
        .expect("golden_rules")
        .iter()
        .map(|g| g["id"].as_str().unwrap().to_string())
        .collect();
    let omitted = ctx["golden_rules_omitted"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    (shown, omitted)
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// A store wrapper that fails chosen reads and can run a hook during the
/// project read.
struct FailStore {
    inner: Arc<dyn VectorStore>,
    fail_namespaces: bool,
    fail_list: Mutex<HashSet<String>>,
    fail_pinned: Mutex<HashSet<String>>,
    on_pinned: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_namespaces: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once the pinned read has returned: after the handler's last
    /// await, before its epoch check.
    after_pinned: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// While on, each pinned read counts itself in `arrivals` and waits
    /// for a permit from `gate`.
    gate_on: AtomicBool,
    gate: tokio::sync::Semaphore,
    arrivals: AtomicUsize,
}

impl FailStore {
    fn wrap(inner: Arc<dyn VectorStore>) -> Self {
        Self {
            inner,
            fail_namespaces: false,
            fail_list: Mutex::default(),
            fail_pinned: Mutex::default(),
            on_pinned: Mutex::default(),
            on_namespaces: Mutex::default(),
            after_pinned: Mutex::default(),
            gate_on: AtomicBool::new(false),
            gate: tokio::sync::Semaphore::new(0),
            arrivals: AtomicUsize::new(0),
        }
    }
}

impl crate::traits::AsAny for FailStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl VectorStore for FailStore {
    async fn active_generation_snapshot(
        &self,
        namespace: &str,
    ) -> anyhow::Result<Vec<(String, u64, u64)>> {
        self.inner.active_generation_snapshot(namespace).await
    }
    async fn delete(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
        self.inner.delete(namespace, id).await
    }
    async fn clear_ingested(&self, namespace: &str) -> anyhow::Result<()> {
        self.inner.clear_ingested(namespace).await
    }
    async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
        self.inner.relink_edges(namespace, source_key).await
    }
    async fn get(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.inner.get(namespace, id).await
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
        let hook = self.on_namespaces.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.fail_namespaces {
            anyhow::bail!("injected catalog failure");
        }
        self.inner.list_namespaces().await
    }
    async fn increment_access_count(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
        self.inner.increment_access_count(namespace, id).await
    }
    async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
        self.inner.export_database(dir).await
    }
    async fn checkpoint(&self) -> anyhow::Result<()> {
        self.inner.checkpoint().await
    }
    async fn init(&self, namespace: &str) -> anyhow::Result<()> {
        self.inner.init(namespace).await
    }
    async fn upsert(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        self.inner.upsert(namespace, id, vector, payload).await
    }
    async fn search(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_tasks: bool,
        include_archived: bool,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner
            .search(namespace, vector, limit, include_tasks, include_archived)
            .await
    }
    async fn list(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        if self.fail_list.lock().unwrap().contains(namespace) {
            anyhow::bail!("injected list failure for {namespace}");
        }
        self.inner.list(namespace, user_id, memory_type).await
    }
    async fn list_pinned(&self, namespace: &str) -> anyhow::Result<Vec<SearchResult>> {
        if self.gate_on.load(SeqCst) {
            self.arrivals.fetch_add(1, SeqCst);
            self.gate.acquire().await.expect("gate open").forget();
        }
        let hook = self.on_pinned.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.fail_pinned.lock().unwrap().contains(namespace) {
            anyhow::bail!("injected pinned-list failure for {namespace}");
        }
        let rows = self.inner.list_pinned(namespace).await;
        let after = self.after_pinned.lock().unwrap().take();
        if let Some(after) = after {
            after();
        }
        rows
    }
    async fn list_marked_registry_rows(
        &self,
        namespace: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner.list_marked_registry_rows(namespace, limit).await
    }
    async fn list_task_row_candidates(
        &self,
        namespace: &str,
        keep_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner
            .list_task_row_candidates(namespace, keep_id, limit)
            .await
    }
    async fn export_graph(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &HashMap<String, PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> anyhow::Result<Value> {
        self.inner
            .export_graph(
                include_retired,
                include_archived,
                project_contexts,
                anchor_override,
            )
            .await
    }
}

fn governed_meta() -> Value {
    json!({"pinned": true, "governs": ["src/one.rs"], "not_definition": BANNER_META})
}

async fn touch(store: &Arc<dyn VectorStore>, ledger: &DeliveredLedger, extra: Value) -> Value {
    let args = merged(
        json!({"namespace": NS, "trigger": "file_touch", "files": ["src/one.rs"]}),
        extra,
    );
    let reply = crate::server::file_touch_plan(&args, store, ledger).await;
    serde_json::from_str(&reply).expect("file touch json")
}

async fn create_task(
    store: &Arc<dyn VectorStore>,
    ledger: &DeliveredLedger,
    extra: Value,
) -> Value {
    let args = merged(
        json!({"namespace": NS, "title": "golden fixture work"}),
        extra,
    );
    let emb: Arc<dyn crate::traits::Embedder> = Arc::new(crate::guard::testkit::StubEmbedder);
    let reply = crate::task::task_create_with_delivery(args, emb, store.clone(), ledger).await;
    serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
}

#[cfg(test)]
async fn claim_task(
    store: &Arc<dyn VectorStore>,
    ledger: &DeliveredLedger,
    id: &str,
    extra: Value,
) -> Value {
    let args = merged(
        json!({"namespace": NS, "id": id, "assignee": "agent", "session_id": "s1"}),
        extra,
    );
    let reply = crate::task::task_claim_with_delivery(args, store.clone(), ledger).await;
    serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
}

/// A create or claim reply's Golden Rule ids and its already_delivered ids.
fn context_golden(reply: &Value) -> (Vec<String>, Vec<String>) {
    let ctx = &reply["auto_retrieved_context"];
    let golden = ctx["golden_rules"]
        .as_array()
        .unwrap_or_else(|| panic!("golden_rules: {reply}"))
        .iter()
        .map(|g| g["id"].as_str().unwrap().to_string())
        .collect();
    let held = ctx["already_delivered"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    (golden, held)
}

/// A store with one Golden Rule and an open task, created untracked.
async fn store_with_task() -> (tempfile::TempDir, Arc<dyn VectorStore>, String) {
    let (tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "shared rule").await;
    let task = create_task(&store, &DeliveredLedger::default(), json!({})).await;
    let id = task["id"].as_str().expect("task id").to_string();
    (tmp, store, id)
}

async fn call_as(
    principal: &str,
    store: &Arc<dyn VectorStore>,
    ledger: &DeliveredLedger,
    extra: Value,
) -> Value {
    crate::server::with_authenticated_principal(principal, call(store, ledger, extra)).await
}

const SECRET_PROJ: &str = "RESTRICTED-PROJECT-RULE";
const SECRET_GLOBAL: &str = "RESTRICTED-GLOBAL-RULE";

/// One open rule and two rules only `alice-gr` (and admin, and the rows'
/// owner) may read: a pinned project rule and a global rule.
async fn store_with_restricted() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
    let (tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "open rule").await;
    let meta = json!({"pinned": true, "visible_to": ["alice-gr"]});
    put(&store, NS, "gr-secret", "rule", SECRET_PROJ, meta).await;
    let global_meta = json!({"visible_to": ["alice-gr"]});
    put(
        &store,
        "global",
        "g-secret",
        "rule",
        SECRET_GLOBAL,
        global_meta,
    )
    .await;
    (tmp, store)
}

async fn three_rules() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
    let (tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "rule one").await;
    pinned(&store, "gr-2", "rule two").await;
    pinned(&store, "gr-3", "rule three").await;
    (tmp, store)
}

fn compact_on(ledger: &DeliveredLedger) -> Box<dyn FnOnce() + Send> {
    let ledger = ledger.clone();
    Box::new(move || {
        ledger.begin_session_epoch(&scope(), EpochStart::Compact);
    })
}
