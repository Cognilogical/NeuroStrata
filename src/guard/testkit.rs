//! Test doubles for the guard's own tests.
//!
//! The guard's contract is about what it *records*, so its tests need a store
//! they can read back. The real LadybugDB store would do that, but it drags an
//! engine and a vector round-trip into every assertion; an in-memory store
//! keeps the assertions on the thing under test -- the recorded signal.

use crate::domain::domain_key;
use crate::traits::{
    DedupCandidateScope, DomainMatchMode, DomainSearchOutcome, DomainSearchRequest, Embedder,
    ExactContentCandidate, MemoryPayload, RawDistanceCandidate, RawDistanceQuery, RelocateOutcome,
    SearchResult, UpsertReport, VectorStore,
};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// One stored row: the namespace it belongs to, its id, its vector, its payload.
#[derive(Clone)]
struct Row {
    namespace: String,
    id: String,
    vector: Vec<f32>,
    payload: MemoryPayload,
}

/// How [`MockStore::fail_list`] makes a listing fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListFailure {
    /// The store's busy error, with nothing dispatched.
    Busy,
    /// Any other store error.
    Other,
}

/// An in-memory `VectorStore` for the guard's tests.
///
/// `search` ignores the query vector and returns the namespace's rows in
/// insertion order: the guard's evaluator asks for the top N candidates, and
/// the tests need to decide which rules are candidates and in what order.
pub struct MockStore {
    rows: Mutex<Vec<Row>>,
    /// Toggle to make search/search_with_domain return an error.
    search_fails: Mutex<bool>,
    /// Toggle to make `search_with_domain` leave `principal` unread, like a
    /// store that does not check the reader.
    search_ignores_reader: Mutex<bool>,
    /// Toggle to make `get` return an error.
    get_fails: Mutex<bool>,
    /// `get_many` fails when asked for exactly these namespaces, in order.
    get_many_fails_for: Mutex<Option<Vec<String>>>,
    /// The listing that fails, how, and how many more times.
    list_failure: Mutex<Option<(String, String, ListFailure, usize)>>,
    /// A `(namespace, memory_type)` listing `list_typed_pairs` leaves out of
    /// its answer, as an incomplete store answer would.
    typed_pair_omitted: Mutex<Option<(String, String)>>,
    /// Track which (namespace, id) pairs have had increment_access_count called.
    incremented_ids: Mutex<Vec<(String, String)>>,
    /// How many times `list_namespaces` was called. Handlers that must reject
    /// caller input before touching the store assert this stays zero.
    list_namespaces_calls: AtomicUsize,
    /// How many times `upsert` was called. Rejection tests assert a refused
    /// call could not have mutated anything.
    upsert_calls: AtomicUsize,
    /// How many times `get` was called. Rejection tests assert a refused
    /// address never reached a store read.
    get_calls: AtomicUsize,
    /// How many times `list` was called. Read routes that must reject caller
    /// input before scanning a namespace assert this stays zero.
    list_calls: AtomicUsize,
    /// How many times `delete` was called. Address-validation tests assert a
    /// refused id never reached the destructive write.
    delete_calls: AtomicUsize,
    /// The namespaced graph body `export_graph` returns. Handler tests seed a
    /// global/other fixture and assert the route's own namespace filter.
    export_graph: Mutex<serde_json::Value>,
    /// The pinned generation set `active_generations` reports by default.
    /// Also the publication lock: a setter and the snapshot fallback hold it
    /// while they change or read the `(generation set, publication version)`
    /// pair, so a concurrent writer cannot tear the pair.
    active_generations: Mutex<HashSet<u64>>,
    /// The pinned source rows `active_generation_snapshot` reports by default.
    /// `None` derives rows from `active_generations` with an empty source key;
    /// `Some` models real sources, so a source swap is a swap of source keys.
    active_sources: Mutex<Option<Vec<(String, u64)>>>,
    /// Optional scripted answers consumed one per `active_generations` call,
    /// so tests can model an ingest publication racing a pinned read.
    active_generations_sequence: Mutex<std::collections::VecDeque<HashSet<u64>>>,
    /// Optional scripted row-pinned snapshots consumed one per
    /// `active_generation_snapshot` call (ABA-safe bracket tests).
    active_generation_snapshot_sequence: Mutex<std::collections::VecDeque<Vec<(String, u64, u64)>>>,
    /// Counts publication-modeling writes (generation setter calls). The
    /// unscripted snapshot fallback uses this monotonic stamp as its
    /// publication version, so an A→B→A flip or a same-set source swap is
    /// detected even though the endpoint tuple looks unchanged.
    publication_writes: AtomicU64,
    /// Toggle to make `active_generation_snapshot` fail as an unsupported or
    /// corrupt store does.
    snapshot_fails: Mutex<bool>,
    /// How many upcoming snapshot reads fail transiently, so a retry policy
    /// can be tested against a fault that clears.
    snapshot_failures_remaining: AtomicUsize,
    /// Optional override for `any_metadata_contains`. `Some(v)` returns `v`
    /// without consulting rows; `None` computes from rows (the default). Used
    /// to model a stale or unanswerable existence probe deterministically.
    any_metadata_contains_result: Mutex<Option<Option<bool>>>,
    /// The `exclude` list of each `list_excluding_types` call, in order, so a
    /// handler test can check that the type filter went to the store.
    excluding_types_calls: Mutex<Vec<Vec<String>>>,
    /// Toggle to make `list_excluding_types` fail as a store read error would.
    excluding_types_fails: Mutex<bool>,
}

