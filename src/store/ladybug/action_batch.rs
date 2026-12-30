use super::Arc;
use super::Connection;
use super::GraphName;
use super::KnownIds;
use super::LadybugStore;
use super::ManagedBatchAccumulator;
use super::MemoryPayload;
use super::ONTOLOGY_MEMORY_TYPE;
use super::OntologyLoad;
#[cfg(test)]
use super::PathBuf;
use super::QUARANTINE_NAMESPACE;
use super::Result;
use super::RowResult;
use super::Value;
use super::VectorStore;
use super::active_index_row;
use super::active_registry_row_in_conn;
use super::add_managed_ontology_graph_on_conn;
use super::cypher_float_array;
use super::drop_managed_ontology_graph_on_conn;
use super::edge_specs;
use super::ensure_no_dependent_managed_imports_on_conn;
use super::escape_ladybug_string;
use super::estimate_action_write_bytes;
use super::extract_row_updated_at_epoch;
use super::graph_name_in_scope;
use super::is_valid_relation_name;
use super::load_ontology_row_into_index;
use super::managed_batch_row_transition;
use super::memory_payload_in_conn;
use super::non_quarantine_predicate;
use super::ontology_projection_options;
use super::ontology_projection_role;
use super::prevalidate_registry_shacl;
use super::reject_embedded_namespace;
use super::resolve_target_on_write;
use super::rollback_or_report_action;
use super::strip_vault_provenance;
use super::table_exists_checked;
use super::validate_managed_payload;

/// One row address as the caller spelled it and the exact spelling its owning
/// namespace gives it. The action transaction resolves which spelling names a
/// live row (see `LadybugStore::commit_action_batch`).
///
/// `is_write` separates an authoritative row write from a mere query key: only
/// a write may be refused because another namespace owns the address, so a
/// reference to a foreign row never aborts the batch.
#[derive(Clone)]
struct ActionIdPair {
    pub(super) raw: String,
    canonical: String,
    is_write: bool,
}

impl LadybugStore {
    pub async fn refresh_ontology(&self, namespace: &str) {
        // `#8`: the recovery namespace never contributes ontology rows.
        if namespace == QUARANTINE_NAMESPACE {
            return;
        }
        let namespace_owned = namespace.to_string();
        let loaded = self
            .with_conn(
                move |conn: &Connection| -> Result<OntologyLoad> {
                    let safe_ns = escape_ladybug_string(&namespace_owned);
                    let mut registry = None;
                    if let Some((id, payload)) = active_registry_row_in_conn(
                        conn,
                        &namespace_owned,
                        chrono::Utc::now().timestamp(),
                    )? {
                        // Registry authority is shared with the catalog. Read/ambiguity
                        // errors fail this load so the outer refresh path preserves the
                        // last good cache instead of silently dropping registry input.
                        registry = Some((id, payload.metadata));
                    }

                    let mut actions = Vec::new();
                    let action_query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = 'action_type' RETURN m.id, m.content, m.user_id, m.agent_name, m.location, m.location_lines, m.metadata",
                        safe_ns
                    );
                    if let Ok(rows) = conn.query(&action_query) {
                        for row in rows {
                            let row = row.row_result()?;
                            let id = format!("{}", row[0]);
                            let content = format!("{}", row[1]);
                            let user_id = format!("{}", row[2]);
                            let agent_name_str = format!("{}", row[3]);
                            let location = format!("{}", row[4]);
                            let location_lines = format!("{}", row[5]);
                            let meta_str = format!("{}", row[6]);
                            let metadata = serde_json::from_str::<serde_json::Value>(&meta_str)
                                .unwrap_or_else(|_| serde_json::json!({}));
                            actions.push((
                                id,
                                MemoryPayload {
                                    content,
                                    user_id,
                                    memory_type: "action_type".to_string(),
                                    agent_name: if agent_name_str.is_empty()
                                        || agent_name_str == "unknown"
                                    {
                                        None
                                    } else {
                                        Some(agent_name_str)
                                    },
                                    location,
                                    location_lines,
                                    metadata,
                                },
                            ));
                        }
                    }

                    let mut concepts = Vec::new();
                    let concept_query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = 'concept' RETURN m.id, m.content, m.user_id, m.agent_name, m.location, m.location_lines, m.metadata",
                        safe_ns
                    );
                    if let Ok(rows) = conn.query(&concept_query) {
                        for row in rows {
                            let row = row.row_result()?;
                            let id = format!("{}", row[0]);
                            let content = format!("{}", row[1]);
                            let user_id = format!("{}", row[2]);
                            let agent_name_str = format!("{}", row[3]);
                            let location = format!("{}", row[4]);
                            let location_lines = format!("{}", row[5]);
                            let meta_str = format!("{}", row[6]);
                            let metadata = serde_json::from_str::<serde_json::Value>(&meta_str)
                                .unwrap_or_else(|_| serde_json::json!({}));
                            concepts.push((
                                id,
                                MemoryPayload {
                                    content,
                                    user_id,
                                    memory_type: "concept".to_string(),
                                    agent_name: if agent_name_str.is_empty()
                                        || agent_name_str == "unknown"
                                    {
                                        None
                                    } else {
                                        Some(agent_name_str)
                                    },
                                    location,
                                    location_lines,
                                    metadata,
                                },
                            ));
                        }
                    }

                    // Ontology rows are authoritative index input: a failed
                    // read keeps the last good cache instead of silently
                    // refreshing as if the namespace had no ontology rows.
                    let mut ontologies = Vec::new();
                    let ontology_query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = '{}' RETURN m.id, m.content, m.user_id, m.agent_name, m.location, m.location_lines, m.metadata",
                        safe_ns, ONTOLOGY_MEMORY_TYPE
                    );
                    for row in conn.query(&ontology_query)? {
                        let row = row.row_result()?;
                        let id = format!("{}", row[0]);
                        let content = format!("{}", row[1]);
                        let user_id = format!("{}", row[2]);
                        let agent_name_str = format!("{}", row[3]);
                        let location = format!("{}", row[4]);
                        let location_lines = format!("{}", row[5]);
                        let meta_str = format!("{}", row[6]);
                        let metadata = serde_json::from_str::<serde_json::Value>(&meta_str)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        ontologies.push((
                            id,
                            MemoryPayload {
                                content,
                                user_id,
                                memory_type: ONTOLOGY_MEMORY_TYPE.to_string(),
                                agent_name: if agent_name_str.is_empty()
                                    || agent_name_str == "unknown"
                                {
                                    None
                                } else {
                                    Some(agent_name_str)
                                },
                                location,
                                location_lines,
                                metadata,
                            },
                        ));
                    }

