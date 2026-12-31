use super::{
    active_generation_of_source, active_generation_snapshot_of, async_trait, bounded,
    bump_access_count, cypher_float_array, escape_ladybug_string, estimate_bulk_delete_bytes,
    estimate_edge_targets_bytes, estimate_field_row_bytes, estimate_maintenance_wal_bytes,
    guarded_checkpoint, is_archived, is_mesh_conflicting, is_retired_at, list_rows_in,
    memory_payload_from_row, parse_metadata_or_warn, raw_distance_row_passes,
    reconcile_contains_parents_on, reconcile_declared_edges_on, reject_embedded_namespace,
    reject_quarantine_namespace, search_inner, search_lexical_paged, task_not_done_sql,
    vector_from_value, write_timeout, write_turn_budget, ActiveGenerations, CheckpointRun,
    DomainSearchOutcome, DomainSearchRequest, HashMap, HashSet, HybridDomainSearchRequest,
    LadybugStore, LexicalSearchRequest, ListScope, MemoryPayload, ProvenancedEdge, RelocateOutcome,
    RowResult, SearchInnerRequest, SearchResult, VectorStore, QUARANTINE_NAMESPACE,
    READ_TURN_BUDGET, STRUCTURAL_MEMORY_TYPES,
};
use anyhow::Result;
use serde_json::Value;

mod export;

mod relink;

mod generation;

mod mutate;

mod init;

mod upsert;