impl MockStore {
    pub fn new() -> Self {
        Self {
            rows: Mutex::new(Vec::new()),
            search_fails: Mutex::new(false),
            search_ignores_reader: Mutex::new(false),
            get_fails: Mutex::new(false),
            get_many_fails_for: Mutex::new(None),
            list_failure: Mutex::new(None),
            typed_pair_omitted: Mutex::new(None),
            incremented_ids: Mutex::new(Vec::new()),
            list_namespaces_calls: AtomicUsize::new(0),
            upsert_calls: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            delete_calls: AtomicUsize::new(0),
            export_graph: Mutex::new(serde_json::json!({"nodes": [], "links": []})),
            active_generations: Mutex::new(HashSet::new()),
            active_sources: Mutex::new(None),
            active_generations_sequence: Mutex::new(std::collections::VecDeque::new()),
            active_generation_snapshot_sequence: Mutex::new(std::collections::VecDeque::new()),
            publication_writes: AtomicU64::new(0),
            snapshot_fails: Mutex::new(false),
            snapshot_failures_remaining: AtomicUsize::new(0),
            any_metadata_contains_result: Mutex::new(None),
            excluding_types_calls: Mutex::new(Vec::new()),
            excluding_types_fails: Mutex::new(false),
        }
    }

    /// Pin the generation set `active_generations` reports. This models a
    /// publication write, so it advances the snapshot fallback's version even
    /// when the set ends up unchanged (a source swap or an A→B→A restore).
    pub fn set_active_generations(&self, active: HashSet<u64>) {
        // The set and the version are one publication: hold the publication
        // lock across both so the fallback never reads a torn pair.
        let mut generations = self.active_generations.lock().expect("mock store lock");
        *generations = active;
        self.publication_writes.fetch_add(1, Ordering::SeqCst);
    }

    /// Pin the source rows `active_generation_snapshot` reports. This models a
    /// publication write on real sources: swapping `src/a.rs` for `src/b.rs`
    /// at the same generation is still a new publication, so it advances the
    /// fallback's version under the same publication lock.
    pub fn set_active_sources(&self, sources: Vec<(String, u64)>) {
        let _publication = self.active_generations.lock().expect("mock store lock");
        *self.active_sources.lock().expect("mock store lock") = Some(sources);
        self.publication_writes.fetch_add(1, Ordering::SeqCst);
    }

    /// Script successive `active_generations` answers; the pinned set answers
    /// once the script is exhausted.
    pub fn set_active_generations_sequence(&self, sequence: Vec<HashSet<u64>>) {
        *self
            .active_generations_sequence
            .lock()
            .expect("mock store lock") = sequence.into();
    }

    /// Compatibility alias for the #700 precheck tests: consume `seq` in order
    /// and pin its last value, so an exhausted script repeats it as the old
    /// FIFO helper did. An empty script pins the empty set instead of leaving a
    /// previous pin in place.
    pub fn set_active_generations_seq(&self, seq: Vec<HashSet<u64>>) {
        let last = seq.last().cloned().unwrap_or_default();
        self.set_active_generations(last);
        self.set_active_generations_sequence(seq);
    }

