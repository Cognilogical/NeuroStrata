use super::bare_id_of;
use super::edge_specs;
use super::escape_ladybug_string;
#[cfg(test)]
use super::estimate_bulk_delete_bytes;
use super::estimate_maintenance_wal_bytes;
use super::exact_target_exists;
use super::explain_engine_error;
use super::failed_id_ref;
use super::hygiene_partial_error;
use super::hygiene_repair_chunk;
use super::hygiene_target_resolves;
use super::is_archived;
use super::is_retired_at;
use super::linked_nodes;
use super::parse_metadata_or_warn;
use super::plan_hygiene_row;
use super::reject_embedded_namespace;
use super::reject_quarantine_namespace;
use super::relation_key;
use super::resolve_declared_targets;
use super::short_id_names_one;
use super::split_scoped_id;
use super::table_exists_checked;
use super::ActiveGenerations;
use super::Connection;
use super::EdgeSpec;
use super::HashMap;
use super::HashSet;
use super::HygieneRow;
use super::HygieneTarget;
use super::HygieneWrite;
use super::LadybugStore;
use super::LinkedNodes;
use super::MemoryPayload;
use super::PrefetchedView;
use super::Result;
use super::RowResult;
use super::SearchResult;
use super::Value;
use super::VectorStore;
use super::HYGIENE_EDGE_KEYS;
use super::QUARANTINE_NAMESPACE;
use super::READ_TURN_BUDGET;
#[cfg(test)]
use super::STAGING_TTL_SECS;

impl ActiveGenerations {
    #[cfg(test)]
    pub(crate) fn read(conn: &Connection, namespace: &str) -> Self {
        Self::of(active_generations_by_source_of(conn, namespace))
    }

    /// For a caller that keeps what it filters with the answer, as an index
    /// load does: a failed read is an error, not "no pointers".
    pub(super) fn read_checked(conn: &Connection, namespace: &str) -> Result<Self> {
        checked_generations_by_source_of(conn, namespace).map(Self::of)
    }

    fn of((by_source, active_set, max_code_gen): GenerationsBySource) -> Self {
        Self {
            by_source,
            active_set,
            max_code_gen,
        }
    }

    /// Same rule as `is_active_scoped_row`: false for a row of a superseded
    /// generation or another namespace.
    pub(crate) fn reaches(
        &self,
        id: &str,
        namespace: &str,
        memory_type: &str,
        metadata: &Value,
    ) -> bool {
        self.reaches_source(id, namespace, memory_type, row_source_key(metadata))
    }

    /// The predicate with the row's source already resolved. Lexical documents
    /// carry the source (from the ingest identity) instead of full metadata.
    pub(crate) fn reaches_source(
        &self,
        id: &str,
        namespace: &str,
        memory_type: &str,
        source_key: Option<&str>,
    ) -> bool {
        is_active_scoped_row_with_source(
            id,
            namespace,
            memory_type,
            source_key,
            &self.by_source,
            &self.active_set,
            self.max_code_gen,
        )
        .is_some()
    }

    /// No pointer rows at all: `is_active_scoped_row` keeps every scoped row
    /// (nothing can be superseded yet), so no query-level filter may run.
    pub(crate) fn is_empty(&self) -> bool {
        self.by_source.is_empty() && self.active_set.is_empty()
    }

    /// The namespace's active generations as the `u64` values the Tantivy
    /// generation field stores. Used as the query-level superset filter.
    pub(crate) fn active_generations_u64(&self) -> HashSet<u64> {
        self.active_set
            .iter()
            .filter(|&&generation| generation > 0)
            .map(|&generation| generation as u64)
            .collect()
    }
}

/// How [`KnownIds`] scopes generation numbers.
///
/// Generation numbers are per source (#746 F0160), so the two consumers
/// deliberately use different scopes:
///
/// - Relink uses [`GenerationScope::SourceActive`] over one source's rows: a
///   declaration relinked for a source must attach only to that source's
///   published generation, never to another source's row at another generation.
/// - Doctor/AC4 classification uses [`GenerationScope::NamespacePinned`] over
///   the namespace's live generation set: it classifies targets across every
///   source in the namespace, and pins still-live generations so a declaration
///   is not rebound onto another source's newer row.
///
/// Both scopes are built through [`KnownIds::for_scope`], the single shared
/// construction point; callers choose the scope that matches their ownership
/// boundary.
#[derive(Clone, Copy)]
pub enum GenerationScope<'a> {
    /// No filter: tests and callers that already narrowed their ids.
    Unpinned,
    /// Only one source's active published generation is reachable; unscoped
    /// ids and rows from other sources or generations are not. Callers pass
    /// the ids already filtered to that source (see relink).
    SourceActive(u64),
    /// Only generations in the namespace-wide live set are reachable.
    /// `settled` says the set is the complete truth: an empty settled set
    /// filters every generation-scoped id, while an empty unsettled set keeps
    /// the legacy no-filter behavior (the caller had no pin to give).
    NamespacePinned {
        active_generations: &'a std::collections::HashSet<u64>,
        settled: bool,
    },
}

type GenerationsBySource = (
    HashMap<String, i64>,
    std::collections::HashSet<i64>,
    Option<i64>,
);

impl LadybugStore {
    /// Public wrapper for internal list — used by SPARQL projection.
    pub async fn list_memories(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        self.list(namespace, user_id, memory_type).await
    }

