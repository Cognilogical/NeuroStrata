use crate::store::ladybug::{
    EdgeCitations, EdgeProvenanceSource, EdgeReplay, KnownIds, LadybugStore, ROW_OVERHEAD_BYTES,
    RowResult, SearchResult, VectorStore, create_missing_edges, edge_provenance_entry, edge_specs,
    emit_write_shape_warning, escape_ladybug_string, estimate_edge_pairs_bytes,
    estimate_edge_targets_bytes, estimate_maintenance_wal_bytes, has_exact_edge_targets,
    is_retired, is_valid_relation_name, non_quarantine_predicate, reconcile_declared_edges_on,
    reject_embedded_namespace, reject_quarantine_namespace, retire_replaced_stubs,
    rollback_or_report, row_source_key, write_shape_warnings,
};
use anyhow::Result;
use serde_json::Value;

impl LadybugStore {
    pub(super) async fn relink_edges_body(
        &self,
        namespace: &str,
        source_key: &str,
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "edge relinking")?;
        reject_embedded_namespace(namespace, "edge relinking")?;
        // Declarations live in each memory's metadata, which survives ingestion;
        // only the edges themselves are lost with the nodes. Replaying them is
        // therefore a read of what is already stored, not a guess.
        // Read the generation FIRST, then build the plan. Reversing these two
        // reads let a publication land in between: the plan would describe the
        // old tree while `active_gen` named the new one, and the in-turn guard
        // below would accept its own stale plan. A publication landing after
        // the plan is built is caught by that same guard.
        let active_gen = self.active_generation(namespace, source_key).await?;
        let memories = self.list(namespace, None, None).await?;

        // Source-scoped rows: mention detection and the mention-relink gate use
        // only the requested source's rows, so a legacy unscoped source (or a
        // different source) cannot enable or influence mention relinking (#587).
        let source_memories: Vec<&SearchResult> = memories
            .iter()
            .filter(|m| {
                row_source_key(&m.payload.metadata)
                    .map(|sk| sk == source_key)
                    .unwrap_or(false)
            })
            .collect();

        // The published generation's logical paths, namespace-wide. A stub
        // materialised before the file was ingested is a placeholder; once the
        // real node arrives it must be retired so the placeholder never shadows
        // the real tree.
        let active_paths: std::collections::HashSet<String> = memories
            .iter()
            .filter_map(|m| match crate::parser::ingest::split_scoped_id(&m.id) {
                Some((_, generation_no, _)) if generation_no == active_gen => {
                    Some(crate::parser::ingest::logical_path_of(&m.id).to_string())
                }
                _ => None,
            })
            .collect();
        // #487 + #587: mention relinking is gated on the *requested source*
        // having an active symbol index. Only ingested symbol rows form that
        // index: a source-scoped rule, task, file or doc section at the active
        // generation is not a symbol, so it must not arm mention rediscovery or
        // cleanup (#632). `symbol` is canonical; `code_ast` is its stored alias.
        // A legacy store has no source-scoped rows, so this is empty and
        // mention rediscovery/cleanup is skipped; another source's rows must
        // never enable it for this source.
        let mention_active_paths: std::collections::HashSet<String> = source_memories
            .iter()
            .filter(|m| {
                m.payload.user_id == "auto-ingestor"
                    && matches!(m.payload.memory_type.as_str(), "symbol" | "code_ast")
            })
            .filter_map(|m| match crate::parser::ingest::split_scoped_id(&m.id) {
                Some((_, generation_no, _)) if generation_no == active_gen => {
                    Some(crate::parser::ingest::logical_path_of(&m.id).to_string())
                }
                _ => None,
            })
            .collect();
        let mention_relink_enabled = !mention_active_paths.is_empty();