    /// Script successive `active_generation_snapshot` answers (row-pinned).
    pub fn set_active_generation_snapshot_seq(&self, seq: Vec<Vec<(String, u64, u64)>>) {
        *self
            .active_generation_snapshot_sequence
            .lock()
            .expect("mock store lock") = seq.into();
    }

    /// Make `active_generation_snapshot` fail, as a store that cannot report
    /// the row-pinned snapshot (or one with a corrupt stamp) does.
    pub fn set_active_generation_snapshot_fails(&self, fails: bool) {
        *self.snapshot_fails.lock().expect("mock store lock") = fails;
    }

    /// Make the next `times` snapshot reads fail, then succeed: a transient
    /// fault a retry can recover from, unlike the persistent toggle above.
    pub fn fail_active_generation_snapshot_times(&self, times: usize) {
        self.snapshot_failures_remaining
            .store(times, Ordering::SeqCst);
    }

    /// Override `any_metadata_contains` with a fixed answer. `Some(v)` returns
    /// `v` without consulting rows; `None` restores the default row scan.
    pub fn set_any_metadata_contains_result(&self, value: Option<Option<bool>>) {
        *self
            .any_metadata_contains_result
            .lock()
            .expect("mock store lock") = value;
    }

    /// Remaining scripted snapshot answers (0 means the full scripted ABA
    /// sequence was consumed).
    pub fn active_generation_snapshot_seq_remaining(&self) -> usize {
        self.active_generation_snapshot_sequence
            .lock()
            .expect("mock store lock")
            .len()
    }

    /// The number of `list_namespaces` calls this store has served.
    pub fn list_namespaces_calls(&self) -> usize {
        self.list_namespaces_calls.load(Ordering::SeqCst)
    }

    /// The number of `get` calls this store has served.
    pub fn get_calls(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }

    /// The number of whole-namespace reads (`list` and
    /// `list_excluding_types`) this store has served.
    pub fn list_calls(&self) -> usize {
        self.list_calls.load(Ordering::SeqCst)
    }

    /// The `exclude` list of each `list_excluding_types` call so far.
    pub(crate) fn excluding_types_calls(&self) -> Vec<Vec<String>> {
        self.excluding_types_calls
            .lock()
            .expect("mock store lock")
            .clone()
    }

    /// Configure whether `list_excluding_types` should fail.
    pub(crate) fn set_excluding_types_fails(&self, fails: bool) {
        *self.excluding_types_fails.lock().expect("mock store lock") = fails;
    }

    /// The number of `upsert` calls this store has served.
    pub fn upsert_calls(&self) -> usize {
        self.upsert_calls.load(Ordering::SeqCst)
    }

    /// The number of `delete` calls this store has served.
    pub fn delete_calls(&self) -> usize {
        self.delete_calls.load(Ordering::SeqCst)
    }

    /// Seed the namespaced graph body `export_graph` returns.
    pub fn set_export_graph(&self, value: serde_json::Value) {
        *self.export_graph.lock().expect("mock store lock") = value;
    }

    /// The `hit_count` the store holds for a row, exactly as it is persisted.
    pub fn hit_count_of(&self, namespace: &str, id: &str) -> Option<u64> {
        let rows = self.rows.lock().expect("mock store lock");
        rows.iter()
            .find(|r| r.namespace == namespace && r.id == id)
            .and_then(|r| r.payload.metadata.get("hit_count").and_then(|v| v.as_u64()))
    }

    /// The whole metadata of a row, for assertions about what was preserved.
    pub fn metadata_of(&self, namespace: &str, id: &str) -> Option<serde_json::Value> {
        let rows = self.rows.lock().expect("mock store lock");
        rows.iter()
            .find(|r| r.namespace == namespace && r.id == id)
            .map(|r| r.payload.metadata.clone())
    }

    /// List of (namespace, id) pairs that have had `increment_access_count` called.
    /// Used by tests to verify the access count was incremented.
    pub(crate) fn incremented_ids(&self) -> Vec<(String, String)> {
        self.incremented_ids
            .lock()
            .expect("mock store lock")
            .clone()
    }