                    Ok((registry, actions, concepts, ontologies))
                },
            )
            .await;
        let (registry, action_rows, concept_rows, ontology_rows) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                // A busy or failed read must leave the last good index in
                // place. Replacing it with a default index would silently drop
                // custom action types, SHACL shapes, and domains until the
                // next successful refresh.
                tracing::warn!(
                    "keeping the cached ontology for namespace '{}': refresh read failed: {}",
                    namespace,
                    error
                );
                return;
            }
        };
        let now_ts = chrono::Utc::now().timestamp();
        let mut idx = registry
            .as_ref()
            .map(|(_, metadata)| crate::rdf::OntologyIndex::from_registry_metadata(metadata))
            .unwrap_or_default();
        // The shipped vocabulary relations (sub-classes, equivalences,
        // sub-properties, symmetric/transitive properties...) are always in
        // the index; ontology rows and the registry may refine or extend them.
        idx.load_vocabulary_value(crate::traits::memory_vocabulary());

        // Ontology rows load in deterministic (valid_from, id) order. Each
        // row overlays the previous one, so the later row wins on a conflicting
        // term or shape definition.
        let mut active_ontology: Vec<(i64, String, MemoryPayload)> = ontology_rows
            .into_iter()
            .filter_map(|(id, payload)| active_index_row(id, payload, now_ts))
            .collect();
        active_ontology.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_vf, row_id, payload) in active_ontology {
            if let Err(error) = load_ontology_row_into_index(&mut idx, &row_id, &payload) {
                // A stored historical row can be malformed even though the
                // write path refuses new ones: warn with the row id and skip
                // it for index load only.
                tracing::warn!(
                    "skipping ontology row '{}' in namespace '{}': {}",
                    row_id,
                    namespace,
                    error
                );
            }
        }

        // Registry metadata is the namespace control plane and loads last:
        // its vocabulary and SHACL shapes outrank every ontology row.
        if let Some((registry_id, m)) = registry.as_ref() {
            if let Some(v) = m.get("vocabulary") {
                let mut registry_vocab = crate::rdf::OntologyIndex::default();
                registry_vocab.load_vocabulary_value(v);
                idx.overlay_higher_priority(&registry_vocab, registry_id);
            }
            if let Some(ttl) = m.get("shacl_shapes").and_then(|v| v.as_str()) {
                // Pre-validate before any index mutation: an oversize or
                // malformed historical registry document must warn and skip,
                // naming its source row, not allocate or panic mid-merge.
                match prevalidate_registry_shacl(ttl) {
                    Ok(()) => {
                        if let Err(error) = idx.merge_shacl_document(ttl, registry_id) {
                            tracing::warn!(
                                "skipping registry SHACL shapes from '{}' in namespace '{}': {}",
                                registry_id,
                                namespace,
                                error
                            );
                        }
                    }
                    Err(error) => tracing::warn!(
                        "skipping registry SHACL shapes from '{}' in namespace '{}': {}",
                        registry_id,
                        namespace,
                        error
                    ),
                }
            }
            if let Some(extra_dom) = m.get("default_domain").and_then(|v| v.as_str()) {
                idx.add_domain(crate::rdf::ontology::DomainEntry {
                    slug: extra_dom.to_string(),
                    parent: None,
                    aliases: Vec::new(),
                    concept_iri: None,
                });
            }
        }

        // Hydrate concept taxonomy rows into the OntologyIndex cache.
        idx.load_concept_rows(&concept_rows, now_ts);

        // Compile active action_type rows in deterministic (valid_from, id) order.
        let mut active_actions: Vec<(i64, String, MemoryPayload)> = action_rows
            .into_iter()
            .filter_map(|(id, payload)| active_index_row(id, payload, now_ts))
            .collect();
        active_actions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_vf, row_id, payload) in active_actions {
            match crate::rdf::action::ActionTypeDefinition::from_payload(&payload) {
                Ok(def) => {
                    let violations = def.validate_definition();
                    if violations.is_empty() {
                        idx.action_types.insert(def.slug.clone(), def);
                    } else {
                        tracing::warn!(
                            "skipping invalid action_type '{}' in namespace '{}': {:?}",
                            row_id,
                            namespace,
                            violations
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "skipping malformed action_type '{}' in namespace '{}': {}",
                        row_id,
                        namespace,
                        err
                    );
                }
            }
        }
        // Keep the read-side accessors honest for every registry shape: an
        // empty global domain must degenerate to "no children / not
        // symmetric" rather than panicking.
        let global_budget = crate::rdf::ontology::QueryBudget::default();
        let _ = (
            idx.domains().len(),
            idx.domain("global"),
            idx.children_of("global"),
            idx.is_symmetric("RELATES_TO"),
            idx.closure_governs("global", &[], &global_budget),
        );
        // Insert into per-namespace map (read-modify-write on ArcSwap).
        let cur = self.ontology.load();
        let mut map: std::collections::BTreeMap<String, crate::rdf::OntologyIndex> =
            (**cur).clone();
        map.insert(namespace.to_string(), idx);
        self.ontology.store(std::sync::Arc::new(map));
    }

    /// Get the cached ontology index for a namespace, building on demand (empty if missing).
    pub fn get_ontology(&self, namespace: &str) -> crate::rdf::OntologyIndex {
        let cur = self.ontology.load();
        cur.get(namespace).cloned().unwrap_or_default()
    }

    /// Access the counterfactual scenario overlay registry for this store.
    pub fn scenarios(&self) -> &crate::rdf::scenario::ScenarioRegistry {
        &self.scenarios
    }

    /// Check whether a directed relationship `(from)-[r:relation]->(to)` exists between two rows in `namespace`.
    pub async fn has_edge(
        &self,
        namespace: &str,
        from: &str,
        relation: &str,
        to: &str,
    ) -> Result<bool> {
        // `#8`: the recovery namespace is not an ordinary graph. Answer the
        // same empty result `list_edges` does before opening any query, so a
        // caller cannot observe recovery-only edges.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(false);
        }
        let rel = match relation {
            "GOVERNS" | "DEPENDS_ON" | "RELATES_TO" | "CONTAINS" | "EXTRACTED_FROM" => {
                relation.to_string()
            }
            _ => anyhow::bail!("unsupported relation '{relation}'"),
        };
        let ns = namespace.to_string();
        let src = from.to_string();
        let dst = to.to_string();
        self.with_conn(move |conn| {
            let q = format!(
                "MATCH (a:Memory {{id: '{}', namespace: '{}'}})-[r:{rel}]->(b:Memory {{id: '{}', namespace: '{}'}}) RETURN a.id LIMIT 1",
                escape_ladybug_string(&src),
                escape_ladybug_string(&ns),
                escape_ladybug_string(&dst),
                escape_ladybug_string(&ns)
            );
            let mut res = conn.query(&q)?;
            Ok(res.next().map(|r| r.row_result()).transpose()?.is_some())
        })
        .await
    }

    #[cfg(test)]
    pub fn set_action_batch_fail_after_writes(&self, n: Option<usize>) {
        let mut map = action_batch_fail_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match n {
            Some(limit) => {
                map.insert(self.local_path.clone(), limit);
            }
            None => {
                map.remove(&self.local_path);
            }
        }
    }

    #[cfg(test)]
    fn action_batch_fail_limit(&self) -> Option<usize> {
        action_batch_fail_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.local_path)
            .copied()
    }

    #[cfg(not(test))]
    fn action_batch_fail_limit(&self) -> Option<usize> {
        None
    }

    /// Minimal pre-write enrichment for batch-staged memory rows (concept_iri/facets).
    /// Used by task completion atomic path so completion-written memories carry the
    /// same metadata enrichment as normal upsert.
    pub async fn enrich_payload_for_batch(
        &self,
        namespace: &str,
        _id: &str,
        payload: &mut MemoryPayload,
    ) {
        if payload.metadata.is_object() {
            let now_ts = chrono::Utc::now().timestamp();
            crate::domain::materialize_facets_bitemporal(
                &payload.memory_type,
                &mut payload.metadata,
                now_ts,
            );
        }
        if payload.metadata.get("concept_iri").is_none() {
            if let Some(domain_val) = payload.metadata.get("domain").cloned() {
                let domains: Vec<String> = match &domain_val {
                    serde_json::Value::String(s) => vec![s.clone()],
                    serde_json::Value::Array(arr) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect(),
                    _ => vec![],
                };
                let mut slugs: Vec<String> = domains
                    .iter()
                    .filter_map(|d| crate::domain::normalize_domain_slug(d))
                    .collect();
                slugs.sort();
                slugs.dedup();
                if !slugs.is_empty() {
                    let reg_payload_opt = match self.stored_registry_row(namespace).await {
                        Ok(v) => v,
                        Err(e) => {
                            let reason = if crate::registry::is_ambiguous_registry_error(&e) {
                                "ambiguous registry rows"
                            } else {
                                "store read failed"
                            };
                            tracing::warn!(
                                "enrich_payload_for_batch registry read failed for '{namespace}': {reason}"
                            );
                            None
                        }
                    };
                    let mut iris: Vec<String> = Vec::new();
                    if let Some((_, reg_payload)) = &reg_payload_opt {
                        let entries =
                            crate::registry::registry_domain_entries(&reg_payload.metadata);
                        for slug in &slugs {
                            for e in &entries {
                                if e.get("slug").and_then(|s| s.as_str()) == Some(slug.as_str()) {
                                    if let Some(iri) = e.get("concept_iri").and_then(|v| v.as_str())
                                    {
                                        if !iri.trim().is_empty()
                                            && !iris.contains(&iri.to_string())
                                        {
                                            iris.push(iri.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if iris.is_empty() {
                        let reg_meta = reg_payload_opt
                            .as_ref()
                            .map(|(_, p)| p.metadata.clone())
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(cfg) = crate::ontology_grounding::resolve_config(&reg_meta) {
                            if let Ok(vocab) = crate::ontology_grounding::load_vocabulary(&cfg.path)
                            {
                                iris = crate::ontology_grounding::concept_iris_from_vocabulary(
                                    &vocab, &slugs,
                                );
                            }
                        }
                    }
                    if !iris.is_empty() {
                        let val = if iris.len() == 1 {
                            serde_json::json!(iris[0])
                        } else {
                            let mut s = iris.clone();
                            s.sort();
                            s.dedup();
                            serde_json::json!(s)
                        };
                        if let Some(obj) = payload.metadata.as_object_mut() {
                            obj.insert("concept_iri".to_string(), val);
                        }
                    }
                }
            }
        }
    }

    /// Compute mention RELATES_TO edge deltas for a batch-staged memory row.
    /// Also stamps `metadata.mentions` to match upsert behavior.
    pub async fn mention_edge_deltas_for_batch(
        &self,
        namespace: &str,
        id: &str,
        payload: &mut MemoryPayload,
    ) -> Result<Vec<crate::rdf::action::EdgeDelta>, String> {
        if payload.user_id == "auto-ingestor" {
            return Ok(Vec::new());
        }
        let ids = self
            .mention_symbol_ids(namespace)
            .await
            .map_err(|e| e.to_string())?;
        let known = KnownIds::new(ids.iter().map(|s| s.as_str()));
        let mut mentions =
            crate::mention::detect_mentions(&payload.content, &payload.location, &known);
        // Exclude every spelling the row may be known by: the caller's raw
        // address and the namespace-canonical address. A self-mention under
        // either must not create an edge to itself.
        let raw_id = id.to_string();
        let canonical_id = crate::domain::canonicalize_id_for_namespace(id, namespace)
            .unwrap_or_else(|_| raw_id.clone());
        mentions.retain(|m| m != &raw_id && m != &canonical_id);
        if let Some(arr) = payload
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
        if let Some(obj) = payload.metadata.as_object_mut() {
            if mentions.is_empty() {
                obj.remove("mentions");
            } else {
                obj.insert("mentions".to_string(), serde_json::json!(mentions.clone()));
            }
        }
        let mut out = Vec::new();
        for m in mentions {
            out.push(crate::rdf::action::EdgeDelta {
                source: id.to_string(),
                relation: "RELATES_TO".to_string(),
                target: m,
                existed_before: false,
                op: crate::rdf::action::EdgeMutationOp::EnsurePresent,
            });
        }
        Ok(out)
    }

    /// Upsert-parity edge-target enrichment for a batch-staged memory row
    /// (issue #532): rewrite unqualified targets in `payload.metadata` to
    /// their resolved, unpinned spelling when unambiguous, and stage the stub
    /// file or directory node a rule's unqualified `governs` target names
    /// when it resolves to nothing yet, together with the `GOVERNS` edge
    /// delta that anchors it. `exact_edge_targets` opts out exactly as it
    /// does for an upsert.
    pub async fn rewrite_targets_and_stub_nodes_for_batch(
        &self,
        namespace: &str,
        id: &str,
        payload: &mut MemoryPayload,
    ) -> Result<
        (
            Vec<crate::rdf::action::StagedMemoryWrite>,
            Vec<crate::rdf::action::EdgeDelta>,
        ),
        String,
    > {
        use crate::rdf::action::{EdgeDelta, EdgeMutationOp, StagedMemoryWrite};
        const EDGE_KEYS: [&str; 5] = [
            "related_to",
            "contained_by",
            "governs",
            "extracted_from",
            "depends_on",
        ];
        if payload
            .metadata
            .get("exact_edge_targets")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok((Vec::new(), Vec::new()));
        }
        let has_unqualified = EDGE_KEYS.iter().any(|key| {
            payload
                .metadata
                .get(*key)
                .and_then(|v| v.as_array())
                .is_some_and(|arr| {
                    arr.iter().any(|item| {
                        item.as_str().is_some_and(|s| {
                            !s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
                        })
                    })
                })
        });
        if !has_unqualified {
            return Ok((Vec::new(), Vec::new()));
        }
        // Fresh symbol list, not `mention_symbol_ids`: that cache is keyed to
        // the active generations and assumes symbol rows only ever appear
        // through ingest (which bumps a generation). A completion can name a
        // file row written since the cache was seeded — a direct API upsert,
        // or a stub materialised by an earlier upsert — so the one-shot batch
        // path pays for a fresh read instead of trusting a stale entry.
        let ids = self
            .symbol_ids(namespace)
            .await
            .map_err(|e| e.to_string())?;
        let known = KnownIds::new(ids.iter().map(|s| s.as_str()));
        let mut stub_writes: Vec<StagedMemoryWrite> = Vec::new();
        let mut stub_edges: Vec<EdgeDelta> = Vec::new();
        for key in EDGE_KEYS {
            let Some(arr) = payload
                .metadata
                .get(key)
                .and_then(|v| v.as_array())
                .cloned()
            else {
                continue;
            };
            let mut new_arr = Vec::with_capacity(arr.len());
            let mut changed = false;
            for item in arr {
                let Some(s) = item.as_str() else {
                    new_arr.push(item);
                    continue;
                };
                if s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                    new_arr.push(Value::String(s.to_string()));
                    continue;
                }
                if let Some(resolved) = known.resolve(s) {
                    // Never pin a rule to one ingest generation: the stored
                    // spelling is the unpinned `ns::path` form, as in upsert.
                    let stored = match crate::parser::ingest::unpinned_target(&resolved) {
                        Some(stored) => stored,
                        None => resolved,
                    };
                    new_arr.push(Value::String(stored));
                    changed = true;
                    continue;
                }
                // Unqualified and unresolvable: a rule's governs target
                // stages the same stub file node an upsert would
                // materialise (spec §3.2), so the declaration still anchors
                // instead of deferring forever.
                if key == "governs" && payload.memory_type == "rule" {
                    let node_path = crate::parser::ingest::normalize_node_path(s);
                    if node_path.is_empty() {
                        new_arr.push(Value::String(s.to_string()));
                        continue;
                    }
                    let stub_id = crate::parser::ingest::qualified_id(namespace, &node_path);
                    let already_staged = stub_writes.iter().any(|w| w.id == stub_id);
                    let exists = if already_staged {
                        true
                    } else {
                        self.get(namespace, &stub_id)
                            .await
                            .map_err(|e| e.to_string())?
                            .is_some()
                    };
                    if !exists {
                        stub_writes.push(StagedMemoryWrite {
                            id: stub_id.clone(),
                            // The same zero vector an upsert's stub carries
                            // (R16): zeros of the store's width, not embedder
                            // output, so no producer identity is recorded.
                            vector: vec![0.0f32; self.dimensions],
                            payload: MemoryPayload {
                                content: String::new(),
                                user_id: "auto-ingestor".to_string(),
                                memory_type: if s.ends_with('/') {
                                    "directory".to_string()
                                } else {
                                    "file".to_string()
                                },
                                agent_name: Some("neurostrata-stub".to_string()),
                                location: node_path.clone(),
                                location_lines: String::new(),
                                metadata: serde_json::json!({
                                    "stub": true,
                                    "absolute_path": node_path,
                                }),
                            },
                        });
                    }
                    stub_edges.push(EdgeDelta {
                        source: id.to_string(),
                        relation: "GOVERNS".to_string(),
                        target: stub_id,
                        existed_before: false,
                        op: EdgeMutationOp::EnsurePresent,
                    });
                }
                new_arr.push(Value::String(s.to_string()));
            }
            if changed {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.insert(key.to_string(), Value::Array(new_arr));
                }
            }
        }
        Ok((stub_writes, stub_edges))
    }

    /// Atomically commit a staged kinetic `ActionWriteSet` inside a single LadybugDB write turn
    /// (`BEGIN TRANSACTION` -> ExpectedHead CAS -> row writes + edge mutations -> `COMMIT`,
    /// with `ROLLBACK` on any failure). Derived FTS and ontology indexes are refreshed only after
    /// `COMMIT` succeeds.
    pub async fn commit_action_batch(
        &self,
        namespace: &str,
        mut batch: crate::rdf::action::ActionWriteSet,
    ) -> std::result::Result<(), crate::rdf::action::ActionError> {
        use crate::rdf::action::{ActionError, EdgeMutationOp, ExpectedHead};

        // DR-1/DR-2 before any write turn: one illegal row refuses the whole
        // batch, so a transaction never begins with a malformed address.
        crate::domain::validate_namespace(namespace)
            .map_err(|e| ActionError::Storage(e.to_string()))?;
        // Kinetic action batches are tenant writes: the recovery-only
        // quarantine namespace is not addressable (#7). Refused here, before
        // id validation, vault provenance or any other pre-turn work.
        if namespace == QUARANTINE_NAMESPACE {
            return Err(ActionError::Storage(format!(
                "namespace '{}' is reserved for store migration; a kinetic action batch is refused",
                QUARANTINE_NAMESPACE
            )));
        }
        // A batch stages arbitrary MemoryPayload rows under one namespace:
        // `_embedded` stores the shared embedded graphs, so committing tenant
        // rows there would recreate the scope collision refused everywhere
        // else. Checked before any read, identity gate or write turn.
        reject_embedded_namespace(namespace, "a kinetic action batch")
            .map_err(|e| ActionError::Storage(e.to_string()))?;
        // Validate ownership/syntax here and retain BOTH spellings: the one the
        // caller used and the exact one this namespace canonicalizes to. The
        // transaction resolves which spelling names a live row; rewriting the
        // batch here would lose the raw address an older release persisted and
        // could fork a second row under the canonical spelling. A foreign
        // prefix is still refused for row addresses; edge endpoints that
        // legitimately name another namespace are left as declared.
        let mut id_pairs: Vec<ActionIdPair> = Vec::new();
        for w in &batch.writes {
            let canonical = crate::domain::canonicalize_id_for_namespace(&w.id, namespace)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            // Rows an earlier release wrote under a read-compatible legacy
            // spelling (a bare file path, the historical `file:` spelling, or
            // a tilde taxonomy row) may only be retired/updated in place,
            // proved inside the transaction at step 1b; a new create under
            // such a shape is never allowed, so only spellings the read gate
            // accepts get a validation pass here. Creates stay strict: any
            // other strict failure keeps the DR-2 error.
            if let Err(err) = crate::domain::validate_id(&canonical) {
                if crate::domain::validate_id_for_read(&canonical).is_err() {
                    return Err(ActionError::Storage(err.to_string()));
                }
            }
            id_pairs.push(ActionIdPair {
                raw: w.id.clone(),
                canonical,
                is_write: true,
            });
        }
        // Expected heads and edge endpoints are query keys too. Validating
        // only the staged row ids lets a malformed reference reach a Cypher
        // query, and an unmatched EnsurePresent can commit row writes while
        // silently skipping the requested edge. They are addressed with the
        // read gate: a row an earlier release wrote under a legacy bare path
        // stays linkable, while a malformed address is still refused. A new
        // row is only ever staged write-side, where the strict gate applies.
        for head in &batch.expected_heads {
            match head {
                ExpectedHead::ActiveRow { row_id, .. } => {
                    crate::domain::validate_id_for_read(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::AbsentOrInactive { row_id } => {
                    // Absent-or-inactive asserts no row is about to be
                    // created under this address, so it keeps the write gate.
                    crate::domain::validate_id(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::RowFingerprint { row_id, .. } => {
                    crate::domain::validate_id_for_read(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::RowPresent { row_id } => {
                    crate::domain::validate_id_for_read(row_id)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    id_pairs.push(ActionIdPair {
                        raw: row_id.clone(),
                        canonical: crate::domain::canonicalize_id_for_namespace(row_id, namespace)
                            .map_err(|e| ActionError::Storage(e.to_string()))?,
                        is_write: false,
                    });
                }
                ExpectedHead::EdgeState { source, target, .. } => {
                    for endpoint in [source, target] {
                        crate::domain::validate_id_for_read(endpoint)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        // Edge endpoints may legitimately name another
                        // namespace; only an owned (or bare) address is
                        // resolved against this transaction's owner map.
                        if let Ok(canonical) =
                            crate::domain::canonicalize_id_for_namespace(endpoint, namespace)
                        {
                            id_pairs.push(ActionIdPair {
                                raw: endpoint.clone(),
                                canonical,
                                is_write: false,
                            });
                        }
                    }
                }
                ExpectedHead::UniqueActionSlug { .. } => {}
            }
        }
        for ed in &batch.edge_deltas {
            for endpoint in [&ed.source, &ed.target] {
                crate::domain::validate_id_for_read(endpoint)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                if let Ok(canonical) =
                    crate::domain::canonicalize_id_for_namespace(endpoint, namespace)
                {
                    id_pairs.push(ActionIdPair {
                        raw: endpoint.clone(),
                        canonical,
                        is_write: false,
                    });
                }
            }
        }
        let ns = namespace.to_string();
        // §8.2 before the write lock: a managed ontology/registry payload is
        // parsed and bounded here, so a malformed source never holds a turn.
        // The transaction repeats the check against each resolved row id.
        for (index, write) in batch.writes.iter().enumerate() {
            let address = id_pairs
                .get(index)
                .map(|pair| pair.canonical.as_str())
                .unwrap_or(write.id.as_str());
            validate_managed_payload(&ns, address, &write.payload)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }
        self.guard_first_write()
            .map_err(|e| ActionError::Storage(e.to_string()))?;
        // Metadata-only batches embed nothing and bypass identity checks.
        if batch
            .writes
            .iter()
            .any(|write| write.vector.iter().any(|component| *component != 0.0))
        {
            self.check_data_bearing_identity()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }
        // A batch owes identity gates only for rows that actually carry a
        // real vector. Edge-only batches and all-zero metadata writes embed
        // nothing: they must neither be refused by a marker disagreement nor
        // pin the store to a model that produced no vectors (#457 re-review).
        let has_vector = batch
            .writes
            .iter()
            .any(|write| write.vector.iter().any(|component| *component != 0.0));
        if has_vector {
            self.check_embedding_marker_identity()
                .await
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }

        // Metadata-only batches still flip the sidecar to data-bearing: the
        // row exists. Only the persisted embedding marker is skipped (#457
        // re-review).
        let first_write_flip = self.first_write_flip(false);
        let first_write_marker = self.first_write_marker(!has_vector);
        let now_ts = crate::rdf::action::current_action_timestamp();
        let ontology = self.get_ontology(&ns);

        let mut lexical_docs = Vec::with_capacity(batch.writes.len());
        let mut refresh_ont = false;

        for (index, w) in batch.writes.iter_mut().enumerate() {
            if let Some(topology) = w.payload.metadata.get_mut("topology") {
                crate::rdf::canonicalize_topology(topology, &ontology);
            }
            if w.payload.metadata.is_object() {
                crate::domain::materialize_facets_bitemporal(
                    &w.payload.memory_type,
                    &mut w.payload.metadata,
                    now_ts,
                );
            }
            let effective_id = id_pairs
                .get(index)
                .map(|pair| pair.canonical.as_str())
                .unwrap_or(w.id.as_str());
            if w.payload.memory_type == "action_type"
                || w.payload.memory_type == "thesis"
                || w.payload.memory_type == "concept"
                || crate::registry::is_registry_row_payload(effective_id, &ns, &w.payload)
            {
                refresh_ont = true;
            }
            lexical_docs.push(Self::lexical_doc(&ns, &w.id, &w.payload));
        }

        // A managed post-image needs the catalog tables before BEGIN: DDL is
        // not allowed inside the transaction. Any other write may still
        // retire or retype a managed pre-image, so a plain probe decides
        // whether drops are possible; an ordinary fresh batch pays one
        // metadata read and no DDL.
        let post_managed = batch.writes.iter().enumerate().any(|(index, write)| {
            let effective_id = id_pairs
                .get(index)
                .map(|pair| pair.canonical.as_str())
                .unwrap_or(write.id.as_str());
            write.payload.memory_type == ONTOLOGY_MEMORY_TYPE
                || crate::registry::is_registry_row_payload(effective_id, &ns, &write.payload)
        });
        let probe_catalog = !batch.writes.is_empty();
        let catalog_context = self.ontobug_catalog_on_conn();

        let fail_after = self.action_batch_fail_limit();
        let ns_for_tx = ns.clone();
        let expected_heads = batch.expected_heads;
        let writes_for_tx = batch.writes;
        let edge_deltas = batch.edge_deltas;
        let incoming_bytes = estimate_action_write_bytes(&writes_for_tx, &edge_deltas, &ns);

        let tx_outcome = self
            .write_with_deadline_within_cap(
                "committing a kinetic action batch",
                Some(incoming_bytes),
                move |conn| {
                let mut writes = writes_for_tx.clone();
                // `CALL table_info` is a catalog read that ends an explicit
                // transaction, so the probe and any DDL happen before BEGIN.
                let catalog_tables = if post_managed {
                    let catalog = ontobug::Catalog::from_database_uninitialized(
                        Arc::clone(&catalog_context.db),
                        &catalog_context.local_path,
                    );
                    catalog
                        .ensure_table_on(conn)
                        .map_err(|error| ActionError::Storage(error.to_string()))?;
                    true
                } else if probe_catalog {
                    table_exists_checked(conn, "SchemaEntry")
                        .map_err(|error| ActionError::Storage(error.to_string()))?
                } else {
                    false
                };
                conn.query("BEGIN TRANSACTION")?;

                let inner: std::result::Result<Vec<String>, ActionError> = (|| {
                    let safe_ns = escape_ladybug_string(&ns_for_tx);

                    // F0547/F0548/F0553/P1: no kinetic action batch is a trusted
                    // vault importer path. Every write strips vault provenance and
                    // the capability marker unconditionally so action metadata
                    // templates (or any other staged write) cannot mint
                    // vault_source/exact_edge_targets or carry the marker into
                    // provenance-dependent resolution and AC4 classification.
                    for write in &mut writes {
                        strip_vault_provenance(&mut write.payload.metadata);
                    }

                    let owner_of = |conn: &Connection,
                                    candidate: &str|
                     -> std::result::Result<Option<String>, ActionError> {
                        let q = format!(
                            "MATCH (m:Memory {{id: '{}'}}) RETURN m.namespace LIMIT 1",
                            escape_ladybug_string(candidate)
                        );
                        let mut res = conn
                            .query(&q)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        Ok(res.next().map(|row| row.row_result()).transpose().map_err(|e| ActionError::Storage(e.to_string()))?.map(|row| format!("{}", row[0])))
                    };

                    // 1. Resolve every distinct address against the transaction's
                    // current state. Only a row *write* is authoritative: an owned
                    // prefix has two spellings, and if either one names a live row
                    // owned by another namespace, the write would steal that row,
                    // so the batch is refused. Expected heads and edge endpoints
                    // are query keys, not writes: they may legitimately reference a
                    // row another namespace owns, so they must never abort the
                    // batch, and a bare address has a single spelling that needs no
                    // lookup at all.
                    let mut resolved: std::collections::BTreeMap<String, String> =
                        std::collections::BTreeMap::new();
                    for pair in id_pairs.iter().filter(|pair| pair.is_write) {
                        if resolved.contains_key(&pair.raw) {
                            continue;
                        }
                        let raw_owner = if pair.raw != pair.canonical {
                            owner_of(conn, &pair.raw)?
                        } else {
                            None
                        };
                        let canon_owner = owner_of(conn, &pair.canonical)?;
                        for (candidate, owner) in
                            [(&pair.raw, &raw_owner), (&pair.canonical, &canon_owner)]
                        {
                            if let Some(existing_ns) = owner {
                                if *existing_ns != ns_for_tx {
                                    // The owner's name is deliberately withheld:
                                    // a caller must not learn which other
                                    // namespace holds the row from this refusal.
                                    return Err(ActionError::Storage(format!(
                                        "cross-namespace id collision: memory '{}' is owned by another namespace, cannot write into '{}'",
                                        candidate, ns_for_tx
                                    )));
                                }
                            }
                        }
                        let effective = if pair.raw != pair.canonical
                            && raw_owner.as_deref() == Some(ns_for_tx.as_str())
                            && canon_owner.is_none()
                        {
                            pair.raw.clone()
                        } else {
                            pair.canonical.clone()
                        };
                        resolved.insert(pair.raw.clone(), effective);
                    }
                    for pair in id_pairs.iter().filter(|pair| !pair.is_write) {
                        // A bare address equals its canonical spelling, so a row
                        // under it may belong to any namespace without becoming a
                        // collision. A write already resolved this key differently.
                        if pair.raw == pair.canonical || resolved.contains_key(&pair.raw) {
                            continue;
                        }
                        let raw_owner = owner_of(conn, &pair.raw)?;
                        let canon_owner = owner_of(conn, &pair.canonical)?;
                        // Resolve strictly inside this namespace: the raw spelling
                        // wins only when this namespace owns it and the canonical
                        // spelling is not ours. Ownership elsewhere is not an error
                        // for a reference and is never named.
                        let effective = if raw_owner.as_deref() == Some(ns_for_tx.as_str())
                            && canon_owner.as_deref() != Some(ns_for_tx.as_str())
                        {
                            pair.raw.clone()
                        } else {
                            pair.canonical.clone()
                        };
                        resolved.insert(pair.raw.clone(), effective);
                    }

                    // Apply the resolution to every key the transaction uses,
                    // so heads, writes and edges all address the same rows.
                    // The closure is `Fn` (a write turn may be retried), so
                    // work on clones rather than moving the captured sets.
                    let mut writes = writes.clone();
                    for w in &mut writes {
                        if let Some(effective) = resolved.get(&w.id) {
                            w.id = effective.clone();
                        }
                    }
                    let mut expected_heads = expected_heads.clone();
                    for head in &mut expected_heads {
                        match head {
                            ExpectedHead::ActiveRow { row_id, .. }
                            | ExpectedHead::AbsentOrInactive { row_id }
                            | ExpectedHead::RowPresent { row_id }
                            | ExpectedHead::RowFingerprint { row_id, .. } => {
                                if let Some(effective) = resolved.get(row_id) {
                                    *row_id = effective.clone();
                                }
                            }
                            ExpectedHead::EdgeState { source, target, .. } => {
                                if let Some(effective) = resolved.get(source) {
                                    *source = effective.clone();
                                }
                                if let Some(effective) = resolved.get(target) {
                                    *target = effective.clone();
                                }
                            }
                            ExpectedHead::UniqueActionSlug { .. } => {}
                        }
                    }
                    let mut edge_deltas = edge_deltas.clone();
                    for ed in &mut edge_deltas {
                        if let Some(effective) = resolved.get(&ed.source) {
                            ed.source = effective.clone();
                        }
                        if let Some(effective) = resolved.get(&ed.target) {
                            ed.target = effective.clone();
                        }
                    }
                    let effective_write_ids: Vec<String> =
                        writes.iter().map(|w| w.id.clone()).collect();

                    // 1b. A read-compatible legacy row may only be retired or
                    // updated where it already lives. The batch validator
                    // admitted the shape for that purpose; prove existence in
                    // this namespace, against the pre-batch state, so a
                    // transaction can never create one.
                    for w in &writes {
                        if crate::domain::validate_id(&w.id).is_err()
                            && crate::domain::validate_id_for_read(&w.id).is_ok()
                        {
                            let q = format!(
                                "MATCH (m:Memory {{id: '{}', namespace: '{safe_ns}'}}) RETURN m.id LIMIT 1",
                                escape_ladybug_string(&w.id)
                            );
                            let present = conn
                                .query(&q)
                                .map_err(|e| ActionError::Storage(e.to_string()))?
                                .next()
                                .is_some();
                            if !present {
                                let message = if crate::domain::is_legacy_taxonomy_row_id(&w.id)
                                {
                                    format!(
                                        "legacy taxonomy row '{}' is not present in namespace '{}'; refusing to create it",
                                        w.id, ns_for_tx
                                    )
                                } else {
                                    format!(
                                        "legacy-shaped memory '{}' is not present in namespace '{}'; refusing to create it",
                                        w.id, ns_for_tx
                                    )
                                };
                                return Err(ActionError::Storage(message));
                            }
                        }
                    }

                    // 2. Re-read and verify every ExpectedHead under the single-writer transaction.
                    for head in &expected_heads {
                        match head {
                            ExpectedHead::ActiveRow {
                                row_id,
                                twin_id,
                                expected_twin_version,
                                expected_task_status,
                                expected_updated_at,
                            } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.metadata LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let Some(row) = res.next().map(|r| r.row_result()).transpose().map_err(|e| ActionError::Storage(e.to_string()))? else {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: "missing".to_string(),
                                    });
                                };
                                let meta_str = format!("{}", row[0]);
                                let meta: Value = serde_json::from_str(&meta_str)
                                    .unwrap_or_else(|_| serde_json::json!({}));
                                let dummy_payload = MemoryPayload {
                                    content: String::new(),
                                    user_id: String::new(),
                                    memory_type: String::new(),
                                    agent_name: None,
                                    location: String::new(),
                                    location_lines: String::new(),
                                    metadata: meta.clone(),
                                };
                                if !crate::rdf::action::is_active_payload(&dummy_payload, now_ts) {
                                    let sup = meta
                                        .get("superseded_by")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("retired")
                                        .to_string();
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: sup,
                                    });
                                }
                                if let Some(exp_ver) = expected_twin_version {
                                    let actual_ver = meta
                                        .get("twin")
                                        .and_then(|t| t.get("version"))
                                        .or_else(|| {
                                            meta.get("digital_twin")
                                                .and_then(|t| t.get("version"))
                                        })
                                        .and_then(|v| v.as_u64());
                                    if actual_ver != Some(*exp_ver) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: format!("version:{}", actual_ver.unwrap_or(0)),
                                        });
                                    }
                                    if let Some(tid) = twin_id {
                                        let q_twins = format!(
                                            "MATCH (m:Memory {{namespace: '{safe_ns}', memory_type: 'digital_twin'}}) RETURN m.id, m.metadata"
                                        );
                                        let res_twins = conn
                                            .query(&q_twins)
                                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                                        for trow in res_twins {
                                            let trow = trow.row_result().map_err(|e| ActionError::Storage(e.to_string()))?;
                                            let other_id = format!("{}", trow[0]);
                                            if &other_id == row_id {
                                                continue;
                                            }
                                            let other_meta_str = format!("{}", trow[1]);
                                            let other_meta: Value =
                                                serde_json::from_str(&other_meta_str)
                                                    .unwrap_or_else(|_| serde_json::json!({}));
                                            let other_dummy = MemoryPayload {
                                                content: String::new(),
                                                user_id: String::new(),
                                                memory_type: "digital_twin".to_string(),
                                                agent_name: None,
                                                location: String::new(),
                                                location_lines: String::new(),
                                                metadata: other_meta.clone(),
                                            };
                                            if !crate::rdf::action::is_active_payload(&other_dummy, now_ts) {
                                                continue;
                                            }
                                            let other_tid = other_meta
                                                .get("twin")
                                                .and_then(|t| t.get("id"))
                                                .or_else(|| {
                                                    other_meta
                                                        .get("digital_twin")
                                                        .and_then(|t| t.get("twin_id").or_else(|| t.get("id")))
                                                })
                                                .and_then(|v| v.as_str());
                                            if other_tid == Some(tid.as_str()) {
                                                let other_ver = other_meta
                                                    .get("twin")
                                                    .and_then(|t| t.get("version"))
                                                    .or_else(|| {
                                                        other_meta
                                                            .get("digital_twin")
                                                            .and_then(|t| t.get("version"))
                                                    })
                                                    .and_then(|v| v.as_u64())
                                                    .unwrap_or(0);
                                                if other_ver > *exp_ver {
                                                    return Err(ActionError::ConflictWithNewerVersion {
                                                        receipt_id: row_id.clone(),
                                                        superseded_by: other_id,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(exp_status) = expected_task_status {
                                    let actual_status = meta
                                        .get("task")
                                        .and_then(|t| t.get("status"))
                                        .and_then(|v| v.as_str());
                                    if actual_status != Some(exp_status.as_str()) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: actual_status
                                                .unwrap_or("unknown")
                                                .to_string(),
                                        });
                                    }
                                }
                                if let Some(exp_upd) = expected_updated_at {
                                    let actual_upd = extract_row_updated_at_epoch(&meta);
                                    if actual_upd != Some(*exp_upd) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: format!(
                                                "updated_at:{}",
                                                actual_upd.unwrap_or(0)
                                            ),
                                        });
                                    }
                                }
                            }
                            ExpectedHead::AbsentOrInactive { row_id } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.metadata LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                if let Some(row) = res.next().map(|r| r.row_result()).transpose().map_err(|e| ActionError::Storage(e.to_string()))? {
                                    let meta_str = format!("{}", row[0]);
                                    let meta: Value = serde_json::from_str(&meta_str)
                                        .unwrap_or_else(|_| serde_json::json!({}));
                                    let dummy_payload = MemoryPayload {
                                        content: String::new(),
                                        user_id: String::new(),
                                        memory_type: String::new(),
                                        agent_name: None,
                                        location: String::new(),
                                        location_lines: String::new(),
                                        metadata: meta,
                                    };
                                    if crate::rdf::action::is_active_payload(&dummy_payload, now_ts) {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: row_id.clone(),
                                            superseded_by: row_id.clone(),
                                        });
                                    }
                                }
                            }
                            ExpectedHead::RowPresent { row_id } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.id LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let present = res
                                    .next()
                                    .map(|r| r.row_result())
                                    .transpose()
                                    .map_err(|e| ActionError::Storage(e.to_string()))?
                                    .is_some();
                                if !present {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: "missing".to_string(),
                                    });
                                }
                            }
                            ExpectedHead::RowFingerprint { row_id, expected_fingerprint } => {
                                let safe_id = escape_ladybug_string(row_id);
                                let q = format!(
                                    "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) RETURN m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata LIMIT 1"
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let live_payload: Option<MemoryPayload> = res
                                    .next()
                                    .map(|row| row.row_result())
                                    .transpose().map_err(|e| ActionError::Storage(e.to_string()))?
                                    .map(|row| {
                                        let content = format!("{}", row[0]);
                                        let user_id = format!("{}", row[1]);
                                        let memory_type = format!("{}", row[2]);
                                        let agent_name_str = format!("{}", row[3]);
                                        let location = format!("{}", row[4]);
                                        let location_lines = format!("{}", row[5]);
                                        let metadata_str = format!("{}", row[6]);
                                        let metadata: Value =
                                            serde_json::from_str(&metadata_str)
                                                .unwrap_or_else(|_| serde_json::json!({}));
                                        let agent_name = if agent_name_str.is_empty()
                                            || agent_name_str == "unknown"
                                        {
                                            None
                                        } else {
                                            Some(agent_name_str)
                                        };
                                        MemoryPayload {
                                            content,
                                            user_id,
                                            memory_type,
                                            agent_name,
                                            location,
                                            location_lines,
                                            metadata,
                                        }
                                    });
                                let actual_live_fp =
                                    crate::rdf::scenario::fingerprint_live_row(live_payload.as_ref(), now_ts);
                                let (matches, reported_fp) = match live_payload.as_ref() {
                                    Some(payload)
                                        if !crate::rdf::action::is_active_payload(payload, now_ts) =>
                                    {
                                        let stored_fp =
                                            crate::rdf::scenario::fingerprint_stored_row(payload);
                                        // Inactive stored rows are guarded by the stored-content
                                        // fingerprint so a read->mutate->commit cannot silently
                                        // overwrite a concurrent in-place change. Legacy
                                        // absent/retired sentinels are not accepted for stored rows.
                                        let ok = *expected_fingerprint == stored_fp;
                                        (ok, stored_fp)
                                    }
                                    _ => (*expected_fingerprint == actual_live_fp, actual_live_fp),
                                };
                                if !matches {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: row_id.clone(),
                                        superseded_by: format!("fingerprint:{reported_fp:016x}"),
                                    });
                                }
                            }
                            ExpectedHead::EdgeState {
                                source,
                                relation,
                                target,
                                expected_exists,
                            } => {
                                if !is_valid_relation_name(relation) {
                                    return Err(ActionError::Storage(format!(
                                        "invalid relation '{relation}'"
                                    )));
                                }
                                let q = format!(
                                    "MATCH (a:Memory {{id: '{}', namespace: '{safe_ns}'}})-[r:{relation}]->(b:Memory {{id: '{}', namespace: '{safe_ns}'}}) RETURN a.id LIMIT 1",
                                    escape_ladybug_string(source),
                                    escape_ladybug_string(target)
                                );
                                let mut res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                let exists = res
                                    .next()
                                    .map(|r| r.row_result())
                                    .transpose()
                                    .map_err(|e| ActionError::Storage(e.to_string()))?
                                    .is_some();
                                if exists != *expected_exists {
                                    return Err(ActionError::ConflictWithNewerVersion {
                                        receipt_id: format!("{source}-[{relation}]->{target}"),
                                        superseded_by: format!("edge_exists:{exists}"),
                                    });
                                }
                            }
                            ExpectedHead::UniqueActionSlug { slug } => {
                                let q = format!(
                                    "MATCH (m:Memory {{namespace: '{safe_ns}', memory_type: 'action_type'}}) RETURN m.metadata"
                                );
                                let res = conn
                                    .query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                                for row in res {
                                    let row = row.row_result().map_err(|e| ActionError::Storage(e.to_string()))?;
                                    let meta_str = format!("{}", row[0]);
                                    let meta: Value = serde_json::from_str(&meta_str)
                                        .unwrap_or_else(|_| serde_json::json!({}));
                                    let dummy_payload = MemoryPayload {
                                        content: String::new(),
                                        user_id: String::new(),
                                        memory_type: "action_type".to_string(),
                                        agent_name: None,
                                        location: String::new(),
                                        location_lines: String::new(),
                                        metadata: meta.clone(),
                                    };
                                    if !crate::rdf::action::is_active_payload(&dummy_payload, now_ts) {
                                        continue;
                                    }
                                    let row_slug = meta
                                        .get("action_type")
                                        .and_then(|v| v.get("slug"))
                                        .and_then(|v| v.as_str());
                                    if row_slug == Some(slug.as_str()) {
                                        return Err(ActionError::DuplicateActionSlug {
                                            namespace: ns_for_tx.clone(),
                                            slug: slug.clone(),
                                        });
                                    }
                                }
                            }
                        }
                    }

                    // 3. Apply staged memory writes inside the transaction.
                    let mut writes_done = 0usize;
                    let mut touches_taxonomy = false;
                    // Managed-graph changes of this batch, folded per graph and
                    // applied once before COMMIT.
                    let mut projection = ManagedBatchAccumulator::default();
                    // `Some(0)` is the pre-commit fault: fail before the first
                    // row is written so the transaction aborts with zero rows.
                    if fail_after == Some(0) {
                        return Err(ActionError::Storage(
                            "injected action batch fault after 0 writes".to_string(),
                        ));
                    }
                    // #409: record the store's embedding identity inside this
                    // writer's turn, before the first vector lands. A marker
                    // failure aborts the transaction with zero rows written,
                    // matching the single-row upsert's contract. An edge-only
                    // or otherwise empty batch writes no vector and must not
                    // pin the store to this process's embedder.
                    if has_vector {
                        first_write_marker
                            .ensure_written_before_first_vector(conn, false)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                    }
                    for w in &writes {
                        if w.payload.memory_type == "thesis" || w.payload.memory_type == "concept" {
                            touches_taxonomy = true;
                        }
                        // Decide update-vs-create from the transaction's own
                        // view: a same-id row owned by another namespace was
                        // refused above, so this only asks whether this
                        // namespace already owns the resolved address. The
                        // pre-image is also what a managed projection must
                        // diff against, and it must be read before the row
                        // write overwrites it.
                        let pre_image = memory_payload_in_conn(conn, &ns_for_tx, &w.id)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        let row_exists = pre_image.is_some();
                        if catalog_tables {
                            // The final id decides managed validation:
                            // resolution can rewrite the caller's spelling.
                            validate_managed_payload(&ns_for_tx, &w.id, &w.payload)
                                .map_err(|e| ActionError::Storage(e.to_string()))?;
                        }
                        conn_upsert_action_row(
                            conn,
                            &ns_for_tx,
                            &w.id,
                            &w.vector,
                            &w.payload,
                            now_ts,
                            row_exists,
                        )
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                        writes_done += 1;
                        if catalog_tables {
                            let transition = managed_batch_row_transition(
                                &ns_for_tx,
                                &w.id,
                                pre_image.as_ref(),
                                &w.payload,
                                crate::rdf::action::is_active_payload(&w.payload, now_ts),
                            )
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                            projection.apply(transition);
                        }
                        if fail_after == Some(writes_done) {
                            return Err(ActionError::Storage(format!(
                                "injected action batch fault after {writes_done} writes"
                            )));
                        }
                    }

                    // 3b. Enforce post-image taxonomy invariants (singleton active thesis,
                    // unique active concept slug, and global DAG + SKOS S27 disjointness)
                    // inside the single-writer transaction before COMMIT.
                    if touches_taxonomy {
                        let q_tax = format!(
                            "MATCH (m:Memory {{namespace: '{safe_ns}'}}) WHERE m.memory_type = 'thesis' OR m.memory_type = 'concept' RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata"
                        );
                        let res_tax = conn
                            .query(&q_tax)
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        let mut active_thesis_ids: Vec<String> = Vec::new();
                        let mut seen_concept_slugs: std::collections::BTreeMap<String, String> =
                            std::collections::BTreeMap::new();
                        let mut post_forest: std::collections::BTreeMap<
                            String,
                            crate::rdf::taxonomy::ConceptSpec,
                        > = std::collections::BTreeMap::new();
                        for trow in res_tax {
                            let trow = trow.row_result().map_err(|e| ActionError::Storage(e.to_string()))?;
                            let tid = format!("{}", trow[0]);
                            let content = format!("{}", trow[1]);
                            let user_id = format!("{}", trow[2]);
                            let memory_type = format!("{}", trow[3]);
                            let agent_name_str = format!("{}", trow[4]);
                            let location = format!("{}", trow[5]);
                            let location_lines = format!("{}", trow[6]);
                            let meta_str = format!("{}", trow[7]);
                            let metadata: Value = serde_json::from_str(&meta_str)
                                .unwrap_or_else(|_| serde_json::json!({}));
                            let agent_name =
                                if agent_name_str.is_empty() || agent_name_str == "unknown" {
                                    None
                                } else {
                                    Some(agent_name_str)
                                };
                            let pl = MemoryPayload {
                                content,
                                user_id,
                                memory_type: memory_type.clone(),
                                agent_name,
                                location,
                                location_lines,
                                metadata,
                            };
                            if !crate::rdf::action::is_active_payload(&pl, now_ts) {
                                continue;
                            }
                            if memory_type == "thesis" {
                                active_thesis_ids.push(tid);
                            } else if memory_type == "concept" {
                                if let Some(spec) =
                                    crate::rdf::taxonomy::ConceptSpec::from_payload(&pl)
                                {
                                    if let Some(prev_id) =
                                        seen_concept_slugs.insert(spec.slug.clone(), tid.clone())
                                    {
                                        return Err(ActionError::ConflictWithNewerVersion {
                                            receipt_id: tid,
                                            superseded_by: format!(
                                                "duplicate_active_concept_slug:{}:{prev_id}",
                                                spec.slug
                                            ),
                                        });
                                    }
                                    post_forest.insert(spec.slug.clone(), spec);
                                }
                            }
                        }
                        if active_thesis_ids.len() > 1 {
                            active_thesis_ids.sort();
                            return Err(ActionError::ConflictWithNewerVersion {
                                receipt_id: "thesis".to_string(),
                                superseded_by: format!(
                                    "multiple_active_theses:{}",
                                    active_thesis_ids.join(",")
                                ),
                            });
                        }
                        if !post_forest.is_empty() {
                            crate::rdf::taxonomy::validate_concept_forest(&post_forest).map_err(
                                |e| ActionError::ConflictWithNewerVersion {
                                    receipt_id: "taxonomy_forest".to_string(),
                                    superseded_by: e,
                                },
                            )?;
                        }
                    }

                    // 4. Apply staged edge mutations inside the transaction.
                    for ed in &edge_deltas {
                        if !is_valid_relation_name(&ed.relation) {
                            return Err(ActionError::Storage(format!(
                                "invalid relation '{}'",
                                ed.relation
                            )));
                        }
                        let safe_src = escape_ladybug_string(&ed.source);
                        let safe_dst = escape_ladybug_string(&ed.target);
                        match ed.op {
                            EdgeMutationOp::EnsurePresent => {
                                let q = format!(
                                    "MATCH (a:Memory {{id: '{safe_src}', namespace: '{safe_ns}'}}), (b:Memory {{id: '{safe_dst}', namespace: '{safe_ns}'}}) MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{safe_ns}', r.valid_from = {now_ts}, r.valid_to = 0, r.generation = 0, r.extractor = 'action', r.confidence = 1.0, r.evidence_id = '{safe_src}', r.origin = 'local' ON MATCH SET r.source = '{safe_ns}', r.valid_from = {now_ts}, r.valid_to = 0, r.extractor = 'action', r.evidence_id = '{safe_src}'",
                                    ed.relation
                                );
                                conn.query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                            }
                            EdgeMutationOp::Remove => {
                                let q = format!(
                                    "MATCH (a:Memory {{id: '{safe_src}', namespace: '{safe_ns}'}})-[r:{}]->(b:Memory {{id: '{safe_dst}', namespace: '{safe_ns}'}}) DELETE r",
                                    ed.relation
                                );
                                conn.query(&q)
                                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                            }
                        }
                    }

                    // 5. Project the managed ontology/registry graphs once for
                    // the whole batch, inside this transaction: imports are
                    // ordered dependencies-first, and a failed projection
                    // rolls every row and edge above back with it.
                    if catalog_tables && !projection.is_empty() {
                        let scope =
                            crate::store::ontology_catalog::namespace_projection_scope(
                                &ns_for_tx,
                            )
                            .map_err(|e| ActionError::Storage(e.to_string()))?;
                        LadybugStore::with_ontobug_catalog_on_conn(
                            &catalog_context,
                            conn,
                            &scope,
                            |catalog, conn, scope| {
                                let entries = catalog.list_on(conn)?;
                                let mut registered: std::collections::BTreeMap<String, String> =
                                    std::collections::BTreeMap::new();
                                for entry in &entries {
                                    // Only an active, in-scope graph can satisfy
                                    // an import -- the same set the dependent-import
                                    // refusal resolves over. An inactive or
                                    // foreign-namespace registration would leave
                                    // the importer with a dangling import.
                                    if !entry.active || !graph_name_in_scope(scope, &entry.graph) {
                                        continue;
                                    }
                                    let GraphName::NamedNode(node) = &entry.graph else {
                                        continue;
                                    };
                                    let graph = node.as_str().to_string();
                                    registered.insert(graph.clone(), graph.clone());
                                    if let Some(iri) = &entry.iri {
                                        registered.insert(iri.as_str().to_string(), graph);
                                    }
                                }
                                let plan = projection
                                    .finish(&registered)
                                    .map_err(|e| ontobug::Error::Other(e.to_string()))?;
                                for graph in &plan.drops {
                                    ensure_no_dependent_managed_imports_on_conn(
                                        catalog, conn, scope, graph, &[],
                                    )?;
                                }
                                for graph in &plan.drops {
                                    drop_managed_ontology_graph_on_conn(
                                        catalog, conn, scope, graph,
                                    )?;
                                }
                                for write in &plan.writes {
                                    let (role, options) = match &write.ontology {
                                        Some(metadata) => (
                                            ontology_projection_role(metadata),
                                            ontology_projection_options(metadata),
                                        ),
                                        None => (
                                            ontobug::SchemaRole::Shacl,
                                            ontobug::AddOptions::default(),
                                        ),
                                    };
                                    add_managed_ontology_graph_on_conn(
                                        catalog,
                                        conn,
                                        scope,
                                        &write.graph,
                                        &write.document,
                                        role,
                                        &options,
                                    )?;
                                }
                                Ok(())
                            },
                        )
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                    }

                    Ok(effective_write_ids)
                })();

                match inner {
                    Ok(effective_write_ids) => {
                        if let Err(e) = conn.query("COMMIT") {
                            return Ok(Err(rollback_or_report_action(
                                conn,
                                ActionError::Storage(format!(
                                    "transaction commit failed: {e}"
                                )),
                            )));
                        }
                        first_write_flip.flip_store_state_to_data(false);
                        Ok(Ok(effective_write_ids))
                    }
                    Err(action_err) => {
                        Ok(Err(rollback_or_report_action(conn, action_err)))
                    }
                }
            })
            .await
            .map_err(|e| ActionError::Storage(e.to_string()))?;

        if let Ok(effective_write_ids) = &tx_outcome {
            // A pre-existing noncanonical row updated in place keeps its raw
            // id: the lexical document must address the row that exists, not
            // the spelling the caller asked for (or the canonical one that
            // never landed).
            for (doc, effective_id) in lexical_docs.into_iter().zip(effective_write_ids.iter()) {
                let mut doc = doc;
                if doc.id != *effective_id {
                    doc.id = effective_id.clone();
                }
                self.lexical_apply_doc(doc);
            }
            if refresh_ont {
                self.refresh_ontology(&ns).await;
            }
        }
        tx_outcome.map(|_| ())
    }
}