        // Ids stored before node ids became repository-relative are absolute, so
        // a rule written to match them declares C:/proj/src/foo.rs and matches
        // nothing now. Resolve those by path suffix against the ids that do
        // exist, and leave an ambiguous suffix alone rather than guess. Only the
        // active generation's nodes are reachable: a rule always re-attaches to
        // this source's published tree, never to a superseded one. Rows stamped
        // with another source's key are excluded (#632): generation numbers are
        // per source, so a namespace-wide index would let another source's rows
        // at the same generation number satisfy this source's declarations.
        // Legacy unscoped rows stay in scope, as they always were -- a store
        // written before rows carried a source key still relinks.
        //
        // F0160: relink deliberately stays source-scoped
        // (`GenerationScope::SourceActive`) over rows filtered to this source
        // (plus legacy unscoped rows). Generation pointers are per source, so
        // a citation or declaration relinked for one source must bind only to
        // that source's published generation, never to another source's row
        // that happens to share the namespace or a generation number. Doctor
        // classification deliberately pins namespace-wide live generations
        // (`GenerationScope::NamespacePinned`); both scopes share construction
        // through `KnownIds::for_scope`.
        let known = KnownIds::active(
            memories
                .iter()
                .filter(|m| row_source_key(&m.payload.metadata).is_none_or(|sk| sk == source_key))
                .map(|m| m.id.as_str()),
            active_gen,
        );
        // The mention candidate index is scoped to the requested source (#587):
        // a rule relinked under one source resolves mentions only against that
        // source's published symbols.
        let mention_known =
            KnownIds::active(source_memories.iter().map(|m| m.id.as_str()), active_gen);
        // Cache warm-up for the mention pass below: derives the candidate
        // map once; every `detect_mentions` call thereafter reads the
        // memoized map instead of rebuilding it per memory.
        let _ = mention_known.mention_candidates();
        // Mention ownership (#587): rows explicitly stamped with another
        // source's key are never rewritten or cleaned by this source's mention
        // pass. Unscoped normative rows stay in scope, as they always were.
        // Ingested symbol rows are not owners either: they never carry mention
        // edges and are excluded from rediscovery above, so treating them as
        // cleanup owners would delete legacy edges nothing regenerates (#632).
        let mention_scope_ids: std::collections::HashSet<String> = memories
            .iter()
            .filter(|m| m.payload.user_id != "auto-ingestor")
            .filter(|m| row_source_key(&m.payload.metadata).is_none_or(|sk| sk == source_key))
            .map(|m| m.id.clone())
            .collect();

        let namespace_ids: std::collections::HashSet<&str> =
            memories.iter().map(|m| m.id.as_str()).collect();