    pub async fn active_generations_public(
        &self,
        namespace: &str,
    ) -> Result<std::collections::HashSet<u64>> {
        // `#8`: quarantine has no ingest pointers.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(std::collections::HashSet::new());
        }
        let namespace = namespace.to_string();
        self.read_with_turn_within(
            "reading active generations",
            READ_TURN_BUDGET,
            move |conn| active_generations_checked(conn, &namespace),
        )
        .await
    }

    /// Test-only read of the live staging markers of a namespace, so an
    /// ingest rollback test can assert that a failed generation left no
    /// orphaned `StagingGeneration` row behind (issue #417).
    #[cfg(test)]
    pub(crate) async fn staging_generations_for_test(&self, namespace: &str) -> Result<Vec<u64>> {
        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            let mut generations: Vec<u64> = staging_generations_of(conn, &namespace)?
                .into_iter()
                .collect();
            generations.sort_unstable();
            Ok(generations)
        })
        .await
    }

    /// Delete every row of one superseded generation in `namespace`.
    ///
    /// # Rollback constraint
    ///
    /// The active generation of each source is the pointer's target, and the
    /// generation immediately before it is the rollback target if a publish is
    /// reversed. This API refuses the active generation outright (move the
    /// pointer first) and [`Self::prune_generations`] always retains every
    /// active generation plus the newest `keep` generations, so the default
    /// keep of 2 leaves the rollback target intact. Deleting a *previous*
    /// generation through this method is possible only by naming it
    /// explicitly; callers that need rollback must not do that.
    #[cfg(test)]
    pub async fn delete_generation(&self, namespace: &str, generation: u64) -> Result<usize> {
        // Explicit operator purge: the caller may intentionally remove a
        // previous generation, so the rollback-target protection is off here.
        self.delete_generation_inner(namespace, generation, false)
            .await
    }

    /// Prune's delete: re-checks the rollback target inside the write turn.
    /// A concurrent publish can make the caller's pointer snapshot stale
    /// between selection and deletion.
    #[cfg(test)]
    pub(super) async fn delete_generation_protected(
        &self,
        namespace: &str,
        generation: u64,
    ) -> Result<usize> {
        self.delete_generation_inner(namespace, generation, true)
            .await
    }

    /// Length of the metadata column a counter write will rewrite in full.
    /// A failed read is an error: admission must not estimate it as empty.
    pub(super) async fn metadata_len_for_estimate(&self, namespace: &str, id: &str) -> Result<u64> {
        let safe_ns = escape_ladybug_string(namespace);
        let safe_id = escape_ladybug_string(id);
        self.with_conn(move |conn| {
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                 RETURN m.metadata"
            );
            let mut rows = conn.query(&query)?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .map(|row| format!("{}", row[0]).len() as u64)
                .unwrap_or(0))
        })
        .await
    }

    /// Preflight stale upsert-owned CONTAINS parent ids for a child so
    /// reconciliation can size WAL admission conservatively before the write.
    /// Read errors propagate rather than shrinking the estimate.
    pub(super) async fn stale_contains_parent_ids_for_estimate(
        &self,
        namespace: &str,
        child: &str,
        keep: &[String],
    ) -> Result<Vec<String>> {
        let namespace = namespace.to_string();
        let child = child.to_string();
        let keep = keep.to_vec();
        self.read_with_turn_within(
            "estimating stale containment edges",
            READ_TURN_BUDGET,
            move |conn| {
                let safe_ns = escape_ladybug_string(&namespace);
                let safe_child = escape_ladybug_string(&child);
                let mut q = format!(
                    "MATCH (a:Memory {{namespace: '{safe_ns}'}})-[r:CONTAINS]->(b:Memory {{id: '{safe_child}', namespace: '{safe_ns}'}}) \
                     WHERE r.extractor = 'upsert'"
                );
                if !keep.is_empty() {
                    let keep_list = keep
                        .iter()
                        .map(|t| format!("'{}'", escape_ladybug_string(t)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    q.push_str(&format!(" AND NOT a.id IN [{keep_list}]"));
                }
                q.push_str(" RETURN a.id");
                let mut out = Vec::new();
                for row in conn.query(&q)? {
                    let row = row.row_result()?;
                    out.push(format!("{}", row[0]).trim_matches('"').to_string());
                }
                Ok(out)
            },
        )
        .await
    }

    /// Count the rows a delete predicate will remove and the edges attached
    /// to them. The counts feed a conservative admission estimate before the
    /// write; a read failure propagates rather than shrinking the estimate.
    pub(super) async fn count_delete_targets(&self, predicate: &str) -> Result<(u64, u64)> {
        let predicate = predicate.to_string();
        self.with_conn(move |conn| {
            let count = |query: String| -> Result<u64> {
                let mut rows = conn.query(&query)?;
                Ok(rows
                    .next()
                    .map(|row| row.row_result())
                    .transpose()?
                    .map(|row| format!("{}", row[0]).parse::<u64>().unwrap_or(0))
                    .unwrap_or(0))
            };
            let rows = count(format!(
                "MATCH (m:Memory) WHERE {predicate} RETURN count(*)"
            ))?;
            let outgoing = count(format!(
                "MATCH (m:Memory)-[r]->(:Memory) WHERE {predicate} RETURN count(*)"
            ))?;
            let incoming = count(format!(
                "MATCH (:Memory)-[r]->(m:Memory) WHERE {predicate} RETURN count(*)"
            ))?;
            Ok((rows, outgoing.saturating_add(incoming)))
        })
        .await
    }

    #[cfg(test)]
    async fn delete_generation_inner(
        &self,
        namespace: &str,
        generation: u64,
        protect_previous: bool,
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "deleting a generation")?;
        reject_embedded_namespace(namespace, "deleting a generation")?;
        if generation == 0 {
            anyhow::bail!("generation 0 is not generation-scoped");
        }
        let namespace_owned = namespace.to_string();
        let safe_ns = escape_ladybug_string(namespace);
        let prefix = crate::parser::ingest::generation_scoped_id(namespace, generation, "");
        let safe_prefix = escape_ladybug_string(&prefix);
        let predicate = format!("m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_prefix}'");
        let (rows, edges) = self.count_delete_targets(&predicate).await?;
        let incoming = estimate_bulk_delete_bytes(&[namespace, &prefix], rows, edges);
        self.write_with_deadline_recovery("pruning a superseded generation", incoming, move |conn| {
            // Both checks run INSIDE the write turn. A publication or rollback
            // (`publish_generation`) takes the same writer lock, so it cannot
            // move the pointer between the check and the delete. The checked
            // read propagates a query failure instead of treating it as "no
            // active generations", which would make every generation look
            // superseded.
            let active = active_generations_checked(conn, &namespace_owned)?;
            if active.contains(&generation) {
                anyhow::bail!(
                    "refusing to delete generation {generation} of '{namespace_owned}': it is active for a source; move the pointer first (it is the rollback target)"
                );
            }
            let staging = staging_generations_of(conn, &namespace_owned)?;
            if staging.contains(&generation) {
                anyhow::bail!(
                    "refusing to delete generation {generation} of '{namespace_owned}': an ingest is still staging it; publish or abort it first"
                );
            }
            if protect_previous {
                let previous = previous_generations_of(conn, &namespace_owned)?;
                if previous.contains(&generation) {
                    anyhow::bail!(
                        "refusing to prune generation {generation} of '{namespace_owned}': it is a source's rollback target; use the explicit delete API to purge it"
                    );
                }
            }
            let safe_ns = escape_ladybug_string(&namespace_owned);
            let prefix =
                crate::parser::ingest::generation_scoped_id(&namespace_owned, generation, "");
            let safe_prefix = escape_ladybug_string(&prefix);
            let count_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_prefix}' RETURN count(m)"
            );
            let count = conn
                .query(&count_query)?
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as usize)
                .unwrap_or(0);
            if count == 0 {
                return Ok(0);
            }
            let delete_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_prefix}' DETACH DELETE m"
            );
            conn.query(&delete_query)?;
            Ok(count)
        })
        .await
    }

    /// Prune superseded generations, keeping every active generation, every
    /// per-source previous generation (the rollback target), every staging
    /// generation, and the newest `keep` generations (clamped to 2).
    ///
    /// Returns the number of rows deleted. Generation numbers are
    /// namespace-wide across sources, so the newest-`keep` window alone cannot
    /// protect a quiet source's rollback target; the pointer rows record each
    /// source's previous generation and it is retained explicitly.
    #[cfg(test)]
    pub async fn prune_generations(&self, namespace: &str, keep: usize) -> Result<usize> {
        reject_quarantine_namespace(namespace, "pruning generations")?;
        reject_embedded_namespace(namespace, "pruning generations")?;
        let keep = keep.max(2);
        // A failed pointer read must fail the prune, not read as "nothing
        // active" (which would make every generation look superseded).
        let ns_for_pointers = namespace.to_string();
        let pointers = self
            .with_conn(move |conn| ingest_pointers_of(conn, &ns_for_pointers))
            .await?;
        let active: std::collections::HashSet<u64> = pointers
            .iter()
            .filter(|(_, active, _)| *active > 0)
            .map(|(_, active, _)| *active)
            .collect();
        // A store upgraded from before `previous_generation` existed has no
        // recorded rollback targets. Recover them from the retained rows'
        // source identities rather than pruning a source's history on the
        // first run after the upgrade.
        let needs_backfill = pointers
            .iter()
            .any(|(_, active, previous)| *active > 0 && *previous == 0);

        let ns_scan = namespace.to_string();
        let (generations, by_source) = self
            .with_conn(move |conn| {
                let safe_ns = escape_ladybug_string(&ns_scan);
                let base = format!(
                    "{}{}",
                    ns_scan,
                    crate::parser::ingest::NAMESPACE_SEPARATOR
                );
                let safe_base = escape_ladybug_string(&base);
                let query = if needs_backfill {
                    format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_base}' RETURN m.id, m.metadata"
                    )
                } else {
                    format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{safe_base}' RETURN m.id"
                    )
                };
                let rows = conn.query(&query)?;
                let mut generations = std::collections::BTreeSet::new();
                let mut by_source: HashMap<String, std::collections::BTreeSet<u64>> =
                    HashMap::new();
                for row in rows {
                    let row = row.row_result()?;
                    let id = format!("{}", row[0]);
                    let Some((_, generation, _)) = split_scoped_id(&id) else {
                        continue;
                    };
                    generations.insert(generation);
                    if needs_backfill {
                        let metadata = parse_metadata_or_warn(
                            &format!("{}", row[1]),
                            "metadata",
                        );
                        if let Some(source) = row_source_key(&metadata) {
                            if !source.is_empty() {
                                by_source
                                    .entry(source.to_string())
                                    .or_default()
                                    .insert(generation);
                            }
                        }
                    }
                }
                Ok((generations, by_source))
            })
            .await?;
        if generations.is_empty() {
            return Ok(0);
        }

        // A crash between begin and publish/abort leaves a marker behind. Clear
        // markers past the TTL first so an abandoned generation does not stay
        // unprunable forever; the live set below then excludes generations
        // whose ingest is genuinely still running.
        let ns_cleanup = namespace.to_string();
        // The cleanup deletes every marker past the TTL, not one nominal
        // row: count them with the same predicate the delete uses and pay
        // for each at admission.
        let cutoff = chrono::Utc::now()
            .timestamp()
            .saturating_sub(STAGING_TTL_SECS);
        let stale_markers = self
            .with_conn({
                let namespace = namespace.to_string();
                move |conn| {
                    let query = format!(
                        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.created_at < {cutoff} RETURN count(*)",
                        escape_ladybug_string(&namespace)
                    );
                    let mut rows = conn.query(&query)?;
                    Ok(rows
                        .next()
                        .map(|row| row.row_result())
                        .transpose()?
                        .map(|row| format!("{}", row[0]).parse::<u64>().unwrap_or(0))
                        .unwrap_or(0))
                }
            })
            .await?;
        let incoming = estimate_maintenance_wal_bytes(&[namespace], stale_markers.max(1) as usize);
        self.write_with_deadline_recovery(
            "clearing abandoned staging markers",
            incoming,
            move |conn| clear_abandoned_staging(conn, &ns_cleanup, chrono::Utc::now().timestamp()),
        )
        .await?;
        let ns_for_staging = namespace.to_string();
        let staging = self
            .with_conn(move |conn| staging_generations_of(conn, &ns_for_staging))
            .await?;
        let mut retained: std::collections::BTreeSet<u64> = active.into_iter().collect();
        // A generation being staged is not superseded yet: pruning it would
        // leave the in-flight ingest to publish a pointer onto deleted rows.
        retained.extend(staging);
        // The newest-two window is namespace-wide, but rollback is per source:
        // retain each source's previous generation explicitly, or a quiet
        // source's rollback target could fall outside the window. For an
        // upgraded store without the recorded value, take the highest retained
        // generation below that source's active one from the row scan.
        let mut backfill: Vec<(String, u64)> = Vec::new();
        for (source, active, previous) in &pointers {
            if *previous > 0 {
                retained.insert(*previous);
            } else if let Some(history) = by_source.get(source) {
                if let Some(generation) = history.range(..*active).next_back() {
                    retained.insert(*generation);
                    backfill.push((source.clone(), *generation));
                }
            }
        }
        // Persist the recovered targets before deleting, with a CAS on
        // `previous_generation = 0`: a concurrent publish that recorded a
        // fresher value wins, and the delete-time recheck then sees whichever
        // value is current.
        if !backfill.is_empty() {
            let ns_backfill = namespace.to_string();
            // Each recovered target rewrites one pointer row. Count every
            // statement's identifier and generation digits, not a single flat
            // allowance, so a large backfill cannot slip under the cap.
            let mut fields: Vec<String> = Vec::with_capacity(backfill.len() * 2);
            for (source, generation) in &backfill {
                fields.push(crate::parser::ingest::generation_key(&ns_backfill, source));
                fields.push(generation.to_string());
            }
            let field_refs: Vec<&str> = fields.iter().map(String::as_str).collect();
            let incoming = estimate_maintenance_wal_bytes(&field_refs, backfill.len());
            self.write_with_deadline_within_cap(
                "recording recovered rollback targets",
                Some(incoming),
                move |conn| {
                    for (source, generation) in backfill.iter() {
                        let key = crate::parser::ingest::generation_key(&ns_backfill, source);
                        let query = format!(
                            "MATCH (g:IngestGeneration) WHERE g.id = '{}' AND g.previous_generation = 0 SET g.previous_generation = {}",
                            escape_ladybug_string(&key),
                            generation
                        );
                        conn.query(&query)?;
                    }
                    Ok(())
                },
            )
            .await?;
        }
        for generation in generations.iter().rev().take(keep) {
            retained.insert(*generation);
        }
        let prune: Vec<u64> = generations
            .iter()
            .filter(|generation| !retained.contains(generation))
            .copied()
            .collect();
        let mut deleted = 0usize;
        for generation in prune {
            deleted += self
                .delete_generation_protected(namespace, generation)
                .await?;
        }
        Ok(deleted)
    }

    pub async fn symbol_ids(&self, namespace: &str) -> Result<Vec<String>> {
        // `#8`: the recovery namespace contributes no symbols to mention
        // detection or lexical scoping.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let gens = self.active_generations_public(namespace).await?;
        let memories = self.list(namespace, Some("auto-ingestor"), None).await?;
        let mut out = Vec::new();
        for m in memories {
            let mt = m.payload.memory_type.as_str();
            if !matches!(
                mt,
                "code_ast" | "symbol" | "markdown" | "directory" | "file"
            ) {
                continue;
            }
            match crate::parser::ingest::split_scoped_id(&m.id) {
                Some((_, gen, _)) => {
                    if !gens.is_empty() && !gens.contains(&gen) {
                        continue;
                    }
                }
                None => {
                    if !gens.is_empty() {
                        continue;
                    }
                }
            }
            out.push(m.id);
        }
        Ok(out)
    }

    pub async fn mention_symbol_ids(&self, namespace: &str) -> Result<std::sync::Arc<Vec<String>>> {
        let gens = self.active_generations_public(namespace).await?;
        {
            let guard = self.mention_symbol_ids.read().await;
            if let Some((cached_gens, vec)) = guard.get(namespace) {
                if *cached_gens == gens {
                    return Ok(vec.clone());
                }
            }
        }
        // Only a complete list is cached: a busy read must not replace a good
        // cache entry with an empty one.
        let vec = std::sync::Arc::new(self.symbol_ids(namespace).await?);
        let mut guard = self.mention_symbol_ids.write().await;
        guard.insert(namespace.to_string(), (gens, vec.clone()));
        Ok(vec)
    }

    pub async fn dangling_edges(&self, namespace: &str) -> Result<Vec<serde_json::Value>> {
        // Diagnostic read-only query - no namespace hygiene repair
        // `#8`: quarantined rows are not part of any tenant's graph.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }

        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            // Ids of the memories that are neither archived nor retired, and the
            // links they declare.
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.id, m.metadata",
                escape_ladybug_string(&namespace)
            );
            let now = chrono::Utc::now().timestamp();
            let mut known_ids = std::collections::BTreeSet::new();
            let mut declared: Vec<(String, EdgeSpec)> = Vec::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                let (lbug::Value::String(id), lbug::Value::String(meta)) = (&row[0], &row[1])
                else {
                    continue;
                };
                let meta: serde_json::Value =
                    serde_json::from_str(meta).unwrap_or(serde_json::json!({}));
                if is_archived(&meta) || is_retired_at(&meta, now) {
                    continue;
                }
                known_ids.insert(id.clone());
                // Skip registry rows.
                if meta.get("domain_registry").is_none() {
                    declared.extend(edge_specs(&meta).into_iter().map(|spec| (id.clone(), spec)));
                }
            }

            let active_gen = link_check_generation(conn, &namespace);
            let resolutions = resolve_declared_targets(
                conn,
                &namespace,
                active_gen,
                declared.iter().map(|(_, spec)| spec.target_id.as_str()),
            );
            let mut out: Vec<serde_json::Value> = Vec::new();
            for (declaring_id, spec) in &declared {
                let target = spec.target_id.as_str();
                let reason = match &resolutions[target] {
                    crate::traits::TargetResolution::Resolved(_) => continue,
                    // When ordinary resolution found nothing, a short id still counts if
                    // it is the start of exactly one known id. Known ids are the rows
                    // read above: string id, string metadata, not archived or retired.
                    crate::traits::TargetResolution::Missing
                        if short_id_names_one(&known_ids, target) =>
                    {
                        continue
                    }
                    crate::traits::TargetResolution::Missing => "missing",
                    crate::traits::TargetResolution::Ambiguous(_) => "ambiguous",
                    crate::traits::TargetResolution::Failed(_) => "unresolvable",
                };
                out.push(serde_json::json!({
                    "rel_type": spec.rel_type,
                    "declaring_id": declaring_id,
                    "declaration_index": spec.declaration_index,
                    "declared_target": target,
                    "reason": reason,
                }));
            }
            // Sort by (rel_type, declaring_id, declaration_index, declared_target, reason).
            out.sort_by(|a, b| {
                let ka = (
                    a.get("rel_type")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    a.get("declaring_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    a.get("declaration_index")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                    a.get("declared_target")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    a.get("reason")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
                let kb = (
                    b.get("rel_type")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    b.get("declaring_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    b.get("declaration_index")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                    b.get("declared_target")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    b.get("reason")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
                ka.cmp(&kb)
            });
            Ok(out)
        })
        .await
    }

    /// `list`, optionally narrowed in the engine to rows whose metadata text
    /// contains `metadata_contains`. The narrowing only drops rows the caller
    /// would discard anyway; every row it returns goes through the same
    /// generation and dedup rules as `list`.
    pub(crate) async fn list_rows(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
        metadata_contains: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        // Optional filters pushed into Cypher (R15).
        let mut conditions = Vec::new();
        if let Some(uid) = user_id {
            conditions.push(format!("m.user_id = '{}'", escape_ladybug_string(uid)));
        }
        if let Some(mt) = memory_type {
            conditions.push(format!("m.memory_type = '{}'", escape_ladybug_string(mt)));
        }
        if let Some(needle) = metadata_contains {
            conditions.push(format!(
                "m.metadata CONTAINS '{}'",
                escape_ladybug_string(needle)
            ));
        }
        self.list_rows_where(namespace, conditions).await
    }

    /// The body of `list_rows`: the rows of `namespace` that match every one
    /// of `conditions` (Cypher predicates over `m`, values already escaped),
    /// through the same generation and dedup rules as `list`. One scan with a
    /// filter returns rows in the same relative order as the unfiltered scan.
    pub(super) async fn list_rows_where(
        &self,
        namespace: &str,
        conditions: Vec<String>,
    ) -> Result<Vec<SearchResult>> {
        let namespace = namespace.to_string();
        // `_quarantine` is reachable only through the explicit recovery path.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);

            // The active generations for this namespace, resolved per source so a
            // row is validated against the source that owns it (not just any
            // active generation in the namespace). Read once per search.
            let (by_source, active_set, max_code_gen) =
                checked_generations_by_source_of(conn, &namespace)?;

            let mut best_by_bare: HashMap<String, (u64, usize)> = HashMap::new();

            let filtered = !conditions.is_empty();
            let mut where_parts = vec![format!("m.namespace = '{}'", safe_ns)];
            where_parts.extend(conditions);
            let where_clause = where_parts.join(" AND ");

            let query = format!("MATCH (m:Memory) WHERE {} RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata", where_clause);

            let result = conn.query(&query)?;
            let mut results = Vec::new();

            for row in result {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let content: String = format!("{}", row[1]);
                let uid: String = format!("{}", row[2]);
                let memory_type: String = format!("{}", row[3]);
                let agent_name: String = format!("{}", row[4]);
                let location: String = format!("{}", row[5]);
                let location_lines: String = format!("{}", row[6]);
                let metadata_str: String = format!("{}", row[7]);

                let metadata_val: Value = parse_metadata_or_warn(&metadata_str, "metadata");

                // Wave 2.1 row filter: same generation-scoped reachability the
                // search path applies, so diagnostics never see superseded rows.
                if is_active_scoped_row(
                    &id,
                    &namespace,
                    &memory_type,
                    &metadata_val,
                    &by_source,
                    &active_set,
                    max_code_gen,
                ).is_none() {
                    continue;
                }

                let sr = SearchResult {
                    id: id.clone(),
                    score: 0.0,
                    payload: MemoryPayload {
                        content,
                        user_id: uid,
                        memory_type,
                        agent_name: Some(agent_name),
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                    evidence: None,
                };

                // Dedup by bare_id across generations: keep the highest
                // generation for each logical id. Unscoped rows (bare_id_of
                // returns None) are never deduped.
                if let Some(bare) = bare_id_of(&id) {
                    let gen = split_scoped_id(&id)
                        .map(|(_, g, _)| g)
                        .unwrap_or(0);
                    match best_by_bare.get(&bare) {
                        Some(&(existing_gen, idx)) if gen > existing_gen => {
                            results[idx] = sr.clone();
                            best_by_bare.insert(bare, (gen, idx));
                        }
                        Some(_) => {
                            // existing entry has higher or equal gen; skip.
                            continue;
                        }
                        None => {
                            let idx = results.len();
                            best_by_bare.insert(bare, (gen, idx));
                            results.push(sr);
                        }
                    }
                } else {
                    results.push(sr);
                }
            }

            // The filter ran before the dedup above, so a row can survive it
            // while a newer active generation of the same bare id, the row the
            // unfiltered list keeps, did not. Drop those rows: a filtered list
            // is the unfiltered list's rows that match, never a shadowed one.
            if filtered && !best_by_bare.is_empty() {
                let shadowed = bare_ids_with_a_newer_active_twin(
                    conn,
                    &namespace,
                    &best_by_bare,
                    &by_source,
                    &active_set,
                    max_code_gen,
                )?;
                if !shadowed.is_empty() {
                    let drop: HashSet<usize> = shadowed
                        .iter()
                        .filter_map(|bare| best_by_bare.get(bare).map(|&(_, idx)| idx))
                        .collect();
                    results = results
                        .into_iter()
                        .enumerate()
                        .filter(|(idx, _)| !drop.contains(idx))
                        .map(|(_, row)| row)
                        .collect();
                }
            }

            Ok(results)
        })
        .await
    }

    /// Repairs row shape and dangling refs.
    ///
    /// Two passes, so that no turn is long and no write rests on a stale read:
    ///   1. A read-only candidate pass pages through the namespace in id
    ///      order, resolves each distinct edge target once, reads the existing
    ///      edges once, and plans every row in Rust. It keeps only the ids of
    ///      the rows that need work; the plan itself is thrown away.
    ///   2. The candidates are repaired in chunks, each in ONE write turn that
    ///      re-reads its rows and everything they are planned from (keyed
    ///      lookups) and plans again before it writes. See
    ///      `hygiene_repair_chunk`.
    ///
    /// Do not go back to scanning and rewriting the whole namespace in one
    /// turn (it outlived the 30 s write deadline on a large namespace), or to a
    /// turn and several lookups per row for every row (about 193 s on the same
    /// namespace). Readers share the
    /// writer's lock, so keep every turn short.
    ///
    /// # Partial success
    ///
    /// Each 25-row chunk is its own write turn. A failed chunk does not abort
    /// the run: the chunks that committed keep their counts, the failure is
    /// logged with those counts, and the run ends with `Err` carrying the
    /// partial totals. A caller must not treat `Err` as "nothing happened":
    /// use the counts in the message for reporting, and leave any completion
    /// marker (the doctor's `last_run_version`) unchanged so the repair is
    /// retried.
    pub async fn repair_namespace_hygiene(&self, namespace: &str) -> Result<(usize, usize)> {
        reject_quarantine_namespace(namespace, "namespace hygiene repair")?;
        reject_embedded_namespace(namespace, "namespace hygiene repair")?;
        const PAGE: usize = 500;
        self.repair_namespace_hygiene_with_page(namespace, PAGE)
            .await
    }

    pub(super) async fn repair_namespace_hygiene_with_page(
        &self,
        namespace: &str,
        page_size: usize,
    ) -> Result<(usize, usize)> {
        const RESOLVE_CHUNK: usize = 50;
        anyhow::ensure!(page_size > 0, "hygiene repair page size must be positive");
        let namespace = namespace.to_string();

        // 1. Pages of rows, ordered by id.
        let mut rows: Vec<HygieneRow> = Vec::new();
        let mut known_ids = std::collections::BTreeSet::new();
        let mut last = String::new();
        loop {
            let (ns, after) = (namespace.clone(), last.clone());
            let page: Vec<(HygieneRow, bool)> = self
                .with_conn(move |conn| {
                    let query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id > '{}' RETURN m.id, m.memory_type, m.location, m.content, m.metadata ORDER BY m.id LIMIT {}",
                        escape_ladybug_string(&ns),
                        escape_ladybug_string(&after),
                        page_size
                    );
                    let res = conn.query(&query)?;
                    let mut out = Vec::new();
                    for row in res {
                        let row = row.row_result()?;
                        let meta_str = format!("{}", row[4]);
                        let meta: Value = serde_json::from_str(&meta_str).unwrap_or(serde_json::json!({}));
                        let archived = meta.get("archived").and_then(|v| v.as_bool()).unwrap_or(false);
                        out.push((
                            HygieneRow {
                                id: format!("{}", row[0]),
                                mtype: format!("{}", row[1]),
                                loc: format!("{}", row[2]),
                                content: format!("{}", row[3]),
                                content_empty: format!("{}", row[3]).trim().is_empty(),
                                meta_str,
                            },
                            archived,
                        ));
                    }
                    Ok(out)
                })
                .await?;
            let Some((tail, _)) = page.last() else { break };
            last = tail.id.clone();
            let full = page.len() == page_size;
            for (row, archived) in page {
                if archived {
                    continue;
                }
                known_ids.insert(row.id.clone());
                rows.push(row);
            }
            if !full {
                break;
            }
        }

        // 2. Each distinct unknown edge target, resolved once.
        let mut unknown: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for row in &rows {
            let meta: Value = serde_json::from_str(&row.meta_str).unwrap_or(serde_json::json!({}));
            for k in HYGIENE_EDGE_KEYS {
                if let Some(arr) = meta.get(k).and_then(|v| v.as_array()) {
                    for t in arr.iter().filter_map(|v| v.as_str()) {
                        if t != "samples" && t != "total" && !known_ids.contains(t) {
                            unknown.insert(t.to_string());
                        }
                    }
                }
            }
        }
        let unknown: Vec<String> = unknown.into_iter().collect();
        let mut targets: HashMap<String, HygieneTarget> = HashMap::new();
        for chunk in unknown.chunks(RESOLVE_CHUNK) {
            let (ns, chunk) = (namespace.clone(), chunk.to_vec());
            let resolved = self
                .with_conn(move |conn| {
                    let mut out = Vec::new();
                    for t in chunk {
                        let exact = exact_target_exists(conn, &t).unwrap_or(false);
                        let resolved =
                            !exact && hygiene_target_resolves(conn, &ns, &t).unwrap_or(false);
                        out.push((t, HygieneTarget { exact, resolved }));
                    }
                    Ok(out)
                })
                .await?;
            targets.extend(resolved);
        }

        // 3. Edges that already exist, so only missing ones are merged.
        let ns_edges = namespace.clone();
        let existing: HashSet<(String, String, &'static str)> = self
            .with_conn(move |conn| {
                let safe = escape_ladybug_string(&ns_edges);
                let mut out = HashSet::new();
                for rel in ["GOVERNS", "RELATES_TO", "CONTAINS", "EXTRACTED_FROM", "DEPENDS_ON"] {
                    let q = format!(
                        "MATCH (a:Memory)-[r:{rel}]->(b:Memory) WHERE a.namespace = '{safe}' OR b.namespace = '{safe}' RETURN a.id, b.id"
                    );
                    if let Ok(mut res) = conn.query(&q) {
                        for row in res.by_ref() {
                            // A failed row is a failed scan: returning a partial
                            // edge set would let the repair treat missing edges
                            // as absent and re-create them.
                            let row = row.row_result()?;
                            out.insert((format!("{}", row[0]), format!("{}", row[1]), rel));
                        }
                    }
                }
                Ok(out)
            })
            .await?;

        // 4. Find the rows that need work. This pass only chooses candidates;
        // it writes nothing, and its plan is thrown away.
        let view = PrefetchedView {
            known_ids,
            targets,
            existing,
        };
        let mut candidates: Vec<String> = Vec::new();
        let mut scratch: Vec<HygieneWrite> = Vec::new();
        for row in &rows {
            // One row's plan at a time: only whether it is non-empty matters,
            // and the statements embed whole metadata copies.
            scratch.clear();
            plan_hygiene_row(row, &namespace, &view, &mut scratch);
            if !scratch.is_empty() {
                candidates.push(row.id.clone());
            }
        }
        // The chunks re-read what they need, so let go of the namespace-sized
        // data before the long write phase.
        drop(scratch);
        drop(view);
        drop(rows);

        // 5. Repair each chunk of candidates in ONE write turn that re-reads
        // the rows and everything they are planned from. Nothing planned
        // earlier is trusted at write time, so a row edited, or a target
        // published, since the read cannot be repaired from a stale copy.
        let (shape_updates, dangling_updates, failed_chunks) =
            self.run_hygiene_chunks(&namespace, &candidates).await?;
        if failed_chunks > 0 {
            return Err(hygiene_partial_error(
                &namespace,
                shape_updates,
                dangling_updates,
                failed_chunks,
            ));
        }
        Ok((shape_updates, dangling_updates))
    }

    /// Run the candidate chunks, one write turn each, continuing past a failed
    /// chunk. Returns `(shape_updates, dangling_updates, failed_chunks)`.
    ///
    /// A chunk failure is never swallowed: the caller reports the partial
    /// counts and refuses to mark the repair complete, so the next run retries
    /// the rows the failed chunk still needs.
    async fn run_hygiene_chunks(
        &self,
        namespace: &str,
        ids: &[String],
    ) -> Result<(usize, usize, usize)> {
        self.run_hygiene_chunks_with(namespace, ids, |ns, chunk| async move {
            let fields = chunk.iter().map(String::as_str).collect::<Vec<_>>();
            let incoming = estimate_maintenance_wal_bytes(&fields, chunk.len());
            self.write_with_deadline_recovery(
                "repairing namespace hygiene",
                incoming,
                move |conn| hygiene_repair_chunk(conn, &ns, &chunk),
            )
            .await
        })
        .await
    }

    /// The chunk-runner seam. Production passes the real write-turn closure;
    /// tests inject a failing chunk without a broken engine.
    pub(super) async fn run_hygiene_chunks_with<F, Fut>(
        &self,
        namespace: &str,
        ids: &[String],
        mut run: F,
    ) -> Result<(usize, usize, usize)>
    where
        F: FnMut(String, Vec<String>) -> Fut,
        Fut: std::future::Future<Output = Result<(usize, usize)>>,
    {
        const REPAIR_CHUNK: usize = 25;
        let total = ids.chunks(REPAIR_CHUNK).count();
        let (mut shape, mut dangling, mut failed) = (0usize, 0usize, 0usize);
        for (index, chunk) in ids.chunks(REPAIR_CHUNK).enumerate() {
            match run(namespace.to_string(), chunk.to_vec()).await {
                Ok((sh, da)) => {
                    shape += sh;
                    dangling += da;
                }
                Err(e) => {
                    failed += 1;
                    tracing::warn!(
                        "hygiene repair chunk {}/{} failed for '{namespace}': {e}; keeping {shape} shape / {dangling} dangling updates from earlier chunks",
                        index + 1,
                        total
                    );
                }
            }
        }
        Ok((shape, dangling, failed))
    }

    /// Advisory shape warnings for every row in the namespace (F18). Never blocks.
    #[cfg(test)]
    pub(super) async fn shape_warnings(&self, namespace: &str) -> Result<Vec<serde_json::Value>> {
        let rows = self.list(namespace, None, None).await?;
        self.shape_warnings_for(namespace, &rows).await
    }

    /// `shape_warnings` for a caller that already listed the namespace.
    pub(crate) async fn shape_warnings_for(
        &self,
        namespace: &str,
        rows: &[SearchResult],
    ) -> Result<Vec<serde_json::Value>> {
        // The links each row declares, read by `edge_specs` as the broken-link
        // check reads them: the metadata key, the relation, and the target as
        // written. A blank target, or a qualified one with an empty half, is
        // no link to either check.
        let links = |row: &SearchResult| {
            edge_specs(&row.payload.metadata)
                .into_iter()
                .filter_map(|spec| {
                    relation_key(spec.rel_type).map(|key| (key, spec.rel_type, spec.target_id))
                })
                .collect::<Vec<_>>()
        };
        // Each row's links are read once, in a loop that yields as the one
        // below does, and reused there.
        let mut row_links = Vec::with_capacity(rows.len());
        for r in rows {
            tokio::task::yield_now().await;
            row_links.push(links(r));
        }
        let targets = row_links
            .iter()
            .flatten()
            .map(|(_, _, target)| target.clone())
            .collect();
        let LinkTargets { types, unread } = self.link_target_types(namespace, targets).await?;
        let mut out = Vec::new();
        for (r, links) in rows.iter().zip(row_links) {
            // Nothing below awaits, so give other tasks on this worker a turn
            // before each row; a yield is cheap next to the validation.
            tokio::task::yield_now().await;
            // shacl validate
            for v in crate::rdf::validate_memory(&r.payload) {
                out.push(serde_json::json!({
                    "id": r.id,
                    "field": v.field,
                    "why": v.why,
                }));
            }
            // edge endpoint roles
            let source_type = &r.payload.memory_type;
            for (key, rel_type, target) in links {
                // A target that could not be resolved, or whose type could
                // not be read, gets its own warning; the rest of the report
                // stands.
                if let Some(why) = unread.get(&target) {
                    out.push(serde_json::json!({
                        "id": r.id,
                        "field": format!("metadata.{}", key),
                        "why": why,
                    }));
                    continue;
                }
                // A missing or ambiguous target contributes no warning. The
                // broken-link check reports it, except a missing short id (at
                // least 7 bytes, the start of exactly one known id) and a
                // link of a row it does not read: archived, retired or
                // registry rows. This check judges every row it is given.
                let Some(target_type) = types.get(&target) else {
                    continue;
                };
                if !crate::rdf::shacl::endpoint_role_allowed(rel_type, source_type, target_type) {
                    out.push(serde_json::json!({
                        "id": r.id,
                        "field": format!("metadata.{}", key),
                        "why": format!("endpoint role mismatch: {} (source={} target={})", rel_type, source_type, target_type),
                    }));
                }
            }
        }
        Ok(out)
    }

    /// The memory type of each declared target that resolves, keyed by the
    /// target as written. Targets resolve by the same rules as the broken-link
    /// check (`dangling_edges`), so against the same stored rows both checks
    /// judge the same row. Each check reads in its own store turn, so a
    /// generation published between two calls can change what they read. A
    /// target that is missing or ambiguous has no type here. A target whose
    /// resolution failed (a failed generation read included), or a resolved
    /// target whose type cannot be read, is in `unread` with the reason. Only
    /// the store turn itself failing fails the call. The short-id rule is not
    /// applied: it only keeps a link off the broken list and names no row,
    /// and a write makes no edge for it.
    ///
    /// Quarantine rows are never found. Nothing to read takes no turn, so
    /// when no row of the list declares a link, a busy store cannot hold up
    /// the warnings. One row that does link makes the read wait for the turn.
    /// Resolution and the type read share that one turn.
    pub(super) async fn link_target_types(
        &self,
        namespace: &str,
        targets: std::collections::BTreeSet<String>,
    ) -> Result<LinkTargets> {
        // `#8`: quarantine has no graph to judge, as in `dangling_edges`.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(LinkTargets::default());
        }
        // Nothing to read takes no turn. Every target, however it is
        // spelled, resolves as in `dangling_edges`.
        if targets.is_empty() {
            return Ok(LinkTargets::default());
        }
        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            let active_gen = link_check_generation(conn, &namespace);
            let resolutions = resolve_declared_targets(
                conn,
                &namespace,
                active_gen,
                targets.iter().map(String::as_str),
            );
            Ok(resolved_link_types(conn, resolutions))
        })
        .await
    }
    /// Advisory ontology warnings for a namespace (F21). Never blocks.
    pub async fn ontology_warnings(&self, namespace: &str) -> Vec<serde_json::Value> {
        // `#8`: quarantine rows are not tenant facts to validate.
        if namespace == QUARANTINE_NAMESPACE {
            return Vec::new();
        }
        crate::ontology_grounding::ontology_warnings(self, namespace).await
    }
}

