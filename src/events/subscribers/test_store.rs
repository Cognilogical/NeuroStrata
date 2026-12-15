//! A store for subscriber tests that records which write a subscriber
//! reached. Every other store call errors, so a subscriber that read the
//! store before writing fails its test too.

use crate::traits::{MemoryPayload, VectorStore};
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts which write the subscriber reached. Every other store call
/// errors, so a subscriber that read the store first would fail too.
#[derive(Default)]
pub(crate) struct WriteRecordingStore {
    appends: AtomicUsize,
    puts: AtomicUsize,
    upserts: AtomicUsize,
}

impl WriteRecordingStore {
    /// (append_record, put_record, upsert) calls so far.
    pub(crate) fn writes(&self) -> (usize, usize, usize) {
        (
            self.appends.load(Ordering::Acquire),
            self.puts.load(Ordering::Acquire),
            self.upserts.load(Ordering::Acquire),
        )
    }
}

fn unused<T>() -> anyhow::Result<T> {
    Err(anyhow::anyhow!(
        "write-recording store: unused by this test"
    ))
}

#[async_trait]
impl VectorStore for WriteRecordingStore {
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
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        self.upserts.fetch_add(1, Ordering::AcqRel);
        unused()
    }
    async fn append_record(
        &self,
        _namespace: &str,
        _id: &str,
        _vector: Vec<f32>,
        _payload: MemoryPayload,
    ) -> anyhow::Result<()> {
        self.appends.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    async fn put_record(
        &self,
        _namespace: &str,
        _id: &str,
        _vector: Vec<f32>,
        _payload: MemoryPayload,
    ) -> anyhow::Result<()> {
        self.puts.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    async fn search(
        &self,
        _namespace: &str,
        _vector: Vec<f32>,
        _limit: usize,
        _include_tasks: bool,
        _include_archived: bool,
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        unused()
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
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        unused()
    }
    async fn get(
        &self,
        _namespace: &str,
        _id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        unused()
    }
    async fn relocate(
        &self,
        _id: &str,
        _from: &str,
        _to: &str,
    ) -> anyhow::Result<crate::traits::RelocateOutcome> {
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
    ) -> anyhow::Result<serde_json::Value> {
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

impl crate::traits::AsAny for WriteRecordingStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
