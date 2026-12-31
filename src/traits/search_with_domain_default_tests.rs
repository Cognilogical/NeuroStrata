//! The trait default `search_with_domain` cuts its page after the read check.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Answers `search` with three rows only alice may read, then two open rows,
/// best first, cut to the limit asked for. Everything else is unused.
#[derive(Default)]
struct RankedRowsStore {
    asked: AtomicUsize,
}

fn unused<T>() -> anyhow::Result<T> {
    Err(anyhow::anyhow!("ranked-rows store: unused by this test"))
}

fn row(id: &str, metadata: Value) -> SearchResult {
    SearchResult {
        id: id.to_string(),
        score: 0.0,
        payload: MemoryPayload {
            content: id.to_string(),
            user_id: "kenton".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        },
        evidence: None,
    }
}

#[async_trait::async_trait]
impl VectorStore for RankedRowsStore {
    async fn init(&self, _namespace: &str) -> anyhow::Result<()> {
        unused()
    }
    async fn active_generation_snapshot(
        &self,
        _namespace: &str,
    ) -> anyhow::Result<Vec<(String, u64, u64)>> {
        unused()
    }
    async fn upsert(
        &self,
        _namespace: &str,
        _id: &str,
        _vector: Vec<f32>,
        _payload: MemoryPayload,
    ) -> anyhow::Result<UpsertReport> {
        unused()
    }
    async fn search(
        &self,
        _namespace: &str,
        _vector: Vec<f32>,
        limit: usize,
        _include_tasks: bool,
        _include_archived: bool,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.asked.store(limit, Ordering::Release);
        let restricted = serde_json::json!({ "visible_to": ["alice"] });
        let mut rows: Vec<SearchResult> = (0..3)
            .map(|i| row(&format!("secret-{i}"), restricted.clone()))
            .collect();
        rows.extend((0..2).map(|i| row(&format!("open-{i}"), serde_json::json!({}))));
        rows.truncate(limit);
        Ok(rows)
    }
    async fn delete(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
        unused()
    }
    async fn clear_ingested(&self, _namespace: &str) -> anyhow::Result<()> {
        unused()
    }
    async fn relink_edges(&self, _namespace: &str, _source_key: &str) -> anyhow::Result<usize> {
        unused()
    }
    async fn list(
        &self,
        _namespace: &str,
        _user_id: Option<&str>,
        _memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        unused()
    }
    async fn get(
        &self,
        _namespace: &str,
        _id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        unused()
    }
    async fn relocate(&self, _id: &str, _from: &str, _to: &str) -> anyhow::Result<RelocateOutcome> {
        unused()
    }
    async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
        unused()
    }
    async fn export_graph(
        &self,
        _include_retired: bool,
        _include_archived: bool,
        _project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
        _anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> anyhow::Result<Value> {
        unused()
    }
    async fn increment_access_count(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
        unused()
    }
    async fn export_database(&self, _dir: &str) -> anyhow::Result<()> {
        unused()
    }
    async fn checkpoint(&self) -> anyhow::Result<()> {
        unused()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl AsAny for RankedRowsStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

async fn page_for(store: &RankedRowsStore, principal: &str) -> Vec<String> {
    let outcome = store
        .search_with_domain(DomainSearchRequest {
            principal,
            namespace: "probe",
            vector: vec![1.0, 0.0],
            limit: 2,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: None,
            exact: false,
        })
        .await
        .unwrap();
    outcome.results.into_iter().map(|r| r.id).collect()
}

/// Rows the caller may not read take no place: the default fetches past the
/// limit, drops them, and only then cuts the page.
#[tokio::test]
async fn the_default_domain_search_cuts_the_page_after_the_read_check() {
    let store = RankedRowsStore::default();
    assert_eq!(page_for(&store, "bob").await, ["open-0", "open-1"]);
    assert!(
        store.asked.load(Ordering::Acquire) > 2,
        "the default must over-fetch"
    );
    assert_eq!(page_for(&store, "alice").await, ["secret-0", "secret-1"]);
}