#[async_trait]
impl VectorStore for LadybugStore {
    async fn init(&self, namespace: &str) -> Result<()> {
        self.init_body(namespace).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_intake_store(&self) -> Option<&dyn crate::traits::IntakeStore> {
        Some(self)
    }

    fn task_store(&self) -> Option<&dyn crate::traits::TaskStore> {
        Some(self)
    }

    async fn commit_action_batch(
        &self,
        namespace: &str,
        batch: crate::rdf::action::ActionWriteSet,
    ) -> std::result::Result<(), crate::rdf::action::ActionError> {
        LadybugStore::commit_action_batch(self, namespace, batch).await
    }

    fn opened_via_recovery(&self) -> bool {
        self.opened_via_recovery()
    }

    async fn upsert(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<crate::traits::UpsertReport> {
        self.upsert_body(namespace, id, vector, payload).await
    }

    /// One `CREATE` in one write turn, for a fresh machine-made record. The
    /// engine refuses an id that already exists, so this can never overwrite
    /// or move a row. See `write_machine_record` for what it skips.
    async fn append_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<()> {
        self.write_machine_record(namespace, id, vector, payload, false)
            .await
    }

    /// The same one-turn write for a machine-made record under a fixed id:
    /// the row is updated in place when this namespace owns it, created when
    /// no row has the id, and refused when another namespace owns it.
    async fn put_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<()> {
        self.write_machine_record(namespace, id, vector, payload, true)
            .await
    }

    /// CAS-by-write-turn: the read and the write happen inside one turn, and
    /// the store's single-writer lock serialises it against every other writer
    /// (in-process and, via the database file lock, cross-process). Concurrent
    /// rule firings therefore serialize instead of losing increments between a
    /// separate get and upsert.
    async fn increment_metadata_counter(&self, namespace: &str, id: &str, key: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "a metadata counter increment")?;
        reject_embedded_namespace(namespace, "a metadata counter increment")?;
        let namespace = namespace.to_string();
        let id = id.to_string();
        let key = key.to_string();
        // #453: a metadata counter rewrite is a growing write; it shares the
        // byte-cap admission instead of slipping through as maintenance.
        let metadata_len = self.metadata_len_for_estimate(&namespace, &id).await?;
        let incoming =
            estimate_field_row_bytes(&[&namespace, &id, &key]).saturating_add(metadata_len);
        self.write_with_deadline_within_cap(
            "recording a metadata counter",
            Some(incoming),
            move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_id = escape_ladybug_string(&id);
            let read = format!(
                "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' RETURN m.metadata"
            );
            let mut rows = conn.query(&read)?;
            let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
                return Ok(());
            };
            let metadata_str = format!("{}", row[0]);
            let mut metadata: Value = serde_json::from_str(&metadata_str)
                .unwrap_or_else(|_| serde_json::json!({}));
            if !metadata.is_object() {
                anyhow::bail!(
                    "memory '{id}' carries metadata that is not an object"
                );
            }
            let hits = metadata
                .get(&key)
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
                .unwrap_or(0);
            if let Some(obj) = metadata.as_object_mut() {
                obj.insert(key.clone(), serde_json::json!(hits + 1));
            }
            let safe_meta =
                escape_ladybug_string(&serde_json::to_string(&metadata)?);
            let write = format!(
                "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' SET m.metadata = '{safe_meta}'"
            );
            conn.query(&write)?;
            Ok(())
        },
        )
        .await
    }

    async fn search(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_tasks: bool,
        include_archived: bool,
    ) -> Result<Vec<SearchResult>> {
        let outcome = search_inner(
            self,
            SearchInnerRequest {
                principal: "admin",
                namespace,
                vector,
                limit,
                include_tasks,
                include_archived,
                include_code_ast: true,
                domain_keys: HashSet::new(),
                query_text: None,
                exact: true,
                search_mode: crate::traits::SearchMode::Default,
                shown: None,
                keeps: None,
                asked_domain_keys: None,
            },
        )
        .await?;
        Ok(outcome.results)
    }

    async fn search_with_domain(
        &self,
        request: DomainSearchRequest<'_>,
    ) -> Result<DomainSearchOutcome> {
        let DomainSearchRequest {
            namespace,
            vector,
            limit,
            include_tasks,
            include_archived,
            domains,
            query_text,
            exact,
            principal,
        } = request;
        self.search_hybrid_with_domain(HybridDomainSearchRequest {
            principal,
            namespace,
            vector,
            limit,
            include_tasks,
            include_archived,
            include_code_ast: true,
            domains,
            query_text,
            exact,
            search_mode: crate::traits::SearchMode::Default,
            shown: None,
            keeps: None,
        })
        .await
    }

    async fn search_lexical(
        &self,
        request: LexicalSearchRequest<'_>,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let LexicalSearchRequest {
            namespace,
            query,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            fuzzy_max_distance,
        } = request;
        search_lexical_paged(
            self,
            namespace,
            query,
            0,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            fuzzy_max_distance,
        )
        .await
    }

    async fn rebuild_lexical_index(&self, namespace: Option<&str>) -> Result<usize> {
        // `#8`: a rebuild of the recovery namespace indexes nothing.
        if namespace == Some(QUARANTINE_NAMESPACE) {
            return Ok(0);
        }
        let namespaces = match namespace {
            Some(namespace) => vec![namespace.to_string()],
            None => self.list_namespaces().await?,
        };

        {
            let mut index = self.lexical.write().unwrap_or_else(|e| e.into_inner());
            let mut loaded = self.lexical_loaded.write().expect("lexical loaded lock");
            for namespace in &namespaces {
                index.clear_namespace(namespace);
                loaded.remove(namespace);
            }
        }

        let mut total = 0;
        for namespace in &namespaces {
            self.ensure_lexical_loaded(namespace).await?;
            total += self
                .lexical
                .read()
                .expect("lexical index lock")
                .namespaces
                .get(namespace)
                .map(|partition| partition.len())
                .unwrap_or(0);
        }
        Ok(total)
    }

    async fn nearest_by_raw_distance(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        query: crate::traits::RawDistanceQuery,
    ) -> Result<Vec<crate::traits::RawDistanceCandidate>> {
        self.nearest_page_by_raw_distance(namespace, vector, query)
            .await
            .map(|page| page.rows)
    }

    async fn nearest_page_by_raw_distance(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        query: crate::traits::RawDistanceQuery,
    ) -> Result<crate::traits::RawDistancePage> {
        // `#8`: quarantined rows never compete as dedup candidates.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(crate::traits::RawDistancePage {
                rows: Vec::new(),
                exhausted: true,
            });
        }
        // This path runs ARRAY_DISTANCE too. The marker and sidecar checks
        // must share the query's store turn, otherwise a concurrent first
        // marker write can change the embedding space in between (#457
        // re-review).
        let identity_gate = self.identity_gate();
        let scope = query.scope;
        let limit = query.limit;
        let namespace = namespace.to_string();
        let is_procedure_scope =
            matches!(scope, crate::traits::DedupCandidateScope::Procedure { .. });
        let is_task_scope = matches!(scope, crate::traits::DedupCandidateScope::Task);
        let proc_trigger = match &scope {
            crate::traits::DedupCandidateScope::Procedure { trigger } => Some(trigger.clone()),
            _ => None,
        };

        self.with_conn(move |conn| {
            identity_gate.check(conn, true)?;
            let safe_ns = escape_ladybug_string(&namespace);
            let vec_str = cypher_float_array(&vector);
            let now = chrono::Utc::now().timestamp();
            // ns-748: dedup candidates must honor active-generation/scoped-row
            // filtering so superseded or staged/unpublished rows cannot block
            // writes or be linked as existing memories.
            let active = ActiveGenerations::read_checked(conn, &namespace)?;

            const FETCH_MULTIPLIER: usize = 10;
            let fetch_limit = limit.max(1).saturating_mul(FETCH_MULTIPLIER);

            // Excluded memory types for Domain scope (structural + task + procedure + symbol/code_ast).
            // Procedure scope restricts to memory_type = 'procedure' instead.
            let excluded_types_str = if is_procedure_scope || is_task_scope {
                // exclude everything; we filter to procedure in Rust + SQL
                String::new()
            } else {
                let mut excluded = STRUCTURAL_MEMORY_TYPES
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>();
                excluded.push("task".to_string());
                excluded.push("procedure".to_string());
                excluded.push("symbol".to_string());
                excluded.push("code_ast".to_string());
                excluded
                    .iter()
                    .map(|t| format!("'{}'", t))
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            let type_filter = if is_procedure_scope {
                "AND m.memory_type = 'procedure'".to_string()
            } else if is_task_scope {
                format!("AND m.memory_type = 'task' AND {}", task_not_done_sql())
            } else {
                format!("AND NOT m.memory_type IN [{}]", excluded_types_str)
            };

            // The task scope also returns the stored vector, for its length.
            let embedding_column = if is_task_scope { ", m.embedding" } else { "" };
            let search_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' {} RETURN m.id, array_distance(m.embedding, {}) AS dist, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata{} ORDER BY dist ASC, m.id ASC LIMIT {}",
                safe_ns, type_filter, vec_str, embedding_column, fetch_limit
            );

            let result = conn.query(&search_query)?;
            let mut out = Vec::new();
            let mut sql_rows = 0usize;
            let mut stopped_at_limit = false;
            for row in result {
                if out.len() >= limit {
                    stopped_at_limit = true;
                    break;
                }
                sql_rows += 1;
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let distance: f32 = match &row[1] {
                    lbug::Value::Float(f) if f.is_finite() && *f >= 0.0 => *f,
                    lbug::Value::Double(d) if d.is_finite() && *d >= 0.0 => *d as f32,
                    _ => continue,
                };
                let content: String = format!("{}", row[2]);
                let user_id: String = format!("{}", row[3]);
                let memory_type: String = format!("{}", row[4]);
                let agent_name: String = format!("{}", row[5]);
                let location: String = format!("{}", row[6]);
                let location_lines: String = format!("{}", row[7]);
                let metadata_str: String = format!("{}", row[8]);
                let metadata_val: Value =
                    parse_metadata_or_warn(&metadata_str, "metadata");

                // Lifecycle filters (Rust side).
                if !raw_distance_row_passes(
                    &id,
                    &namespace,
                    &user_id,
                    &memory_type,
                    &metadata_val,
                    &active,
                    now,
                ) || is_done_task(&memory_type, &metadata_val)
                {
                    continue;
                }

                // Procedure scope: trigger match, not lapsed, not spent.
                if is_procedure_scope {
                    let trig_ok = proc_trigger
                        .as_ref()
                        .map(|t| {
                            metadata_val
                                .get("trigger")
                                .and_then(|v| v.as_str())
                                .map(|s| s == t)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if !trig_ok {
                        continue;
                    }
                    // lapsed?
                    if is_retired_at(&metadata_val, now) {
                        continue;
                    }
                    // spent?
                    if let Some(rf) = metadata_val.get("remaining_fires") {
                        if !rf.is_null() && rf.as_i64() == Some(0) {
                            continue;
                        }
                    }
                }

                let stored_norm = if is_task_scope {
                    let stored = vector_from_value(&row[9])?;
                    Some(stored.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>().sqrt() as f32)
                } else {
                    None
                };

                out.push(crate::traits::RawDistanceCandidate {
                    id,
                    raw_distance: distance,
                    payload: MemoryPayload {
                        content,
                        user_id,
                        memory_type,
                        agent_name: if agent_name == "unknown" || agent_name.is_empty() {
                            None
                        } else {
                            Some(agent_name)
                        },
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                    stored_norm,
                });
            }
            // Both conditions: the SQL fetch came back short of its cap (no
            // row hidden by the cut) and the row limit did not stop the scan.
            let exhausted = sql_rows < fetch_limit && !stopped_at_limit;
            Ok(crate::traits::RawDistancePage {
                rows: out,
                exhausted,
            })
        })
        .await
    }

    async fn task_row_still_eligible(
        &self,
        namespace: &str,
        id: &str,
    ) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(None);
        }
        // The row's vector is compared with a query embedding, so the same
        // identity gate as the lookup runs in this store turn.
        let identity_gate = self.identity_gate();
        let namespace = namespace.to_string();
        let id = id.to_string();
        self.with_conn(move |conn| {
            identity_gate.check(conn, true)?;
            let active = ActiveGenerations::read_checked(conn, &namespace)?;
            let now = chrono::Utc::now().timestamp();
            task_row_still_eligible_in_conn(conn, &namespace, &id, &active, now)
        })
        .await
    }

    async fn find_active_exact_content(
        &self,
        namespace: &str,
        exact_content: &str,
        scope: crate::traits::DedupCandidateScope,
    ) -> Result<Vec<crate::traits::ExactContentCandidate>> {
        // `#8`: quarantined rows never compete as duplicate-content candidates.
        // The exact-content lookup has no task filter; refuse the scope
        // rather than answer it as Domain.
        crate::traits::refuse_task_scope(&scope)?;
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let is_procedure_scope =
            matches!(scope, crate::traits::DedupCandidateScope::Procedure { .. });
        let proc_trigger = match &scope {
            crate::traits::DedupCandidateScope::Procedure { trigger } => Some(trigger.clone()),
            _ => None,
        };
        let namespace = namespace.to_string();
        let exact_content = exact_content.to_string();
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_content = escape_ladybug_string(&exact_content);
            let now = chrono::Utc::now().timestamp();
            // ns-748: dedup candidates must honor active-generation/scoped-row
            // filtering so superseded or staged/unpublished rows cannot block
            // writes or be linked as existing memories.
            let active = ActiveGenerations::read_checked(conn, &namespace)?;

            let type_filter = if is_procedure_scope {
                "AND m.memory_type = 'procedure'".to_string()
            } else {
                let mut excluded = STRUCTURAL_MEMORY_TYPES
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>();
                excluded.push("task".to_string());
                excluded.push("procedure".to_string());
                excluded.push("symbol".to_string());
                excluded.push("code_ast".to_string());
                let s = excluded.iter().map(|t| format!("'{}'", t)).collect::<Vec<_>>().join(", ");
                format!("AND NOT m.memory_type IN [{}]", s)
            };

            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.content = '{}' {} RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata",
                safe_ns, safe_content, type_filter
            );
            let result = conn.query(&query)?;
            let mut out = Vec::new();
            for row in result {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let content: String = format!("{}", row[1]);
                let user_id: String = format!("{}", row[2]);
                let memory_type: String = format!("{}", row[3]);
                let agent_name: String = format!("{}", row[4]);
                let location: String = format!("{}", row[5]);
                let location_lines: String = format!("{}", row[6]);
                let metadata_str: String = format!("{}", row[7]);
                let metadata_val: Value =
                    parse_metadata_or_warn(&metadata_str, "metadata");

                if is_retired_at(&metadata_val, now) {
                    continue;
                }
                if is_archived(&metadata_val) {
                    continue;
                }
                if is_mesh_conflicting(&metadata_val) {
                    continue;
                }
                if crate::registry::is_registry_row(&metadata_val) {
                    continue;
                }
                if memory_type != "procedure" && user_id == "auto-ingestor" {
                    continue;
                }
                // ns-748: exclude superseded/staged-unpublished scoped rows.
                if !active.reaches(&id, &namespace, &memory_type, &metadata_val) {
                    continue;
                }

                if is_procedure_scope {
                    let trig_ok = proc_trigger
                        .as_ref()
                        .map(|t| {
                            metadata_val
                                .get("trigger")
                                .and_then(|v| v.as_str())
                                .map(|s| s == t)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if !trig_ok {
                        continue;
                    }
                    if is_retired_at(&metadata_val, now) {
                        continue;
                    }
                    if let Some(rf) = metadata_val.get("remaining_fires") {
                        if !rf.is_null() && rf.as_i64() == Some(0) {
                            continue;
                        }
                    }
                }

                out.push(crate::traits::ExactContentCandidate {
                    id,
                    payload: MemoryPayload {
                        content,
                        user_id,
                        memory_type,
                        agent_name: if agent_name == "unknown" || agent_name.is_empty() {
                            None
                        } else {
                            Some(agent_name)
                        },
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                });
            }
            Ok(out)
        })
        .await
    }

    async fn delete(&self, namespace: &str, id: &str) -> Result<()> {
        self.delete_body(namespace, id).await
    }

    async fn relocate(&self, id: &str, from: &str, to: &str) -> Result<RelocateOutcome> {
        self.relocate_body(id, from, to).await
    }

    async fn export_database(&self, dir: &str) -> Result<()> {
        let dir = std::path::PathBuf::from(dir);
        let source = self.local_path.clone();
        // Checkpoint first so the snapshot cannot miss writes still in the
        // WAL. The engine's EXPORT DATABASE is not used: it SIGSEGVd in
        // lbug 0.20.4's planner on every store (planExportTableData ->
        // std::__format on a dangling string_view). Revalidated on lbug
        // 0.22.3: EXPORT DATABASE of a fixture store succeeded (Linux
        // x86_64); the file copy below remains the snapshot mechanism.
        //
        // The turn is held across the CHECKPOINT and every file copy, so a
        // writer of this process cannot interleave a write between the
        // flush and the copies (issue #95). It cannot travel through
        // `with_conn`: that takes `write_lock` itself, and tokio's Mutex
        // is not reentrant — so the turn is acquired here, handed to the
        // blocking task through `write_owning_turn`, and kept for the
        // copies below. An external writer (another process, or the same
        // store without this instance's lock) can still mutate the source
        // mid-copy; the metadata bracket on the copy catches that.
        // Decided before the turn, as in `checkpoint`: a busy store must not
        // hide a latched skip behind a busy error (#211).
        if self.checkpoints.skips_before_admission() {
            anyhow::bail!("{}", self.checkpoints.skip_message());
        }
        let mut turn = self
            .acquire_write_turn_within(
                "exporting the database",
                write_turn_budget(),
                std::panic::Location::caller(),
            )
            .await?;
        let started = std::time::Instant::now();
        let latch = self.checkpoints.clone();
        let checkpoint_run: CheckpointRun = {
            let (returned, outcome) = Self::write_owning_turn(
                self.db.clone(),
                latch.clone(),
                None,
                turn,
                None,
                move |conn| Ok(guarded_checkpoint(conn, &latch)),
            )
            .await?;
            turn = returned;
            outcome?
        };
        match checkpoint_run {
            // A skip is not a failed checkpoint: nothing was attempted (#211).
            CheckpointRun::Skipped => {
                anyhow::bail!("{}", self.checkpoints.skip_message());
            }
            CheckpointRun::Attempted(result) => {
                crate::storage::snapshot::record_checkpoint_outcome(
                    &self.local_path,
                    started.elapsed().as_millis() as u64,
                    result.is_ok(),
                );
                result?;
            }
        }
        // Still held: no writer of this process reaches the copies below.
        let _write_guard = turn;

        Self::export_database_files_with_provenance(&source, &dir, true)
    }

    async fn checkpoint(&self) -> Result<()> {
        // Cleared first: a write that lands while the engine is flushing must
        // survive, and clearing afterwards would drop its mark.
        let had_writes = self.dirty.take();

        if self.checkpoints.skips_before_admission() {
            if had_writes {
                self.dirty.mark();
            }
            anyhow::bail!("{}", self.checkpoints.skip_message());
        }

        // The duration and success of every real checkpoint is recorded so
        // `compute_storage_status` reports actual hygiene, not constants.
        let started = std::time::Instant::now();
        let latch = self.checkpoints.clone();
        let run = self
            .with_conn(move |conn| Ok(guarded_checkpoint(conn, &latch)))
            .await;
        let outcome = match run {
            // The latch skipped it: no CHECKPOINT ran, so nothing is recorded
            // as a failed one. The latch counted the skip itself (#211).
            Ok(CheckpointRun::Skipped) => {
                if had_writes {
                    self.dirty.mark();
                }
                anyhow::bail!("{}", self.checkpoints.skip_message());
            }
            Ok(CheckpointRun::Attempted(result)) => {
                crate::storage::snapshot::record_checkpoint_outcome(
                    &self.local_path,
                    started.elapsed().as_millis() as u64,
                    result.is_ok(),
                );
                result
            }
            // A checkpoint the engine refused to even start is a failed
            // attempt in the same accounting as one that failed inside it.
            Err(e) => {
                crate::storage::snapshot::record_checkpoint_outcome(
                    &self.local_path,
                    started.elapsed().as_millis() as u64,
                    false,
                );
                Err(e)
            }
        };

        if outcome.is_err() && had_writes {
            self.dirty.mark();
        }
        outcome
    }

    fn is_dirty(&self) -> bool {
        self.dirty.is_set()
    }

    async fn list_edges(&self, namespace: &str) -> Result<Vec<ProvenancedEdge>> {
        LadybugStore::list_edges(self, namespace).await
    }

    async fn reconcile_contains_parents(
        &self,
        namespace: &str,
        child: &str,
        keep: &[String],
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "containment edge reconciliation")?;
        reject_embedded_namespace(namespace, "containment edge reconciliation")?;
        let namespace = namespace.to_string();
        let child = child.to_string();
        let keep = keep.to_vec();
        // Preflight stale edges and metadata size so WAL admission is
        // conservative for unbounded stale deletions + metadata rewrite.
        // Read errors propagate rather than shrinking the estimate.
        let stale_parents = self
            .stale_contains_parent_ids_for_estimate(&namespace, &child, &keep)
            .await?;
        let metadata_len = self.metadata_len_for_estimate(&namespace, &child).await?;
        let mut sized: Vec<&str> = vec![&namespace, &child];
        sized.extend(keep.iter().map(String::as_str));
        sized.extend(stale_parents.iter().map(String::as_str));
        let incoming = estimate_maintenance_wal_bytes(&sized, stale_parents.len().max(1) as usize)
            .saturating_add(metadata_len);
        self.write_with_deadline_within_cap(
            "reconciling containment edges",
            Some(incoming),
            move |conn| reconcile_contains_parents_on(conn, &namespace, &child, &keep),
        )
        .await
    }

    async fn reconcile_declared_edges(
        &self,
        namespace: &str,
        id: &str,
        rel_type: &str,
        keep: &[String],
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "declared-edge reconciliation")?;
        reject_embedded_namespace(namespace, "declared-edge reconciliation")?;
        let namespace = namespace.to_string();
        let id = id.to_string();
        let rel_type = rel_type.to_string();
        let keep = keep.to_vec();
        // A reconcile rewrites provenance metadata and can re-add retained
        // bindings; pay for every edge before the write (#453 follow-up).
        // The rewrite serializes the row's whole metadata column, so the
        // existing metadata length pays too, not only the edge targets.
        let incoming = estimate_edge_targets_bytes(&rel_type, &id, keep.iter().map(String::as_str))
            .saturating_add(self.metadata_len_for_estimate(&namespace, &id).await?);
        self.write_with_deadline_within_cap(
            "reconciling declared edges",
            Some(incoming),
            move |conn| reconcile_declared_edges_on(conn, &namespace, &id, &rel_type, &keep),
        )
        .await
    }

    async fn rebind_declared_edges(
        &self,
        namespace: &str,
        id: &str,
        rel_type: &str,
        declared: &[String],
        keep: &[String],
    ) -> Result<usize> {
        self.rebind_declared_edges_body(namespace, id, rel_type, declared, keep)
            .await
    }

    async fn relink_edges(&self, namespace: &str, source_key: &str) -> Result<usize> {
        self.relink_edges_body(namespace, source_key).await
    }

    async fn clear_ingested(&self, namespace: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "clearing ingested rows")?;
        reject_embedded_namespace(namespace, "clearing ingested rows")?;
        let namespace = namespace.to_string();
        let index_namespace = namespace.clone();
        let safe_ns = escape_ladybug_string(&namespace);
        let predicate = format!("m.namespace = '{safe_ns}' AND m.user_id = 'auto-ingestor'");
        let (rows, edges) = self.count_delete_targets(&predicate).await?;
        // Strict admission: bulk ingest deletion is not a remedy for a full
        // store. Only raising the cap or a specific-id delete is supported.
        let incoming = estimate_bulk_delete_bytes(&[&namespace], rows, edges);
        let outcome = self.write_with_deadline_within_cap(
            "clearing the ingested rows",
            Some(incoming),
            move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);

            // Every row the ingester owns: the AST symbols and the directory/file
            // nodes too, since ingestion rebuilds the whole structure for a namespace
            let query = format!("MATCH (m:Memory) WHERE m.namespace = '{}' AND m.user_id = 'auto-ingestor' DETACH DELETE m", safe_ns);
            conn.query(&query)?;
            Ok(())
            },
        )
        .await;
        if outcome.is_ok() {
            self.lexical_remove_where(&index_namespace, |doc| doc.user_id == "auto-ingestor");
        }
        outcome
    }

    async fn begin_generation(&self, namespace: &str, source_key: &str) -> Result<u64> {
        self.begin_generation_body(namespace, source_key).await
    }

    async fn publish_generation(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<()> {
        self.publish_generation_body(namespace, source_key, generation)
            .await
    }

    async fn supports_atomic_publication(&self) -> bool {
        true
    }

    async fn publish_generation_cas(
        &self,
        namespace: &str,
        source_key: &str,
        expected: u64,
        target: u64,
        pending: bool,
    ) -> Result<Option<u64>> {
        let published = self
            .publish_generation_cas_versioned(namespace, source_key, expected, 0, target, pending)
            .await?;
        Ok(published.map(|(displaced, _)| displaced))
    }

    async fn publish_generation_cas_versioned(
        &self,
        namespace: &str,
        source_key: &str,
        expected: u64,
        expected_version: u64,
        target: u64,
        pending: bool,
    ) -> Result<Option<(u64, u64)>> {
        self.publish_generation_cas_versioned_body(
            namespace,
            source_key,
            expected,
            expected_version,
            target,
            pending,
        )
        .await
    }

    async fn relink_committed_for(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<bool> {
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            namespace, source_key,
        ));
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        // A relink that timed out may still own the writer turn in its blocking
        // worker. An unbounded read here would hang the ingest behind it, so
        // the status probe shares the write deadline and reports an error when
        // the answer cannot be obtained.
        bounded(
            "checking whether a relink committed",
            write_timeout(),
            true,
            self.with_conn(move |conn| {
                let read = format!(
                    "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.relink_pending, g.stage_lease_id, g.namespace, g.source_key"
                );
                let Some(row) = conn.query(&read)?.next().map(|r| r.row_result()).transpose()? else {
                    return Ok(false);
                };
                if format!("{}", row[2]) != namespace || format!("{}", row[3]) != source_key {
                    anyhow::bail!(
                        "lease provenance mismatch: '{namespace}'/'{source_key}' cannot read the relink status of a pointer owned by '{}'/'{}'",
                        row[2],
                        row[3]
                    );
                }
                if format!("{}", row[0]).eq_ignore_ascii_case("true") {
                    return Ok(false);
                }
                // A pre-lease pointer carries NULL in the added column; its
                // owner columns are the only provenance it has.
                if matches!(row[1], lbug::Value::Null(_)) {
                    return Ok(false);
                }
                let expected = crate::parser::generation::stage_lease_id(
                    &namespace, &source_key, generation,
                );
                Ok(format!("{}", row[1]) == expected)
            }),
        )
        .await
    }

    async fn recover_pending_relink(&self, namespace: &str, source_key: &str) -> Result<usize> {
        reject_quarantine_namespace(namespace, "recovering a pending relink")?;
        reject_embedded_namespace(namespace, "recovering a pending relink")?;
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            &namespace,
            &source_key,
        ));
        let read_ns = namespace.clone();
        let read_sk = source_key.clone();
        let pending = self
            .with_conn(move |conn| {
                let read = format!(
                    "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.relink_pending, g.stage_lease_id, g.active_generation, g.namespace, g.source_key"
                );
                let Some(row) = conn.query(&read)?.next().map(|r| r.row_result()).transpose()? else {
                    return Ok(false);
                };
                // An added lease column reads as NULL on rows created before
                // it existed; that is the same legacy case as an empty lease.
                let stored_lease = if matches!(row[1], lbug::Value::Null(_)) {
                    String::new()
                } else {
                    format!("{}", row[1])
                };
                let stored_ns = format!("{}", row[3]);
                let stored_sk = format!("{}", row[4]);
                // Validate the owner on EVERY use, not just when the marker is
                // pending. A lookalike pair shares the pointer key and would
                // otherwise publish over the real owner's tree as soon as a
                // relink happened to leave the marker clear.
                if stored_ns.is_empty() && stored_sk.is_empty() && stored_lease.is_empty() {
                    // A pre-lease, unattributed pointer has no work to recover.
                    return Ok(false);
                }
                if stored_ns != read_ns || stored_sk != read_sk {
                    anyhow::bail!(
                        "lease provenance mismatch: '{read_ns}'/'{read_sk}' cannot recover a pending relink owned by '{stored_ns}'/'{stored_sk}'"
                    );
                }
                // A clear marker means the last relink completed. An older
                // writer may have published a new generation without touching
                // the lease column; with matching owner columns that row is
                // compatible and has no pending work to replay.
                if !format!("{}", row[0]).eq_ignore_ascii_case("true") {
                    return Ok(false);
                }
                if stored_lease.is_empty() {
                    // A pre-lease pointer: owner columns are its provenance.
                    return Ok(true);
                }
                let active = format!("{}", row[2]).parse::<i64>().unwrap_or(0).max(0) as u64;
                let expected = crate::parser::generation::stage_lease_id(
                    &read_ns, &read_sk, active,
                );
                if stored_lease != expected {
                    anyhow::bail!(
                        "lease provenance mismatch: stage lease does not belong to the active generation for '{read_ns}'/'{read_sk}'"
                    );
                }
                Ok(true)
            })
            .await?;
        if !pending {
            return Ok(0);
        }
        // A crash after publication but before relinking leaves the marker set.
        // Replay the declarations against the now-active generation before any
        // new ingest stages rows over them.
        self.relink_edges(&namespace, &source_key).await
    }

    async fn abort_generation(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<()> {
        self.abort_generation_body(namespace, source_key, generation)
            .await
    }

    async fn active_generation(&self, namespace: &str, source_key: &str) -> Result<u64> {
        // `#8`: quarantine has no ingest pointers.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(0);
        }
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        self.with_conn(move |conn| Ok(active_generation_of_source(conn, &namespace, &source_key)))
            .await
    }

    async fn active_generations(&self, namespace: &str) -> Result<std::collections::HashSet<u64>> {
        self.active_generations_public(namespace).await
    }

    async fn active_generation_snapshot(&self, namespace: &str) -> Result<Vec<(String, u64, u64)>> {
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace = namespace.to_string();
        self.read_with_turn_within(
            "reading active generation snapshot",
            READ_TURN_BUDGET,
            move |conn| active_generation_snapshot_of(conn, &namespace),
        )
        .await
    }

    async fn generation_nodes(&self, namespace: &str, generation: u64) -> Result<Vec<String>> {
        // `#8`: quarantine has no generations.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            let prefix = crate::parser::ingest::generation_scoped_id(&namespace, generation, "");
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id STARTS WITH '{}' RETURN m.id",
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&prefix)
            );
            let rows = conn.query(&query)?;
            let mut ids = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                ids.push(format!("{}", row[0]));
            }
            Ok(ids)
        })
        .await
    }

    /// One generation's rows, narrowed by id prefix in the engine and reduced
    /// to what ingest reads. Same reachability rule as `list` (a row of a
    /// superseded generation or another namespace is skipped), but the row's
    /// content is never fetched and its metadata is parsed, summarised and
    /// dropped one row at a time. Separate from `list_rows` on purpose: that
    /// one backs `list` and `list_pinned` and must keep returning full rows.
    async fn generation_summary(
        &self,
        namespace: &str,
        generation: u64,
    ) -> Result<Vec<crate::traits::GenerationRow>> {
        // `#8`: quarantine has no generations.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            let active = ActiveGenerations::read_checked(conn, &namespace)?;
            let prefix = crate::parser::ingest::generation_scoped_id(&namespace, generation, "");
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id STARTS WITH '{}' RETURN m.id, m.memory_type, m.location, m.metadata",
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&prefix)
            );
            let result = conn.query(&query)?;
            let mut out = Vec::new();
            for row in result {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let memory_type: String = format!("{}", row[1]);
                let location: String = format!("{}", row[2]);
                let metadata_str: String = format!("{}", row[3]);
                // The same warning `list` gives for a row whose metadata does not
                // parse; the row is then read as having none.
                let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");
                if !active.reaches(&id, &namespace, &memory_type, &metadata) {
                    continue;
                }
                out.push(crate::traits::GenerationRow::from_parts(id, memory_type, location, &metadata));
            }
            Ok(out)
        })
        .await
    }

    async fn list(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        self.list_rows(namespace, user_id, memory_type, None).await
    }

    /// One store turn and one scan for every pair: the scan costs about the
    /// same however few rows match, so one scan filtered to all the pairs
    /// costs about one listing. Each pair's rows are what
    /// `list(namespace, None, Some(memory_type))` returns: `list_rows_in`
    /// gives each namespace its own generation filter and dedups and
    /// shadow-checks each type on its own, as a listing of that type alone
    /// would (a shadow check per type, only when generation-scoped rows were
    /// listed; it may run more than one query, as in `list`). A repeated
    /// pair gets its own copy of the rows.
    async fn list_typed_pairs(
        &self,
        pairs: &[(&str, &str)],
    ) -> Result<Vec<crate::traits::TypedListing>> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(n, t)| (n.to_string(), t.to_string()))
            .collect();
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let asked = pairs.clone();
        let listed = self
            .with_conn(move |conn| {
                let pairs = asked;
                // One scope per namespace, with the distinct types asked of it.
                // `_quarantine` is reachable only through the explicit recovery
                // path, as in `list_rows_where`: its pairs get empty listings.
                let mut scopes: Vec<ListScope> = Vec::new();
                for (namespace, memory_type) in &pairs {
                    if namespace == QUARANTINE_NAMESPACE {
                        continue;
                    }
                    let at = match scopes.iter().position(|s| s.namespace == *namespace) {
                        Some(at) => at,
                        None => {
                            scopes.push(ListScope {
                                namespace: namespace.clone(),
                                memory_types: Vec::new(),
                            });
                            scopes.len() - 1
                        }
                    };
                    if !scopes[at].memory_types.contains(memory_type) {
                        scopes[at].memory_types.push(memory_type.clone());
                    }
                }
                let listed = list_rows_in(conn, &scopes, Vec::new())?;
                let namespaces: Vec<String> = scopes.into_iter().map(|s| s.namespace).collect();
                Ok((namespaces, listed))
            })
            .await?;
        // Split the rows per pair after the turn is released. Each row moves
        // to its pair's listing; only a repeated pair copies an earlier one.
        let (namespaces, listed) = listed;
        let mut by_pair: HashMap<(String, String), Vec<SearchResult>> = HashMap::new();
        for (namespace, rows) in namespaces.into_iter().zip(listed) {
            for row in rows {
                by_pair
                    .entry((namespace.clone(), row.payload.memory_type.clone()))
                    .or_default()
                    .push(row);
            }
        }
        let mut out: Vec<crate::traits::TypedListing> = Vec::with_capacity(pairs.len());
        for (namespace, memory_type) in pairs {
            let key = (namespace, memory_type);
            let rows = match by_pair.remove(&key) {
                Some(rows) => rows,
                None => out
                    .iter()
                    .find(|l| l.namespace == key.0 && l.memory_type == key.1)
                    .map(|l| l.rows.clone())
                    .unwrap_or_default(),
            };
            let (namespace, memory_type) = key;
            out.push(crate::traits::TypedListing {
                namespace,
                memory_type,
                rows,
            });
        }
        Ok(out)
    }

    async fn list_pinned(&self, namespace: &str) -> Result<Vec<SearchResult>> {
        self.list_rows(namespace, None, None, Some("pinned")).await
    }

    async fn list_metadata_containing(
        &self,
        namespace: &str,
        needle: &str,
    ) -> Result<Vec<SearchResult>> {
        self.list_rows(namespace, None, None, Some(needle)).await
    }

    async fn list_marked_registry_rows(
        &self,
        namespace: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let namespace = namespace.to_string();
        let lim = limit.saturating_add(1).max(2) as i64;
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.metadata CONTAINS '\"domain_registry\"' RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata ORDER BY m.id LIMIT {lim}"
            );
            let rows = conn.query(&query).map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut out = Vec::new();
            for row in rows {
                let r = row.row_result().map_err(|e| anyhow::anyhow!("{e}"))?;
                let id = r.first().map(|v| format!("{v}")).unwrap_or_default();
                let payload = memory_payload_from_row(&r[1..]);
                out.push(crate::traits::SearchResult {
                    id,
                    score: 0.0,
                    payload,
                    evidence: None,
                });
            }
            Ok(out)
        })
        .await
    }

    /// F0342 (#746): two bounded queries instead of listing the namespace.
    /// The target row is fetched by id (so its presence is decided without a
    /// scan), then at most `limit` other task rows, ordered by id so the
    /// candidate set is deterministic. Candidates only: `related_rulings`
    /// still filters retirement, archive and relevance in Rust.
    async fn list_task_row_candidates(
        &self,
        namespace: &str,
        keep_id: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let namespace = namespace.to_string();
        let keep_id = keep_id.to_string();
        let lim = limit.max(1) as i64;
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_keep = escape_ladybug_string(&keep_id);
            let select = "m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata";
            let queries = [
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.memory_type = 'task' AND m.id = '{safe_keep}' RETURN {select} LIMIT 1"
                ),
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.memory_type = 'task' AND m.id <> '{safe_keep}' RETURN {select} ORDER BY m.id LIMIT {lim}"
                ),
            ];
            let mut out = Vec::new();
            for query in queries {
                let rows = conn.query(&query).map_err(|e| anyhow::anyhow!("{e}"))?;
                for row in rows {
                    let r = row.row_result().map_err(|e| anyhow::anyhow!("{e}"))?;
                    let id = r.first().map(|v| format!("{v}")).unwrap_or_default();
                    let payload = memory_payload_from_row(&r[1..]);
                    out.push(crate::traits::SearchResult {
                        id,
                        score: 0.0,
                        payload,
                        evidence: None,
                    });
                }
            }
            Ok(out)
        })
        .await
    }

    /// One query, at most one row back. Metadata is stored as the
    /// `serde_json` text of the row's metadata, which writes object keys
    /// unescaped, so a key's name is a substring of that text; `list_pinned`
    /// relies on the same property.
    #[cfg(test)]
    async fn any_metadata_contains(
        &self,
        namespaces: &[&str],
        memory_types: &[&str],
        needle: &str,
    ) -> Result<Option<bool>> {
        if namespaces.is_empty() || memory_types.is_empty() {
            return Ok(Some(false));
        }
        let quoted = |values: &[&str]| {
            values
                .iter()
                .map(|v| format!("'{}'", escape_ladybug_string(v)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace IN [{}] AND m.memory_type IN [{}] AND m.metadata CONTAINS '{}' RETURN m.id LIMIT 1",
            quoted(namespaces),
            quoted(memory_types),
            escape_ladybug_string(needle)
        );
        self.with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            Ok(Some(
                rows.next().map(|r| r.row_result()).transpose()?.is_some(),
            ))
        })
        .await
    }

    async fn list_excluding_types(
        &self,
        namespace: &str,
        exclude: &[&str],
        unless_metadata_mentions: &[&str],
    ) -> Result<Vec<SearchResult>> {
        if exclude.is_empty() {
            return self.list_rows_where(namespace, Vec::new()).await;
        }
        let types = exclude
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        // A NULL type would make the NOT itself NULL and drop the row, where
        // the in-memory default keeps it.
        let mut keep = vec![format!(
            "m.memory_type IS NULL OR NOT (m.memory_type IN [{}])",
            types
        )];
        for needle in unless_metadata_mentions {
            keep.push(format!(
                "m.metadata CONTAINS '{}'",
                escape_ladybug_string(needle)
            ));
        }
        // One scan with one predicate, so the rows keep the relative order the
        // unfiltered list would give them.
        self.list_rows_where(namespace, vec![format!("({})", keep.join(" OR "))])
            .await
    }

    async fn list_unqualified_ingested(&self, namespace: &str) -> Result<Vec<SearchResult>> {
        let prefix = crate::parser::ingest::qualified_id(namespace, "");
        self.list_rows_where(
            namespace,
            vec![
                "m.user_id = 'auto-ingestor'".to_string(),
                format!(
                    "NOT (m.id STARTS WITH '{}')",
                    escape_ladybug_string(&prefix)
                ),
            ],
        )
        .await
    }

    async fn get(&self, namespace: &str, id: &str) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.get_row(namespace, id, false).await
    }

    async fn get_many(
        &self,
        namespaces: &[&str],
        ids: &[String],
    ) -> Result<Vec<(String, MemoryPayload)>> {
        // The reserved `__neurostrata_migration_quarantine_408_b76e9591`
        // namespace is not bulk-readable by ordinary callers.
        let namespaces: Vec<&str> = namespaces
            .iter()
            .copied()
            .filter(|namespace| *namespace != QUARANTINE_NAMESPACE)
            .collect();
        if namespaces.is_empty() || ids.is_empty() {
            return Ok(Vec::new());
        }
        let quoted = |items: Vec<&str>| {
            items
                .iter()
                .map(|s| format!("'{}'", escape_ladybug_string(s)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        // Include both the requested qualified ids and their legacy bare
        // identities so a caller reading by qualified id sees the row its
        // qualified upsert actually wrote.
        let mut lookup_ids = ids.to_vec();
        // Keep the caller's ids as the identity of the result: a qualified
        // request resolved onto a legacy bare row must still come back under
        // the id the caller asked for, or task cleanup cannot correlate the
        // row with its task-block entry. A row asked for under both spellings
        // comes back under each, so a caller checking either finds it. A
        // failed alias lookup fails the read: a missing row would read as no
        // row at all, and callers keep text for ids that name no row.
        let mut requested_for: HashMap<String, Vec<String>> = HashMap::new();
        for id in ids {
            requested_for
                .entry(id.clone())
                .or_default()
                .push(id.clone());
            for namespace in &namespaces {
                if let Some(aliased) = self.resolve_legacy_alias(namespace, id).await? {
                    if aliased != *id {
                        requested_for
                            .entry(aliased.clone())
                            .or_default()
                            .push(id.clone());
                        lookup_ids.push(aliased);
                    }
                }
            }
        }
        for spellings in requested_for.values_mut() {
            spellings.sort();
            spellings.dedup();
        }
        let mut seen = HashSet::new();
        lookup_ids.retain(|id| seen.insert(id.clone()));
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace IN [{}] AND m.id IN [{}] RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata",
            quoted(namespaces),
            quoted(lookup_ids.iter().map(String::as_str).collect()),
        );
        self.with_conn(move |conn| {
            let mut out = Vec::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                let metadata_str = format!("{}", row[7]);
                let metadata = parse_metadata_or_warn(&metadata_str, "metadata");
                let stored_id = format!("{}", row[0]);
                let payload = MemoryPayload {
                    content: format!("{}", row[1]),
                    user_id: format!("{}", row[2]),
                    memory_type: format!("{}", row[3]),
                    agent_name: Some(format!("{}", row[4])),
                    location: format!("{}", row[5]),
                    location_lines: format!("{}", row[6]),
                    metadata,
                };
                let returned_ids = requested_for
                    .get(&stored_id)
                    .cloned()
                    .unwrap_or_else(|| vec![stored_id]);
                for returned_id in returned_ids {
                    out.push((returned_id, payload.clone()));
                }
            }
            Ok(out)
        })
        .await
    }

    async fn list_namespaces(&self) -> Result<Vec<String>> {
        self.with_conn(move |conn| {
            let query = "MATCH (m:Memory) RETURN DISTINCT m.namespace AS ns;";
            let result = conn.query(query)?;

            let mut namespaces = Vec::new();
            for row in result {
                let row = row.row_result()?;
                if let lbug::Value::String(ns) = row[0].clone() {
                    // Reserved migration namespace: never advertised to
                    // ordinary callers as a tenant namespace.
                    if ns != QUARANTINE_NAMESPACE {
                        namespaces.push(ns);
                    }
                }
            }

            Ok(namespaces)
        })
        .await
    }

    async fn export_graph(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> Result<serde_json::Value> {
        self.export_graph_body(
            include_retired,
            include_archived,
            project_contexts,
            anchor_override,
        )
        .await
    }

    /// Retrieval bumps a counter, so it has to cost about what a counter costs.
    /// Routing it through get() and upsert() rewrote the entire row -- its
    /// 768-float embedding included -- and re-ran every edge MERGE, five times
    /// per search, fire and forget. Later writes queued behind that burst: a
    /// delete issued with no pause after a search took 154s where an idle one
    /// takes none (bead neurostrata-3fi.6). Touch one column instead.
    async fn increment_access_count(&self, namespace: &str, id: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "an access-count increment")?;
        reject_embedded_namespace(namespace, "an access-count increment")?;
        let namespace = namespace.to_string();
        let id = id.to_string();
        // #453: retrieval rewrites a metadata column, so this is a metered
        // write too -- it cannot bypass the store cap as maintenance.
        let metadata_len = self.metadata_len_for_estimate(&namespace, &id).await?;
        let incoming = estimate_field_row_bytes(&[&namespace, &id]).saturating_add(metadata_len);
        self.write_with_deadline_within_cap("counting a read", Some(incoming), move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_id = escape_ladybug_string(&id);

            let read = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' RETURN m.metadata",
                safe_ns, safe_id
            );
            let mut result = conn.query(&read)?;
            let current = match result.next() {
                Some(row) => match row.row_result() {
                    Ok(row) => format!("{}", row[0]),
                    Err(e) => return Err(e),
                },
                None => return Ok(()),
            };

            let write = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' SET m.metadata = '{}'",
                safe_ns,
                safe_id,
                escape_ladybug_string(&bump_access_count(&current))
            );
            conn.query(&write)?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod link_origin_tests;

use lbug::Connection;

/// Recheck a legacy-shaped address inside the write turn. The owner check can
/// go stale when another caller deletes the row first; without this a write
/// could recreate a row whose shape new writes refuse. The check is scoped to
/// the namespace that asked: a same-id row owned elsewhere is a collision, not
/// permission to update it.
pub(super) fn legacy_row_still_present(
    conn: &Connection,
    namespace: &str,
    id: &str,
) -> Result<bool> {
    let query = format!(
        "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) RETURN m LIMIT 1",
        escape_ladybug_string(id),
        escape_ladybug_string(namespace)
    );
    let mut result = conn.query(&query)?;
    Ok(result.next().map(|r| r.row_result()).transpose()?.is_some())
}

impl crate::traits::AsAny for LadybugStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A zero vector of `dimensions` floats, decimal-formatted for the engine's
/// `ARRAY_DISTANCE` binder (R16) -- the shape structural nodes store.
pub(super) fn zero_vector_str(dimensions: usize) -> String {
    format!("[{}]", vec!["0.0"; dimensions].join(","))
}

/// Materialises a stub `file` node for a `GOVERNS` target that does not exist
/// yet (spec §3.2). The stub carries the legacy two-segment qualified id
/// (`namespace::path`), so `logical_path_of` still recovers the bare path a
/// rule names, and a later ingest replaces it. `ON CREATE` only: an existing
/// node is never overwritten.
pub(super) fn materialize_stub_file_node(
    conn: &Connection,
    namespace: &str,
    declared: &str,
    zero_vec: &str,
) -> Result<String> {
    // A declaration that names a directory carries a trailing slash (the same
    // convention `KnownIds::resolve` already honours); an unindexed ancestor
    // directory must materialise as `directory` so the graph-read's
    // `AncestorDirectory` match finds it.
    let is_directory = declared.ends_with('/');
    let node_path = crate::parser::ingest::normalize_node_path(declared);
    if node_path.is_empty() {
        anyhow::bail!("cannot materialise a stub node for an empty path");
    }
    let stub_id = crate::parser::ingest::qualified_id(namespace, &node_path);
    let safe_id = escape_ladybug_string(&stub_id);
    let safe_ns = escape_ladybug_string(namespace);
    let safe_location = escape_ladybug_string(&node_path);
    // `#7`: never adopt an id a quarantined row already holds. The MERGE is
    // keyed by id alone, so it would otherwise silently keep a recovery-only
    // row as a live edge endpoint (and `ON CREATE` would not even run).
    let quarantine_probe = format!(
        "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.id LIMIT 1",
        safe_id,
        escape_ladybug_string(QUARANTINE_NAMESPACE)
    );
    if conn
        .query(&quarantine_probe)?
        .next()
        .map(|r| r.row_result())
        .transpose()?
        .is_some()
    {
        anyhow::bail!(
            "refusing to materialise stub '{stub_id}': that id belongs to a quarantined row"
        );
    }
    let memory_type = if is_directory { "directory" } else { "file" };
    let metadata = serde_json::json!({ "stub": true, "absolute_path": node_path });
    let safe_metadata = escape_ladybug_string(&serde_json::to_string(&metadata)?);
    let query = format!(
        "MERGE (m:Memory {{id: '{}'}}) ON CREATE SET m.namespace = '{}', m.content = '', m.user_id = 'auto-ingestor', m.memory_type = '{}', m.agent_name = 'neurostrata-stub', m.location = '{}', m.location_lines = '', m.metadata = '{}', m.embedding = {}",
        safe_id, safe_ns, memory_type, safe_location, safe_metadata, zero_vec
    );
    conn.query(&query)?;
    Ok(stub_id)
}

/// Deletes stub nodes (`agent_name = 'neurostrata-stub'`) whose logical path is
/// now held by the published generation, so a placeholder never shadows the
/// real ingested node that replaced it.
pub(super) fn retire_replaced_stubs(
    conn: &Connection,
    namespace: &str,
    active_paths: &std::collections::HashSet<String>,
) -> Result<usize> {
    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.agent_name = 'neurostrata-stub' RETURN m.id",
        escape_ladybug_string(namespace)
    );
    let rows = conn.query(&query)?;
    let mut stubs = Vec::new();
    for row in rows {
        let row = row.row_result()?;
        let id = format!("{}", row[0]);
        let path = crate::parser::ingest::logical_path_of(&id);
        if active_paths.contains(path) {
            stubs.push(id);
        }
    }
    let mut removed = 0usize;
    for id in stubs {
        let del = format!(
            "MATCH (m:Memory {{id: '{}'}}) DETACH DELETE m",
            escape_ladybug_string(&id)
        );
        conn.query(&del)?;
        removed += 1;
    }
    Ok(removed)
}