    /// Make `list_typed_pairs` leave the `(namespace, memory_type)` listing
    /// out of its answer.
    pub(crate) fn omit_typed_pair(&self, namespace: &str, memory_type: &str) {
        *self.typed_pair_omitted.lock().expect("mock store lock") =
            Some((namespace.to_string(), memory_type.to_string()));
    }

    /// Make the next `times` listings of `memory_type` in `namespace` fail.
    /// An empty `memory_type` fails the untyped listings (all types).
    pub(crate) fn fail_list(
        &self,
        namespace: &str,
        memory_type: &str,
        failure: ListFailure,
        times: usize,
    ) {
        *self.list_failure.lock().expect("mock store lock") = Some((
            namespace.to_string(),
            memory_type.to_string(),
            failure,
            times,
        ));
    }

    /// Configure whether `search_with_domain` leaves `principal` unread.
    pub(crate) fn set_search_ignores_reader(&self, ignores: bool) {
        *self.search_ignores_reader.lock().expect("mock store lock") = ignores;
    }

    /// Configure whether `search` and `search_with_domain` should fail.
    /// Used by tests to exercise error paths.
    pub(crate) fn set_search_fails(&self, fails: bool) {
        *self.search_fails.lock().expect("mock store lock") = fails;
    }

    /// Configure whether `get` should fail, as a store read error would.
    pub(crate) fn set_get_fails(&self, fails: bool) {
        *self.get_fails.lock().expect("mock store lock") = fails;
    }

    /// Make `get_many` fail when it is asked for exactly `namespaces`, so a
    /// test can fail one keyed read and let another through.
    pub(crate) fn set_get_many_fails_for(&self, namespaces: Option<&[&str]>) {
        *self.get_many_fails_for.lock().expect("mock store lock") =
            namespaces.map(|ns| ns.iter().map(|n| n.to_string()).collect());
    }
}

impl Default for MockStore {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl VectorStore for MockStore {
    async fn init(&self, _namespace: &str) -> Result<()> {
        Ok(())
    }