/// The namespace's latest active generation, for the link checks, by the
/// write path's rule (`active_generation_of`): a NULL or non-positive pointer
/// is skipped, the highest valid one counts, and none reads as 0. A store with
/// no `IngestGeneration` table reads as 0 too. Any other read failure is
/// returned, so the targets that need the generation are reported.
pub(super) fn link_check_generation(
    conn: &Connection,
    namespace: &str,
) -> std::result::Result<u64, String> {
    match active_generations_checked(conn, namespace) {
        Ok(gens) => Ok(gens.into_iter().max().unwrap_or(0)),
        // The catalog says whether the table is there, in the same turn; a
        // failed probe keeps the read's own error.
        Err(error) => match table_exists_checked(conn, "IngestGeneration") {
            Ok(false) => Ok(0),
            _ => Err(format!("{error:#}")),
        },
    }
}

/// What the shape check knows about its link targets, keyed by the target
/// as written: the memory type of each one that resolved, and the reason for
/// each one it could not judge.
#[derive(Debug, Default)]
pub(super) struct LinkTargets {
    pub(super) types: HashMap<String, String>,
    pub(super) unread: HashMap<String, String>,
}

/// The memory type of each target that `resolutions` resolves. A missing or
/// ambiguous target has neither a type nor a reason. A failed resolution, or
/// a resolved row whose type cannot be read, is reported per target, so one
/// failure does not hide the rest of the report. The type read stops at the
/// first id that fails: that id carries its full error, and each id after it
/// gets a short reason naming that id. Every link that declares the failed id
/// still shows its full error.
pub(super) fn resolved_link_types(
    conn: &Connection,
    resolutions: HashMap<&str, crate::traits::TargetResolution>,
) -> LinkTargets {
    resolved_link_types_with(conn, resolutions, linked_nodes)
}