        // Grouped by relationship because the type is part of the statement and
        // cannot be a value in it: three groups, so three statements, whatever
        // the edge count.
        let mut wanted: std::collections::HashMap<&'static str, Vec<(String, String)>> =
            std::collections::HashMap::new();
        // Vault declarations are replayed under the same ownership as their
        // materialisation (`upsert`), so a later reconcile can retire them.
        let mut vault_wanted: std::collections::HashMap<&'static str, Vec<(String, String)>> =
            std::collections::HashMap::new();
        let mut vault_citations: EdgeCitations = std::collections::HashMap::new();
        // The resolved outgoing binding set replay owns per declarer. It is
        // recorded before resolution so a declaration whose target is absent
        // still retires the alias binding it replaced.
        let mut vault_keep: std::collections::HashMap<(String, &'static str), Vec<String>> =
            std::collections::HashMap::new();
        let mut by_suffix = 0usize;
        let mut mention_pairs: Vec<(String, String)> = Vec::new();
        let mut mention_updates: Vec<(String, String)> = Vec::new();

        for memory in &memories {
            // A retired memory no longer governs anything. Replaying its
            // declarations would give the corrected-away wording its edges back.
            // Its id stays among the known targets above, though: something live
            // may still point at it.
            if is_retired(&memory.payload.metadata) {
                continue;
            }
            // An ingested node from a superseded generation must not have its
            // structural (`contained_by`) edges replayed: only this source's
            // active generation is live. Rules, facts and tasks (never
            // generation-scoped) are always live.
            if memory.payload.user_id == "auto-ingestor" {
                match crate::parser::ingest::split_scoped_id(&memory.id) {
                    Some((_, generation_no, _)) if generation_no == active_gen => {}
                    _ => continue,
                }
            }
            // Emit any shape warnings from this memory's metadata.
            let warnings = write_shape_warnings(&memory.payload);
            for w in &warnings {
                emit_write_shape_warning(namespace, &memory.id, w);
            }
            // A vault declaration names an exact id. Replay binds it verbatim
            // in this namespace, and a target not written yet stays deferred:
            // path or symbol inference would relink a colliding ingested node.
            let exact_edge_targets = has_exact_edge_targets(&memory.payload.metadata);
            let specs = edge_specs(&memory.payload.metadata);
            // Built once per flagged declarer: the evidence id hashes the
            // content, and every declaration on the row shares the same
            // coordinates.
            let provenance_source = (exact_edge_targets && !specs.is_empty()).then(|| {
                EdgeProvenanceSource::from_row(
                    &memory.payload.metadata,
                    &memory.payload.location,
                    &memory.payload.location_lines,
                    &memory.payload.content,
                )
            });
            for edge in specs {
                if exact_edge_targets && edge.points_at_target {
                    vault_keep
                        .entry((memory.id.clone(), edge.rel_type))
                        .or_default();
                }
                let target = if exact_edge_targets {
                    match crate::parser::ingest::exact_target_match(
                        namespace,
                        &edge.target_id,
                        |candidate| namespace_ids.contains(candidate),
                    ) {
                        Some(found) => found.to_string(),
                        None => continue,
                    }
                } else {
                    match known.resolve(&edge.target_id) {
                        Some(resolved) => {
                            if resolved != edge.target_id {
                                by_suffix += 1;
                            }
                            resolved
                        }
                        // Kept as declared rather than dropped: it names nothing this
                        // namespace holds, but the match is not namespaced, so it can
                        // still land on a node another namespace ingested -- which is
                        // what the statement-per-edge loop did.
                        None => edge.target_id.clone(),
                    }
                };
                let pair = if edge.points_at_target {
                    (memory.id.clone(), target)
                } else {
                    (target, memory.id.clone())
                };
                if exact_edge_targets && edge.points_at_target {
                    vault_keep
                        .entry((memory.id.clone(), edge.rel_type))
                        .or_default()
                        .push(pair.1.clone());
                }
                if let Some(source) = provenance_source.as_ref() {
                    let orientation = if edge.points_at_target {
                        "self_to_target"
                    } else {
                        "target_to_self"
                    };
                    let resolved_target = if edge.points_at_target {
                        &pair.1
                    } else {
                        &pair.0
                    };
                    let (_, entry) = edge_provenance_entry(
                        &memory.id,
                        edge.rel_type,
                        edge.declaration_index,
                        &edge.target_id,
                        resolved_target,
                        orientation,
                        source,
                    );
                    vault_citations
                        .entry(edge.rel_type)
                        .or_default()
                        .insert(pair.clone(), (memory.id.clone(), entry));
                    vault_wanted.entry(edge.rel_type).or_default().push(pair);
                } else {
                    wanted.entry(edge.rel_type).or_default().push(pair);
                }
            }

            // Mention linking (OxiRS §1.8): rediscover mentions against new index.
            if mention_relink_enabled
                && memory.payload.user_id != "auto-ingestor"
                && row_source_key(&memory.payload.metadata).is_none_or(|sk| sk == source_key)
            {
                let mut mentions = crate::mention::detect_mentions(
                    &memory.payload.content,
                    &memory.payload.location,
                    &mention_known,
                );
                mentions.retain(|m| m != &memory.id);
                if let Some(arr) = memory
                    .payload
                    .metadata
                    .get("related_to")
                    .and_then(|v| v.as_array())
                {
                    let declared: std::collections::HashSet<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                    mentions.retain(|m| !declared.contains(m));
                }
                let mut meta = memory.payload.metadata.clone();
                if mentions.is_empty() {
                    if let Some(obj) = meta.as_object_mut() {
                        obj.remove("mentions");
                    }
                } else {
                    if let Some(obj) = meta.as_object_mut() {
                        obj.insert("mentions".to_string(), serde_json::json!(mentions));
                    }
                    for m in &mentions {
                        mention_pairs.push((memory.id.clone(), m.clone()));
                    }
                }
                if meta != memory.payload.metadata {
                    mention_updates.push((memory.id.clone(), meta.to_string()));
                }
            }
        }

        if wanted.is_empty()
            && vault_wanted.is_empty()
            && vault_keep.is_empty()
            && active_paths.is_empty()
            && mention_pairs.is_empty()
            && mention_updates.is_empty()
        {
            // No work is still a successful relink: the pending marker must be
            // cleared so a later ingest does not replay recovery for this
            // generation forever. Use the same active-generation and lease
            // guard as the normal completion path.
            self.clear_pending_relink_if_active(namespace, source_key, active_gen)
                .await?;
            return Ok(0);
        }

        if by_suffix > 0 {
            println!(
                "Relinked {} edge(s) whose declared target was an older absolute path",
                by_suffix
            );
        }

        let namespace_owned = namespace.to_string();
        // Replay writes every retained binding and every mention edge, plus
        // the metadata rows carrying their provenance. Account for all of it
        // before the write, not just for the declarer (#453 follow-up).
        let incoming = wanted
            .iter()
            .chain(vault_wanted.iter())
            .fold(0u64, |total, (rel, pairs)| {
                total.saturating_add(estimate_edge_pairs_bytes(
                    rel,
                    pairs
                        .iter()
                        .map(|(source, target)| (source.as_str(), target.as_str())),
                ))
            })
            .saturating_add(estimate_edge_pairs_bytes(
                "RELATES_TO",
                mention_pairs
                    .iter()
                    .map(|(source, target)| (source.as_str(), target.as_str())),
            ))
            .saturating_add(mention_updates.iter().fold(0u64, |total, (_, meta)| {
                total
                    .saturating_add(meta.len() as u64)
                    .saturating_add(ROW_OVERHEAD_BYTES)
            }));
        let source_key_owned = source_key.to_string();
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            namespace, source_key,
        ));
        let lease = escape_ladybug_string(&crate::parser::generation::stage_lease_id(
            namespace, source_key, active_gen,
        ));
        self.write_with_deadline_within_cap("relinking the graph", Some(incoming), move |conn| {
            // One transaction: a later statement failing must not leave an
            // earlier mentions rewrite, stub retirement or edge replay
            // committed against a pointer the caller is about to roll back.
            conn.query("BEGIN TRANSACTION")?;
            // Re-check inside the write turn. The plan was built from an
            // active-generation snapshot taken before this turn; a newer
            // publication may have landed in between, and applying the stale
            // plan (or clearing its pending marker) would strand the newer
            // tree with missing edges.
            let active_read = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.active_generation, g.namespace, g.source_key"
            );
            let owner = conn
                .query(&active_read)?
                .next()
                .map(|row| row.row_result())
                .transpose()?;
            let current = owner
                .as_ref()
                .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as u64)
                .unwrap_or(0);
            let owner_matches = owner.as_ref().is_none_or(|row| {
                format!("{}", row[1]) == namespace_owned && format!("{}", row[2]) == source_key_owned
            });
            if current != active_gen || !owner_matches {
                return Err(rollback_or_report(
                    conn,
                    anyhow::anyhow!(
                        "stale relink plan: generation {active_gen} no longer owns this pointer; refusing to apply its edges"
                    ),
                ));
            }
            let inner: Result<usize> = (|| {
            // Update only mentions metadata rows that actually changed, batched
            // via UNWIND to avoid a separate write transaction per memory.
            for chunk in mention_updates.chunks(100) {
                let list = chunk
                    .iter()
                    .map(|(id, meta)| {
                        format!(
                            "{{id: '{}', meta: '{}'}}",
                            escape_ladybug_string(id),
                            escape_ladybug_string(meta)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let batch_q = format!(
                    "UNWIND [{}] AS u MATCH (m:Memory {{id: u.id}}) WHERE m.namespace = '{}' SET m.metadata = u.meta",
                    list,
                    escape_ladybug_string(&namespace_owned)
                );
                if let Err(e) = conn.query(&batch_q) {
                    tracing::warn!("relink: mentions metadata batch write failed ({e}), falling back to per-row");
                    for (id, meta) in chunk {
                        let q = format!(
                            "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' SET m.metadata = '{}'",
                            escape_ladybug_string(&namespace_owned),
                            escape_ladybug_string(id),
                            escape_ladybug_string(meta)
                        );
                        conn.query(&q).map_err(|e| {
                            anyhow::anyhow!("relink: mentions metadata write failed for {id}: {e}")
                        })?;
                    }
                }
            }
            // Retire stubs before replaying edges: the replayed declaration
            // then points at the real node, not the placeholder it replaced.
            let _ = retire_replaced_stubs(conn, &namespace_owned, &active_paths)?;
            let mut created = 0usize;
            let relink_now = chrono::Utc::now().timestamp();
            // Vault declarations first: a pair declared by both a flagged row
            // and an ordinary row belongs to reconciliation.
            let vault_replay = EdgeReplay {
                namespace: &namespace_owned,
                generation: active_gen,
                now: relink_now,
                extractor: "upsert",
                citations: Some(&vault_citations),
            };
            for (rel_type, pairs) in &vault_wanted {
                created += create_missing_edges(conn, rel_type, pairs, &vault_replay)?;
            }
            // Replay owns the exact binding set, so retire what the preferred
            // targets replaced before ordinary declarations replay: a pair
            // both declare is then re-created under its own owner.
            for ((declarer, rel_type), keep) in &vault_keep {
                reconcile_declared_edges_on(
                    conn,
                    &namespace_owned,
                    declarer,
                    rel_type,
                    keep,
                )?;
            }
            let relink_replay = EdgeReplay {
                namespace: &namespace_owned,
                generation: active_gen,
                now: relink_now,
                extractor: "relink",
                citations: None,
            };
            for (rel_type, pairs) in &wanted {
                created += create_missing_edges(conn, rel_type, pairs, &relink_replay)?;
            }
            // Only delete existing mention-detector edges if any are stale
            // (not present in the current mention_pairs set). Skip entirely when
            // mention relink is disabled (#487: legacy unscoped stores have no
            // active-generation symbol index to rediscover against).
            if mention_relink_enabled {
                let wanted_mention_set: std::collections::HashSet<&(String, String)> =
                    mention_pairs.iter().collect();
                let existing_mention_q = format!(
                    "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory) WHERE a.namespace = '{}' AND r.extractor = 'mention-detector' RETURN a.id, b.id",
                    escape_ladybug_string(&namespace_owned)
                );
                // Only edges owned by this source's rows (or unscoped rows)
                // are candidates: another source's mention edges belong to
                // its own relink (#587).
                let mut stale_mention_pairs: Vec<(String, String)> = Vec::new();
                for row in conn.query(&existing_mention_q)? {
                    let row = row.row_result()?;
                    let pair = (format!("{}", row[0]), format!("{}", row[1]));
                    if mention_scope_ids.contains(&pair.0) && !wanted_mention_set.contains(&pair) {
                        stale_mention_pairs.push(pair);
                    }
                }
                // Delete only the stale pairs, batched: a namespace-wide wipe
                // would also strip another source's mention edges (#587).
                for chunk in stale_mention_pairs.chunks(100) {
                    let list = chunk
                        .iter()
                        .map(|(a, b)| {
                            format!(
                                "{{a: '{}', b: '{}'}}",
                                escape_ladybug_string(a),
                                escape_ladybug_string(b)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let del_q = format!(
                        "UNWIND [{}] AS u MATCH (a:Memory {{id: u.a}})-[r:RELATES_TO]->(b:Memory {{id: u.b}}) WHERE a.namespace = '{}' AND r.extractor = 'mention-detector' AND {} DELETE r",
                        list,
                        escape_ladybug_string(&namespace_owned),
                        non_quarantine_predicate("b")
                    );
                    conn.query(&del_q).map_err(|e| {
                        anyhow::anyhow!("relink: mention-detector edge cleanup failed: {e}")
                    })?;
                }
                if !mention_pairs.is_empty() {
                    created += create_missing_edges(
                        conn,
                        "RELATES_TO",
                        &mention_pairs,
                        &EdgeReplay {
                            namespace: &namespace_owned,
                            generation: active_gen,
                            now: relink_now,
                            extractor: "mention-detector",
                            citations: None,
                        },
                    )?;
                }
            }
            Ok(created)
            })();
            match inner {
                Ok(created) => {
                    // Clear only the marker this relink completed, and only
                    // while the pointer still names its generation. Another
                    // publication must keep its own pending recovery. A failed
                    // clear rolls the transaction back so the caller can retry
                    // rather than reporting a complete graph with a stale marker.
                    let clear = format!(
                        "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' AND g.active_generation = {active_gen} AND (g.stage_lease_id = '{lease}' OR (g.stage_lease_id = '' AND g.namespace = '{}' AND g.source_key = '{}')) SET g.relink_pending = false",
                        escape_ladybug_string(&namespace_owned),
                        escape_ladybug_string(&source_key_owned)
                    );
                    conn.query(&clear).map_err(|e| {
                        anyhow::anyhow!("relink: could not clear the pending marker: {e}")
                    })?;
                    conn.query("COMMIT")?;
                    Ok(created)
                }
                Err(e) => {
                    Err(rollback_or_report(conn, e))
                }
            }
        })
        .await
    }

    pub(super) async fn rebind_declared_edges_body(
        &self,
        namespace: &str,
        id: &str,
        rel_type: &str,
        declared: &[String],
        keep: &[String],
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "declared-edge rebinding")?;
        reject_embedded_namespace(namespace, "declared-edge rebinding")?;
        if !is_valid_relation_name(rel_type) {
            anyhow::bail!("invalid relation name for edge rebind: {rel_type}");
        }
        let namespace = namespace.to_string();
        let id = id.to_string();
        let rel_type = rel_type.to_string();
        let keep_owned = keep.to_vec();
        let declared_owned = declared.to_vec();
        // Rebinding and stale-edge reconciliation are ONE admitted write: a
        // refused second phase must not leave the first phase's edges behind.
        // Both phases rewrite the row's metadata column in full (the
        // rebind adds provenance; the reconcile can rewrite it again), so
        // the existing metadata length is charged twice, once per rewrite.
        let metadata_len = self.metadata_len_for_estimate(&namespace, &id).await?;
        let incoming = estimate_edge_targets_bytes(&rel_type, &id, keep.iter().map(String::as_str))
            .saturating_add(estimate_edge_targets_bytes(
                &rel_type,
                &id,
                keep.iter().map(String::as_str),
            ))
            .saturating_add(estimate_maintenance_wal_bytes(
                &[&namespace, &id, &rel_type],
                1,
            ))
            .saturating_add(metadata_len.saturating_mul(2));
        let created = self
            .write_with_deadline_within_cap(
                "rebinding declared edges",
                Some(incoming),
                move |conn| {
                    if keep_owned.is_empty() {
                        reconcile_declared_edges_on(conn, &namespace, &id, &rel_type, &keep_owned)?;
                        return Ok(0);
                    }
                    let safe_ns = escape_ladybug_string(&namespace);
                    let safe_id = escape_ladybug_string(&id);
                    let targets = keep_owned
                        .iter()
                        .map(|target| format!("'{}'", escape_ladybug_string(target)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    // Existing targets are not churn: only a genuinely new binding
                    // is reported as materialised.
                    let existing_query = format!(
                        "MATCH (a:Memory {{id: '{safe_id}'}})-[r:{rel_type}]->(b:Memory) \
                     WHERE a.namespace = '{safe_ns}' AND b.id IN [{targets}] RETURN b.id"
                    );
                    let mut existing = std::collections::HashSet::new();
                    for row in conn.query(&existing_query)? {
                        let row = row.row_result()?;
                        existing.insert(format!("{}", row[0]));
                    }
                    // The unchanged head is the provenance source: its stored
                    // coordinates are what `upsert` would have stamped had the
                    // declaration reached it on this pass.
                    let source = {
                        let query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                         RETURN m.metadata, m.location, m.location_lines, m.content"
                    );
                        let mut rows = conn.query(&query)?;
                        rows.next()
                            .map(|row| row.row_result())
                            .transpose()?
                            .map(|row| {
                                let metadata = match &row[0] {
                                    lbug::Value::String(raw) => serde_json::from_str(raw)
                                        .unwrap_or_else(|_| serde_json::json!({})),
                                    _ => serde_json::json!({}),
                                };
                                EdgeProvenanceSource::from_row(
                                    &metadata,
                                    &format!("{}", row[1]),
                                    &format!("{}", row[2]),
                                    &format!("{}", row[3]),
                                )
                            })
                    };
                    let now = chrono::Utc::now().timestamp();
                    let mut created = 0usize;
                    let mut fresh_entries: Vec<Value> = Vec::new();
                    for (index, target) in keep_owned.iter().enumerate() {
                        if existing.contains(target) {
                            continue;
                        }
                        let declared_target = declared_owned
                            .get(index)
                            .map(String::as_str)
                            .unwrap_or(target.as_str());
                        let (evidence_id, entry) = match &source {
                            Some(source) => {
                                let (evidence_id, entry) = edge_provenance_entry(
                                    &id,
                                    &rel_type,
                                    index,
                                    declared_target,
                                    target,
                                    "self_to_target",
                                    source,
                                );
                                (evidence_id, Some(entry))
                            }
                            None => (id.clone(), None),
                        };
                        let safe_target = escape_ladybug_string(target);
                        let safe_evidence = escape_ladybug_string(&evidence_id);
                        // Both endpoints must belong to the namespace; a global
                        // MATCH on a repeated id would otherwise bridge namespaces.
                        let query = format!(
                        "MATCH (a:Memory {{id: '{safe_id}'}}), (b:Memory {{id: '{safe_target}'}}) \
                         WHERE a.namespace = '{safe_ns}' AND b.namespace = '{safe_ns}' \
                         MERGE (a)-[r:{rel_type}]->(b) ON CREATE SET r.source = '{safe_ns}', \
                         r.valid_from = {now}, r.valid_to = 0, r.generation = 0, \
                         r.extractor = 'upsert', r.confidence = 1.0, \
                         r.evidence_id = '{safe_evidence}', r.origin = 'local' RETURN r"
                    );
                        // A target that vanished between planning and this write
                        // binds nothing, exactly like upsert, and reports no edge.
                        for _row in conn.query(&query)? {
                            created += 1;
                            if let Some(entry) = entry.clone() {
                                fresh_entries.push(entry);
                            }
                        }
                    }
                    if !fresh_entries.is_empty() {
                        let read_q = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                         RETURN m.metadata"
                    );
                        let mut rows = conn.query(&read_q)?;
                        if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
                            if let lbug::Value::String(meta_str) = &row[0] {
                                if let Ok(mut meta) = serde_json::from_str::<Value>(meta_str) {
                                    if let Some(obj) = meta.as_object_mut() {
                                        let sources = obj
                                            .entry("edge_sources".to_string())
                                            .or_insert_with(|| serde_json::json!([]));
                                        if !sources.is_array() {
                                            *sources = serde_json::json!([]);
                                        }
                                        let sources = sources.as_array_mut().expect("array");
                                        for entry in fresh_entries {
                                            // One citation per live binding: only
                                            // the entry for this binding is
                                            // replaced, so retained declarations
                                            // and earlier rebinds keep theirs.
                                            sources.retain(|existing| {
                                                !(existing.get("rel_type") == entry.get("rel_type")
                                                    && existing.get("extractor")
                                                        == entry.get("extractor")
                                                    && existing.get("resolved_target")
                                                        == entry.get("resolved_target"))
                                            });
                                            sources.push(entry);
                                        }
                                        if let Ok(new_meta) = serde_json::to_string(&meta) {
                                            let update_q = format!(
                                                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' \
                                             AND m.id = '{safe_id}' SET m.metadata = '{}'",
                                                escape_ladybug_string(&new_meta)
                                            );
                                            conn.query(&update_q)?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    reconcile_declared_edges_on(conn, &namespace, &id, &rel_type, &keep_owned)?;
                    Ok(created)
                },
            )
            .await?;
        Ok(created)
    }
}