    async fn upsert(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<UpsertReport> {
        self.upsert_calls.fetch_add(1, Ordering::SeqCst);
        let mut rows = self.rows.lock().expect("mock store lock");
        let row = Row {
            namespace: namespace.to_string(),
            id: id.to_string(),
            vector,
            payload,
        };
        match rows
            .iter_mut()
            .find(|r| r.namespace == namespace && r.id == id)
        {
            Some(existing) => *existing = row,
            None => rows.push(row),
        }
        Ok(UpsertReport {
            id: id.to_string(),
            deferred_edges: Vec::new(),
        })
    }

    async fn search(
        &self,
        namespace: &str,
        _vector: Vec<f32>,
        limit: usize,
        _include_tasks: bool,
        _include_archived: bool,
    ) -> Result<Vec<SearchResult>> {
        if *self.search_fails.lock().expect("mock store lock") {
            return Err(anyhow::anyhow!("MockStore search configured to fail"));
        }
        let rows = self.rows.lock().expect("mock store lock");
        Ok(rows
            .iter()
            .filter(|r| r.namespace == namespace)
            .take(limit)
            .map(|r| SearchResult {
                id: r.id.clone(),
                score: 1.0,
                payload: r.payload.clone(),
                evidence: Some(vec![crate::traits::SearchEvidence {
                    kind: crate::traits::EvidenceKind::DirectMatch,
                    path: vec![],
                    explanation: "This memory matched the query vector.".to_string(),
                    derivation: vec![],
                }]),
            })
            .collect())
    }

    /// Rows whose content holds a query word, as a lexical index would find
    /// them; `set_search_ignores_reader` hands them back unchecked too.
    async fn search_lexical(
        &self,
        request: crate::traits::LexicalSearchRequest<'_>,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let words: Vec<String> = request
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let ignores_reader = *self.search_ignores_reader.lock().expect("mock store lock");
        let rows = self.rows.lock().expect("mock store lock");
        let results: Vec<SearchResult> = rows
            .iter()
            .filter(|r| r.namespace == request.namespace)
            .filter(|r| {
                let content = r.payload.content.to_lowercase();
                words.iter().any(|w| content.contains(w.as_str()))
            })
            .filter(|r| {
                ignores_reader
                    || crate::rebac::can_read_memory(
                        request.principal,
                        &r.payload.user_id,
                        &r.payload.metadata,
                    )
            })
            .take(request.limit)
            .map(|r| SearchResult {
                id: r.id.clone(),
                score: 0.0,
                payload: r.payload.clone(),
                evidence: None,
            })
            .collect();
        Ok(crate::traits::LexicalSearchOutcome::new(results, false))
    }

    async fn search_with_domain(
        &self,
        request: DomainSearchRequest<'_>,
    ) -> Result<DomainSearchOutcome> {
        let DomainSearchRequest {
            namespace,
            domains,
            limit,
            principal,
            ..
        } = request;
        if *self.search_fails.lock().expect("mock store lock") {
            return Err(anyhow::anyhow!(
                "MockStore search_with_domain configured to fail"
            ));
        }

        // Normalize the provided domains into a set (lowercase-kebab).
        let domain_keys: std::collections::HashSet<String> = domains
            .iter()
            .filter_map(|d| crate::domain::normalize_domain_slug(d))
            .collect();

        let rows = self.rows.lock().expect("mock store lock");
        let mut all_primaries = Vec::new();
        let mut filtered_primaries = Vec::new();

        // Like a real store, rows the principal may not read take no slot.
        let ignores_reader = *self.search_ignores_reader.lock().expect("mock store lock");
        let readable = |r: &&Row| {
            ignores_reader
                || crate::rebac::can_read_memory(principal, &r.payload.user_id, &r.payload.metadata)
        };
        for r in rows
            .iter()
            .filter(|r| r.namespace == namespace)
            .filter(readable)
        {
            // Domain filter check: happens BEFORE we consider the row for the filtered set.
            // The domain_keys set is already normalized (lowercase-kebab).
            let domain_match = if domain_keys.is_empty() {
                true // empty key set = no filter asked for
            } else {
                domain_key(&r.payload.metadata)
                    .map(|k| domain_keys.contains(&k))
                    .unwrap_or(false)
            };

            let sr = SearchResult {
                id: r.id.clone(),
                score: 1.0,
                payload: r.payload.clone(),
                evidence: Some(vec![crate::traits::SearchEvidence {
                    kind: crate::traits::EvidenceKind::DirectMatch,
                    path: vec![],
                    explanation: "This memory matched the query vector.".to_string(),
                    derivation: vec![],
                }]),
            };

            // Every accepted row goes to all_primaries
            all_primaries.push(sr.clone());

            // Only domain-matching rows go to filtered_primaries
            if domain_match {
                filtered_primaries.push(sr);
            }

            // Stop condition: honour limit in the no-filter branch too,
            // matching the real store's behaviour (src/store/ladybug.rs:164-172).
            let stop_count = if domain_keys.is_empty() {
                all_primaries.len()
            } else {
                filtered_primaries.len()
            };
            if stop_count >= limit {
                break;
            }
        }

        // Determine chosen set and mode (soft fallback when filter empties candidates).
        let (chosen_primaries, mode) = if domain_keys.is_empty() {
            // No filter asked for: all rows go to both lists, mode is Vector
            (all_primaries, DomainMatchMode::Vector)
        } else if filtered_primaries.is_empty() && !all_primaries.is_empty() {
            // Filter would empty the candidates: skip it, use unfiltered, mode is Vector
            (
                all_primaries.into_iter().take(limit).collect(),
                DomainMatchMode::Vector,
            )
        } else {
            // Filter applied successfully
            (
                filtered_primaries.into_iter().take(limit).collect(),
                DomainMatchMode::Domain,
            )
        };

        Ok(DomainSearchOutcome {
            results: chosen_primaries,
            mode,
            incomplete: false,
            window_filled: false,
        })
    }

    async fn list_marked_registry_rows(
        &self,
        namespace: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let rows = self.rows.lock().expect("mock store lock");
        let mut out: Vec<SearchResult> = rows
            .iter()
            .filter(|r| r.namespace == namespace)
            .filter(|r| r.payload.metadata.get("domain_registry").is_some())
            .map(|r| SearchResult {
                id: r.id.clone(),
                score: 0.0,
                payload: r.payload.clone(),
                evidence: None,
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        // Same headroom as the Ladybug query: the canonical row is part of the
        // marked set, so `limit` alone can hide a second marked row and turn an
        // ambiguity into a silent pick.
        out.truncate(limit.saturating_add(1).max(2));
        Ok(out)
    }

    async fn nearest_by_raw_distance(
        &self,
        namespace: &str,
        _vector: Vec<f32>,
        query: RawDistanceQuery,
    ) -> Result<Vec<RawDistanceCandidate>> {
        crate::traits::refuse_task_scope(&query.scope)?;
        let rows = self.rows.lock().expect("mock store lock");
        let mut out = Vec::new();
        for r in rows.iter().filter(|r| r.namespace == namespace) {
            if out.len() >= query.limit {
                break;
            }
            out.push(RawDistanceCandidate {
                id: r.id.clone(),
                raw_distance: 0.0,
                payload: r.payload.clone(),
                stored_norm: None,
            });
        }
        Ok(out)
    }

    async fn find_active_exact_content(
        &self,
        namespace: &str,
        exact_content: &str,
        scope: DedupCandidateScope,
    ) -> Result<Vec<ExactContentCandidate>> {
        crate::traits::refuse_task_scope(&scope)?;
        let rows = self.rows.lock().expect("mock store lock");
        Ok(rows
            .iter()
            .filter(|r| r.namespace == namespace && r.payload.content == exact_content)
            .map(|r| ExactContentCandidate {
                id: r.id.clone(),
                payload: r.payload.clone(),
            })
            .collect())
    }

    async fn delete(&self, namespace: &str, id: &str) -> Result<()> {
        self.delete_calls.fetch_add(1, Ordering::SeqCst);
        let mut rows = self.rows.lock().expect("mock store lock");
        rows.retain(|r| !(r.namespace == namespace && r.id == id));
        Ok(())
    }

    async fn clear_ingested(&self, _namespace: &str) -> Result<()> {
        Ok(())
    }

    async fn relink_edges(&self, _namespace: &str, _source_key: &str) -> Result<usize> {
        Ok(0)
    }

    /// Answers like the real store: a substring test on the metadata's JSON
    /// text, over every row of those namespaces and types. A configured
    /// override wins, so tests can model a stale/unanswerable probe.
    async fn any_metadata_contains(
        &self,
        namespaces: &[&str],
        memory_types: &[&str],
        needle: &str,
    ) -> Result<Option<bool>> {
        if let Some(forced) = *self
            .any_metadata_contains_result
            .lock()
            .expect("mock store lock")
        {
            return Ok(forced);
        }
        let rows = self.rows.lock().expect("mock store lock");
        Ok(Some(rows.iter().any(|r| {
            namespaces.contains(&r.namespace.as_str())
                && memory_types.contains(&r.payload.memory_type.as_str())
                && serde_json::to_string(&r.payload.metadata)
                    .map(|text| text.contains(needle))
                    .unwrap_or(true)
        })))
    }

    /// The trait default's filter, without going through `list`; it records
    /// each call's `exclude` list and can fail, either by its own switch or by
    /// a [`Self::fail_list`] failure armed for a type this read can return: one
    /// not in `exclude`, or any type when `unless_metadata_mentions` can bring
    /// excluded rows back. It
    /// still counts in [`Self::list_calls`], since it reads the whole
    /// namespace as the default's `list` call did.
    async fn list_excluding_types(
        &self,
        namespace: &str,
        exclude: &[&str],
        unless_metadata_mentions: &[&str],
    ) -> Result<Vec<SearchResult>> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        self.excluding_types_calls
            .lock()
            .expect("mock store lock")
            .push(exclude.iter().map(|t| t.to_string()).collect());
        if *self.excluding_types_fails.lock().expect("mock store lock") {
            anyhow::bail!("mock list_excluding_types failure");
        }
        if let Some((ns, listed_type, failure, left)) =
            self.list_failure.lock().expect("mock store lock").as_mut()
        {
            let can_return =
                !exclude.contains(&listed_type.as_str()) || !unless_metadata_mentions.is_empty();
            if ns == namespace && can_return && *left > 0 {
                *left -= 1;
                return Err(match failure {
                    ListFailure::Busy => {
                        crate::store::ladybug::StoreBusy::for_tests("listing rows", false)
                    }
                    ListFailure::Other => anyhow::anyhow!("mock list failure"),
                });
            }
        }
        let rows = self.rows.lock().expect("mock store lock");
        Ok(rows
            .iter()
            .filter(|r| r.namespace == namespace)
            .filter(|r| {
                if !exclude.contains(&r.payload.memory_type.as_str()) {
                    return true;
                }
                let text = r.payload.metadata.to_string();
                unless_metadata_mentions.iter().any(|n| text.contains(n))
            })
            .map(|r| SearchResult {
                id: r.id.clone(),
                score: 0.0,
                payload: r.payload.clone(),
                evidence: None,
            })
            .collect())
    }

    /// The trait default, one `list` per pair, less the pair
    /// `omit_typed_pair` names.
    async fn list_typed_pairs(
        &self,
        pairs: &[(&str, &str)],
    ) -> Result<Vec<crate::traits::TypedListing>> {
        let omitted = self
            .typed_pair_omitted
            .lock()
            .expect("mock store lock")
            .clone();
        let mut out = Vec::with_capacity(pairs.len());
        for &(namespace, memory_type) in pairs {
            let rows = self.list(namespace, None, Some(memory_type)).await?;
            if omitted
                .as_ref()
                .is_some_and(|(n, t)| n == namespace && t == memory_type)
            {
                continue;
            }
            out.push(crate::traits::TypedListing {
                namespace: namespace.to_string(),
                memory_type: memory_type.to_string(),
                rows,
            });
        }
        Ok(out)
    }

    async fn list(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        if let Some((ns, listed_type, failure, left)) =
            self.list_failure.lock().expect("mock store lock").as_mut()
        {
            let type_matches = if listed_type.is_empty() {
                memory_type.is_none()
            } else {
                Some(listed_type.as_str()) == memory_type
            };
            if ns == namespace && type_matches && *left > 0 {
                *left -= 1;
                return Err(match failure {
                    ListFailure::Busy => {
                        crate::store::ladybug::StoreBusy::for_tests("listing rows", false)
                    }
                    ListFailure::Other => anyhow::anyhow!("mock list failure"),
                });
            }
        }
        let rows = self.rows.lock().expect("mock store lock");
        Ok(rows
            .iter()
            .filter(|r| r.namespace == namespace)
            .filter(|r| user_id.map(|u| r.payload.user_id == u).unwrap_or(true))
            .filter(|r| {
                memory_type
                    .map(|mt| r.payload.memory_type == mt)
                    .unwrap_or(true)
            })
            .map(|r| SearchResult {
                id: r.id.clone(),
                score: 0.0,
                payload: r.payload.clone(),
                evidence: None,
            })
            .collect())
    }

    async fn get_many(
        &self,
        namespaces: &[&str],
        ids: &[String],
    ) -> Result<Vec<(String, MemoryPayload)>> {
        if let Some(failing) = self
            .get_many_fails_for
            .lock()
            .expect("mock store lock")
            .as_ref()
        {
            if failing
                .iter()
                .map(String::as_str)
                .eq(namespaces.iter().copied())
            {
                return Err(anyhow::anyhow!("MockStore get_many configured to fail"));
            }
        }
        let mut out = Vec::new();
        for namespace in namespaces {
            for id in ids {
                if let Some((_, payload)) = self.get(namespace, id).await? {
                    out.push((id.clone(), payload));
                }
            }
        }
        Ok(out)
    }

    async fn get(&self, namespace: &str, id: &str) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        if *self.get_fails.lock().expect("mock store lock") {
            return Err(anyhow::anyhow!("MockStore get configured to fail"));
        }
        let rows = self.rows.lock().expect("mock store lock");
        Ok(rows
            .iter()
            .find(|r| r.namespace == namespace && r.id == id)
            .map(|r| (r.vector.clone(), r.payload.clone())))
    }

    async fn relocate(&self, _id: &str, _from: &str, _to: &str) -> Result<RelocateOutcome> {
        Ok(RelocateOutcome::SameNamespace)
    }

    async fn active_generations(&self, _namespace: &str) -> Result<HashSet<u64>> {
        if let Some(scripted) = self
            .active_generations_sequence
            .lock()
            .expect("mock store lock")
            .pop_front()
        {
            return Ok(scripted);
        }
        Ok(self
            .active_generations
            .lock()
            .expect("mock store lock")
            .clone())
    }

    async fn active_generation_snapshot(
        &self,
        _namespace: &str,
    ) -> Result<Vec<(String, u64, u64)>> {
        if *self.snapshot_fails.lock().expect("mock store lock")
            || self
                .snapshot_failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        {
            return Err(anyhow::anyhow!(
                "MockStore active_generation_snapshot configured to fail"
            ));
        }
        if let Some(scripted) = self
            .active_generation_snapshot_sequence
            .lock()
            .expect("mock store lock")
            .pop_front()
        {
            return Ok(scripted);
        }
        // Fallback for tests that only script the generation set: the
        // publication version is the monotonic publication-write counter, not
        // the generation value or the observed set. A constant set with no
        // writes stays stable (the bracket passes); an A→B→A flip, a same-set
        // rewrite, or a source swap advances the counter and is caught.
        // `set_active_generations` and `set_active_sources` are the only
        // stamped doors; a publish that bypasses them must script exact
        // snapshot rows.
        let scripted = self
            .active_generations_sequence
            .lock()
            .expect("mock store lock")
            .pop_front();
        // Hold the publication lock while reading the set, the sources, and
        // the version, matching the setters: the three are one publication.
        let publication = self.active_generations.lock().expect("mock store lock");
        let gens = scripted.unwrap_or_else(|| publication.clone());
        let sources = self.active_sources.lock().expect("mock store lock").clone();
        let version = self.publication_writes.load(Ordering::SeqCst) + 1;
        drop(publication);
        let mut out: Vec<(String, u64, u64)> = match sources {
            Some(sources) => sources
                .into_iter()
                .map(|(source_key, generation)| (source_key, generation, version))
                .collect(),
            None => gens
                .into_iter()
                .map(|generation| (String::new(), generation, version))
                .collect(),
        };
        out.sort();
        Ok(out)
    }

    async fn list_namespaces(&self) -> Result<Vec<String>> {
        self.list_namespaces_calls.fetch_add(1, Ordering::SeqCst);
        let rows = self.rows.lock().expect("mock store lock");
        let mut names: Vec<String> = Vec::new();
        for r in rows.iter() {
            if !names.contains(&r.namespace) {
                names.push(r.namespace.clone());
            }
        }
        Ok(names)
    }

    async fn export_graph(
        &self,
        _include_retired: bool,
        _include_archived: bool,
        _project_contexts: &HashMap<String, PathBuf>,
        _anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> Result<serde_json::Value> {
        Ok(self.export_graph.lock().expect("mock store lock").clone())
    }

    async fn increment_access_count(&self, namespace: &str, id: &str) -> Result<()> {
        self.incremented_ids
            .lock()
            .expect("mock store lock")
            .push((namespace.to_string(), id.to_string()));
        Ok(())
    }

    async fn export_database(&self, _dir: &str) -> Result<()> {
        Ok(())
    }

    async fn checkpoint(&self) -> Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl crate::traits::AsAny for MockStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// An embedder that produces a fixed-size vector without touching a model.
///
/// The mock store ignores the vector, so the values only have to be a valid
/// `Vec<f32>` of the declared length.
pub struct StubEmbedder;

#[async_trait::async_trait]
impl Embedder for StubEmbedder {
    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let mut v = vec![0.0f32; 4];
        for (i, b) in text.bytes().enumerate() {
            v[i % 4] += b as f32;
        }
        for (i, x) in v.iter_mut().enumerate() {
            *x += (i as f32 + 1.0) * 0.001;
        }
        Ok(v)
    }

    fn dimensions(&self) -> usize {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty script is a real pin of the empty set, not "keep whatever was
    /// pinned before".
    #[tokio::test]
    async fn an_empty_generation_script_clears_the_previous_pin() {
        let mock = MockStore::new();
        mock.set_active_generations(HashSet::from([7]));
        mock.set_active_generations_seq(Vec::new());
        assert_eq!(mock.active_generations("ns").await.unwrap(), HashSet::new());
    }
}