/// An engine error's text with the advice `explain_engine_error` adds for a
/// full buffer pool, so the advice reaches the warning that reports it.
fn with_engine_advice(error: &str) -> String {
    format!("{:#}", explain_engine_error(anyhow::anyhow!("{error}")))
}

/// `resolved_link_types` with the type read as a seam.
pub(super) fn resolved_link_types_with(
    conn: &Connection,
    resolutions: HashMap<&str, crate::traits::TargetResolution>,
    read_types: impl FnOnce(&Connection, &std::collections::BTreeSet<String>) -> LinkedNodes,
) -> LinkTargets {
    let mut out = LinkTargets::default();
    let mut resolved: Vec<(&str, String)> = Vec::new();
    for (target, resolution) in resolutions {
        match resolution {
            crate::traits::TargetResolution::Resolved(stored) => resolved.push((target, stored)),
            crate::traits::TargetResolution::Failed(error) => {
                out.unread.insert(
                    target.to_string(),
                    format!(
                        "link target could not be resolved: {target}: {}",
                        with_engine_advice(&error)
                    ),
                );
            }
            _ => {}
        }
    }
    let stored: std::collections::BTreeSet<String> =
        resolved.iter().map(|(_, stored)| stored.clone()).collect();
    let (nodes, unread) = read_types(conn, &stored);
    // The type read stops at its first failure, so a row it did not return
    // after that may never have been read.
    let stopped = unread.keys().min();
    for (target, stored) in resolved {
        let why = if let Some(node) = nodes.get(&stored) {
            match &node.memory_type {
                Ok(memory_type) => {
                    out.types.insert(target.to_string(), memory_type.clone());
                    continue;
                }
                Err(value) => format!(
                    "link target type could not be read: {target}: no string memory type: {value}"
                ),
            }
        } else if let Some(error) = unread.get(&stored) {
            format!(
                "link target type could not be read: {target}: {}",
                with_engine_advice(error)
            )
        } else if let Some(failed_id) = stopped {
            format!(
                "link target type could not be read: {target}: type read stopped at {}",
                failed_id_ref(failed_id)
            )
        } else {
            continue;
        };
        out.unread.insert(target.to_string(), why);
    }
    out
}