/// `task_row_still_eligible` inside a store turn, with the turn's active
/// generations and clock. Reached only from tests until a caller uses
/// `task_row_still_eligible`.
#[cfg_attr(not(test), allow(dead_code))]
fn task_row_still_eligible_in_conn(
    conn: &Connection,
    namespace: &str,
    id: &str,
    active: &ActiveGenerations,
    now: i64,
) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' AND m.memory_type = 'task' RETURN m.embedding, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata LIMIT 1",
        escape_ladybug_string(namespace),
        escape_ladybug_string(id)
    );
    let mut result = conn.query(&query)?;
    let Some(row) = result.next().map(|r| r.row_result()).transpose()? else {
        return Ok(None);
    };
    let vec = vector_from_value(&row[0])?;
    // A row with no embedding, or a non-finite value in it, has no usable
    // distance, so the lookup never returns it; the re-read treats it the
    // same way.
    if vec.is_empty() || !vec.iter().all(|x| x.is_finite()) {
        return Ok(None);
    }
    let content: String = format!("{}", row[1]);
    let user_id: String = format!("{}", row[2]);
    let memory_type: String = format!("{}", row[3]);
    let agent_name: String = format!("{}", row[4]);
    let location: String = format!("{}", row[5]);
    let location_lines: String = format!("{}", row[6]);
    let metadata_str: String = format!("{}", row[7]);
    let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");
    if !raw_distance_row_passes(
        id,
        namespace,
        &user_id,
        &memory_type,
        &metadata,
        active,
        now,
    ) || is_done_task(&memory_type, &metadata)
    {
        return Ok(None);
    }
    Ok(Some((
        vec,
        MemoryPayload {
            content,
            user_id,
            memory_type,
            agent_name: if agent_name == "unknown" || agent_name.is_empty() {
                None
            } else {
                Some(agent_name)
            },
            location,
            location_lines,
            metadata,
        },
    )))
}

/// The query condition that drops done task rows before a task query's
/// LIMIT, so they never take a row of the page. A task's status has no column
/// of its own yet; it lives in the metadata JSON, matched as the compact text
/// the store writes ([`crate::task::machine::Status::metadata_text`]). A row
/// in another layout passes here and is dropped by [`is_done_task`]. The text
/// under another key also matches; such a task is left out, which only misses
/// a match.
fn task_not_done_sql() -> String {
    format!(
        "(m.metadata IS NULL OR NOT m.metadata CONTAINS '{}')",
        escape_ladybug_string(&crate::task::machine::Status::Done.metadata_text())
    )
}

/// Whether a row is a done task, read from its parsed status: both Task-scope
/// reads drop it, which also catches a layout the query's text match misses.
fn is_done_task(memory_type: &str, metadata: &Value) -> bool {
    memory_type == "task"
        && crate::task::gate::task_status_of(metadata) == crate::task::machine::Status::Done
}