#[cfg(test)]
fn action_batch_fail_map() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, usize>> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(super) fn conn_upsert_action_row(
    conn: &Connection,
    namespace: &str,
    id: &str,
    vector: &[f32],
    payload: &MemoryPayload,
    edge_now: i64,
    row_exists: bool,
) -> Result<()> {
    let safe_id = escape_ladybug_string(id);
    let safe_ns = escape_ladybug_string(namespace);
    let safe_content = escape_ladybug_string(&payload.content);
    let safe_user_id = escape_ladybug_string(&payload.user_id);
    let safe_memory_type = escape_ladybug_string(&payload.memory_type);
    let safe_agent_name = escape_ladybug_string(payload.agent_name.as_deref().unwrap_or("unknown"));
    let safe_location = escape_ladybug_string(&payload.location);
    let safe_location_lines = escape_ladybug_string(&payload.location_lines);
    let safe_metadata = escape_ladybug_string(&serde_json::to_string(&payload.metadata)?);

    let vec_str = cypher_float_array(vector);

    if row_exists {
        // Update only the row this namespace owns. A foreign row with the same
        // id was refused before this write, and the transaction's own view is
        // authoritative, so no unscoped MERGE can relocate it.
        let update_query = format!(
            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', m.metadata = '{}', m.embedding = {}",
            safe_id,
            safe_ns,
            safe_content,
            safe_user_id,
            safe_memory_type,
            safe_agent_name,
            safe_location,
            safe_location_lines,
            safe_metadata,
            vec_str
        );
        conn.query(&update_query)?;
    } else {
        // No row exists for this address anywhere (step 1 refused a foreign
        // owner), so a plain CREATE lands exactly one row here.
        let insert_query = format!(
            "CREATE (m:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '{}', location: '{}', location_lines: '{}', metadata: '{}', embedding: {}}})",
            safe_id,
            safe_ns,
            safe_content,
            safe_user_id,
            safe_memory_type,
            safe_agent_name,
            safe_location,
            safe_location_lines,
            safe_metadata,
            vec_str
        );
        conn.query(&insert_query)?;
    }

    for edge in edge_specs(&payload.metadata) {
        if !is_valid_relation_name(edge.rel_type) {
            continue;
        }
        if let crate::traits::TargetResolution::Resolved(target) =
            resolve_target_on_write(conn, namespace, &edge.target_id)
        {
            let target_safe = escape_ladybug_string(&target);
            let (from, to) = if edge.points_at_target {
                (safe_id.as_str(), target_safe.as_str())
            } else {
                (target_safe.as_str(), safe_id.as_str())
            };
            let edge_query = format!(
                "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{}', r.valid_from = {}, r.valid_to = 0, r.generation = 0, r.extractor = 'upsert', r.confidence = 1.0, r.evidence_id = '{}', r.origin = 'local' ON MATCH SET r.source = '{}', r.valid_from = {}, r.extractor = 'upsert', r.evidence_id = '{}'",
                from,
                to,
                non_quarantine_predicate("a"),
                non_quarantine_predicate("b"),
                edge.rel_type,
                safe_ns,
                edge_now,
                safe_id,
                safe_ns,
                edge_now,
                safe_id
            );
            conn.query(&edge_query)?;
        }
    }
    Ok(())
}