/// Relevance floor (similarity) below which a normative candidate is eligible
/// for a reserved search slot. Scores are distances (lower = better, [0.0, 1.0]
/// normalized in hybrid / cosine-L2 in default mode), so the similarity floor
/// maps to a maximum distance of `MAX_NORMATIVE_DISTANCE`.
pub(super) const NORMATIVE_RELEVANCE_FLOOR: f32 = 0.20;

/// The most recently published generation for a namespace across all sources.
/// Used to resolve a declared edge target on write, where the source is not
/// carried: the latest tree is the best available answer. A query that cannot
/// run reports `0` rather than failing, so resolution degrades to "no
/// generation" instead of erroring out of a write it is only trying to guide.
pub(super) fn active_generation_of(conn: &Connection, namespace: &str) -> u64 {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.active_generation",
        escape_ladybug_string(namespace)
    );
    match conn.query(&query) {
        Ok(rows) => {
            let mut latest: u64 = 0;
            for row in rows {
                let row = match row.row_result() {
                    Ok(row) => row,
                    Err(e) => {
                        // Disposition: mirror this query's failure handling (warn, report none).
                        tracing::warn!("active_generation_of query failed for {namespace}: {e}");
                        return 0;
                    }
                };
                if let Ok(g) = format!("{}", row[0]).parse::<i64>() {
                    if g > 0 {
                        latest = latest.max(g as u64);
                    }
                }
            }
            latest
        }
        Err(e) => {
            tracing::warn!("active_generation_of query failed for {namespace}: {e}");
            0
        }
    }
}

/// One active-generation pointer. The query already filters `> 0`, so a
/// non-numeric value is corruption, not an absent pointer: skipping it would
/// hide a generation and make its rows look superseded. Zero means "no active
/// pointer" and is the only non-positive value accepted.
pub(super) fn active_generation_pointer_of(value: &lbug::Value, namespace: &str) -> Result<u64> {
    let raw = format!("{value}");
    match raw.parse::<i64>() {
        Ok(generation) if generation > 0 => Ok(generation as u64),
        Ok(_) => Ok(0),
        Err(_) => anyhow::bail!(
            "active_generations_checked: unreadable active_generation in namespace '{namespace}': {value:?}"
        ),
    }
}

/// Row-pinned active-generation snapshot for ABA-safe bracketing.
///
/// Returns sorted `(source_key, active_generation, publication_version)` rows.
/// `publication_version` changes on every write that moves the IngestGeneration
/// active pointer (publish, advance CAS, rollback/abort restore, and a recovery
/// advance that actually moves it), so an A→B→A flip that restores the same
/// active generation number is still detected. A recovery pass that only
/// reconciles leftovers moves the legacy alias and quarantines bare rows, not
/// this pointer, so it leaves the stamp alone -- the claim is scoped to the
/// snapshot pointer, not to every write the publication path makes.
pub(super) fn active_generation_snapshot_of(
    conn: &Connection,
    namespace: &str,
) -> Result<Vec<(String, u64, u64)>> {
    // Deliberately no `active_generation > 0` in the query: that filter would
    // silently hide a corrupt (NULL, negative, unreadable) generation before
    // the validator ever saw it. Exactly zero means "no active pointer" and is
    // skipped below; everything else is validated or fails closed.
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' \
         RETURN g.source_key, g.active_generation, g.publication_version",
        escape_ladybug_string(namespace)
    );
    let mut out = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        if row.len() < 3 {
            anyhow::bail!(
                "active-generation snapshot row for namespace '{namespace}' has {} column(s), expected 3",
                row.len()
            );
        }
        // A corrupt or missing value must fail the bracket, never be skipped
        // or read as zero: skipping hides a source, and zero disables the
        // publication-version ABA check.
        let generation = snapshot_generation_of(&row[1], namespace)?;
        if generation == 0 {
            // No active pointer for this row: an explicit "none", not a
            // corrupt value. The namespace counter row legitimately carries an
            // empty source key and no stamp, so nothing else is validated.
            continue;
        }
        // Typed first: a NULL column is NULL regardless of how it formats. The
        // empty key is the only other missing form; a source literally named
        // "null" in any case is a legitimate name, not a missing value.
        let source_is_null = matches!(&row[0], lbug::Value::Null(_));
        let source_key = format!("{}", row[0]);
        if source_is_null || source_key.is_empty() {
            anyhow::bail!(
                "active-generation snapshot has a missing source_key for generation {generation} in namespace '{namespace}': {:?}",
                row[0]
            );
        }
        if generation < 0 {
            anyhow::bail!(
                "active-generation snapshot has a nonpositive active_generation for source '{source_key}' in namespace '{namespace}': {generation}"
            );
        }
        let version = format!("{}", row[2])
            .parse::<i64>()
            .ok()
            .filter(|version| *version > 0)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "active-generation snapshot has an unreadable or nonpositive publication_version for source '{source_key}' generation {generation} in namespace '{namespace}': {:?} (the store-open migration repairs a nonpositive stamp at the next open)",
                    row[2]
                )
            })?;
        out.push((source_key, generation as u64, version as u64));
    }
    out.sort();
    Ok(out)
}

/// The active generation per source plus the namespace-wide active set and the
/// max active generation among non-`"docs"` sources.
///
/// Unlike `active_generations_of` (a flat `HashSet` across all `source_key`
/// rows), this keeps the `source_key -> active_gen` mapping so a row can be
/// validated against the source that actually owns it. Two worktrees of one
/// namespace ingest at different times, so `IngestGeneration` holds multiple
/// rows per namespace (e.g. `source_key = "docs" -> 3`, `source_key = "dirA" ->
/// 5`); a `doc_section` row must match *its* source's active generation, not
/// just any active generation in the namespace.
///
/// A failed read warns and counts as no pointers: a partial set would let
/// generation filters hide current rows or expose superseded ones. Production
/// readers use [`checked_generations_by_source_of`] instead.
#[cfg(test)]
pub(crate) fn active_generations_by_source_of(
    conn: &Connection,
    namespace: &str,
) -> GenerationsBySource {
    checked_generations_by_source_of(conn, namespace).unwrap_or_else(|e| {
        tracing::warn!("active_generations_by_source_of query failed: {e}");
        GenerationsBySource::default()
    })
}

/// Fallible active-generation read for destructive operations.
///
/// A read surface can degrade to "no generations" when the query fails; a
/// delete cannot: an empty set would make every generation look superseded.
/// `delete_generation`/`prune_generations` use this and propagate the error.
pub(super) fn active_generations_checked(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.active_generation",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let generation = active_generation_pointer_of(&row[0], namespace)?;
        if generation > 0 {
            gens.insert(generation);
        }
    }
    Ok(gens)
}

/// The set of active generations for a namespace, one per source that has
/// published. Read surfaces (`list`, `export_graph`) drop rows from a
/// superseded generation against this set.
pub(super) fn active_generations_of(
    conn: &Connection,
    namespace: &str,
) -> std::collections::HashSet<u64> {
    match active_generations_checked(conn, namespace) {
        Ok(gens) => gens,
        Err(e) => {
            tracing::warn!("active_generations_of query failed: {e}");
            std::collections::HashSet::new()
        }
    }
}

/// The active `(namespace, generation)` pairs across every namespace, for the
/// whole-graph read surface (`export_graph`). A generation-scoped node whose
/// pair is absent was superseded by a later publish and is dropped.
pub(super) fn all_active_generations(
    conn: &Connection,
) -> std::collections::HashSet<(String, u64)> {
    let query = "MATCH (g:IngestGeneration) WHERE g.active_generation > 0 RETURN g.namespace, g.active_generation";
    let mut pairs = std::collections::HashSet::new();
    match conn.query(query) {
        Ok(rows) => {
            for row in rows {
                let row = match row.row_result() {
                    Ok(row) => row,
                    Err(e) => {
                        // A row that fails to materialize reports the same empty
                        // state as a failed query: a partial pair set would let
                        // generation filters hide current rows or expose
                        // superseded ones.
                        tracing::warn!("all_active_generations query failed: {e}");
                        return std::collections::HashSet::new();
                    }
                };
                let ns = if let lbug::Value::String(s) = &row[0] {
                    s.clone()
                } else {
                    continue;
                };
                if let Ok(g) = format!("{}", row[1]).parse::<i64>() {
                    if g > 0 {
                        pairs.insert((ns, g as u64));
                    }
                }
            }
        }
        Err(e) => {
            tracing::warn!("all_active_generations query failed: {e}");
        }
    }
    pairs
}

/// The bare ids in `kept` (bare id -> (generation, index), as a filtered
/// `list_rows_where` scan kept them) that a newer reachable generation of the
/// namespace also holds. The unfiltered list keeps that newer row instead, so
/// the filtered list must not return the older one.
///
/// With generation pointers a reachable row's generation is one of the active
/// ones, so the twins are keyed lookups of `kept x newer active generations`,
/// not a second scan. Without pointers every scoped row is reachable, so the
/// scoped ids are read (ids only).
fn bare_ids_with_a_newer_active_twin(
    conn: &Connection,
    namespace: &str,
    kept: &HashMap<String, (u64, usize)>,
    by_source: &HashMap<String, i64>,
    active_set: &HashSet<i64>,
    max_code_gen: Option<i64>,
) -> Result<HashSet<String>> {
    let safe_ns = escape_ladybug_string(namespace);
    let mut shadowed = HashSet::new();
    if by_source.is_empty() && active_set.is_empty() {
        let prefix = escape_ladybug_string(&crate::parser::ingest::qualified_id(namespace, ""));
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{prefix}' RETURN m.id"
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            if let Some((ns, generation, bare)) = split_scoped_id(&id) {
                if ns == namespace && kept.get(&bare).is_some_and(|&(g, _)| generation > g) {
                    shadowed.insert(bare);
                }
            }
        }
        return Ok(shadowed);
    }
    let candidates: Vec<String> = kept
        .iter()
        .flat_map(|(bare, &(generation, _))| {
            active_set
                .iter()
                .filter(move |&&g| g > 0 && g as u64 > generation)
                .map(move |&g| {
                    crate::parser::ingest::generation_scoped_id(namespace, g as u64, bare)
                })
        })
        .collect();
    for chunk in candidates.chunks(500) {
        let ids = chunk
            .iter()
            .map(|id| format!("'{}'", escape_ladybug_string(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id IN [{ids}] RETURN m.id, m.memory_type, m.metadata"
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            let memory_type = format!("{}", row[1]);
            let metadata: Value = parse_metadata_or_warn(&format!("{}", row[2]), "metadata");
            if is_active_scoped_row(
                &id,
                namespace,
                &memory_type,
                &metadata,
                by_source,
                active_set,
                max_code_gen,
            )
            .is_some()
            {
                if let Some(bare) = bare_id_of(&id) {
                    shadowed.insert(bare);
                }
            }
        }
    }
    Ok(shadowed)
}

/// [`active_generations_by_source_of`], with a failed read reported as such.
pub(crate) fn checked_generations_by_source_of(
    conn: &Connection,
    namespace: &str,
) -> Result<GenerationsBySource> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.source_key, g.active_generation",
        escape_ladybug_string(namespace)
    );
    let mut by_source = HashMap::new();
    let mut active_set = std::collections::HashSet::new();
    let mut max_non_doc: Option<i64> = None;
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let source_key = format!("{}", row[0]);
        let gen = match format!("{}", row[1]).parse::<i64>() {
            Ok(g) if g > 0 => g,
            _ => continue,
        };
        by_source.insert(source_key.clone(), gen);
        active_set.insert(gen);
        if source_key != "docs" {
            max_non_doc = Some(max_non_doc.unwrap_or(0).max(gen));
        }
    }
    Ok((by_source, active_set, max_non_doc))
}

#[cfg(test)]
fn clear_abandoned_staging(conn: &Connection, namespace: &str, now: i64) -> Result<()> {
    let cutoff = now.saturating_sub(STAGING_TTL_SECS);
    let query = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.created_at < {cutoff} DELETE s",
        escape_ladybug_string(namespace)
    );
    conn.query(&query)?;
    Ok(())
}

/// Published source pointers: `(source_key, active_generation,
/// previous_generation)`. `previous_generation` is 0 for a store upgraded from
/// before the column existed, or for a source that has published once.
#[cfg(test)]
fn ingest_pointers_of(conn: &Connection, namespace: &str) -> Result<Vec<(String, u64, u64)>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.source_key, g.active_generation, g.previous_generation",
        escape_ladybug_string(namespace)
    );
    let mut out = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let source = format!("{}", row[0]);
        let active = format!("{}", row[1]).parse::<i64>().unwrap_or(0).max(0) as u64;
        let previous = format!("{}", row[2]).parse::<i64>().unwrap_or(0).max(0) as u64;
        if active > 0 {
            out.push((source, active, previous));
        }
    }
    Ok(out)
}

/// Row filter for generation-scoped reads (`search_inner`, `list`, SPARQL
/// projection). Returns `Some(full_id)` when the row is reachable and `None`
/// when it belongs to a superseded generation or another namespace.
///
/// - Unscoped rows (`split_scoped_id == None`) — normative `rule`/`fact`/
///   `decision`/`procedure` and legacy AST ids — are always kept.
/// - Scoped rows are kept only against their owning source's active
///   generation. The source is `metadata.source_key`, else the ingest
///   identity's `worktree_id`; a source with no pointer falls back to the
///   namespace set. `doc_section` rows fall back to the namespace's `docs`
///   pointer (or any active doc generation when no pointer exists).
/// - Deduplication of equal `bare_id` across active generations (keep highest
///   `gen`) is the caller's job; this predicate is stateless per row.
pub(crate) fn is_active_scoped_row(
    id: &str,
    namespace: &str,
    memory_type: &str,
    metadata: &Value,
    by_source: &HashMap<String, i64>,
    active_set: &std::collections::HashSet<i64>,
    max_non_doc_gen: Option<i64>,
) -> Option<String> {
    is_active_scoped_row_with_source(
        id,
        namespace,
        memory_type,
        row_source_key(metadata),
        by_source,
        active_set,
        max_non_doc_gen,
    )
}

fn is_active_scoped_row_with_source(
    id: &str,
    namespace: &str,
    memory_type: &str,
    source_key: Option<&str>,
    by_source: &HashMap<String, i64>,
    active_set: &std::collections::HashSet<i64>,
    _max_non_doc_gen: Option<i64>,
) -> Option<String> {
    let Some((scoped_ns, gen, _bare_id)) = split_scoped_id(id) else {
        // Unscoped (normative or legacy): always reachable.
        return Some(id.to_string());
    };
    if scoped_ns != namespace {
        return None;
    }
    let gen_i = gen as i64;
    if by_source.is_empty() && active_set.is_empty() {
        // No generation table entries yet: nothing is superseded.
        return Some(id.to_string());
    }
    let keep = if let Some(source_key) = source_key {
        // Explicit source pointer: the row must equal that source's active
        // generation. A source with no pointer (a pre-source-split store
        // whose single namespace pointer is keyed by the empty source) falls
        // back to the namespace set, exactly as a row without a stamp does.
        match by_source.get(source_key) {
            Some(&active) => active == gen_i,
            None => active_set.contains(&gen_i),
        }
    } else if memory_type == "doc_section" {
        // `doc_section` rows without an explicit `source_key`: match the docs
        // pointer when present, otherwise any active doc generation.
        if let Some(&docs_gen) = by_source.get("docs") {
            docs_gen == gen_i
        } else {
            active_set.contains(&gen_i)
        }
    } else if by_source.is_empty() {
        active_set.contains(&gen_i)
    } else {
        by_source.iter().any(|(k, &g)| k != "docs" && g == gen_i)
    };
    if keep {
        Some(id.to_string())
    } else {
        None
    }
}

/// Each source's recorded previous generation (the rollback target).
#[cfg(test)]
fn previous_generations_of(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' RETURN g.previous_generation",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        if let Ok(g) = format!("{}", row[0]).parse::<i64>() {
            if g > 0 {
                gens.insert(g as u64);
            }
        }
    }
    Ok(gens)
}

/// Test-only publication barrier used by the process-crash fixture.
///
/// When the parent arms a phase and a generation, the matching call writes a
/// marker file and then blocks forever. The parent waits for the marker and
/// `SIGKILL`s the child, so the store is reopened from a real crash at that
/// exact point rather than from a simulated in-process failure. Compiled out
/// of production builds.
#[cfg(test)]
pub(super) fn publication_phase_barrier(phase: &str, generation: u64) {
    let Ok(wanted_phase) = std::env::var("NEUROSTRATA_TEST_PUBLICATION_PHASE") else {
        return;
    };
    if wanted_phase != phase {
        return;
    }
    let wanted_generation = std::env::var("NEUROSTRATA_TEST_PUBLICATION_GENERATION")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    if wanted_generation != Some(generation) {
        return;
    }
    if let Ok(marker) = std::env::var("NEUROSTRATA_TEST_PUBLICATION_MARKER") {
        let _ = std::fs::write(marker, phase);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// The source a row belongs to, for the generation predicate: the explicit
/// `source_key` when a writer set one, else the ingest identity's worktree
/// (the same value `parser::ingest::source_key_for` stores in the pointer
/// table), else `None` (the namespace-set fallback).
pub(crate) fn row_source_key(metadata: &Value) -> Option<&str> {
    metadata
        .get("source_key")
        .and_then(|v| v.as_str())
        .or_else(|| {
            metadata
                .get("source_identity")
                .and_then(|v| v.get("worktree_id"))
                .and_then(|v| v.as_str())
        })
}

/// Parse one snapshot generation, failing closed on anything that is not a
/// plain integer: a non-numeric string, a typed NULL, or a value wider than
/// i64. Never defaults to zero, which would disable the ABA check.
pub(super) fn snapshot_generation_of(value: &lbug::Value, namespace: &str) -> Result<i64> {
    format!("{value}").parse::<i64>().map_err(|_| {
        anyhow::anyhow!(
            "active-generation snapshot has an unreadable active_generation in namespace '{namespace}': {value:?}"
        )
    })
}

#[cfg(test)]
fn staging_generations_at(
    conn: &Connection,
    namespace: &str,
    now: i64,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' RETURN s.generation, s.base_generation, s.created_at",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let created_at = format!("{}", row[2]).parse::<i64>().unwrap_or(0);
        if now.saturating_sub(created_at) > STAGING_TTL_SECS {
            continue;
        }
        for index in [0usize, 1usize] {
            if let Ok(g) = format!("{}", row[index]).parse::<i64>() {
                if g > 0 {
                    gens.insert(g as u64);
                }
            }
        }
    }
    Ok(gens)
}

/// The generations an ingest has allocated but not published or aborted.
///
/// One `StagingGeneration` row per in-flight ingest, so overlapping ingests of
/// one source are both protected (a scalar on the pointer row would lose the
/// older one). Publish/abort delete only their own generation's row. A staged
/// generation is not superseded, so retention must never prune it: the ingest
/// would publish a pointer onto deleted rows.
#[cfg(test)]
fn staging_generations_of(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    staging_generations_at(conn, namespace, chrono::Utc::now().timestamp())
}

/// The generation currently active for one source (`0` = none published).
pub(super) fn active_generation_of_source(
    conn: &Connection,
    namespace: &str,
    source_key: &str,
) -> u64 {
    let key = crate::parser::ingest::generation_key(namespace, source_key);
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.id = '{}' RETURN g.active_generation",
        escape_ladybug_string(&key)
    );
    match conn.query(&query) {
        Ok(mut rows) => match rows.next() {
            Some(row) => match row.row_result() {
                Ok(row) => format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as u64,
                Err(e) => {
                    // Disposition: mirror this query's failure handling (warn, report none).
                    tracing::warn!(
                        "active_generation_of_source query failed for ({namespace}, {source_key}): {e}"
                    );
                    0
                }
            },
            None => 0,
        },
        Err(e) => {
            tracing::warn!(
                "active_generation_of_source query failed for ({namespace}, {source_key}): {e}"
            );
            0
        }
    }
}
